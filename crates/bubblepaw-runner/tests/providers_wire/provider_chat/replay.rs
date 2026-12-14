use super::*;

// https://openrouter.ai/docs/guides/best-practices/reasoning-tokens:
// delta.reasoning_details is an ordered sequence across chunks, even when
// objects share an index. Plain reasoning can mirror those same text bytes.
fn openrouter_details() -> Vec<Value> {
    vec![
        json!({"type":"reasoning.text","text":"Think ","signature":null,"id":"reasoning-text-1","format":"anthropic-claude-v1","index":0}),
        json!({"type":"reasoning.text","text":"π","signature":"sig+/==\n猫","id":"reasoning-text-1","format":"anthropic-claude-v1","index":0}),
        json!({"type":"reasoning.summary","summary":"plan","id":null,"format":"unknown","index":1}),
        json!({"type":"reasoning.encrypted","data":"cipher+/==\n猫","id":"encrypted-1","format":"openai-responses-v1","index":2}),
    ]
}

#[tokio::test]
async fn openrouter_reasoning_continuation_is_stored_and_replayed_in_order() {
    let details = openrouter_details();
    let (base, requests, server) = serve(vec![
        sse(&[
            json!({"choices":[{"delta":{"reasoning":"Think ","reasoning_details":[details[0].clone()]}}]}),
            json!({"choices":[{"delta":{"reasoning":"π","reasoning_details":details[1..].to_vec(),"content":"A"},"finish_reason":"length"}]}),
        ]),
        sse(&[json!({"choices":[{"delta":{"reasoning":"tail","reasoning_details":[details[3].clone()],"content":"B"},"finish_reason":"stop"}]})]),
        reply(json!({"content":"next"}), "stop"),
        reply(json!({"content":"foreign"}), "stop"),
    ])
    .await;
    let provider = chat(base)
        .with_reasoning_replay(BTreeMap::from([(
            "chat-model".into(),
            ReasoningReplay::All,
        )]))
        .unwrap();
    let response = send(&provider, request()).await.unwrap();
    assert_eq!(response.text, "AB");
    let state = response.provider_state.clone().unwrap();
    assert_eq!(state["rounds"][0]["message_fields"]["reasoning"], "Think π");
    assert_eq!(
        state["rounds"][0]["message_fields"]["reasoning_details"],
        json!(details)
    );
    assert_eq!(state["rounds"][1]["message_fields"]["reasoning"], "tail");
    assert_eq!(
        state["rounds"][1]["message_fields"]["reasoning_details"],
        json!([details[3].clone()])
    );
    for round in state["rounds"].as_array().unwrap() {
        assert!(
            round.get("opaque_stream_fragments").is_none(),
            "assembled reasoning must not be duplicated in the journal"
        );
    }
    assert_eq!(body(&requests, 1)["messages"][2]["reasoning"], "Think π");
    assert_eq!(
        body(&requests, 1)["messages"][2]["reasoning_details"],
        json!(details)
    );

    let root = tempfile::tempdir().unwrap();
    let store = bubblepaw_core::Store::open(root.path().join("chat.sqlite")).unwrap();
    let session = store.create_session("OpenRouter continuation").unwrap();
    let mut assistant = message(Role::Assistant, &response.text);
    assistant.session_id = session.id.clone();
    assistant.provider_state = Some(state.clone());
    store.append_batch(&[assistant]).unwrap();
    let stored = store.messages(&session.id).unwrap();
    assert_eq!(
        serde_json::to_vec(stored[0].provider_state.as_ref().unwrap()).unwrap(),
        serde_json::to_vec(&state).unwrap()
    );
    let mut next = request();
    next.messages.extend(stored);
    send(&provider, next.clone()).await.unwrap();
    let sent = body(&requests, 2);
    assert_eq!(sent["messages"][2]["content"], "A");
    assert_eq!(sent["messages"][2]["reasoning"], "Think π");
    assert_eq!(sent["messages"][2]["reasoning_details"], json!(details));
    assert_eq!(sent["messages"][3]["content"], "B");
    assert_eq!(sent["messages"][3]["reasoning"], "tail");
    assert_eq!(
        sent["messages"][3]["reasoning_details"],
        json!([details[3].clone()])
    );
    next.model = "foreign-model".into();
    send(&provider, next).await.unwrap();
    assert_eq!(
        body(&requests, 3)["messages"][2],
        json!({"role":"assistant","content":"AB"})
    );
    server.abort();
}

#[tokio::test]
async fn openrouter_reasoning_tool_loop_replays_plain_details_or_both() {
    for (plain, detailed) in [(true, false), (false, true), (true, true)] {
        let details = openrouter_details();
        let mut delta = json!({"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read","arguments":"{\"path\":\"a\"}"}}]});
        if plain {
            delta["reasoning"] = json!("Think π");
        }
        if detailed {
            delta["reasoning_details"] = json!(details);
        }
        let (base, requests, server) = serve(vec![
            sse(&[json!({"choices":[{"delta":delta,"finish_reason":"tool_calls"}]})]),
            reply(json!({"content":"Done."}), "stop"),
        ])
        .await;
        let provider = chat(base);
        let mut req = tool_request();
        let first = send(&provider, req.clone()).await.unwrap();
        let mut assistant = message(Role::Assistant, &first.text);
        assistant.provider_state = first.provider_state;
        assistant.tool_calls = first.tool_calls;
        req.messages.push(assistant);
        let mut result = message(Role::Tool, "file contents");
        result.tool_call_id = Some("call_a".into());
        req.messages.push(result);
        send(&provider, req).await.unwrap();
        let sent = body(&requests, 1);
        assert_eq!(
            sent["messages"][2]["reasoning"],
            if plain {
                json!("Think π")
            } else {
                Value::Null
            }
        );
        assert_eq!(
            sent["messages"][2]["reasoning_details"],
            if detailed {
                json!(details)
            } else {
                Value::Null
            }
        );
        assert_eq!(sent["messages"][2]["tool_calls"][0]["id"], "call_a");
        server.abort();
    }
}
