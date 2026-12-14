//! Provider extensions: tool surface, registry routing and the out-of-process host.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Capabilities, ExecutionMode, Harness, HarnessConfig, HistoryCursor, Message,
    ModelRequest, ModelResponse, Provider, ProviderError, ProviderErrorKind, Role, RunOptions,
    Store, StreamCallback, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
    ToolSurface,
};
use bubblepaw_runner::{
    artifacts::ArtifactStore,
    codemode::CodeMode,
    provider::{ExtensionConfig, ExtensionProvider, ProviderRegistry, load_extensions},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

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
fn fake() -> ExtensionProvider {
    fake_with_capabilities(None)
}
fn fake_with_capabilities(caps: Option<Value>) -> ExtensionProvider {
    let args = caps
        .map(|v| vec![format!("--capabilities={v}")])
        .unwrap_or_default();
    let cfg = ExtensionConfig {
        id: "fake".into(),
        command: env!("CARGO_BIN_EXE_bubblepaw-fake-extension").into(),
        args,
        ..Default::default()
    };
    bubblepaw_runner::provider::extension_provider(cfg)
}
fn fake_with_env(id: &str, env: &[(&str, &str)]) -> ExtensionProvider {
    let env = env
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let cfg = ExtensionConfig {
        id: id.into(),
        command: env!("CARGO_BIN_EXE_bubblepaw-fake-extension").into(),
        env,
        ..Default::default()
    };
    bubblepaw_runner::provider::extension_provider(cfg)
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
async fn call(p: &ExtensionProvider, r: ModelRequest) -> Result<ModelResponse> {
    p.generate(r, Arc::new(|_| {}), CancellationToken::new())
        .await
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

#[path = "provider_ext/errors.rs"]
mod errors;
#[path = "provider_ext/execution_modes.rs"]
mod execution_modes;
#[path = "provider_ext/in_flight.rs"]
mod in_flight;
#[path = "provider_ext/routing.rs"]
mod routing;
#[path = "provider_ext/submission.rs"]
mod submission;
#[path = "provider_ext/tool_calls.rs"]
mod tool_calls;

#[tokio::test]
async fn extension_lifecycle_cursor_and_tool_surface() {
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
    );
    assert!(
        caps.tool_surface == ToolSurface::Code
            && p.capabilities("direct-model").tool_surface == ToolSurface::Direct
    );
    let st = call(&p, ext_step("direct-model", "hello", "e1", Some("m0")))
        .await
        .unwrap()
        .provider_state
        .unwrap();
    assert!(st["step_count"] == 1 && st["history"] == json!({"epoch":"e1","rewritten_from":"m0"}));
}

#[tokio::test]
async fn extension_tool_calls_round_trip_and_error_kinds_map() {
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

    let p = fake();
    for (name, kind) in [
        ("auth", ProviderErrorKind::Auth),
        (
            "rate_limit",
            ProviderErrorKind::RateLimit {
                resets_at: Some("2026-10-08T14:00:00Z".into()),
            },
        ),
    ] {
        let fut = call(
            &p,
            ext_step("direct-model", &format!("error {name}"), "e1", None),
        );
        let (res, rows) = bubblepaw_core::capture_request_usage(
            "s",
            Some("r"),
            bubblepaw_core::RequestKind::Main,
            fut,
        )
        .await;
        assert!(
            rows.len() == 1
                && rows[0].failed
                && ProviderError::of(&res.unwrap_err()).unwrap().kind == kind
        );
    }
}

#[tokio::test]
async fn extension_streaming_batches_flushes_and_does_not_retry_error() {
    let p = Arc::new(fake());
    p.start().await.unwrap();
    let pieces = vec!["猫🦀é"; 200];
    let (res, streamed) = stream_call(&p, &format!("text {}", pieces.join("|"))).await;
    assert!(
        streamed.concat() == pieces.concat()
            && res.unwrap().text == pieces.concat()
            && streamed.len() < 30
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let pc = p.clone();
    let task = tokio::spawn(async move {
        let cb = bubblepaw_core::text_callback(move |t| {
            let _ = tx.send(t.into());
        });
        pc.generate(
            ext_step("direct-model", "text-delay 2000 猫🦀", "e1", None),
            cb,
            CancellationToken::new(),
        )
        .await
    });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap(),
        "猫🦀"
    );
    assert!(!task.is_finished() && task.await.unwrap().unwrap().text == "猫🦀");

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
