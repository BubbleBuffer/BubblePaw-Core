use super::support::{
    Api, PROMPT, chat_cut, chat_done, chat_reasoning, messages_blocks, messages_reply, noop,
    occurrences, request, responses_cut, responses_done, sse, start, user, workspace_read_tool,
};
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, Message, Provider, RequestKind, Role, RunOptions,
    Store, ToolRegistry, Usage,
};
use bubblepaw_runner::provider::{ChatCompletionsProvider, MessagesProvider, ResponsesProvider};
use serde_json::json;

#[tokio::test]
async fn messages_continuation_carries_round_one_reasoning_and_stores_all_rounds_once() {
    let thinking_one = json!({"type":"thinking","thinking":"Plan π","signature":"sig-one+/==猫"});
    let redacted_one = json!({"type":"redacted_thinking","data":"cipher-one+/=="});
    let text_one = json!({"type":"text","text":"Part one "});
    let thinking_two = json!({"type":"thinking","thinking":"Resume","signature":"sig-two+/=="});
    let (base, mock) = start(vec![
        messages_blocks(
            &[thinking_one.clone(), redacted_one.clone(), text_one.clone()],
            "max_tokens",
        ),
        messages_blocks(
            &[thinking_two, json!({"type":"text","text":"part two."})],
            "end_turn",
        ),
    ])
    .await;
    let res = MessagesProvider::api_key("synthetic-key", base)
        .unwrap()
        .generate(
            request("claude-haiku-5-5", None),
            noop(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.text, "Part one part two.");
    let reqs = mock.requests.lock().unwrap();
    let msgs = reqs[1]["messages"].as_array().unwrap();
    assert_eq!(msgs[msgs.len() - 2]["role"], "assistant");
    assert_eq!(
        msgs[msgs.len() - 2]["content"],
        json!([thinking_one, redacted_one, text_one])
    );
    assert_eq!(msgs[msgs.len() - 1]["content"][0]["text"], PROMPT);
    let state = res.provider_state.unwrap();
    for needle in ["sig-one+/==猫", "cipher-one+/==", "sig-two+/=="] {
        assert_eq!(occurrences(&state, needle), 1);
    }
    let kinds: Vec<_> = state["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["thinking", "redacted_thinking", "text", "thinking", "text"]
    );
}

#[tokio::test]
async fn responses_continuation_carries_round_one_reasoning_and_stores_all_rounds_once() {
    let reasoning_one = json!({"type":"reasoning","id":"rs_one","encrypted_content":"enc-one+/==猫","summary":[{"type":"summary_text","text":"plan"}]});
    let message_one = json!({"type":"message","id":"msg_one","role":"assistant","status":"incomplete","content":[{"type":"output_text","text":"Part one ","annotations":[]}]});
    let reasoning_two =
        json!({"type":"reasoning","id":"rs_two","encrypted_content":"enc-two+/==","summary":[]});
    let message_two = json!({"type":"message","id":"msg_two","role":"assistant","status":"completed","content":[{"type":"output_text","text":"part two.","annotations":[]}]});
    let (base, mock) = start(vec![
        responses_cut("Part one ", json!([reasoning_one.clone(), message_one.clone()])),
        sse(&[
            json!({"type":"response.output_text.delta","delta":"part two."}),
            json!({"type":"response.completed","response":{"status":"completed","output":[reasoning_two, message_two],"usage":{"input_tokens":6,"output_tokens":4}}}),
        ]),
    ]).await;
    let res = ResponsesProvider::api_key("synthetic-key", base)
        .unwrap()
        .generate(
            request("gpt-6-luna", None),
            noop(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.text, "Part one part two.");
    let reqs = mock.requests.lock().unwrap();
    let input = reqs[1]["input"].as_array().unwrap();
    let last = input.len() - 1;
    assert_eq!(input[last]["content"][0]["text"], PROMPT);
    assert_eq!(input[last - 2..last], [reasoning_one, message_one]);
    let state = res.provider_state.unwrap();
    for needle in ["enc-one+/==猫", "enc-two+/==", "rs_one", "rs_two"] {
        assert_eq!(occurrences(&state, needle), 1);
    }
    let kinds: Vec<_> = state["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["reasoning", "message", "reasoning", "message"]);
}

#[tokio::test]
async fn chat_continuation_stores_reasoning_from_every_round() {
    let (base, mock) = start(vec![
        chat_reasoning("think one", "Part one ", "length"),
        chat_reasoning("think two", "part two.", "stop"),
    ])
    .await;
    let res = ChatCompletionsProvider::api_key("synthetic-key", base)
        .unwrap()
        .generate(
            request("episode-model", None),
            noop(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.text, "Part one part two.");
    let state = res.provider_state.unwrap();
    for needle in ["think one", "think two"] {
        assert_eq!(occurrences(&state, needle), 1);
    }
    let reqs = mock.requests.lock().unwrap();
    assert!(!reqs[1].to_string().contains("think one"));
    let msgs = reqs[1]["messages"].as_array().unwrap();
    assert_eq!(
        msgs[msgs.len() - 2],
        json!({"role":"assistant","content":"Part one "})
    );
}

#[tokio::test]
async fn messages_continuation_omits_a_thinking_block_cut_before_its_signature() {
    let signed = json!({"type":"thinking","thinking":"Plan","signature":"sig-kept+/=="});
    let text_one = json!({"type":"text","text":"Part one "});
    let unsigned = json!({"type":"thinking","thinking":"Half thought","signature":""});
    let (base, mock) = start(vec![
        messages_blocks(&[signed.clone(), text_one.clone(), unsigned], "max_tokens"),
        messages_blocks(&[json!({"type":"text","text":"part two."})], "end_turn"),
    ])
    .await;
    let res = MessagesProvider::api_key("synthetic-key", base)
        .unwrap()
        .generate(
            request("claude-haiku-5-5", None),
            noop(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.text, "Part one part two.");
    let reqs = mock.requests.lock().unwrap();
    let msgs = reqs[1]["messages"].as_array().unwrap();
    assert_eq!(msgs[msgs.len() - 2]["content"], json!([signed, text_one]));
    assert!(!reqs[1].to_string().contains("Half thought"));
    let state = res.provider_state.unwrap();
    assert_eq!(
        (
            occurrences(&state, "sig-kept+/=="),
            occurrences(&state, "Half thought")
        ),
        (1, 1)
    );
    assert_eq!(
        state["content"][2],
        json!({"type":"thinking","thinking":"Half thought","signature":"","unsigned_cut":true})
    );
}

#[tokio::test]
async fn messages_withheld_thinking_stays_out_of_tool_rounds_and_next_turns() {
    let signed = json!({"type":"thinking","thinking":"Plan","signature":"sig-kept+/=="});
    let text_one = json!({"type":"text","text":"Part one "});
    let unsigned = json!({"type":"thinking","thinking":"Half thought","signature":""});
    let call = json!({"type":"tool_use","id":"toolu_read","name":"workspace_read","input":{"path":"a.txt"}});
    let (base, mock) = start(vec![
        messages_blocks(&[signed.clone(), text_one.clone(), unsigned], "max_tokens"),
        sse(&[
            json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_read","name":"workspace_read","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"a.txt\"}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":5}}),
            json!({"type":"message_stop"}),
        ]),
        messages_blocks(&[json!({"type":"text","text":"Read it."})], "end_turn"),
        messages_blocks(&[json!({"type":"text","text":"Next answer."})], "end_turn"),
    ]).await;
    let provider = MessagesProvider::api_key("synthetic-key", base).unwrap();
    let mut first = request("claude-haiku-5-5", None);
    first.tools = vec![workspace_read_tool()];
    let round = provider
        .generate(first.clone(), noop(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(round.tool_calls.len(), 1);
    assert_eq!(
        round.provider_state.as_ref().unwrap()["content"][2],
        json!({"type":"thinking","thinking":"Half thought","signature":"","unsigned_cut":true})
    );
    let mut tool_round = first;
    tool_round.messages.push(Message {
        role: Role::Assistant,
        content: bubblepaw_core::text_blocks(round.text.clone()),
        tool_calls: round.tool_calls.clone(),
        provider_state: round.provider_state.clone(),
        ..user("")
    });
    tool_round.messages.push(Message {
        role: Role::Tool,
        content: bubblepaw_core::text_blocks("alpha"),
        tool_call_id: Some("toolu_read".into()),
        ..user("")
    });
    let tool_done = provider
        .generate(tool_round.clone(), noop(), CancellationToken::new())
        .await
        .unwrap();
    let mut next_turn = tool_round;
    next_turn.messages.push(Message {
        role: Role::Assistant,
        content: bubblepaw_core::text_blocks(tool_done.text),
        provider_state: tool_done.provider_state,
        ..user("")
    });
    next_turn.messages.push(user("Next question."));
    provider
        .generate(next_turn, noop(), CancellationToken::new())
        .await
        .unwrap();
    let reqs = mock.requests.lock().unwrap();
    assert_eq!(reqs.len(), 4);
    for later in [&reqs[2], &reqs[3]] {
        assert!(!later.to_string().contains("Half thought"));
        assert_eq!(
            later["messages"][1]["content"],
            json!([signed, text_one, call])
        );
    }
}

#[tokio::test]
async fn physical_continuation_rows_commit_with_the_assistant() -> anyhow::Result<()> {
    let (cb, _) = start(vec![chat_cut("Part one "), chat_done("part two.")]).await;
    let (mb, _) = start(vec![
        messages_reply("Part one ", "max_tokens", 50),
        messages_reply("part two.", "end_turn", 7),
    ])
    .await;
    let (rb, _) = start(vec![
        responses_cut("Part one ", json!([])),
        responses_done("part two."),
    ])
    .await;
    for (provider_name, provider) in [
        ("chat-completions", Api::Chat.provider(cb)),
        ("anthropic-messages", Api::Messages.provider(mb)),
        ("responses", Api::Responses.provider(rb)),
    ] {
        let dir = tempfile::tempdir()?;
        let store = Store::open_data_dir(dir.path())?;
        let session = store.create_session("physical usage")?.id;
        let harness = Harness::new(
            store.clone(),
            provider,
            ToolRegistry::new(),
            HarnessConfig {
                model: "fixture-model".into(),
                ..Default::default()
            },
        );
        let before = store.storage_stats()?;
        let run = harness
            .prompt(&session, "Continue", RunOptions::default())
            .await?;
        assert_eq!(run.status, "completed", "{provider_name}: {:?}", run.error);
        let rows = store.request_usage()?;
        assert_eq!(rows.len(), 2, "{provider_name}");
        let mut total = Usage::default();
        for row in &rows {
            assert_eq!(
                (
                    row.provider.as_str(),
                    row.model.as_str(),
                    row.session_id.as_str(),
                    row.run_id.as_deref(),
                    row.kind,
                    row.failed
                ),
                (
                    provider_name,
                    "fixture-model",
                    session.as_str(),
                    Some(run.id.as_str()),
                    RequestKind::Main,
                    false
                )
            );
            total.add(&row.usage);
        }
        assert_eq!(run.usage.as_ref(), Some(&total));
        assert_eq!(
            store.storage_stats()?.chat_transaction_count - before.chat_transaction_count,
            2
        );
        drop(harness);
        drop(store);
        assert_eq!(Store::read_request_usage_data_dir(dir.path())?.len(), 2);
    }
    Ok(())
}
