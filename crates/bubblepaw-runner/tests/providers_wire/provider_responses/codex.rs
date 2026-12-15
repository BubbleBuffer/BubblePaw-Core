use super::*;

#[tokio::test]
async fn codex_auth_rereads_file_omits_output_limit_and_401_retries_once() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("auth.json");
    std::fs::write(
        &path,
        r#"{"tokens":{"access_token":"old-synthetic","account_id":"synthetic-account"}}"#,
    )
    .unwrap();
    let app = Router::new().route(
        "/responses",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer new-synthetic");
            assert_eq!(headers["chatgpt-account-id"], "synthetic-account");
            assert!(body.get("max_output_tokens").is_none());
            ([("content-type", "text/event-stream")], sse()).into_response()
        }),
    );
    let (base, server) = serve(app).await;
    let provider = ResponsesProvider::codex_auth(&path, base).unwrap();
    std::fs::write(
        &path,
        r#"{"tokens":{"access_token":"new-synthetic","account_id":"synthetic-account"}}"#,
    )
    .unwrap();
    let expected = std::fs::read(&path).unwrap();
    send(&provider, request()).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), expected);
    server.abort();

    for (rotate, second_401) in [(true, false), (false, false), (true, true)] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        let original = br#"{ "tokens": { "access_token": "old-synthetic", "account_id": "old-account" }, "refresh_token": "untouched" }"#;
        let rotated = br#"{ "tokens": { "access_token": "new-synthetic", "account_id": "new-account" }, "refresh_token": "untouched" }"#;
        let rotated_again = br#"{ "tokens": { "access_token": "third-synthetic", "account_id": "third-account" }, "refresh_token": "untouched" }"#;
        std::fs::write(&path, original).unwrap();
        let observed = Arc::new(Mutex::new(Vec::<(HeaderMap, Value)>::new()));
        let (sink, auth_path) = (observed.clone(), path.clone());
        let app = Router::new().route("/responses", post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let (sink, auth_path) = (sink.clone(), auth_path.clone());
            async move {
                let index = { let mut r = sink.lock().unwrap(); r.push((headers, body)); r.len() };
                if index == 1 {
                    if rotate { std::fs::write(auth_path, rotated).unwrap(); }
                    (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":"credential expired","access_token":"SERVER_SECRET_SENTINEL","key_echo":"old-synthetic"}}))).into_response()
                } else if second_401 {
                    std::fs::write(auth_path, rotated_again).unwrap();
                    (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":"credential expired","access_token":"SERVER_SECRET_SENTINEL","key_echo":"new-synthetic"}}))).into_response()
                } else {
                    ([("content-type", "text/event-stream")], sse()).into_response()
                }
            }
        }));
        let (base, server) = serve(app).await;
        let result = send(
            &ResponsesProvider::codex_auth(&path, base).unwrap(),
            request(),
        )
        .await;
        if rotate && !second_401 {
            assert_eq!(result.unwrap().text, "Reading.");
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                ProviderError::of(&error).unwrap().kind,
                ProviderErrorKind::Auth
            );
            let msg = error.to_string();
            assert!(
                msg.contains("Codex CLI owns token refresh")
                    && msg.contains("codex login")
                    && msg.contains(path.to_str().unwrap())
            );
            assert!(msg.contains("credential expired") && msg.contains("body="));
            assert!(
                !format!("{error:?}").contains("SERVER_SECRET_SENTINEL")
                    && !msg.contains("old-synthetic")
                    && !msg.contains("new-synthetic")
            );
        }
        assert_eq!(
            std::fs::read(&path).unwrap(),
            if second_401 {
                rotated_again.as_slice()
            } else if rotate {
                rotated.as_slice()
            } else {
                original.as_slice()
            }
        );
        let observed = observed.lock().unwrap();
        assert_eq!(observed.len(), if rotate { 2 } else { 1 });
        assert_eq!(observed[0].0["authorization"], "Bearer old-synthetic");
        if rotate {
            assert_eq!(
                (
                    observed[1].0["authorization"].to_str().unwrap(),
                    observed[1].0["chatgpt-account-id"].to_str().unwrap()
                ),
                ("Bearer new-synthetic", "new-account")
            );
            assert_eq!(
                observed[0].0["idempotency-key"],
                observed[1].0["idempotency-key"]
            );
            assert_eq!(
                serde_json::to_vec(&observed[0].1).unwrap(),
                serde_json::to_vec(&observed[1].1).unwrap()
            );
        }
        server.abort();
    }
}

#[tokio::test]
async fn codex_auth_errors_name_the_file_and_never_modify_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("auth.json");
    let missing = ResponsesProvider::codex_auth(&path, "http://127.0.0.1:9")
        .err()
        .unwrap();
    assert_eq!(
        ProviderError::of(&missing).unwrap().kind,
        ProviderErrorKind::Auth
    );
    assert!(missing.to_string().contains(path.to_str().unwrap()) && !path.exists());
    for bytes in [
        b"{SERVER_SECRET_SENTINEL".as_slice(),
        br#"{}"#,
        br#"{"tokens":{"access_token":"SERVER_SECRET_SENTINEL"}}"#,
        br#"{"tokens":{"account_id":"synthetic"}}"#,
        br#"{"tokens":{"access_token":"","account_id":"synthetic"}}"#,
        br#"{"tokens":{"access_token":"SERVER_SECRET_SENTINEL","account_id":""}}"#,
        br#"{"tokens":{"access_token":42,"account_id":"synthetic"}}"#,
    ] {
        std::fs::write(&path, bytes).unwrap();
        let error = ResponsesProvider::codex_auth(&path, "http://127.0.0.1:9")
            .err()
            .unwrap();
        assert_eq!(
            ProviderError::of(&error).unwrap().kind,
            ProviderErrorKind::Auth
        );
        assert!(error.to_string().contains(path.to_str().unwrap()));
        assert!(!format!("{error:?}").contains("SERVER_SECRET_SENTINEL"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    std::fs::write(
        &path,
        br#"{"tokens":{"access_token":"synthetic","account_id":"synthetic"}}"#,
    )
    .unwrap();
    let provider = ResponsesProvider::codex_auth(&path, "http://127.0.0.1:9").unwrap();
    std::fs::write(&path, b"{SERVER_SECRET_SENTINEL").unwrap();
    let error = send(&provider, request()).await.unwrap_err();
    assert_eq!(
        ProviderError::of(&error).unwrap().kind,
        ProviderErrorKind::Auth
    );
    assert!(error.to_string().contains(path.to_str().unwrap()));
    assert_eq!(std::fs::read(&path).unwrap(), b"{SERVER_SECRET_SENTINEL");
    std::fs::remove_file(&path).unwrap();
    let error = send(&provider, request()).await.unwrap_err();
    assert_eq!(
        ProviderError::of(&error).unwrap().kind,
        ProviderErrorKind::Auth
    );
    assert!(error.to_string().contains(path.to_str().unwrap()) && !path.exists());
}
