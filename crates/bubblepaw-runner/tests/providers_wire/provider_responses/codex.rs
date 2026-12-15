use super::*;

#[tokio::test]
async fn codex_auth_rereads_file_omits_output_limit_and_401_retries_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    std::fs::write(
        &path,
        br#"{"tokens":{"access_token":"old-synthetic","account_id":"acct"}}"#,
    )
    .unwrap();
    let app = Router::new().route(
        "/responses",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer new-synthetic");
            assert_eq!(headers["chatgpt-account-id"], "acct");
            assert!(body.get("max_output_tokens").is_none());
            ([("content-type", "text/event-stream")], sse()).into_response()
        }),
    );
    let (base, server) = serve(app).await;
    let provider = ResponsesProvider::codex_auth(&path, base).unwrap();
    let rotated = br#"{"tokens":{"access_token":"new-synthetic","account_id":"acct"}}"#;
    std::fs::write(&path, rotated).unwrap();
    send(&provider, request()).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), rotated);
    server.abort();

    for (rotate, second_401) in [(true, false), (false, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let orig = br#"{"tokens":{"access_token":"old-synthetic","account_id":"old-acct"},"refresh_token":"r"}"#;
        let rot1 = br#"{"tokens":{"access_token":"new-synthetic","account_id":"new-acct"},"refresh_token":"r"}"#;
        let rot2 = br#"{"tokens":{"access_token":"third-synthetic","account_id":"third-acct"},"refresh_token":"r"}"#;
        std::fs::write(&path, orig).unwrap();
        let observed = Arc::new(Mutex::new(Vec::<(HeaderMap, Value)>::new()));
        let (sink, ap) = (observed.clone(), path.clone());
        let app = Router::new().route(
            "/responses",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let (sink, ap) = (sink.clone(), ap.clone());
                async move {
                    let idx = {
                        let mut r = sink.lock().unwrap();
                        r.push((headers, body));
                        r.len()
                    };
                    if idx == 1 {
                        if rotate {
                            std::fs::write(ap, rot1).unwrap();
                        }
                        (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error":{"message":"credential expired","access_token":"SERVER_SECRET_SENTINEL","key_echo":"old-synthetic"}})),
                        )
                            .into_response()
                    } else if second_401 {
                        std::fs::write(ap, rot2).unwrap();
                        (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error":{"message":"credential expired","access_token":"SERVER_SECRET_SENTINEL","key_echo":"new-synthetic"}})),
                        )
                            .into_response()
                    } else {
                        ([("content-type", "text/event-stream")], sse()).into_response()
                    }
                }
            }),
        );
        let (base, server) = serve(app).await;
        let res = send(
            &ResponsesProvider::codex_auth(&path, base).unwrap(),
            request(),
        )
        .await;
        if rotate && !second_401 {
            assert_eq!(res.unwrap().text, "Reading.");
        } else {
            let err = res.unwrap_err();
            assert_eq!(
                ProviderError::of(&err).unwrap().kind,
                ProviderErrorKind::Auth
            );
            let msg = err.to_string();
            assert!(
                msg.contains("Codex CLI owns token refresh")
                    && msg.contains("codex login")
                    && msg.contains(path.to_str().unwrap())
                    && msg.contains("credential expired")
            );
            assert!(
                !format!("{err:?}").contains("SERVER_SECRET_SENTINEL")
                    && !msg.contains("old-synthetic")
                    && !msg.contains("new-synthetic")
            );
        }
        let exp = if second_401 {
            rot2.as_slice()
        } else if rotate {
            rot1.as_slice()
        } else {
            orig.as_slice()
        };
        assert_eq!(std::fs::read(&path).unwrap(), exp);
        let obs = observed.lock().unwrap();
        assert_eq!(obs.len(), if rotate { 2 } else { 1 });
        assert_eq!(obs[0].0["authorization"], "Bearer old-synthetic");
        if rotate {
            assert_eq!(
                (
                    obs[1].0["authorization"].to_str().unwrap(),
                    obs[1].0["chatgpt-account-id"].to_str().unwrap()
                ),
                ("Bearer new-synthetic", "new-acct")
            );
            assert_eq!(obs[0].0["idempotency-key"], obs[1].0["idempotency-key"]);
            assert_eq!(
                serde_json::to_vec(&obs[0].1).unwrap(),
                serde_json::to_vec(&obs[1].1).unwrap()
            );
        }
        server.abort();
    }
}

#[tokio::test]
async fn codex_auth_errors_name_the_file_and_never_modify_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let check_err = |err: anyhow::Error, p: &std::path::Path| {
        assert_eq!(
            ProviderError::of(&err).unwrap().kind,
            ProviderErrorKind::Auth
        );
        assert!(err.to_string().contains(p.to_str().unwrap()));
        assert!(!format!("{err:?}").contains("SERVER_SECRET_SENTINEL"));
    };
    check_err(
        ResponsesProvider::codex_auth(&path, "http://127.0.0.1:9")
            .err()
            .unwrap(),
        &path,
    );
    assert!(!path.exists());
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
        check_err(
            ResponsesProvider::codex_auth(&path, "http://127.0.0.1:9")
                .err()
                .unwrap(),
            &path,
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    std::fs::write(
        &path,
        br#"{"tokens":{"access_token":"s","account_id":"s"}}"#,
    )
    .unwrap();
    let provider = ResponsesProvider::codex_auth(&path, "http://127.0.0.1:9").unwrap();
    std::fs::write(&path, b"{SERVER_SECRET_SENTINEL").unwrap();
    check_err(send(&provider, request()).await.unwrap_err(), &path);
    assert_eq!(std::fs::read(&path).unwrap(), b"{SERVER_SECRET_SENTINEL");
    std::fs::remove_file(&path).unwrap();
    check_err(send(&provider, request()).await.unwrap_err(), &path);
    assert!(!path.exists());
}
