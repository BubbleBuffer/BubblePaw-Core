//! Forks keep a delegated main task's tools and go out without wire schemas; the
//! report is plain text, and a second tool call fails the fork.
use super::*;
use bubblepaw_core::JsonSchema;

pub(super) fn main_schema() -> JsonSchema {
    JsonSchema::new(
        "delegated_answer",
        json!({
            "type":"object", "properties":{"done":{"type":"boolean"}},
            "required":["done"], "additionalProperties":false
        }),
    )
    .unwrap()
}

pub(super) fn native_request(structured: bool) -> ModelRequest {
    let mut parent = request();
    parent.tools.push(ToolDefinition {
        name: "call_tool".into(),
        description: "Frozen native dispatcher".into(),
        input_schema: json!({"type":"object","properties":{"name":{"type":"string"},"arguments":{"type":"object"}},"required":["name","arguments"],"additionalProperties":false}),
        read_only: true,
        approval: Default::default(),
    });
    if structured {
        parent.tools.push(ToolDefinition {
            name: "submit_result".into(),
            description: "Submit the main task's result".into(),
            input_schema: main_schema().schema,
            read_only: true,
            approval: Default::default(),
        });
    }
    // A legacy caller may still set this field; neither provider nor fork may
    // turn it into a response-format constraint.
    parent.output_schema = structured.then(main_schema);
    parent.messages[0].origin = Some(MessageOrigin::ChildTask);
    parent
}

pub(super) fn delivery(tool: &str, arguments: Value) -> Value {
    json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"discard this wrapper text","tool_calls":[{"id":"branch-return","type":"function","function":{"name":tool,"arguments":arguments.to_string()}}]}}],"usage":{"prompt_tokens":501,"completion_tokens":23,"prompt_tokens_details":{"cached_tokens":400}}})
}

pub(super) fn submit(target: &str, summary: &str) -> Value {
    delivery(
        "call_tool",
        json!({"name":target,"arguments":{"summary":summary}}),
    )
}

#[tokio::test]
async fn native_report_preserves_tools_and_prefix_without_schema() -> Result<()> {
    for structured in [false, true] {
        let text = "# Native memory\nExact evidence [source-t] [call-exact].\nOpen: repair";
        let f = fixture(vec![
            reply("{\"done\":false}"),
            reply(text),
            reply("{\"done\":true}"),
        ])
        .await?;
        let parent = native_request(structured);
        let before = serde_json::to_vec(&parent)?;
        f.registry
            .generate(parent.clone(), Arc::new(|_| {}), CancellationToken::new())
            .await?;
        let result = models(f.registry.clone(), None)?
            .summarize_fork(input(), fork(f.registry.clone(), parent.clone()))
            .await?;
        assert_eq!(result.title, "Native memory");
        assert_eq!(result.summary, text);
        assert_eq!(result.usage.cache_read_tokens, 400);
        assert_eq!(serde_json::to_vec(&parent)?, before);
        f.registry
            .generate(parent, Arc::new(|_| {}), CancellationToken::new())
            .await?;
        let rows = f.wire.requests.lock().unwrap();
        let main = &rows[0].1;
        let branch = &rows[1].1;
        assert_eq!(
            serde_json::to_vec(&branch["tools"])?,
            serde_json::to_vec(&main["tools"])?
        );
        assert!(main.get("response_format").is_none());
        assert!(branch.get("response_format").is_none());
        let prefix = main["messages"].as_array().unwrap();
        assert_eq!(
            serde_json::to_vec(&branch["messages"].as_array().unwrap()[..prefix.len()])?,
            serde_json::to_vec(prefix)?
        );
        assert_eq!(&rows[2].1, main);
    }
    Ok(())
}

#[tokio::test]
async fn a_second_tool_call_fails_a_native_or_js_fork() -> Result<()> {
    let mut with_schema = request();
    with_schema.output_schema = Some(main_schema());
    for (parent, returned) in [
        (
            native_request(true),
            submit("submit_summary", "# Memory\nRecorded."),
        ),
        (
            native_request(true),
            delivery("submit_result", json!({"done":true})),
        ),
        (with_schema, delivery("submit_result", json!({"done":true}))),
        (
            request(),
            delivery(
                "js",
                json!({"code":"await tools.submit_result({done:true})"}),
            ),
        ),
    ] {
        let f = fixture(vec![returned.clone(), returned]).await?;
        let error = models(f.registry.clone(), None)?
            .summarize_fork(input(), fork(f.registry.clone(), parent))
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("tool_call_returned"),
            "{error:#}"
        );
        assert_eq!(decision_error_usage(&error).unwrap().input_tokens, 1002);
        let rows = f.wire.requests.lock().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[1].1.get("response_format").is_none());
    }
    Ok(())
}

#[tokio::test]
async fn native_and_js_plain_text_accept_legacy_schema_without_publishing_it() -> Result<()> {
    for native in [false, true] {
        for legacy_schema in [false, true] {
            let f = fixture(vec![reply("# Plain memory\nRecorded.\nOpen: none")]).await?;
            let mut parent = if native {
                native_request(legacy_schema)
            } else {
                request()
            };
            parent.output_schema = legacy_schema.then(main_schema);
            let result = models(f.registry.clone(), None)?
                .summarize_fork(input(), fork(f.registry.clone(), parent))
                .await?;
            assert_eq!(result.title, "Plain memory");
            let rows = f.wire.requests.lock().unwrap();
            assert_eq!(rows.len(), 1);
            assert!(rows[0].1.get("response_format").is_none());
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_report_of_protocol_markup_only_is_rejected() -> Result<()> {
    let f = fixture(vec![reply("# Memory\n<tool_call>execute</tool_call>")]).await?;
    let error = models(f.registry.clone(), None)?
        .summarize_fork(input(), fork(f.registry.clone(), native_request(true)))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("tool_protocol_output"),
        "{error}"
    );
    assert_eq!(f.wire.requests.lock().unwrap().len(), 1);
    Ok(())
}
