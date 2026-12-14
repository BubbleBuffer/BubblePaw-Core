use super::*;
use bubblepaw_core::{JsonSchema, ReasoningEffort};

#[tokio::test]
async fn extension_omits_schema_forwards_effort_and_rejects_unsupported_effort() {
    let raw = json!({"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false});
    let schema = JsonSchema::new("answer", raw).unwrap();
    let p = fake_with_capabilities(Some(json!({"output_schema":true,"reasoning_effort":true})));
    let mut req = ext_step("direct-model", "hello", "e1", Some("m0"));
    req.output_schema = Some(schema);
    req.reasoning_effort = Some(ReasoningEffort::High);
    let mut exp = bubblepaw_core::plain_content(|| serde_json::to_value(&req)).unwrap();
    exp.as_object_mut().unwrap().remove("output_schema");
    let st = call(&p, req).await.unwrap().provider_state.unwrap();
    assert_eq!(st["request"], exp);

    let mut plain = ext_step("direct-model", "hello", "e1", None);
    plain.output_schema = Some(JsonSchema {
        name: "invalid name".into(),
        schema: json!({"type":"object"}),
    });
    let st = call(&fake(), plain).await.unwrap().provider_state.unwrap();
    assert!(
        st["request"].get("output_schema").is_none()
            && st["request"].get("reasoning_effort").is_none()
    );

    let pu = fake_with_capabilities(None);
    let mut r = ext_step("direct-model", "hello", "e1", None);
    r.reasoning_effort = Some(ReasoningEffort::High);
    let err = call(&pu, r).await.unwrap_err();
    let typed = ProviderError::of(&err).unwrap();
    assert!(
        typed.kind == ProviderErrorKind::Fatal
            && typed.message == "extension fake does not support reasoning_effort"
    );
    assert_eq!(
        call(&pu, ext_step("direct-model", "hello", "e1", None))
            .await
            .unwrap()
            .provider_state
            .unwrap()["step_count"],
        1
    );
}

#[tokio::test]
async fn extension_forwards_reserved_submission_and_rejects_undeclared_names() {
    let provider = fake();
    let mut req = ext_step("direct-model", "call submit_result", "e1", None);
    req.tools.clear();
    req.disabled_tools.push(ToolDefinition {
        name: "submit_result".into(), description: "Frozen".into(),
        input_schema: json!({"type":"object","properties":{"old":{"type":"string"}},"required":["old"],"additionalProperties":false}),
        read_only: true, approval: Default::default(),
    });
    let frozen = bubblepaw_core::plain_content(|| serde_json::to_value(&req)).unwrap();
    let res = call(&provider, req).await.unwrap();
    assert_eq!(res.tool_calls[0].name, "submit_result");
    assert_eq!(
        res.provider_state.unwrap()["request"]["disabled_tools"],
        frozen["disabled_tools"]
    );

    let mut bad = ext_step("direct-model", "call unknown", "e1", None);
    bad.tools.clear();
    let err = call(&fake(), bad).await.unwrap_err();
    let typed = ProviderError::of(&err).unwrap();
    assert!(typed.kind == ProviderErrorKind::Fatal && typed.message.contains("unavailable tool"));
    assert_eq!(typed.usage.as_ref().unwrap().input_tokens, 5);
}
