use crate::common::ok_stdout;
use anyhow::{Result, bail};
use async_trait::async_trait;
use bubblepaw_core::*;
use bubblepaw_runner::trace::{JsonlTrace, TraceConfig, read_report};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

struct Script(AtomicUsize, bool, Option<Arc<Notify>>);
#[async_trait]
impl Provider for Script {
    async fn generate(
        &self,
        _: ModelRequest,
        text: StreamCallback,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        if let Some(n) = &self.2 {
            n.notify_one();
            cancel.cancelled().await;
            bail!("cancelled");
        }
        if self.1 {
            bail!("provider-private-failure");
        }
        text(StreamEvent::TextDelta("hello"));
        let r = self.0.fetch_add(1, Ordering::Relaxed);
        let calls = if r == 0 {
            vec![ToolCall {
                id: "outer".into(),
                name: "composite".into(),
                arguments: json!({}),
            }]
        } else {
            vec![]
        };
        let usage = Some(Usage {
            input_tokens: if r == 0 { 12 } else { 3 },
            output_tokens: if r == 0 { 7 } else { 2 },
            ..Default::default()
        });
        Ok(ModelResponse {
            text: if r == 0 {
                String::new()
            } else {
                "done-private-text".into()
            },
            tool_calls: calls,
            usage,
            provider_state: Some(json!({"authorization":"provider-private-state"})),
            ..Default::default()
        })
    }
}

struct FakeTool(bool);
#[async_trait]
impl Tool for FakeTool {
    fn definition(&self) -> ToolDefinition {
        let (n, s) = if self.0 {
            ("composite", json!({"type":"object"}))
        } else {
            ("exec", json!({"type":"object","required":["command"]}))
        };
        ToolDefinition {
            approval: Default::default(),
            name: n.into(),
            description: n.into(),
            input_schema: s,
            read_only: true,
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        Ok(ToolResult::text(json!({"status":"exited","handle":"process:fake","exitCode":9,"stdout":"private-stdout-data","headers":{"Authorization":"tool-private-credential"}}).to_string()))
    }
    async fn invoke_with_dispatcher(
        &self,
        ctx: ToolContext,
        a: Value,
        disp: ToolDispatcher,
    ) -> Result<ToolResult> {
        if !self.0 {
            return self.invoke(ctx, a).await;
        }
        let d = disp.with_execution("cell-42", "main", 7);
        d.invoke(ctx.clone(), "exec", json!({"command":{"parts":["echo ",""],"values":["private-value"]},"authorization":"input-private-credential"})).await?;
        anyhow::ensure!(
            d.invoke(ctx.clone(), "exec", json!({"wrong":true}))
                .await?
                .is_error
        );
        d.emit_output(
            &ctx,
            "cell-42",
            json!({"type":"execution","status":"failed","error":"private-output-error"}),
        )?;
        Ok(ToolResult::text("composition done"))
    }
}

fn open_trace(path: &Path, mode: ObservationMode, rot: Option<(u64, usize)>) -> Result<JsonlTrace> {
    let mut cfg = TraceConfig {
        path: path.to_owned(),
        mode,
        label: "revision-a".into(),
        max_payload_bytes: if mode == ObservationMode::Contents {
            128
        } else {
            512
        },
        ..Default::default()
    };
    if let Some((bytes, files)) = rot {
        (cfg.max_record_bytes, cfg.max_file_bytes, cfg.retained_files) = (1024, bytes, files);
    }
    JsonlTrace::open(cfg)
}

fn mk_harness(
    dir: &Path,
    trace: &JsonlTrace,
    p: Arc<dyn Provider>,
    tools: ToolRegistry,
) -> Result<(Harness, String)> {
    let store = Store::open(dir.join("archive.sqlite"))?;
    let sid = store.create_session("trace test")?.id;
    let cfg = HarnessConfig {
        observation: Some(trace.observation()),
        ..Default::default()
    };
    Ok((Harness::new(store, p, tools, cfg), sid))
}

async fn run_trace(path: &Path, mode: ObservationMode, fail: bool) -> Result<(Run, String)> {
    let trace = open_trace(path, mode, None)?;
    let (dir, mut reg) = (tempfile::tempdir()?, ToolRegistry::new());
    reg.register_host(Arc::new(FakeTool(false)))?;
    reg.register(Arc::new(FakeTool(true)))?;
    let (h, sid) = mk_harness(
        dir.path(),
        &trace,
        Arc::new(Script(AtomicUsize::new(0), fail, None)),
        reg,
    )?;
    let res = tokio::time::timeout(
        Duration::from_secs(10),
        h.prompt(&sid, "private-prompt", RunOptions::default()),
    )
    .await??;
    h.shutdown(Duration::from_secs(2)).await?;
    trace.finish(Duration::from_secs(2))?;
    Ok((res, std::fs::read_to_string(path)?))
}

#[tokio::test]
async fn metadata_contents_correlation_failures_and_redaction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let meta = dir.path().join("trace.jsonl");
    let (result, raw) = run_trace(&meta, ObservationMode::Metadata, false).await?;
    for s in [
        "private-prompt",
        "private-value",
        "done-private-text",
        "provider-private-state",
        "tool-private-credential",
        "input-private-credential",
        "private-stdout-data",
    ] {
        assert!(!raw.contains(s), "{s}");
    }
    let recs: Vec<Value> = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|e| e["record"].clone())
        .collect();
    let nested: Vec<_> = recs
        .iter()
        .filter(|r| r["kind"] == "tool_started" && r["metrics"]["nested"] == true)
        .collect();
    assert_eq!(nested.len(), 2);
    assert!(nested.iter().all(|c| {
        c["execution_id"] == "cell-42"
            && c["generation"] == 7
            && c["model_request_id"].is_string()
            && c["run_id"] == result.id
            && c.get("payload").is_none()
    }));
    let r = read_report(meta)?;
    assert!(
        result.status == "completed"
            && r.model_calls == 2
            && r.input_tokens == 15
            && r.output_tokens == 9
            && r.tool_errors == 1
            && r.process_nonzero_exits == 1
            && r.tool_calls["exec"] == 2
            && r.execution_errors == 1
    );

    let (_, craw) = run_trace(
        &dir.path().join("capped.jsonl"),
        ObservationMode::Contents,
        false,
    )
    .await?;
    let crecs: Vec<Value> = craw
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert!(
        crecs
            .iter()
            .any(|r| r["record"]["payload_truncated"] == true)
            && crecs
                .iter()
                .filter_map(|r| r["record"]["payload"].as_str())
                .all(|p| p.len() <= 128)
            && !craw.contains("provider-private-state")
    );

    let fail_path = dir.path().join("fail.jsonl");
    let (failed, fraw) = run_trace(&fail_path, ObservationMode::Metadata, true).await?;
    let fr = read_report(&fail_path)?;
    assert!(
        failed.status == "failed"
            && fr.model_calls == 1
            && fr.model_errors == 1
            && fr.model_calls_without_usage == 1
            && !fraw.contains("provider-private-failure")
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_steering_and_rotation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("trace.jsonl");
    let trace = open_trace(&path, ObservationMode::Metadata, None)?;
    let entered = Arc::new(Notify::new());
    let (h, sid) = mk_harness(
        dir.path(),
        &trace,
        Arc::new(Script(AtomicUsize::new(0), false, Some(entered.clone()))),
        ToolRegistry::default(),
    )?;
    h.start(&sid, "start", RunOptions::default())?;
    tokio::time::timeout(Duration::from_secs(2), entered.notified()).await?;
    h.steer(&sid, "private-steering-text")?;
    h.followup(&sid, "private-followup-text")?;
    assert!(h.cancel(&sid));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), h.wait_for_idle(&sid))
            .await??
            .status,
        "cancelled"
    );
    trace.finish(Duration::from_secs(2))?;
    let (r, raw) = (read_report(&path)?, std::fs::read_to_string(path)?);
    assert!(
        r.model_calls == 1
            && r.model_errors == 1
            && r.cancel_intents == 1
            && r.accepted_inputs["steer"] == 1
            && r.accepted_inputs["followup"] == 1
    );
    assert!(!raw.contains("private-steering-text") && !raw.contains("private-followup-text"));

    std::fs::create_dir(dir.path().join("rot.jsonl.1"))?;
    let rot = open_trace(
        &dir.path().join("rot.jsonl"),
        ObservationMode::Metadata,
        Some((1024, 2)),
    )?;
    for _ in 0..12 {
        rot.runtime_info(json!({"test":"forced rotation failure"}));
    }
    assert!(
        rot.finish(Duration::from_secs(2)).is_err()
            && rot.status().write_errors > 0
            && rot.status().dropped > 0
    );

    let cap_dir = dir.path().join("cap");
    std::fs::create_dir(&cap_dir)?;
    let cap_path = cap_dir.join("trace.jsonl");
    let cap = open_trace(&cap_path, ObservationMode::Metadata, Some((2048, 2)))?;
    cap.runtime_info(json!({"oversized":"x".repeat(4096)}));
    for _ in 0..16 {
        cap.runtime_info(json!({"test":"cap"}));
    }
    cap.finish(Duration::from_secs(2))?;
    let files: Vec<_> = std::fs::read_dir(&cap_dir)?.collect::<std::io::Result<_>>()?;
    let crep = read_report(cap_path)?;
    assert!(
        files.len() <= 2
            && files.iter().all(|f| f.metadata().unwrap().len() <= 2048)
            && crep.dropped_records == 1
            && crep.records > 0
    );
    Ok(())
}

#[test]
fn cli_trace_modes_report_default_off_and_reject_store_paths() {
    assert!(HarnessConfig::default().observation.is_none());
    let temp = tempfile::tempdir().unwrap();
    let (root, data, bin) = (
        temp.path(),
        temp.path().join("data"),
        env!("CARGO_BIN_EXE_bubblepaw"),
    );
    let run = |args: &[&str]| {
        Command::new(bin)
            .args(["--provider", "demo", "--workspace", root.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap()
    };

    let (db, path) = (root.join("trace.sqlite"), root.join("contents.jsonl"));
    let off = run(&[
        "--db",
        db.to_str().unwrap(),
        "run",
        "private-observation-sentinel",
    ]);
    assert!(
        off.status.success()
            && !root.join("off.jsonl").exists()
            && !String::from_utf8_lossy(&off.stderr).contains("tracing enabled")
    );

    let tf = path.to_str().unwrap();
    let out = run(&[
        "--db",
        db.to_str().unwrap(),
        "--trace-file",
        tf,
        "--trace-mode",
        "contents",
        "--trace-label",
        "cli-verification",
        "run",
        "private-observation-sentinel",
    ]);
    let contents = std::fs::read_to_string(&path).unwrap();
    assert!(
        out.status.success()
            && contents.contains("private-observation-sentinel")
            && contents.contains("source_fingerprint")
    );
    let r = ok_stdout(
        Command::new(bin)
            .args(["trace-report"])
            .arg(&path)
            .output()
            .unwrap(),
    );
    let report: Value = serde_json::from_slice(&r).unwrap();
    assert!(
        report["model_calls"].as_u64().unwrap() >= 2
            && report["tool_errors"] == 0
            && report["malformed_records"] == 0
    );

    for rel in ["catalog.db", "chats/new.db"] {
        let tf = data.join(rel);
        let out = run(&[
            "--data-dir",
            data.to_str().unwrap(),
            "--trace-file",
            tf.to_str().unwrap(),
            "run",
            "must be rejected",
        ]);
        assert!(
            !out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains("must be separate")
        );
    }
    assert!(!data.join("chats/new.db").exists());
}
