//! Provider extensions: lifecycle, tool calls, redaction, routing and submission guards.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Capabilities, EventKind, Harness, HarnessConfig, HistoryCursor, Message,
    ModelRequest, ModelResponse, Provider, ProviderError, ProviderErrorKind, ReasoningEffort, Role,
    RunOptions, Store, StreamCallback, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
    ToolSurface,
};
use bubblepaw_runner::{
    config::{EffectiveConfig, LoadOptions},
    provider::{ExtensionConfig, ExtensionProvider, LiveProviderConfig, ProviderRegistry},
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[path = "../support/fixture_binary.rs"]
mod fixture_binary;

struct Named(&'static str);
#[async_trait]
impl Tool for Named {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            approval: Default::default(),
            name: self.0.into(),
            description: "test".into(),
            read_only: true,
            input_schema: json!({"type":"object"}),
        }
    }
    async fn invoke(&self, _: ToolContext, input: Value) -> Result<ToolResult> {
        Ok(ToolResult::text(
            json!({"tool":self.0,"value":input["value"]}).to_string(),
        ))
    }
}

struct CountedEcho(Arc<AtomicUsize>);
#[async_trait]
impl Tool for CountedEcho {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            approval: Default::default(),
            name: "echo".into(),
            description: "counted".into(),
            input_schema: json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"],"additionalProperties":false}),
            read_only: false,
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::text("should never execute"))
    }
}

#[derive(Default)]
struct Probe {
    requests: Mutex<Vec<ModelRequest>>,
    closed: Mutex<Vec<String>>,
}
#[async_trait]
impl Provider for Probe {
    fn capabilities(&self, m: &str) -> Capabilities {
        Capabilities {
            context_window: Some(m.len()),
            ..Default::default()
        }
    }
    async fn generate(
        &self,
        r: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.requests.lock().unwrap().push(r);
        Ok(ModelResponse::default())
    }
    async fn close_session(&self, sid: &str) -> Result<()> {
        self.closed.lock().unwrap().push(sid.into());
        Ok(())
    }
}

fn step(m: &str, s: &str, epoch: &str, rw: Option<&str>) -> ModelRequest {
    ModelRequest {
        model: m.into(),
        session_id: s.into(),
        history: HistoryCursor {
            epoch: epoch.into(),
            rewritten_from: rw.map(Into::into),
        },
        ..Default::default()
    }
}
fn fake_cmd() -> std::path::PathBuf {
    fixture_binary::resolve(
        env!("CARGO_BIN_EXE_bubblepaw-fake-extension"),
        "bubblepaw-fake-extension",
    )
}
fn fake() -> ExtensionProvider {
    fake_with_capabilities(None)
}
fn fake_with_capabilities(caps: Option<Value>) -> ExtensionProvider {
    let args = caps
        .map(|v| vec![format!("--capabilities={v}")])
        .unwrap_or_default();
    bubblepaw_runner::provider::extension_provider(ExtensionConfig {
        id: "fake".into(),
        command: fake_cmd(),
        args,
        ..Default::default()
    })
}
fn fake_with_env(id: &str, env: &[(&str, &str)]) -> ExtensionProvider {
    bubblepaw_runner::provider::extension_provider(ExtensionConfig {
        id: id.into(),
        command: fake_cmd(),
        env: env
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect(),
        ..Default::default()
    })
}
fn ext_step(m: &str, content: &str, epoch: &str, rw: Option<&str>) -> ModelRequest {
    let msg = Message {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: "s".into(),
        role: Role::User,
        content: bubblepaw_core::text_blocks(content),
        created_at: "2026-10-08T00:00:00Z".into(),
        ..Default::default()
    };
    ModelRequest {
        messages: vec![msg],
        ..step(m, "s", epoch, rw)
    }
}
async fn call(p: &impl Provider, r: ModelRequest) -> Result<ModelResponse> {
    p.generate(r, Arc::new(|_| {}), CancellationToken::new())
        .await
}
async fn call_err(p: &impl Provider, r: ModelRequest) -> anyhow::Error {
    call(p, r).await.unwrap_err()
}
async fn stream_call(p: &ExtensionProvider, cmd: &str) -> (Result<ModelResponse>, Vec<String>) {
    let sink = Arc::new(Mutex::new(Vec::<String>::new()));
    let s2 = sink.clone();
    let cb = bubblepaw_core::text_callback(move |t| s2.lock().unwrap().push(t.into()));
    let res = p
        .generate(
            ext_step("direct-model", cmd, "e1", None),
            cb,
            CancellationToken::new(),
        )
        .await;
    let out = sink.lock().unwrap().clone();
    (res, out)
}
async fn wait_log(log: &Path, needle: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !std::fs::read_to_string(log)
            .unwrap_or_default()
            .contains(needle)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}
fn load_cfg(path: &Path, text: &str) -> EffectiveConfig {
    let opts = LoadOptions {
        workspace: path.parent().unwrap().to_owned(),
        home: None,
        custom_file: Some(path.to_owned()),
        env: std::env::vars()
            .filter(|(n, _)| matches!(n.as_str(), "PATH" | "SystemRoot" | "TEMP" | "TMP"))
            .collect(),
        cli: vec![],
    };
    EffectiveConfig::load_with_file(opts, path, text).unwrap()
}

#[tokio::test]
async fn extension_lifecycle_tool_calls_cursor_and_failover() {
    let p0 = fake();
    let tok = CancellationToken::new();
    tok.cancel();
    let err = p0
        .generate(
            ext_step("direct-model", "hi", "e1", None),
            Arc::new(|_| {}),
            tok,
        )
        .await
        .unwrap_err();
    assert!(ProviderError::of(&err).unwrap().message == "cancelled" && p0.models().is_empty());

    let p = fake();
    p.start().await.unwrap();
    let ids: Vec<_> = p.models().into_iter().map(|m| m.id).collect();
    let caps = p.capabilities("code-model");
    assert!(
        ids == ["code-model", "direct-model"]
            && caps.context_window == Some(200_000)
            && caps.stateful
            && caps.tool_surface == ToolSurface::Code
            && p.capabilities("direct-model").tool_surface == ToolSurface::Direct
    );
    let st = call(&p, ext_step("direct-model", "hello", "e1", Some("m0")))
        .await
        .unwrap()
        .provider_state
        .unwrap();
    assert!(st["step_count"] == 1 && st["history"] == json!({"epoch":"e1","rewritten_from":"m0"}));

    let store = Store::in_memory().unwrap();
    let sid = store.create_session("ext").unwrap().id;
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(Named("echo"))).unwrap();
    let mut reg = ProviderRegistry::new("demo", Arc::new(Probe::default()));
    reg.insert("fake", Arc::new(fake())).unwrap();
    let h = Harness::new(
        store.clone(),
        Arc::new(reg),
        tools,
        HarnessConfig {
            model: "fake/direct-model".into(),
            ..Default::default()
        },
    );
    let run = h.prompt(&sid, "call", RunOptions::default()).await.unwrap();
    assert_eq!(
        run.text.as_deref(),
        Some(r#"tool result: {"tool":"echo","value":"hi"}"#)
    );
    let msgs = store.messages(&sid).unwrap();
    assert_eq!(
        msgs[1].provider_state.as_ref().unwrap()["history"]["epoch"],
        msgs[3].provider_state.as_ref().unwrap()["history"]["epoch"]
    );

    let mut reg = ProviderRegistry::new("demo", Arc::new(Probe::default()));
    reg.insert(
        "cc-a",
        Arc::new(fake_with_env("cc-a", &[("BP_FAKE_FAIL", "usage_limit")])),
    )
    .unwrap();
    reg.insert(
        "cc-b",
        Arc::new(fake_with_env("cc-b", &[("BP_FAKE_ENV", "b")])),
    )
    .unwrap();
    let err = call_err(&reg, ext_step("cc-a/direct-model", "hi", "e1", None)).await;
    assert_eq!(
        ProviderError::of(&err).unwrap().message,
        "extension usage limit reached: five_hour, resets 2026-10-19T18:00:00Z"
    );
    reg.set_model_fallbacks("cc-a/direct-model".into(), vec!["cc-b/direct-model".into()])
        .unwrap();
    let resp = call(&reg, ext_step("cc-a/direct-model", "hi", "e2", None))
        .await
        .unwrap();
    let st = resp.provider_state.as_ref().unwrap();
    assert!(
        resp.text == "ok"
            && st["_bubblepaw_selected_model"] == "cc-b/direct-model"
            && st["_bubblepaw_fallback_from"] == json!(["cc-a/direct-model"])
    );

    for (env, exp_model, exp_priced) in [
        (
            &[("BP_FAKE_REPORTED_MODEL", "claude-haiku-5-5")][..],
            "claude-haiku-5-5",
            true,
        ),
        (&[], "haiku", false),
    ] {
        let prov = fake_with_env("claude-code", env);
        let (res, rows) = bubblepaw_core::capture_request_usage(
            "s",
            Some("r"),
            bubblepaw_core::RequestKind::Main,
            call(&prov, ext_step("haiku", "hi", "e1", None)),
        )
        .await;
        res.unwrap();
        let at = bubblepaw_runner::pricing::instant(&rows[0].created_at);
        let priced = bubblepaw_runner::pricing::PriceTable::shared()
            .usage_cost(&rows[0].model, &rows[0].usage, at)
            .is_some();
        assert!(rows[0].model == exp_model && !rows[0].failed && priced == exp_priced);
    }

    let (codex, other) = (Arc::new(Probe::default()), Arc::new(Probe::default()));
    let mut switch_reg = ProviderRegistry::new("codex", codex.clone());
    switch_reg.insert("other", other.clone()).unwrap();
    for m in ["codex/gpt-y", "other/m1", "other/m1"] {
        call(&switch_reg, step(m, "s", "e1", Some("x")))
            .await
            .unwrap();
    }
    assert_eq!(*codex.closed.lock().unwrap(), ["s"]);
    let reqs = other.requests.lock().unwrap();
    assert!(
        reqs[0].model == "m1"
            && reqs[0].history.epoch != "e1"
            && reqs[0].history.rewritten_from.is_none()
            && reqs[1].history.epoch == reqs[0].history.epoch
    );

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let command = serde_json::to_string(&fake_cmd()).unwrap();
    let initial =
        format!("[model]\nmain='fixture/test'\n[extensions.fixture]\ncommand={command}\n");
    let live = LiveProviderConfig::new(load_cfg(&cfg_path, &initial)).unwrap();
    let mut r = ext_step("fixture/test", "hi", "host-epoch", None);
    r.session_id = "synthetic-session".into();
    let orig = call(&live, r.clone())
        .await
        .unwrap()
        .provider_state
        .unwrap();
    assert_eq!(orig["history"]["epoch"], "host-epoch");
    let changed = initial.replace(
        &format!("command={command}"),
        "command='this-edited-extension-needs-a-restart'",
    );
    {
        let _u = live.lock_update().unwrap();
        live.apply_prepared(live.prepare(load_cfg(&cfg_path, &changed)).unwrap());
    }
    let next = call(&live, r.clone())
        .await
        .unwrap()
        .provider_state
        .unwrap();
    let followup = call(&live, r).await.unwrap().provider_state.unwrap();
    assert!(
        orig["pid"] == next["pid"]
            && next["history"]["epoch"] != "host-epoch"
            && next["history"]["epoch"] == followup["history"]["epoch"]
            && followup["step_count"] == 3
            && live
                .snapshot()
                .effective
                .restart_needed(live.startup_config())
    );
    live.close_session("synthetic-session").await.unwrap();
}

#[tokio::test]
async fn extension_cancel_crash_respawn_and_no_retry_after_text() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("steps.jsonl");
    let prov = Arc::new(fake_with_env(
        "fake",
        &[("BP_FAKE_STEP_LOG", log.to_str().unwrap())],
    ));
    prov.start().await.unwrap();
    let token = CancellationToken::new();
    let (p, t) = (prov.clone(), token.clone());
    let task = tokio::spawn(async move {
        p.generate(
            ext_step("direct-model", "hang", "e1", None),
            Arc::new(|_| {}),
            t,
        )
        .await
    });
    wait_log(&log, "\"hang\"").await;
    token.cancel();
    let err = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(ProviderError::of(&err).unwrap().message, "cancelled");

    let before = call(&*prov, ext_step("direct-model", "x", "e1", None))
        .await
        .unwrap()
        .provider_state
        .unwrap();
    let p = prov.clone();
    let slow =
        tokio::spawn(
            async move { call(&*p, ext_step("direct-model", "sleep 2000", "e1", None)).await },
        );
    wait_log(&log, "\"sleep 2000\"").await;
    let e1 = call_err(&*prov, ext_step("direct-model", "exit", "e1", None)).await;
    let e2 = slow.await.unwrap().unwrap_err();
    assert!(
        ProviderError::of(&e1).unwrap().kind == ProviderErrorKind::Transient
            && ProviderError::of(&e2).unwrap().kind == ProviderErrorKind::Transient
    );
    let after = call(&*prov, ext_step("direct-model", "x", "e1", Some("m3")))
        .await
        .unwrap()
        .provider_state
        .unwrap();
    assert!(
        after["pid"] != before["pid"]
            && after["history"]["epoch"] != "e1"
            && after["history"]["rewritten_from"] == Value::Null
    );

    let p_err = fake();
    let (res_err, strm) = stream_call(&p_err, "text-error 尾|猫|🦀").await;
    let err = res_err.unwrap_err();
    assert!(
        strm.concat() == "尾猫🦀"
            && ProviderError::of(&err).unwrap().published
            && !bubblepaw_core::provider_error_retryable(&err)
    );
    assert_eq!(
        call(&p_err, ext_step("direct-model", "hello", "e1", None))
            .await
            .unwrap()
            .provider_state
            .unwrap()["step_count"],
        2
    );
}

#[tokio::test]
async fn extension_errors_hide_raw_text_stderr_and_redact_secrets() {
    let p = fake();
    for (cmd, expected) in [
        (
            "raw-error auth|RAW_RPC_ERROR_SENTINEL",
            "extension authentication failed",
        ),
        (
            "option-error output_schema|RAW_RPC_ERROR_SENTINEL",
            "extension rejected output_schema",
        ),
        ("raw-error transient|cancelled", "cancelled"),
        ("stderr-exit RAW_STDERR_SENTINEL", "extension fake exited"),
        ("invalid-step", "extension fake sent an invalid step result"),
    ] {
        let err = call_err(&p, ext_step("direct-model", cmd, "e1", None)).await;
        assert_eq!(ProviderError::of(&err).unwrap().message, expected);
        let full = format!("{err:#}");
        assert!(
            !full.contains("RAW_RPC_ERROR_SENTINEL")
                && !full.contains("RAW_STDERR_SENTINEL")
                && !full.contains("RAW_INVALID_STEP_SENTINEL")
        );
    }

    let fp = fake_with_env("fake", &[("FAKE_API_TOKEN", "configured-secret-value")]);
    let cmd = "raw-error fatal|Bad --foo configured-secret-value Bearer bearer-secret ANTHROPIC_API_KEY=env-secret";
    let err = call_err(&fp, ext_step("direct-model", cmd, "e1", None)).await;
    let typed = ProviderError::of(&err).unwrap();
    assert_eq!(typed.kind, ProviderErrorKind::Fatal);
    assert_eq!(
        typed.message,
        "extension request failed: Bad --foo [redacted] Bearer [redacted] ANTHROPIC_API_KEY=[redacted]"
    );
    let empty = call_err(
        &fp,
        ext_step("direct-model", "raw-error fatal|", "e1", None),
    )
    .await;
    assert_eq!(
        ProviderError::of(&empty).unwrap().message,
        "extension request failed"
    );
}

#[tokio::test]
async fn extension_invalid_tool_args_and_submission_guards() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("rejected.db"))?;
    let sid = store.create_session("rejected")?.id;
    let inv = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CountedEcho(inv.clone())))?;
    let h = Harness::new(
        store.clone(),
        Arc::new(fake()),
        tools,
        HarnessConfig {
            model: "direct-model".into(),
            ..Default::default()
        },
    );
    let run = h
        .prompt(&sid, "bad-call schema", RunOptions::default())
        .await?;
    assert_eq!(
        (run.status.as_str(), inv.load(Ordering::SeqCst)),
        ("completed", 0)
    );
    assert!(store.pending_effects(&sid)?.is_empty());
    let db = rusqlite::Connection::open(store.chat_path(&sid)?.unwrap())?;
    let effects: i64 = db.query_row("SELECT COUNT(*) FROM effects", [], |r| r.get(0))?;
    assert_eq!(effects, 0);
    let usage = run.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (10, 4));
    let rows = store.request_usage()?;
    let billed = rows
        .iter()
        .fold(bubblepaw_core::Usage::default(), |mut a, r| {
            a.add(&r.usage);
            a
        });
    assert_eq!((rows.len(), billed), (2, usage));
    let msgs = store.messages(&sid)?;
    let tc = &msgs
        .iter()
        .find(|m| !m.tool_calls.is_empty())
        .unwrap()
        .tool_calls[0];
    let rej = msgs.iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(
        tc.id == "bad-extension-call"
            && rej.tool_call_id.as_deref() == Some("bad-extension-call")
            && rej.is_error
    );
    let evs = h.events_after(0, Some(&sid), 100)?;
    assert!(
        evs.iter().filter(|e| matches!(&e.kind, EventKind::ToolStarted { call } if call.id == "bad-extension-call")).count() == 1
            && evs.iter().filter(|e| matches!(&e.kind, EventKind::ToolFinished { call_id, result, .. } if call_id == "bad-extension-call" && result.is_error)).count() == 1
    );

    let mut bad = ext_step("direct-model", "call unknown", "e1", None);
    bad.tools.clear();
    let err = call_err(&fake(), bad).await;
    let typed = ProviderError::of(&err).unwrap();
    assert!(
        typed.kind == ProviderErrorKind::Fatal
            && typed.message.contains("unavailable tool")
            && typed.usage.as_ref().unwrap().input_tokens == 5
    );

    let pu = fake_with_capabilities(None);
    let mut r = ext_step("direct-model", "hello", "e1", None);
    r.reasoning_effort = Some(ReasoningEffort::High);
    let err = call_err(&pu, r).await;
    let typed = ProviderError::of(&err).unwrap();
    assert!(
        typed.kind == ProviderErrorKind::Fatal
            && typed.message == "extension fake does not support reasoning_effort"
    );
    assert_eq!(
        call(&pu, ext_step("direct-model", "hello", "e1", None))
            .await?
            .provider_state
            .unwrap()["step_count"],
        1
    );
    Ok(())
}
