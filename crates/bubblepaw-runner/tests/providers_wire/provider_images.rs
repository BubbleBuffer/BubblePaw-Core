use crate::http_server;
use anyhow::{Result, ensure};
use async_trait::async_trait;
use axum::{Json, Router, routing::post};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bubblepaw_core::{
    CancellationToken, Capabilities, Harness, HarnessConfig, ModelRequest, ModelResponse, Provider,
    Role, RunOptions, Store, StreamCallback, ToolRegistry,
};
use bubblepaw_runner::{
    artifacts::ArtifactStore,
    codemode::CodeMode,
    config::{EffectiveConfig, LoadOptions},
    images::ImageProvider,
    provider::{ChatCompletionsProvider, LiveProviderConfig, MessagesProvider, ResponsesProvider},
    tools::WorkspaceTools,
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

const PNG: &[u8] = include_bytes!("../fixtures/image-two-colors.png");

#[derive(Clone, Copy)]
enum Kind {
    Chat,
    Responses,
    Messages,
}

struct Fixture {
    _root: tempfile::TempDir,
    store: Store,
    session: String,
    manager: Arc<CodeMode>,
    harness: Harness,
}

impl Fixture {
    fn new(provider: Arc<dyn Provider>, model: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("diagram.png"), PNG).unwrap();
        let store = Store::in_memory().unwrap();
        let session = store.create_session("image transport").unwrap().id;
        let mut tools = ToolRegistry::new();
        tools.show_always(bubblepaw_runner::tools::ALWAYS_SHOWN_TOOLS.iter().copied());
        WorkspaceTools::new(root.path())
            .unwrap()
            .register(&mut tools, true, &store)
            .unwrap();
        let artifacts =
            Arc::new(ArtifactStore::new(root.path(), root.path().join("artifacts")).unwrap());
        let manager = Arc::new(CodeMode::new(root.path().to_owned(), artifacts).unwrap());
        manager.register(&mut tools, &store).unwrap();
        let harness = Harness::new(
            store.clone(),
            Arc::new(ImageProvider::new(provider, store.clone())),
            tools,
            HarnessConfig {
                execution_mode: bubblepaw_core::ExecutionMode::Js,
                model: model.into(),
                max_rounds: Some(4),
                ..Default::default()
            },
        );
        Self {
            _root: root,
            store,
            session,
            manager,
            harness,
        }
    }
}

fn provider(kind: Kind, key: String, base: &str) -> Arc<dyn Provider> {
    match kind {
        Kind::Chat => Arc::new(ChatCompletionsProvider::api_key(key, base).unwrap()),
        Kind::Responses => Arc::new(ResponsesProvider::api_key(key, base).unwrap()),
        Kind::Messages => Arc::new(MessagesProvider::api_key(key, base).unwrap()),
    }
}

fn reply(kind: Kind, first: bool) -> (&'static str, String) {
    let args = json!({"code":"await tools.read({path:'diagram.png'}); await tools.read({path:'diagram.png'}); return 'image read';"});
    let second = json!({"code":"return 'ordinary text result';"});
    match kind {
        Kind::Chat => ("application/json", json!({"choices":[{"message":if first {
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"image","type":"function","function":{"name":"js","arguments":args.to_string()}},{"id":"text","type":"function","function":{"name":"js","arguments":second.to_string()}}]})
        } else { json!({"role":"assistant","content":"done"}) },"finish_reason":if first {"tool_calls"} else {"stop"}}],"usage":{"prompt_tokens":2,"completion_tokens":2}}).to_string()),
        Kind::Messages => ("application/json", json!({"type":"message","role":"assistant","content":if first {
            json!([{"type":"tool_use","id":"image","name":"js","input":args},{"type":"tool_use","id":"text","name":"js","input":second}])
        } else { json!([{"type":"text","text":"done"}]) },"stop_reason":if first {"tool_use"} else {"end_turn"},"usage":{"input_tokens":2,"output_tokens":2}}).to_string()),
        Kind::Responses => {
            let output = if first {
                vec![json!({"type":"function_call","call_id":"image","name":"js","arguments":args.to_string()}), json!({"type":"function_call","call_id":"text","name":"js","arguments":second.to_string()})]
            } else {
                vec![json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]})]
            };
            let mut events: Vec<Value> = output.iter().enumerate()
                .map(|(i, item)| json!({"type":"response.output_item.done","output_index":i,"item":item}))
                .collect();
            if !first {
                events.insert(0, json!({"type":"response.output_text.delta","delta":"done"}));
            }
            events.push(json!({"type":"response.completed","response":{"status":"completed","output":output,"usage":{"input_tokens":2,"output_tokens":2}}}));
            ("text/event-stream", events.iter().map(|e| format!("data: {e}\n\n")).collect())
        }
    }
}

#[tokio::test]
async fn tool_images_reach_each_adapter_natively() {
    for kind in [Kind::Chat, Kind::Responses, Kind::Messages] {
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let r2 = requests.clone();
        let route = match kind {
            Kind::Chat => "/chat/completions",
            Kind::Responses => "/responses",
            Kind::Messages => "/messages",
        };
        let app = Router::new().route(
            route,
            post(move |Json(b): Json<Value>| {
                let r2 = r2.clone();
                async move {
                    let first = {
                        let mut v = r2.lock().unwrap();
                        v.push(b);
                        v.len() == 1
                    };
                    let (mime, body) = reply(kind, first);
                    ([("content-type", mime)], body)
                }
            }),
        );
        let (base, srv) = http_server::serve(app).await;
        let fixture = Fixture::new(provider(kind, "synthetic-key".into(), &base), "fixture");
        let run = fixture
            .harness
            .prompt(
                &fixture.session,
                "Inspect the diagram.",
                RunOptions::default(),
            )
            .await
            .unwrap();
        assert!(run.error.is_none(), "{:?}", run.error);
        {
            let reqs = requests.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            let encoded = STANDARD.encode(PNG);
            let data_url = format!("data:image/png;base64,{encoded}");
            assert_eq!(reqs[1].to_string().matches(&encoded).count(), 1);
            assert!(!reqs[1].to_string().contains("BubblePawImage"));
            match kind {
                Kind::Chat => {
                    let msgs = reqs[1]["messages"].as_array().unwrap();
                    let tools: Vec<_> = msgs
                        .iter()
                        .enumerate()
                        .filter(|(_, m)| m["role"] == "tool")
                        .collect();
                    assert_eq!(
                        (
                            tools.len(),
                            tools[0].1["tool_call_id"].as_str(),
                            tools[1].1["tool_call_id"].as_str()
                        ),
                        (2, Some("image"), Some("text"))
                    );
                    assert_eq!(
                        msgs[tools[1].0 + 1]["content"][1]["image_url"]["url"],
                        data_url
                    );
                }
                Kind::Responses => {
                    let res: Vec<_> = reqs[1]["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|i| i["type"] == "function_call_output")
                        .collect();
                    assert_eq!(
                        (
                            res.len(),
                            res[0]["output"][1]["type"].as_str(),
                            res[0]["output"][1]["image_url"].as_str()
                        ),
                        (2, Some("input_image"), Some(data_url.as_str()))
                    );
                }
                Kind::Messages => {
                    let res: Vec<_> = reqs[1]["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .flat_map(|m| m["content"].as_array().unwrap())
                        .filter(|b| b["type"] == "tool_result")
                        .collect();
                    assert_eq!(res.len(), 2);
                    assert_eq!(
                        res[0]["content"][1]["source"],
                        json!({"type":"base64","media_type":"image/png","data":encoded})
                    );
                }
            }
            assert!(
                fixture
                    .store
                    .messages(&fixture.session)
                    .unwrap()
                    .iter()
                    .all(|m| !m.text().contains(&encoded))
            );
        }
        fixture.manager.shutdown().await;
        srv.abort();
    }
}

#[test]
fn configured_image_capability_is_pinned_to_the_live_provider_generation() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    let cfg = |enabled: bool| {
        EffectiveConfig::load_with_file(
            LoadOptions { workspace: root.path().to_owned(), home: None, custom_file: Some(path.clone()), env: Vec::new(), cli: Vec::new() },
            &path,
            &format!("[model]\nprovider='demo'\nmain='demo/fixture'\n[providers.demo]\nkind='scripted'\nmodels=[{{id='fixture',image_input={enabled}}}]\n"),
        ).unwrap()
    };
    let live = Arc::new(
        LiveProviderConfig::new(cfg(false))
            .unwrap()
            .with_image_store(Store::in_memory().unwrap()),
    );
    let (model, old) = live.request_binding();
    assert!(!old.capabilities(&model).image_input);
    live.apply_prepared(live.prepare(cfg(true)).unwrap());
    let (_, new) = live.request_binding();
    assert!(new.capabilities(&model).image_input && !old.capabilities(&model).image_input);
}

struct Limited {
    inner: Arc<dyn Provider>,
    calls: Arc<AtomicUsize>,
}
#[async_trait]
impl Provider for Limited {
    fn capabilities(&self, model: &str) -> Capabilities {
        self.inner.capabilities(model)
    }
    async fn generate(
        &self,
        mut req: ModelRequest,
        on_text: StreamCallback,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        ensure!(
            self.calls.fetch_add(1, Ordering::SeqCst) < 4,
            "live limit exceeded"
        );
        req.max_output_tokens = Some(512);
        self.inner.generate(req, on_text, cancel).await
    }
}
async fn live(kind: Kind) {
    if std::env::var("BP_LIVE_IMAGES").as_deref() != Ok("1") {
        return;
    }
    let Ok(key) = std::env::var("OPENROUTER_API_KEY") else {
        return;
    };
    let model = std::env::var("BP_LIVE_IMAGES_MODEL").unwrap_or_else(|_| {
        match kind {
            Kind::Responses => "openai/gpt-4.1-nano",
            Kind::Chat | Kind::Messages => "google/gemini-2.5-flash-lite",
        }
        .into()
    });
    let inner = Arc::new(Limited {
        inner: provider(kind, key, "https://openrouter.ai/api/v1"),
        calls: Arc::default(),
    });
    let fixture = Fixture::new(inner, &model);
    let result = fixture.harness.prompt(&fixture.session, "Use js and tools.read({path:'diagram.png'}) to inspect diagram.png. State the left and right half colors in one short sentence.", RunOptions { max_tool_calls: Some(8), ..Default::default() }).await.unwrap();
    assert!(result.error.is_none(), "{:?}", result.error);
    let text = result.text.unwrap_or_default().to_lowercase();
    assert!(
        fixture
            .store
            .messages(&fixture.session)
            .unwrap()
            .iter()
            .any(|m| m.role == Role::Tool && m.images().next().is_some())
    );
    assert!(
        text.find("left")
            .zip(text.find("right"))
            .zip(text.find("red").zip(text.find("blue")))
            .is_some_and(|((l, r), (rd, b))| (l < r) == (rd < b))
    );
    fixture.manager.shutdown().await;
}
#[tokio::test]
#[ignore = "paid OpenRouter image acceptance; requires explicit environment gate"]
async fn live_openrouter_chat_read_js_image() {
    live(Kind::Chat).await;
}
#[tokio::test]
#[ignore = "paid OpenRouter image acceptance; requires explicit environment gate"]
async fn live_openrouter_responses_read_js_image() {
    live(Kind::Responses).await;
}
