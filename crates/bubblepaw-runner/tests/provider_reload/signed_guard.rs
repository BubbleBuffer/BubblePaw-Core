use super::*;

pub(super) async fn signed_messages_endpoint_guard(path: &Path) {
    let (first_base, first, t1) = start("first", true).await;
    let (second_base, second, t2) = start("second", true).await;
    let initial = config(
        &first_base,
        "fixture/signed-model",
        "anthropic-messages",
        &[],
    );
    let live = LiveProviderConfig::new(load(path, &initial)).unwrap();
    let mut req0 = request("fixture/signed-model");
    req0.tools.push(bubblepaw_core::ToolDefinition {
        name: "echo".into(),
        description: "fixture".into(),
        input_schema: json!({"type":"object"}),
        read_only: true,
        approval: Default::default(),
    });
    let reply = generate(&live, req0.clone()).await.unwrap();
    assert_eq!(reply.tool_calls.len(), 1);
    let mut assistant = uuid_message("synthetic-session", Role::Assistant, reply.text);
    assistant.tool_calls = reply.tool_calls;
    assistant.provider_state = reply.provider_state;
    let mut result = uuid_message("synthetic-session", Role::Tool, "synthetic result");
    result.tool_call_id = Some("call-1".into());
    let mut followup = request("fixture/signed-model");
    followup.tools = req0.tools;
    followup.messages.extend([assistant, result]);
    generate(&live, followup.clone()).await.unwrap();
    assert_eq!(first.requests.lock().unwrap().len(), 2);

    // Plain upgrade retains pre-route-tag signed history with identical request bytes.
    let mut legacy = followup.clone();
    legacy.messages[1]
        .provider_state
        .as_mut()
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("_bubblepaw_route_origin");
    let preserved = legacy.messages[1].provider_state.clone();
    let live = LiveProviderConfig::new(load(path, &initial)).unwrap();
    generate(&live, legacy.clone()).await.unwrap();
    assert_eq!(first.requests.lock().unwrap().len(), 3);
    {
        let reqs = first.raw_requests.lock().unwrap();
        assert_eq!(reqs[1], reqs[2], "upgrade changed signed request bytes");
    }
    assert_eq!(legacy.messages[1].provider_state, preserved);

    let mut foreign_model = legacy.clone();
    foreign_model.model = "fixture/another-model".into();
    fatal_req(&live, foreign_model, "compatible replay state").await;
    let mut foreign_kind = legacy;
    foreign_kind.messages[1].provider_state.as_mut().unwrap()
        [bubblepaw_core::PROVIDER_STATE_ORIGIN_FIELD]["provider_kind"] = json!("chat-completions");
    fatal_req(&live, foreign_kind, "compatible replay state").await;
    assert_eq!(first.requests.lock().unwrap().len(), 3);

    std::fs::write(
        path,
        config(
            &second_base,
            "fixture/signed-model",
            "anthropic-messages",
            &[],
        ),
    )
    .unwrap();
    live.reload().unwrap();
    fatal_req(&live, followup, "compatible replay state").await;
    assert!(second.requests.lock().unwrap().is_empty());
    t1.abort();
    t2.abort();
}
