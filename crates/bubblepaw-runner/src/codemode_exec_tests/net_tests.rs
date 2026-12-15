use super::*;

struct PendingWebResponse {
    url: String,
    started: tokio::sync::oneshot::Receiver<()>,
    release: tokio::sync::oneshot::Sender<()>,
    closed: tokio::sync::oneshot::Receiver<()>,
    task: tokio::task::JoinHandle<()>,
}

async fn pending_web_response(search: bool) -> PendingWebResponse {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (started_tx, started) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    let (closed_tx, closed) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut buffer).await.unwrap();
            assert!(read > 0, "request ended before its headers");
            request.extend_from_slice(&buffer[..read]);
            assert!(request.len() <= 16 * 1024);
        }
        started_tx.send(()).unwrap();
        tokio::select! {
            _ = release_rx => {
                let body = if search {
                    r#"{"results":[{"title":"Delayed source","url":"https://example.com/source","content":"waited-search"}]}"#
                } else {
                    "waited-fetch"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    if search { "application/json" } else { "text/plain" },
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            read = socket.read(&mut buffer) => {
                assert_eq!(read.unwrap(), 0, "cancelled GET connection should close");
                let _ = closed_tx.send(());
            }
        }
    });
    PendingWebResponse {
        url,
        started,
        release,
        closed,
        task,
    }
}

fn waiting_web_fixture(url: &str, search: bool) -> Fixture {
    let web = WebConfig {
        search: vec![SearchBackend::SearxNg { url: url.into() }],
        allow_private: true,
        cache_ttl_secs: 0,
        ..Default::default()
    };
    let code = if search {
        "await tools.web_search({query:'shortened-idle-deadline'})".into()
    } else {
        format!(
            "await tools.web_fetch({})",
            json!({"url":format!("{url}/page")})
        )
    };
    Fixture::with_config_and_web(code, ExecConfig::default(), Some(&web))
}

#[tokio::test]
async fn real_web_calls_outlast_shortened_idle_deadlines() {
    for search in [false, true] {
        let server = pending_web_response(search).await;
        let fixture = waiting_web_fixture(&server.url, search);
        let control = async {
            tokio::time::timeout(IDLE * 70, server.started)
                .await
                .unwrap()
                .unwrap();
            // The request remains pending for five times the fixture's idle limit.
            tokio::time::sleep(IDLE * 5).await;
            server.release.send(()).unwrap();
        };
        let (result, ()) = tokio::time::timeout(IDLE * 100, async {
            tokio::join!(fixture.result(), control)
        })
        .await
        .unwrap();
        assert!(!result.is_error, "{}", result.text());
        let value: Value =
            serde_json::from_str(result.text().split("\n[---]\n").next().unwrap()).unwrap();
        if search {
            assert_eq!(value["results"][0]["snippet"], "waited-search");
        } else {
            assert_eq!(value["content"], "waited-fetch");
        }
        server.task.await.unwrap();
        fixture.shutdown().await;
    }
}

#[tokio::test]
async fn real_web_calls_cancel_cleanly_after_outlasting_idle_deadlines() {
    for search in [false, true] {
        let server = pending_web_response(search).await;
        let fixture = waiting_web_fixture(&server.url, search);
        fixture
            .harness
            .start(&fixture.session, "execute", RunOptions::default())
            .unwrap();
        tokio::time::timeout(IDLE * 70, server.started)
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(IDLE * 5).await;
        assert!(
            fixture.harness.cancel(&fixture.session),
            "web call must still be running"
        );
        let run = tokio::time::timeout(IDLE * 70, fixture.harness.wait_for_idle(&fixture.session))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(run.status, "cancelled", "{:?}", run.error);
        tokio::time::timeout(IDLE * 70, server.closed)
            .await
            .unwrap()
            .unwrap();
        drop(server.release);
        server.task.await.unwrap();
        fixture.shutdown().await;
    }
}
