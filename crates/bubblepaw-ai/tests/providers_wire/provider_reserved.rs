//! Transport regression: reserved submission names and legacy output_schema handling.
use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
use bubblepaw_ai::adapter::{ChatCompletionsProvider, MessagesProvider, ResponsesProvider};
use bubblepaw_ai::{
    CancellationToken, JsonSchema, Message, ModelRequest, Provider, ReasoningEffort, Role,
    ToolDefinition,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug)]
enum Adapter {
    Chat,
    Messages,
    Responses,
    Codex,
}

#[derive(Clone)]
enum Mode {
    ToolCall { name: String, streamed: bool },
    JsonText,
}

#[derive(Clone)]
struct Fixture {
    adapter: Adapter,
    mode: Mode,
    requests: Arc<Mutex<Vec<Value>>>,
}

async fn reply(State(state): State<Fixture>, Json(body): Json<Value>) -> axum::response::Response {
    state.requests.lock().unwrap().push(body);
    match &state.mode {
        Mode::JsonText => {
            let text = r#"{"title":"ready","count":2}"#;
            match state.adapter {
                Adapter::Messages => Json(json!({"type":"message","role":"assistant","content":[{"type":"text","text":text}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}})).into_response(),
                Adapter::Responses | Adapter::Codex => {
                    let event = json!({"type":"response.completed","response":{"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}],"usage":{"input_tokens":2,"output_tokens":3}}});
                    ([("content-type", "text/event-stream")], format!("data: {event}\n\n")).into_response()
                }
                Adapter::Chat => Json(json!({"choices":[{"message":{"role":"assistant","content":text}}],"usage":{"prompt_tokens":2,"completion_tokens":3}})).into_response(),
            }
        }
        Mode::ToolCall { name, streamed } => {
            let arguments = json!({"value":17});
            let events = match state.adapter {
                Adapter::Chat => {
                    let call = json!({"id":"call","type":"function","function":{"name":name,"arguments":arguments.to_string()}});
                    if !streamed {
                        return Json(json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[call]},"finish_reason":"tool_calls"}]})).into_response();
                    }
                    let (start, end) = name.split_at(name.len() / 2);
                    vec![
                        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","type":"function","function":{"name":start,"arguments":""}}]}}]}),
                        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":end,"arguments":arguments.to_string()}}]},"finish_reason":"tool_calls"}]}),
                    ]
                }
                Adapter::Messages => {
                    let call = json!({"type":"tool_use","id":"call","name":name,"input":arguments});
                    if !streamed {
                        return Json(json!({"type":"message","role":"assistant","content":[call],"stop_reason":"tool_use"})).into_response();
                    }
                    vec![
                        json!({"type":"message_start","message":{"id":"fixture","type":"message","role":"assistant","content":[]}}),
                        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":name,"input":{}}}),
                        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":arguments.to_string()}}),
                        json!({"type":"content_block_stop","index":0}),
                        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                        json!({"type":"message_stop"}),
                    ]
                }
                Adapter::Responses | Adapter::Codex => vec![
                    json!({"type":"response.completed","response":{"output":[{"type":"function_call","call_id":"call","name":name,"arguments":arguments.to_string()}]}}),
                ],
            };
            let mut body = events
                .iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect::<String>();
            if matches!(state.adapter, Adapter::Chat) {
                body.push_str("data: [DONE]\n\n");
            }
            ([("content-type", "text/event-stream")], body).into_response()
        }
    }
}

async fn fixture(
    adapter: Adapter,
    mode: Mode,
) -> (Box<dyn Provider>, Fixture, tokio::task::JoinHandle<()>) {
    let state = Fixture {
        adapter,
        mode,
        requests: Arc::default(),
    };
    let app = Router::new()
        .route("/chat/completions", post(reply))
        .route("/messages", post(reply))
        .route("/responses", post(reply))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let auth_dir = tempfile::tempdir().unwrap();
    let auth = auth_dir.path().join("auth.json");
    std::fs::write(
        &auth,
        r#"{"tokens":{"access_token":"synthetic","account_id":"fixture"}}"#,
    )
    .unwrap();
    let provider: Box<dyn Provider> = match adapter {
        Adapter::Chat => Box::new(ChatCompletionsProvider::api_key("synthetic", base).unwrap()),
        Adapter::Messages => Box::new(MessagesProvider::api_key("synthetic", base).unwrap()),
        Adapter::Responses => Box::new(ResponsesProvider::api_key("synthetic", base).unwrap()),
        Adapter::Codex => Box::new(ResponsesProvider::codex_auth(&auth, base).unwrap()),
    };
    let task = tokio::spawn(async move {
        let _auth_dir = auth_dir;
        axum::serve(listener, app).await.unwrap();
    });
    (provider, state, task)
}

fn request(declaration: u8) -> ModelRequest {
    let mut request = ModelRequest {
        model: "fixture".into(),
        messages: vec![Message {
            id: "user".into(),
            session_id: "session".into(),
            role: Role::User,
            origin: None,
            content: bubblepaw_ai::text_blocks("Submit the current result."),
            tool_calls: vec![],
            tool_call_id: None,
            provider_state: None,
            is_error: false,
            created_at: String::new(),
            ..Default::default()
        }],
        ..Default::default()
    };
    if declaration > 0 {
        request.tools.push(ToolDefinition {
            name: if declaration == 1 { "ordinary" } else { "submit_result" }.into(),
            description: "Frozen declaration".into(),
            input_schema: json!({"type":"object","properties":{"old":{"type":"string"}},"required":["old"],"additionalProperties":false}),
            read_only: true,
            approval: Default::default(),
        });
        if declaration == 3 {
            request.disabled_tools = std::mem::take(&mut request.tools);
        }
    }
    request
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Answer {
    title: String,
    count: u32,
}

fn assert_no_response_schema(body: &Value) {
    assert!(body.get("output_schema").is_none());
    assert!(body.get("response_format").is_none());
    assert!(body["output_config"].get("format").is_none());
    assert!(body.get("text").is_none());
}

#[tokio::test]
async fn reserved_submission_and_undeclared_calls_bypass_frozen_declarations() {
    for adapter in [
        Adapter::Chat,
        Adapter::Messages,
        Adapter::Responses,
        Adapter::Codex,
    ] {
        for streamed in [false, true] {
            for declaration in 0..=3 {
                let case = format!("{adapter:?} streamed={streamed} declaration={declaration}");
                let (provider, state, server) = fixture(
                    adapter,
                    Mode::ToolCall {
                        name: "submit_result".into(),
                        streamed,
                    },
                )
                .await;
                let request = request(declaration);
                let frozen = request
                    .tools
                    .first()
                    .or_else(|| request.disabled_tools.first())
                    .cloned();
                let result = provider
                    .generate(request, Arc::new(|_| {}), CancellationToken::new())
                    .await
                    .unwrap_or_else(|error| panic!("{case}: {error}"));
                assert_eq!(result.tool_calls.len(), 1, "{case}");
                assert_eq!(result.tool_calls[0].name, "submit_result", "{case}");
                assert_eq!(
                    result.tool_calls[0].arguments,
                    json!({"value":17}),
                    "{case}"
                );
                let requests = state.requests.lock().unwrap();
                let body = &requests[0];
                if let Some(tool) = frozen {
                    let declaration = &body["tools"][0];
                    let schema = match adapter {
                        Adapter::Chat => &declaration["function"]["parameters"],
                        Adapter::Messages => &declaration["input_schema"],
                        _ => &declaration["parameters"],
                    };
                    assert_eq!(*schema, tool.input_schema);
                    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
                } else {
                    assert!(body.get("tools").is_none());
                }
                assert_no_response_schema(body);
                server.abort();
            }

            let (provider, _, server) = fixture(
                adapter,
                Mode::ToolCall {
                    name: "unknown".into(),
                    streamed,
                },
            )
            .await;
            let result = provider
                .generate(request(1), Arc::new(|_| {}), CancellationToken::new())
                .await
                .unwrap_or_else(|error| panic!("{adapter:?} streamed={streamed}: {error}"));
            assert_eq!(result.tool_calls.len(), 1, "{adapter:?}");
            assert_eq!(result.tool_calls[0].name, "unknown", "{adapter:?}");
            server.abort();
        }
    }
}

#[tokio::test]
async fn legacy_output_schema_never_reaches_provider_wire_and_effort_is_preserved() {
    let schema = json!({
        "type":"object","additionalProperties":false,
        "properties":{"title":{"type":"string"},"count":{"type":"integer"}},
        "required":["title","count"]
    });
    for adapter in [
        Adapter::Messages,
        Adapter::Responses,
        Adapter::Chat,
        Adapter::Codex,
    ] {
        let (provider, state, server) = fixture(adapter, Mode::JsonText).await;
        for effort in [None, Some(ReasoningEffort::High)] {
            let mut req = request(0);
            req.tools = vec![ToolDefinition {
                name: "submit_result".into(),
                description: "Submit the completed result.".into(),
                input_schema: schema.clone(),
                read_only: true,
                approval: Default::default(),
            }];
            req.output_schema = Some(JsonSchema::new("answer", schema.clone()).unwrap());
            req.reasoning_effort = effort;
            let tool_schema = req.tools[0].input_schema.clone();
            let result = provider
                .generate(req, Arc::new(|_| {}), CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(
                result.parse_json::<Answer>().unwrap(),
                Answer {
                    title: "ready".into(),
                    count: 2
                }
            );
            let body = state.requests.lock().unwrap().last().unwrap().clone();
            assert_no_response_schema(&body);
            let expected_effort = effort.unwrap_or_default().as_str();
            match adapter {
                Adapter::Messages => {
                    assert_eq!(body["output_config"], json!({"effort":expected_effort}));
                    assert_eq!(body["thinking"], json!({"type":"adaptive"}));
                    assert_eq!(body["tools"][0]["input_schema"], tool_schema);
                }
                Adapter::Responses | Adapter::Codex => {
                    assert_eq!(body["reasoning"]["effort"], expected_effort);
                    assert_eq!(body["tools"][0]["parameters"], tool_schema);
                }
                Adapter::Chat => {
                    assert_eq!(body["reasoning_effort"], expected_effort);
                    assert_eq!(body["tools"][0]["function"]["parameters"], tool_schema);
                }
            }
        }
        // Invalid legacy schema also stays off the wire and does not fail transport.
        let mut invalid = request(0);
        invalid.output_schema = Some(JsonSchema::new("answer", schema.clone()).unwrap());
        invalid.output_schema.as_mut().unwrap().schema =
            json!({"type":"object","properties":{"child":{"type":"object"}}});
        provider
            .generate(invalid, Arc::new(|_| {}), CancellationToken::new())
            .await
            .unwrap();
        assert_no_response_schema(state.requests.lock().unwrap().last().unwrap());
        server.abort();
    }
}
