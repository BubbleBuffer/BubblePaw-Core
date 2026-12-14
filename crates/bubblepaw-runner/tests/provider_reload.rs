//! Live generations through synthetic loopback transports.
#[path = "support/chat_messages.rs"]
mod chat_messages;
use axum::{
    Router, extract::State, http::header, response::IntoResponse, response::Response, routing::post,
};
use bubblepaw_core::{
    CancellationToken, ModelRequest, Provider, ProviderError, ProviderErrorKind, Role,
};
use bubblepaw_runner::{
    config::{EffectiveConfig, LoadOptions},
    provider::LiveProviderConfig,
};
use chat_messages::uuid_message;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Notify;

const KEY_ENV: &str = "BP_PROVIDER_RELOAD_FIXTURE_KEY";
const CHILD_ENV: &str = "BP_PROVIDER_RELOAD_FIXTURE_CHILD";

fn load(path: &Path, text: &str) -> EffectiveConfig {
    let opts = LoadOptions {
        workspace: path.parent().unwrap().to_owned(),
        home: None,
        custom_file: Some(path.to_owned()),
        env: std::env::vars()
            .filter(|(n, _)| {
                n == KEY_ENV || matches!(n.as_str(), "PATH" | "SystemRoot" | "TEMP" | "TMP")
            })
            .collect(),
        cli: vec![],
    };
    EffectiveConfig::load_with_file(opts, path, text).unwrap()
}

fn apply(live: &LiveProviderConfig, path: &Path, text: &str) {
    let _u = live.lock_update().unwrap();
    live.apply_prepared(live.prepare(load(path, text)).unwrap());
}

fn config(base: &str, main: &str, kind: &str, models: &[&str]) -> String {
    let r = if kind == "chat-completions" {
        "reasoning_replay='all'\n"
    } else {
        ""
    };
    let models: String = models
        .iter()
        .map(|id| format!("[[providers.fixture.models]]\nid='{id}'\n{r}"))
        .collect();
    format!(
        "[model]\nmain='{main}'\nprovider='fixture'\n[providers.fixture]\nkind='{kind}'\nbase_url='{base}'\nkey_env='{KEY_ENV}'\n{models}"
    )
}

fn request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        messages: vec![uuid_message(
            "synthetic-session",
            Role::User,
            "synthetic task",
        )],
        ..Default::default()
    }
}

async fn generate(
    p: &impl Provider,
    req: ModelRequest,
) -> anyhow::Result<bubblepaw_core::ModelResponse> {
    p.generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
}

async fn text_for(p: &impl Provider, model: &str) -> String {
    generate(p, request(model)).await.unwrap().text
}

async fn fatal_req(p: &impl Provider, req: ModelRequest, frag: &str) {
    let err = generate(p, req).await.unwrap_err();
    assert_eq!(
        ProviderError::of(&err).map(|e| &e.kind),
        Some(&ProviderErrorKind::Fatal)
    );
    assert!(err.to_string().contains(frag), "unexpected error: {err}");
}

#[derive(Clone)]
struct Fixture {
    label: &'static str,
    messages: bool,
    requests: Arc<Mutex<Vec<Value>>>,
    raw_requests: Arc<Mutex<Vec<Vec<u8>>>>,
    block: Arc<AtomicBool>,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

async fn handle(State(s): State<Fixture>, body: String) -> Response {
    s.raw_requests
        .lock()
        .unwrap()
        .push(body.as_bytes().to_vec());
    let body: Value = serde_json::from_str(&body).unwrap();
    s.requests.lock().unwrap().push(body.clone());
    if s.block.swap(false, Ordering::SeqCst) {
        s.started.notify_one();
        s.release.notified().await;
    }
    let stream: String = if s.messages {
        [
            json!({"type":"message_start","message":{"id":"s","type":"message","role":"assistant","model":body["model"],"content":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"plan","signature":"sig"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call-1","name":"echo","input":{}}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ].iter().map(|e| format!("data: {e}\n\n")).collect()
    } else {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"id":"s","choices":[{"index":0,"delta":{"content":s.label,"reasoning_content":"r"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}})
        )
    };
    ([(header::CONTENT_TYPE, "text/event-stream")], stream).into_response()
}

async fn start(
    label: &'static str,
    messages: bool,
) -> (String, Fixture, tokio::task::JoinHandle<()>) {
    let state = Fixture {
        label,
        messages,
        requests: Arc::default(),
        raw_requests: Arc::default(),
        block: Arc::default(),
        started: Arc::default(),
        release: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/chat/completions", post(handle))
        .route("/messages", post(handle))
        .with_state(state.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, state, task)
}

#[test]
fn live_provider_reload_local_transports() {
    if std::env::var_os(CHILD_ENV).is_none() {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "live_provider_reload_local_transports",
            "--nocapture",
        ])
        .env_clear()
        .env(CHILD_ENV, "1")
        .env(KEY_ENV, "synthetic-local-fixture");
        #[cfg(windows)]
        for name in ["SystemRoot", "TEMP", "TMP"] {
            if let Some(val) = std::env::var_os(name) {
                cmd.env(name, val);
            }
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "fixture failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let (first_base, first, t1) = start("first", false).await;
            let (second_base, second, t2) = start("second", false).await;
            let initial = config(
                &first_base,
                "fixture/model-a",
                "chat-completions",
                &["model-a"],
            );
            std::fs::write(&path, &initial).unwrap();
            let live = Arc::new(LiveProviderConfig::new(load(&path, &initial)).unwrap());
            let original = live.snapshot();
            let initial_reply = generate(&*live, request("fixture/model-a")).await.unwrap();
            assert_eq!(initial_reply.text, "first");

            // In-flight request retains client, model and endpoint across reload.
            first.block.store(true, Ordering::SeqCst);
            let live_bg = live.clone();
            let running =
                tokio::spawn(async move { generate(&*live_bg, request("fixture/model-a")).await });
            tokio::time::timeout(std::time::Duration::from_secs(5), first.started.notified())
                .await
                .unwrap();
            let changed = config(
                &second_base,
                "fixture/model-b",
                "chat-completions",
                &["model-b"],
            );
            apply(&live, &path, &changed);
            assert_eq!(live.main_model(), "fixture/model-b");
            assert_eq!(text_for(&*live, "fixture/model-b").await, "second");
            first.release.notify_one();
            assert_eq!(running.await.unwrap().unwrap().text, "first");
            assert_eq!(
                first.requests.lock().unwrap().last().unwrap()["model"],
                "model-a"
            );
            assert_eq!(
                second.requests.lock().unwrap().last().unwrap()["model"],
                "model-b"
            );
            assert_eq!(
                text_for(&*original.registry, "fixture/model-a").await,
                "first"
            );

            // Invalid policy/client candidates publish nothing.
            let serving = live.snapshot();
            for bad in [
                config(
                    "http://example.com",
                    "fixture/model-b",
                    "chat-completions",
                    &["model-b"],
                ),
                changed.replace(KEY_ENV, "BP_UNKNOWN_FIXTURE_SECRET"),
            ] {
                assert!(live.prepare(load(&path, &bad)).is_err());
                assert!(Arc::ptr_eq(&serving, &live.snapshot()));
            }

            // Removed configured IDs stay tombstoned; bare IDs and re-adds work.
            fatal_req(&*live, request("fixture/model-a"), "removed").await;
            fatal_req(&*live, request("removed/model-b"), "unavailable").await;
            assert!(
                live.prepare(load(
                    &path,
                    &config(
                        &second_base,
                        "fixture/model-a",
                        "chat-completions",
                        &["model-b"]
                    )
                ))
                .is_err()
            );
            assert_eq!(text_for(&*live, "legacy-bare-model").await, "second");
            assert!(live.prepare(load(&path, &initial)).is_ok());

            // Same model at another endpoint or alias cannot receive old opaque reasoning.
            let mut assistant =
                uuid_message("synthetic-session", Role::Assistant, initial_reply.text);
            assistant.provider_state = initial_reply.provider_state;
            let preserved = assistant.provider_state.clone();
            let same_model = config(
                &second_base,
                "fixture/model-a",
                "chat-completions",
                &["model-a"],
            );
            let other_route = config(
                &first_base,
                "fixture/model-a",
                "chat-completions",
                &["model-a"],
            )
            .replace("providers.fixture", "providers.other")
            .replace("fixture/model-a", "other/model-a")
            .replace("provider='fixture'", "provider='other'");
            for (cfg_text, model, srv) in [
                (same_model, "fixture/model-a", &second),
                (other_route, "other/model-a", &first),
            ] {
                apply(&live, &path, &cfg_text);
                let mut replay = request(model);
                replay.messages.extend([
                    assistant.clone(),
                    uuid_message("synthetic-session", Role::User, "c"),
                ]);
                generate(&*live, replay).await.unwrap();
                assert!(
                    srv.requests.lock().unwrap().last().unwrap()["messages"][1]
                        .get("reasoning_content")
                        .is_none()
                );
                assert_eq!(assistant.provider_state, preserved);
            }
            fatal_req(&*live, request("fixture/model-a"), "unavailable").await;

            // Reload uses startup inputs; invalid config retains active snapshot.
            std::fs::write(&path, &changed).unwrap();
            live.reload().unwrap();
            assert_eq!(live.main_model(), "fixture/model-b");
            let serving = live.snapshot();
            std::fs::write(&path, "invalid = [").unwrap();
            assert!(live.reload().is_err());
            assert!(Arc::ptr_eq(&serving, &live.snapshot()));

            t1.abort();
            t2.abort();
            signed_guard::signed_messages_endpoint_guard(&path).await;
        });
}

#[test]
fn exec_applies_live_while_storage_cache_and_disabled_urls_are_retained() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let initial = "[model]\nmain='demo/test'\n[providers.opencode]\nbase_url=''\n[providers.opencode-messages]\nbase_url=''\n[storage]\narchive_after_days=5\n[web]\ncache_ttl_secs=7\n[exec]\nsync_timeout_secs=5\n";
    let live = LiveProviderConfig::new(load(&path, initial)).unwrap();
    let changed = initial.replace("sync_timeout_secs=5", "sync_timeout_secs=25");
    let exec_only = load(&path, &changed);
    assert!(
        !exec_only.restart_needed(live.startup_config())
            && !exec_only.same_provider_config(live.startup_config())
    );
    let changed = changed
        .replace("archive_after_days=5", "archive_after_days=9")
        .replace("cache_ttl_secs=7", "cache_ttl_secs=17");
    let effective = load(&path, &changed);
    assert!(
        effective.restart_needed(live.startup_config())
            && !effective.same_provider_config(live.startup_config())
    );
    let _u = live.lock_update().unwrap();
    let applied = live.apply_prepared(live.prepare(effective).unwrap());
    let eff = applied.effective.settings().unwrap();
    assert_eq!(
        (
            applied.settings.exec.sync_timeout_secs,
            applied.settings.storage.archive_after_days,
            applied.settings.web.cache_ttl_secs
        ),
        (25, 5, 7)
    );
    assert_eq!(
        applied.settings.providers["opencode"].base_url.as_deref(),
        Some("")
    );
    assert_eq!(
        (
            eff.storage.archive_after_days,
            eff.web.cache_ttl_secs,
            eff.exec.sync_timeout_secs
        ),
        (9, 17, 25)
    );
}

#[path = "provider_reload/extension_client.rs"]
mod extension_client;
#[path = "provider_reload/signed_guard.rs"]
mod signed_guard;
