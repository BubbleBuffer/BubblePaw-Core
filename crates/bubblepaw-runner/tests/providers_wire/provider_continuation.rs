#[path = "provider_continuation/reasoning.rs"]
mod reasoning;
#[path = "provider_continuation/support.rs"]
mod support;

use bubblepaw_core::{
    CancellationToken, Provider, ProviderError, ProviderErrorKind, RequestKind, Usage,
    capture_request_usage,
};
use bubblepaw_runner::provider::{ChatCompletionsProvider, MessagesProvider, ResponsesProvider};
use serde_json::json;
use support::{
    Api, PROMPT, chat_cut, chat_done, chat_sse, messages_cut_in_tool, messages_reply, noop,
    request, responses_cut, responses_done, sse, start, without_usage, workspace_read_tool,
};

#[tokio::test]
async fn length_stop_is_continued_and_joined_for_every_http_adapter() {
    let cases = [
        (
            Api::Messages,
            "claude-haiku-5-5",
            vec![
                messages_reply("Part one ", "max_tokens", 50),
                messages_reply("part two.", "end_turn", 7),
            ],
            (20, 57, None, Some(10), Some(7)),
        ),
        (
            Api::Responses,
            "gpt-6-luna",
            vec![
                responses_cut("Part one ", json!([])),
                responses_done("part two."),
            ],
            (11, 34, None, Some(6), Some(4)),
        ),
        (
            Api::Chat,
            "episode-model",
            vec![chat_cut("Part one "), chat_done("part two.")],
            (16, 45, Some(2), Some(8), Some(5)),
        ),
    ];
    for (api, model, replies, (in_tok, out_tok, reason_tok, last_in, last_out)) in cases {
        let (base, mock) = start(replies).await;
        let res = api
            .provider(base)
            .generate(request(model, None), noop(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(res.text, "Part one part two.");
        assert!(res.tool_calls.is_empty());
        let usage = res.usage.unwrap();
        assert_eq!(
            (
                usage.input_tokens,
                usage.output_tokens,
                usage.reasoning_tokens
            ),
            (in_tok, out_tok, reason_tok)
        );
        let last = res.last_request_usage.unwrap();
        assert_eq!((last.input_tokens, last.output_tokens), (last_in, last_out));
        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        match api {
            Api::Messages => {
                assert_eq!(requests[0]["max_tokens"], 128_000);
                let msgs = requests[1]["messages"].as_array().unwrap();
                let n = msgs.len() - 1;
                assert_eq!(msgs[n]["role"], "user");
                assert_eq!(msgs[n]["content"][0]["text"], PROMPT);
                assert_eq!(msgs[n - 1]["role"], "assistant");
                assert_eq!(msgs[n - 1]["content"][0]["text"], "Part one ");
                assert_eq!(msgs[n - 1]["content"].as_array().unwrap().len(), 1);
            }
            Api::Responses => {
                assert!(
                    requests
                        .iter()
                        .all(|b| b.get("max_output_tokens").is_none())
                );
                let input = requests[1]["input"].as_array().unwrap();
                let n = input.len() - 1;
                assert_eq!(input[n]["content"][0]["text"], PROMPT);
                assert_eq!(input[n - 1]["role"], "assistant");
                assert_eq!(input[n - 1]["content"][0]["text"], "Part one ");
            }
            Api::Chat => {
                assert!(requests.iter().all(|b| b.get("max_tokens").is_none()));
                let msgs = requests[1]["messages"].as_array().unwrap();
                let n = msgs.len() - 1;
                assert_eq!(msgs[n]["role"], "user");
                assert_eq!(msgs[n]["content"], PROMPT);
                assert_eq!(msgs[n - 1]["role"], "assistant");
                assert_eq!(msgs[n - 1]["content"], "Part one ");
            }
        }
    }
}

#[tokio::test]
async fn cut_inside_a_tool_call_drops_it_and_continues_for_every_http_adapter() {
    let chat_cut_tool = chat_sse(&[
        json!({"choices":[{"index":0,"delta":{"content":"Working "}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_cut","type":"function","function":{"name":"workspace_read","arguments":"{\"path\":\"a"}}]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":40}}),
    ]);
    let partial_fn = json!([{"type":"function_call","call_id":"call_cut","name":"workspace_read","arguments":"{\"path\": \"a"}]);
    for (api, model, replies, expected_text, forbidden) in [
        (
            Api::Messages,
            "claude-haiku-5-5",
            vec![
                messages_cut_in_tool("Let me read. "),
                messages_reply("Done.", "end_turn", 5),
            ],
            "Let me read. Done.",
            &["toolu_cut", "tool_use"][..],
        ),
        (
            Api::Responses,
            "gpt-6-luna",
            vec![
                responses_cut("Working ", partial_fn),
                responses_done("done."),
            ],
            "Working done.",
            &["call_cut"][..],
        ),
        (
            Api::Chat,
            "synthetic-tools",
            vec![chat_cut_tool, chat_done("done.")],
            "Working done.",
            &["call_cut"][..],
        ),
    ] {
        let (base, mock) = start(replies).await;
        let mut req = request(model, None);
        req.tools = vec![workspace_read_tool()];
        let res = api
            .provider(base)
            .generate(req, noop(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(res.text, expected_text);
        assert!(res.tool_calls.is_empty(), "the cut call is dropped");
        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let serialized = requests[1].to_string();
        for needle in forbidden {
            assert!(!serialized.contains(needle));
        }
        if matches!(api, Api::Chat) {
            let msgs = requests[1]["messages"].as_array().unwrap();
            assert_eq!(
                msgs[msgs.len() - 2],
                json!({"role":"assistant","content":"Working "})
            );
            assert_eq!(msgs.last().unwrap()["content"], PROMPT);
        }
    }
}

#[tokio::test]
async fn continuation_limit_returns_incomplete_for_every_http_adapter() {
    for (api, model, replies) in [
        (
            Api::Messages,
            "claude-haiku-5-5",
            (0..5)
                .map(|_| messages_reply("x", "max_tokens", 9))
                .collect(),
        ),
        (
            Api::Responses,
            "gpt-6-luna",
            (0..5).map(|_| responses_cut("x", json!([]))).collect(),
        ),
        (
            Api::Chat,
            "episode-model",
            (0..5).map(|_| chat_cut("x")).collect(),
        ),
    ] {
        let (base, mock) = start(replies).await;
        let res = api
            .provider(base)
            .generate(request(model, None), noop(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(res.text, "xxxxx");
        assert_eq!(mock.requests.lock().unwrap().len(), 5);
    }
}

#[tokio::test]
async fn output_limit_comes_from_table_or_role_for_every_http_adapter() {
    let (base, mock) = start(vec![
        messages_reply("a", "end_turn", 1),
        messages_reply("b", "end_turn", 1),
        messages_reply("c", "end_turn", 1),
    ])
    .await;
    let msg_p = MessagesProvider::api_key("synthetic-key", base).unwrap();
    for (m, lim) in [
        ("claude-haiku-5-5", None),
        ("some-other-model", None),
        ("claude-haiku-5-5", Some(1000)),
    ] {
        msg_p
            .generate(request(m, lim), noop(), CancellationToken::new())
            .await
            .unwrap();
    }
    {
        let reqs = mock.requests.lock().unwrap();
        assert_eq!(
            (
                &reqs[0]["max_tokens"],
                &reqs[1]["max_tokens"],
                &reqs[2]["max_tokens"]
            ),
            (&json!(128_000), &json!(64_000), &json!(1000))
        );
    }

    let (base, mock) = start(vec![responses_done("a"), responses_done("b")]).await;
    let resp_p = ResponsesProvider::api_key("synthetic-key", base).unwrap();
    for lim in [None, Some(500)] {
        resp_p
            .generate(request("gpt-6-luna", lim), noop(), CancellationToken::new())
            .await
            .unwrap();
    }
    {
        let reqs = mock.requests.lock().unwrap();
        assert!(reqs[0].get("max_output_tokens").is_none());
        assert_eq!(reqs[1]["max_output_tokens"], 500);
    }

    let (base, mock) = start(vec![chat_done("a"), chat_done("b")]).await;
    let chat_p = ChatCompletionsProvider::api_key("synthetic-key", base).unwrap();
    for lim in [None, Some(77)] {
        chat_p
            .generate(
                request("episode-model", lim),
                noop(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    let reqs = mock.requests.lock().unwrap();
    assert!(reqs[0].get("max_tokens").is_none());
    assert_eq!(reqs[1]["max_tokens"], 77);
}

#[tokio::test]
async fn malformed_continuation_retains_every_reported_physical_response() {
    let (mb, mm) = start(vec![
        messages_reply("partial", "max_tokens", 50),
        sse(&[
            json!({"type":"message_start","message":{"usage":{"input_tokens":20,"output_tokens":1,"cache_read_input_tokens":3,"cache_creation_input_tokens":2}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"","name":"workspace_read","input":{}}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5,"reasoning_tokens":1}}),
            json!({"type":"message_stop"}),
        ]),
    ]).await;
    let (rb, rm) = start(vec![
        responses_cut("partial", json!([])),
        sse(&[json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","call_id":"","name":"workspace_read","arguments":"{}"}],"usage":{"input_tokens":6,"output_tokens":4,"input_tokens_details":{"cached_tokens":3,"cache_creation_tokens":2},"output_tokens_details":{"reasoning_tokens":1}}}})]),
    ]).await;
    let (cb, cm) = start(vec![
        chat_cut("partial"),
        chat_sse(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"","type":"function","function":{"name":"workspace_read","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":4,"cache_creation_tokens":2},"completion_tokens_details":{"reasoning_tokens":1}}}),
        ]),
    ]).await;
    for (provider, mock, expected) in [
        (
            Api::Messages.provider(mb),
            mm,
            Usage {
                input_tokens: 35,
                output_tokens: 55,
                cache_read_tokens: 3,
                cache_creation_tokens: 2,
                reasoning_tokens: Some(1),
            },
        ),
        (
            Api::Responses.provider(rb),
            rm,
            Usage {
                input_tokens: 11,
                output_tokens: 34,
                cache_read_tokens: 3,
                cache_creation_tokens: 2,
                reasoning_tokens: Some(1),
            },
        ),
        (
            Api::Chat.provider(cb),
            cm,
            Usage {
                input_tokens: 19,
                output_tokens: 43,
                cache_read_tokens: 4,
                cache_creation_tokens: 2,
                reasoning_tokens: Some(1),
            },
        ),
    ] {
        let mut req = request("fixture-model", None);
        req.tools = vec![workspace_read_tool()];
        let (result, records) = capture_request_usage(
            "fixture-session",
            Some("fixture-run"),
            RequestKind::Main,
            provider.generate(req, noop(), CancellationToken::new()),
        )
        .await;
        let error = result.unwrap_err();
        assert_eq!(records.len(), 2);
        assert!(!records[0].failed && records[1].failed);
        let mut recorded = Usage::default();
        for record in &records {
            recorded.add(&record.usage);
            assert_eq!(
                (record.session_id.as_str(), record.run_id.as_deref()),
                ("fixture-session", Some("fixture-run"))
            );
        }
        assert_eq!(recorded, expected);
        assert_ne!(records[0].request_id, records[1].request_id);
        let classified = ProviderError::of(&error).unwrap();
        assert_eq!(classified.kind, ProviderErrorKind::Fatal);
        assert!(classified.published);
        assert_eq!(classified.usage.as_ref(), Some(&expected));
        assert_eq!(mock.requests.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn final_continuation_without_input_usage_stays_unknown_for_every_http_adapter() {
    let (mb, _) = start(vec![
        messages_reply("one", "max_tokens", 30),
        without_usage(messages_reply("two", "end_turn", 4)),
    ])
    .await;
    let (rb, _) = start(vec![
        responses_cut("one", json!([])),
        without_usage(responses_done("two")),
    ])
    .await;
    let (cb, _) = start(vec![chat_cut("one"), without_usage(chat_done("two"))]).await;
    for (provider, expected_input) in [
        (Api::Messages.provider(mb), 10),
        (Api::Responses.provider(rb), 5),
        (Api::Chat.provider(cb), 8),
    ] {
        let res = provider
            .generate(
                request("fixture-model", None),
                noop(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let last = res.last_request_usage.unwrap();
        assert_eq!((last.input_tokens, last.output_tokens), (None, None));
        assert_eq!(res.usage.unwrap().input_tokens, expected_input);
    }
}

#[tokio::test]
async fn stream_errors_are_not_continued_and_keep_their_kind() {
    let (base, _) = start(vec![sse(&[
        json!({"type":"error","error":{"type":"invalid_request_error"}}),
    ])])
    .await;
    let err = MessagesProvider::api_key("synthetic-key", base)
        .unwrap()
        .generate(
            request("claude-haiku-5-5", None),
            noop(),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        ProviderError::of(&err).map(|e| e.kind.clone()),
        Some(ProviderErrorKind::Fatal)
    );
}
