#[allow(unused_imports)]
mod eventually {
    use std::time::Duration;

    pub fn wait_timeout() -> Duration {
        Duration::from_secs(if cfg!(windows) { 30 } else { 10 })
    }

    pub async fn eventually(what: &str, mut ready: impl FnMut() -> bool) {
        let waited = tokio::time::timeout(wait_timeout(), async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(waited.is_ok(), "timed out waiting for {what}");
    }
}

#[allow(unused_imports)]
mod http_server {
    use axum::Router;

    pub async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, task)
    }
}

mod provider_reserved;
mod provider_responses_tools_off;
mod provider_scripted;
mod provider_stream;
mod provider_structured;
mod tool_error_prefix;
