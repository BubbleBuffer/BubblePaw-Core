use super::*;

#[tokio::test]
async fn stdio_can_cancel_an_outstanding_provider_request() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let h = move || {
            let tx = tx.clone();
            async move {
                let _ = tx.send(());
                std::future::pending::<()>().await;
                "never"
            }
        };
        axum::serve(
            listener,
            axum::Router::new().route("/responses", axum::routing::post(h)),
        )
        .await
        .unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(fixture_binary::resolve(
        env!("CARGO_BIN_EXE_bubblepaw"),
        "bubblepaw",
    ));
    let args = [
        "--provider",
        "api",
        "--base-url",
        &format!("http://{addr}"),
        "--summary-model",
        "api/gpt-6-luna",
        "--workspace",
    ];
    cmd.args(args)
        .arg(temp.path())
        .arg("--db")
        .arg(temp.path().join("archive.sqlite"))
        .arg("stdio")
        .env("OPENAI_API_KEY", "synthetic-fixture");
    let (child, mut i, mut o, sid) = open_stdio(cmd).await;
    send(
        &mut i,
        2,
        "run.start",
        json!({"session_id":sid,"text":"Wait for provider"}),
    )
    .await;
    response(&mut o, 2).await;
    tokio::time::timeout(Duration::from_secs(10), entered.recv())
        .await
        .unwrap()
        .unwrap();
    send(&mut i, 3, "run.cancel", json!({"session_id":sid})).await;
    assert_eq!(response(&mut o, 3).await["requested"], true);
    send(&mut i, 4, "shutdown", json!({})).await;
    response(&mut o, 4).await;
    wait_exit(child).await;
    server.abort();
}
