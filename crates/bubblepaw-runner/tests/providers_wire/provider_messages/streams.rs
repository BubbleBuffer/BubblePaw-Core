use super::*;

#[tokio::test]
async fn streamed_and_continuation_usage_tracks_only_reported_reasoning_tokens() {
    for reported in [None, Some(0), Some(7)] {
        let mut start = json!({"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":20,"cache_creation_input_tokens":30});
        let mut middle = json!({"output_tokens":5});
        let mut final_usage = json!({"output_tokens":9});
        if let Some(tokens) = reported {
            start["reasoning_tokens"] = json!(0);
            middle["reasoning_tokens"] = json!(tokens.min(3));
            final_usage["reasoning_tokens"] = json!(tokens);
        }
        let (base, fixture, server) = serve_events(vec![
            json!({"type":"message_start","message":{"usage":start}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"Synthetic reasoning has no estimated token count.","signature":"synthetic-signature"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Done."}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{},"usage":middle}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":final_usage}),
            json!({"type":"message_stop"}),
        ])
        .await;
        let response = send(&api(base), request()).await.unwrap();
        assert_eq!(response.text, "Done.");
        let u = response.usage.unwrap();
        assert_eq!(
            (
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_creation_tokens,
                u.reasoning_tokens
            ),
            (60, 9, 20, 30, reported)
        );
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);
        server.abort();
    }

    for (first_tokens, second_tokens, expected) in [
        (None, None, None),
        (Some(2), Some(3), Some(5)),
        (Some(2), None, Some(2)),
        (None, Some(3), Some(3)),
    ] {
        let mut first = payload(json!([{"type":"text","text":"Part "}]), "max_tokens");
        let mut second = payload(json!([{"type":"text","text":"done."}]), "end_turn");
        if let Some(tokens) = first_tokens {
            first["usage"]["reasoning_tokens"] = json!(tokens);
        }
        if let Some(tokens) = second_tokens {
            second["usage"]["reasoning_tokens"] = json!(tokens);
        }
        let (base, fixture, server) =
            serve(vec![(StatusCode::OK, first), (StatusCode::OK, second)]).await;
        let response = send(&api(base), request()).await.unwrap();
        assert_eq!(response.text, "Part done.");
        let u = response.usage.unwrap();
        assert_eq!(
            (
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_creation_tokens,
                u.reasoning_tokens
            ),
            (120, 8, 40, 60, expected)
        );
        assert_eq!(fixture.requests.lock().unwrap().len(), 2);
        server.abort();
    }
}

#[tokio::test]
async fn stream_errors_are_typed_without_exposing_server_text_or_retrying() {
    for (error_type, message, expected) in [
        (
            "authentication_error",
            "private-body",
            ProviderErrorKind::Auth,
        ),
        ("permission_error", "private-body", ProviderErrorKind::Auth),
        (
            "rate_limit_error",
            "private-body",
            ProviderErrorKind::RateLimit { resets_at: None },
        ),
        ("api_error", "private-body", ProviderErrorKind::Transient),
        (
            "timeout_error",
            "private-body",
            ProviderErrorKind::Transient,
        ),
        (
            "overloaded_error",
            "private-body",
            ProviderErrorKind::Transient,
        ),
        (
            "conflict_error",
            "private-body",
            ProviderErrorKind::Transient,
        ),
        (
            "invalid_request_error",
            "prompt is too long",
            ProviderErrorKind::Context,
        ),
        (
            "invalid_request_error",
            "private-body",
            ProviderErrorKind::Fatal,
        ),
        ("unknown_error", "private-body", ProviderErrorKind::Fatal),
    ] {
        for published in [false, true] {
            let mut events =
                vec![json!({"type":"message_start","message":{"usage":{"input_tokens":1}}})];
            if published {
                events.extend([
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Partial"}}),
                    json!({"type":"content_block_stop","index":0}),
                ]);
            }
            events.push(json!({"type":"error","error":{"type":error_type,"message":message}}));
            let (base, fixture, server) = serve_events(events).await;
            let output = Arc::new(Mutex::new(String::new()));
            let error = send_with(&api(base), request(), &output).await.unwrap_err();
            let typed = ProviderError::of(&error).unwrap();
            let retryable = !published
                && matches!(
                    expected,
                    ProviderErrorKind::Transient | ProviderErrorKind::RateLimit { .. }
                );
            assert_eq!(
                (
                    &typed.kind,
                    typed.published,
                    typed.retryable(),
                    provider_error_retryable(&error)
                ),
                (&expected, published, retryable, retryable)
            );
            assert!(
                error
                    .to_string()
                    .contains("Messages stream reported an error")
            );
            assert!(
                !error.to_string().contains(message)
                    && !error.to_string().contains("synthetic-key")
            );
            assert_eq!(
                *output.lock().unwrap(),
                if published { "Partial" } else { "" }
            );
            assert_eq!(fixture.requests.lock().unwrap().len(), 1);
            assert!(provider_retry_after(&error).is_none());
            server.abort();
        }
    }
}

#[tokio::test]
async fn partial_stream_usage_survives_error_event_and_cut() {
    let started = json!({"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1,"cache_read_input_tokens":40,"cache_creation_input_tokens":25}}});
    let text = vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Partial"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{},"usage":{"output_tokens":7}}),
    ];
    let error_event =
        json!({"type":"error","error":{"type":"overloaded_error","message":"private-body"}});
    let cases = [
        (
            vec![started.clone(), error_event.clone()],
            ProviderErrorKind::Transient,
            false,
            1,
        ),
        (
            [vec![started.clone()], text.clone(), vec![error_event]].concat(),
            ProviderErrorKind::Transient,
            true,
            7,
        ),
        (
            [vec![started.clone()], text].concat(),
            ProviderErrorKind::Fatal,
            true,
            7,
        ),
        (vec![started], ProviderErrorKind::Transient, false, 1),
    ];
    for (events, expected, published, output_tokens) in cases {
        let (base, server) = serve_cut_events(events).await;
        let received = Arc::new(Mutex::new(String::new()));
        let error = send_with(&api(base), request(), &received)
            .await
            .unwrap_err();
        let typed = ProviderError::of(&error).unwrap();
        assert_eq!(
            (&typed.kind, typed.published, typed.retryable()),
            (
                &expected,
                published,
                !published && expected == ProviderErrorKind::Transient
            )
        );
        let u = typed
            .usage
            .as_ref()
            .expect("failed stream keeps reported usage");
        assert_eq!(
            (
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_creation_tokens
            ),
            (77, output_tokens, 40, 25)
        );
        assert_eq!(
            *received.lock().unwrap(),
            if published { "Partial" } else { "" }
        );
        assert!(!error.to_string().contains("private-body"));
        server.abort();
    }
}

#[tokio::test]
async fn continuation_failure_keeps_publication_usage_and_retry_metadata() {
    for status in [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::OK,
    ] {
        let second = if status == StatusCode::OK {
            payload(
                json!([{"type":"tool_use","id":"","name":"read","input":{}}]),
                "tool_use",
            )
        } else {
            json!({"error":{"message":"continuation temporarily unavailable","api_key":"SERVER_SECRET_SENTINEL","key_echo":"synthetic"}})
        };
        let (base, fixture, server) = serve(vec![
            (
                StatusCode::OK,
                payload(json!([{"type":"text","text":"Part "}]), "max_tokens"),
            ),
            (status, second),
        ])
        .await;
        let text = Arc::new(Mutex::new(String::new()));
        let error = send_with(
            &MessagesProvider::api_key("synthetic", base).unwrap(),
            request(),
            &text,
        )
        .await
        .unwrap_err();
        let typed = ProviderError::of(&error).unwrap();
        assert!(typed.published && !typed.retryable() && !provider_error_retryable(&error));
        assert_eq!(
            (
                text.lock().unwrap().as_str(),
                fixture.requests.lock().unwrap().len()
            ),
            ("Part ", 2)
        );
        assert!(!format!("{error:?}").contains("SERVER_SECRET_SENTINEL"));
        if status != StatusCode::OK {
            let diagnostic = error.to_string();
            assert!(
                diagnostic.contains("continuation temporarily unavailable")
                    && diagnostic.contains("body=")
                    && !diagnostic.contains("synthetic")
            );
        }
        match status {
            StatusCode::INTERNAL_SERVER_ERROR => {
                assert_eq!(typed.kind, ProviderErrorKind::Transient)
            }
            StatusCode::TOO_MANY_REQUESTS => {
                assert!(matches!(
                    typed.kind,
                    ProviderErrorKind::RateLimit { resets_at: Some(_) }
                ));
                assert!(provider_retry_after(&error).is_some());
            }
            _ => {
                assert_eq!(typed.kind, ProviderErrorKind::Fatal);
                let usage = decision_error_usage(&error)
                    .expect("publication context retains metered usage");
                assert_eq!((usage.input_tokens, usage.output_tokens), (60, 4));
            }
        }
        server.abort();
    }
}
