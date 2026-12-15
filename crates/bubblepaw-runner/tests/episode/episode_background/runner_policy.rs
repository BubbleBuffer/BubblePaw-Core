use super::{MainModel, mk_summary, tpl};
use anyhow::Result;
use axum::{Json, Router, routing::post};
use bubblepaw_core::Store;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[test]
fn removed_episode_activation_flag_is_rejected() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_bubblepaw"))
        .args(["--episodes", "sessions"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unexpected argument '--episodes'"));
}

#[tokio::test]
async fn runner_explicit_episode_policy_gathers_responses_source_and_applies_at_pressure()
-> Result<()> {
    let episode_prompt = include_str!("../../../../bubblepaw-context/src/summary_prompt.txt")
        .split("{target}")
        .next()
        .unwrap();
    let (compactions, ordinary) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (sc, oc) = (compactions.clone(), ordinary.clone());
    let handler = move |Json(body): Json<Value>| {
        let (sc, oc) = (sc.clone(), oc.clone());
        async move {
            let inst = body["instructions"].as_str().unwrap_or("");
            let text = if inst.starts_with(episode_prompt) {
                sc.fetch_add(1, Ordering::SeqCst);
                "# Existing compaction\nRetained.".to_owned()
            } else if inst.contains("Which numbered boundary") {
                r#"{"choice":"none"}"#.to_owned()
            } else {
                oc.fetch_add(1, Ordering::SeqCst);
                " abc".repeat(35_000)
            };
            let ev = json!({"type":"response.completed","response":{"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}]}});
            (
                [("content-type", "text/event-stream")],
                format!("data: {ev}\n\n"),
            )
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/responses", post(handler))).await
    });
    struct AbortServer(tokio::task::JoinHandle<std::io::Result<()>>);
    impl Drop for AbortServer {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _server = AbortServer(server);
    let root = tempfile::tempdir()?;
    std::fs::create_dir_all(root.path().join(".bubblepaw"))?;
    std::fs::write(
        root.path().join(".bubblepaw/config.toml"),
        "[context.lcm]\nsummary_input = \"episode\"\n",
    )?;
    let db = root.path().join("archive.sqlite");
    let session = Store::open(&db)?.create_session("episodes always on")?.id;
    for index in 0..4 {
        let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_bubblepaw"))
            .args(["--provider", "api", "--read-only", "--trust-workspace"])
            .arg("--workspace")
            .arg(root.path())
            .arg("--db")
            .arg(&db)
            .args([
                "--base-url",
                &base_url,
                "--model",
                "fake-main",
                "--episode-summary-base-url=",
                "--episode-summary-reasoning-fields={}",
                "--compact-threshold-tokens",
                "100000",
                "run",
                &format!("request {index}"),
                "--session",
                &session,
            ])
            .env("OPENAI_API_KEY", "synthetic-key")
            .env_remove("OPENCODE_API_KEY")
            .env_remove("OPENROUTER_API_KEY")
            .output()
            .await?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let store = Store::open(&db)?;
        assert!(
            store.context_chapters(&session)?.is_empty()
                && store.context_decisions(&session)?.is_empty()
        );
        if index < 2 {
            assert!(
                store.context_episodes(&session)?.is_empty()
                    && compactions.load(Ordering::SeqCst) == 0
            );
        }
        if index == 1 {
            let est = mk_summary(&store, Arc::new(MainModel))?;
            let mut req = tpl();
            req.messages = store.messages(&session)?;
            assert!(
                est.estimated_tokens(&req) >= 50_000
                    && store.context_chapters(&session)?.is_empty()
            );
        } else if index == 3 {
            assert!(
                store.context_view(&session)?.is_some()
                    && !store.context_episodes(&session)?.is_empty()
                    && !store.context_subject_chapters(&session)?.is_empty()
            );
        }
    }
    let summary_calls = compactions.load(Ordering::SeqCst);
    assert_eq!(ordinary.load(Ordering::SeqCst), 4);
    assert!((1..=2).contains(&summary_calls), "calls={summary_calls}");
    Ok(())
}
