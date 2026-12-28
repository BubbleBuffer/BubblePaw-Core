use super::*;
use bubblepaw_core::Run;
use bubblepaw_runner::provider::{ProviderRegistry, RetryPolicy};

/// A streamed reply with one complete `read` call and the given end marker.
fn call_reply(finish: Option<&str>) -> Reply {
    sse(&[
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"read","arguments":"{\"path\":\"a\"}"}}]}}]}),
        json!({"choices":[{"delta":{},"finish_reason":finish}],"usage":{"prompt_tokens":10,"completion_tokens":5}}),
    ])
}

/// One run over `first` and then a plain "Done." reply: the run, the requests
/// sent and how often the tool ran.
async fn run_after(first: Reply) -> (Run, Captured, usize) {
    let done = reply(json!({"content": "Done."}), "stop");
    let (base, requests, server) = serve(vec![first, done]).await;
    let registry =
        ProviderRegistry::new("chat", Arc::new(chat(base))).with_retry_policy(RetryPolicy {
            max_attempts: 3,
            initial_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(1),
            yield_rate_limits: false,
        });
    let tools = Arc::new(CountingTools::default());
    let mut offered = ToolRegistry::new();
    offered.register(tools.clone()).unwrap();
    let run = worker_jobs::Fixture::new(Arc::new(registry), offered, "chat-model")
        .run("Read.")
        .await;
    server.abort();
    (run, requests, tools.0.load(Ordering::SeqCst))
}

#[tokio::test]
async fn complete_calls_run_and_broken_off_replies_are_retried() {
    let text = |finish| reply(json!({"content": "Partial"}), finish);
    for (case, first, executed) in [
        ("stop", call_reply(Some("stop")), 1),
        ("function_call", call_reply(Some("function_call")), 1),
        (
            "out of resources",
            call_reply(Some("insufficient_system_resource")),
            0,
        ),
        ("unknown", call_reply(Some("vendor_abort")), 0),
        ("missing", call_reply(None), 0),
        ("text only", text("insufficient_system_resource"), 0),
        (
            "no text",
            reply(json!({"content": null}), "vendor_abort"),
            0,
        ),
    ] {
        let (run, requests, calls) = run_after(first).await;
        assert_eq!(
            (run.status.as_str(), run.text.as_deref(), calls),
            ("completed", Some("Done."), executed),
            "{case}: {:?}",
            run.error
        );
        assert_eq!(requests.lock().unwrap().len(), 2, "{case}");
        // A retry repeats the request; nothing of the first reply is kept.
        assert_eq!(
            body(&requests, 0) == body(&requests, 1),
            executed == 0,
            "{case}"
        );
    }
}

#[tokio::test]
async fn a_call_stopped_for_repetition_goes_back_to_the_model() {
    let first = sse(&[
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"read","arguments":"{\"path\":\"aaaa"}}]}}]}),
        json!({"choices":[{"delta":{},"finish_reason":"repetition"}]}),
    ]);
    let (run, requests, calls) = run_after(first).await;
    assert_eq!((run.status.as_str(), calls), ("completed", 0));
    assert_eq!(requests.lock().unwrap().len(), 2);
    let second = body(&requests, 1).to_string();
    assert!(second.contains("The call was not executed"), "{second}");
}

#[tokio::test]
async fn unusable_end_markers_are_named_once_and_not_retried_after_text() {
    let streamed_text = sse(&[
        json!({"choices":[{"delta":{"content":"Partial"}}]}),
        json!({"choices":[{"delta":{},"finish_reason":"aborted"}]}),
    ]);
    for (first, error) in [
        (
            call_reply(Some("content_filter")),
            "Chat completions tool calls ended with finish_reason content_filter",
        ),
        (
            streamed_text,
            "Chat completions response was broken off (finish_reason aborted)",
        ),
    ] {
        let (run, requests, calls) = run_after(first).await;
        assert_eq!(
            (run.status.as_str(), run.error.as_deref(), calls),
            ("failed", Some(error), 0)
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    let (base, _, server) = serve(vec![
        call_reply(Some("private prompt text")),
        reply(json!({"content": "Hello."}), "eos"),
    ])
    .await;
    let provider = chat(base);
    let error = send(&provider, tool_request()).await.unwrap_err();
    assert!(provider_error_retryable(&error));
    assert_eq!(decision_error_usage(&error).unwrap().input_tokens, 10);
    assert_eq!(
        error.to_string(),
        "Chat completions response was broken off (finish_reason unrecognized)"
    );
    // A provider's own word for `stop` still ends a text reply.
    assert_eq!(send(&provider, request()).await.unwrap().text, "Hello.");
    server.abort();
}
