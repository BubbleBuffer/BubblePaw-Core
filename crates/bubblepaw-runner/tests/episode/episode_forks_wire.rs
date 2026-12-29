//! Summary forks on the Messages and Responses wires: the fork body keeps the
//! main body's instructions, tools and prefix up to the cut, byte for byte.
use anyhow::Result;
use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use bubblepaw_core::{
    CancellationToken, Message, ModelRequest, Provider, ReasoningEffort, Role, Store, ToolCall,
    ToolDefinition,
};
use bubblepaw_runner::{
    episode_models::{
        EpisodeFork, EpisodeModelConfig, EpisodeModels, HttpEpisodeModels, SummaryInput,
    },
    model_roles::ModelRoles,
    provider::{MessagesProvider, ProviderRegistry, ResponsesProvider},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

const SUMMARY: &str = "# Recorded fix\nFailure remains [source-t2] [call-2].\nOpen: repair";
type Rows = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

async fn serve(path: &'static str, events: Vec<Value>) -> Result<(String, Rows)> {
    let rows = Rows::default();
    let stream: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    let app = Router::new()
        .route(
            path,
            post(
                move |State(rows): State<Rows>, headers: HeaderMap, Json(body): Json<Value>| {
                    let stream = stream.clone();
                    async move {
                        rows.lock().unwrap().push((headers, body));
                        ([("content-type", "text/event-stream")], stream)
                    }
                },
            ),
        )
        .with_state(rows.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", l.local_addr()?);
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    Ok((base, rows))
}

fn msg(session: &str, id: &str, role: Role, content: &str) -> Message {
    Message {
        id: id.into(),
        session_id: session.into(),
        role,
        content: bubblepaw_core::text_blocks(content),
        ..Default::default()
    }
}

fn request(
    session: &str,
    model: &str,
    state: impl Fn(usize) -> Value,
    adapter: &str,
    native_model: &str,
) -> ModelRequest {
    let step = |i: usize, text: &str| {
        let mut a = msg(session, &format!("source-a{i}"), Role::Assistant, text);
        a.tool_calls.push(ToolCall {
            id: format!("call-{i}"),
            name: "js".into(),
            arguments: json!({}),
        });
        a.provider_state = Some(
            bubblepaw_core::with_provider_state_origin(
                state(i),
                adapter,
                Some(native_model),
                "native",
            )
            .unwrap(),
        );
        let mut t = msg(session, &format!("source-t{i}"), Role::Tool, "result");
        t.tool_call_id = Some(format!("call-{i}"));
        [a, t]
    };
    let mut messages = vec![msg(session, "source-u", Role::User, "Fix the failure")];
    messages.extend(step(1, ""));
    messages.extend(step(2, "Checking"));
    let tool = ToolDefinition {
        name: "js".into(),
        description: "Frozen js declaration".into(),
        input_schema: json!({"type":"object"}),
        read_only: false,
        approval: Default::default(),
    };
    ModelRequest {
        model: model.into(),
        system_prompt: "Frozen original opening instructions".into(),
        messages,
        tools: vec![tool],
        max_output_tokens: Some(8000),
        reasoning_effort: Some(ReasoningEffort::High),
        session_id: session.into(),
        ..Default::default()
    }
}

async fn main_then_fork(
    provider: Arc<dyn Provider>,
    store: Store,
    request: ModelRequest,
    rows: Rows,
) -> Result<Vec<(HeaderMap, Value)>> {
    let session = request.session_id.clone();
    let registry = Arc::new(ProviderRegistry::new("p", provider));
    registry.set_usage_store(store.clone());
    store
        .cache_accounting()
        .context
        .build(request.clone(), &session, "root", &[]);
    registry
        .generate(request.clone(), Arc::new(|_| {}), CancellationToken::new())
        .await?;
    let cfg = EpisodeModelConfig {
        roles: ModelRoles::for_models(request.model.clone()),
        retry_base_delay: Duration::ZERO,
    };
    let models = HttpEpisodeModels::from_registry(cfg, registry.clone(), None)?;
    models.record_fork_context(&session, &request, &[]);
    models
        .summarize_fork(
            SummaryInput {
                focus: None,
                session_id: session,
                span_text: "unused".into(),
                first: 0,
                last: 1,
                users: "(none)".into(),
                episode: 1,
                episode_tokens: 2000,
                list_tokens: 300,
                list: String::new(),
                running: false,
                leaving: String::new(),
                leaving_text: String::new(),
                archive_tokens: 700,
                archive: String::new(),
            },
            EpisodeFork {
                request,
                first_message_id: "source-u".into(),
                last_message_id: "source-t2".into(),
                provider: registry,
                max_request_bytes: 2 * 1024 * 1024,
                context_window: Some(200_000),
                output_reserve_tokens: 4000,
                dispatched: true,
            },
        )
        .await?;
    let rows = rows.lock().unwrap().clone();
    assert_eq!(rows.len(), 2);
    Ok(rows)
}

fn without_marks(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| *k != "cache_control")
                .map(|(k, v)| (k.clone(), without_marks(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_marks).collect()),
        other => other.clone(),
    }
}

#[tokio::test]
async fn messages_fork_keeps_signed_thinking_prefix_and_marks_the_cut() -> Result<()> {
    let usage = json!({"input_tokens":501,"cache_read_input_tokens":400,"output_tokens":1});
    let (base, rows) = serve("/v1/messages", vec![
        json!({"type":"message_start","message":{"usage":usage}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":SUMMARY}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":23}}),
        json!({"type":"message_stop"}),
    ]).await?;
    let provider =
        MessagesProvider::api_key("synthetic-key", format!("{base}/v1"))?.with_opencode_route();
    let store = Store::in_memory()?;
    let session = store.create_session("Fork wire")?.id;
    let request = request(
        &session,
        "p/claude-test",
        |i| {
            let mut c = vec![
                json!({"type":"thinking","thinking":format!("thought {i}"),"signature":format!("SIG{i}")}),
            ];
            if i == 2 {
                c.push(json!({"type":"text","text":"Checking"}));
            }
            c.push(json!({"type":"tool_use","id":format!("call-{i}"),"name":"js","input":{}}));
            json!({"adapter":"anthropic-messages","content":c})
        },
        "anthropic-messages",
        "claude-test",
    );
    let rows = main_then_fork(Arc::new(provider), store, request, rows).await?;
    let ((mh, main), (fh, fork)) = (&rows[0], &rows[1]);
    for k in [
        "model",
        "system",
        "tools",
        "tool_choice",
        "thinking",
        "output_config",
        "max_tokens",
    ] {
        assert_eq!(fork[k], main[k], "{k}");
    }
    assert_eq!(fh["x-opencode-session"], mh["x-opencode-session"]);
    let (main, fork) = (
        main["messages"].as_array().unwrap(),
        fork["messages"].as_array().unwrap(),
    );
    let last = main.len() - 1;
    assert!(fork.len() == main.len() && fork[1]["content"][0]["signature"] == "SIG1");
    assert_eq!(
        without_marks(&json!(fork[..last])),
        without_marks(&json!(main[..last]))
    );
    let blocks = fork[last]["content"].as_array().unwrap();
    assert!(
        blocks.len() == 3 && without_marks(&blocks[0]) == without_marks(&main[last]["content"][0])
    );
    assert_eq!(blocks[0]["cache_control"], json!({"type":"ephemeral"}));
    let ctrl = blocks[1]["text"].as_str().unwrap();
    assert!(ctrl.starts_with("<harness>\nSPAN MEMORY BRANCH"));
    for pos in [
        r#""wire_positions":["1.0","1.1"]"#,
        r#""wire_positions":["3.0","3.1","3.2"]"#,
        r#""wire_positions":["4.0"]"#,
    ] {
        assert!(ctrl.contains(pos));
    }
    assert!(
        blocks[2]["text"]
            .as_str()
            .unwrap()
            .starts_with("HOST SUMMARY RETURN CONTROL")
    );
    Ok(())
}

#[tokio::test]
async fn responses_and_codex_forks_keep_reasoning_prefix_instructions_and_cache_key() -> Result<()>
{
    let output = json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":SUMMARY}]}]);
    let events = vec![
        json!({"type":"response.output_text.delta","delta":SUMMARY}),
        json!({"type":"response.completed","response":{"output":output,"usage":{"input_tokens":501,"input_tokens_details":{"cached_tokens":400},"output_tokens":23}}}),
    ];
    let mk_req = |session: &str| {
        request(
            session,
            "p/gpt-test",
            |i| {
                let mut items = vec![
                    json!({"type":"reasoning","id":format!("rs_{i}"),"summary":[],"encrypted_content":format!("ENC{i}")}),
                ];
                if i == 2 {
                    items.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Checking"}]}));
                }
                items.push(json!({"type":"function_call","call_id":format!("call-{i}"),"name":"js","arguments":"{}"}));
                json!({"adapter":"responses","items":items})
            },
            "responses",
            "gpt-test",
        )
    };

    let (base, rows) = serve("/responses", events.clone()).await?;
    let store = Store::in_memory()?;
    let session = store.create_session("Fork wire")?.id;
    let provider = ResponsesProvider::api_key("synthetic-key", base)?.with_opencode_route();
    let rows = main_then_fork(Arc::new(provider), store, mk_req(&session), rows).await?;
    let ((mh, main), (fh, fork)) = (&rows[0], &rows[1]);
    for k in [
        "model",
        "instructions",
        "tools",
        "reasoning",
        "include",
        "store",
        "max_output_tokens",
    ] {
        assert_eq!(fork[k], main[k], "{k}");
    }
    assert_eq!(fh["x-opencode-session"], mh["x-opencode-session"]);
    let (mi, fi) = (
        main["input"].as_array().unwrap(),
        fork["input"].as_array().unwrap(),
    );
    assert!(
        fi.len() == mi.len() + 2 && &fi[..mi.len()] == mi && fi[4]["encrypted_content"] == "ENC2"
    );
    let ctrl = fi[mi.len()]["content"][0]["text"].as_str().unwrap();
    assert!(ctrl.starts_with("<harness>\nSPAN MEMORY BRANCH"));
    for pos in [
        r#""wire_positions":[1,2]"#,
        r#""wire_positions":[4,5,6]"#,
        r#""wire_positions":[7]"#,
    ] {
        assert!(ctrl.contains(pos));
    }

    let (cbase, crows) = serve("/responses", events).await?;
    let dir = tempfile::tempdir()?;
    let auth = dir.path().join("auth.json");
    std::fs::write(
        &auth,
        json!({"tokens":{"access_token":"synthetic-access","account_id":"synthetic-account"}})
            .to_string(),
    )?;
    let cprov = ResponsesProvider::codex_auth(&auth, cbase)?;
    let cstore = Store::in_memory()?;
    let csid = cstore.create_session("Codex fork")?.id;
    let crows = main_then_fork(Arc::new(cprov), cstore, mk_req(&csid), crows).await?;
    let ((cmh, cmain), (cfh, cfork)) = (&crows[0], &crows[1]);
    assert!(
        cmain["prompt_cache_key"] == json!(csid)
            && cfork["prompt_cache_key"] == cmain["prompt_cache_key"]
    );
    for h in ["session-id", "thread-id"] {
        assert!(cmh[h].to_str()? == csid && cfh[h] == cmh[h]);
    }
    Ok(())
}
