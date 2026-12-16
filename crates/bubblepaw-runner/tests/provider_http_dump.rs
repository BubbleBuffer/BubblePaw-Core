//! Local HTTP only; environment changes are isolated to a test subprocess.
use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use bubblepaw_core::{
    CancellationToken, Message, ModelRequest, Provider, RequestKind, Role, capture_request_usage,
};
use bubblepaw_runner::provider::{ChatCompletionsProvider, MessagesProvider, ResponsesProvider};
use futures_util::StreamExt;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

const CHILD: &str = "BP_DUMP_TEST_CHILD";
const DIR_ENV: &str = "BP_DUMP_TEST_DIRECTORY";
const DUMP_ENV: &str = "BUBBLEPAW_PROVIDER_DUMP_DIR";
const TOKEN: &str = "synthetic-auth-token-never-dump";
const RESPONSE_HEADER: &str = "synthetic-response-header-never-dump";
type Captured = Arc<Mutex<Vec<(String, HeaderMap, Vec<u8>)>>>;

#[test]
fn raw_http_dumps_local_transports() {
    if let Ok(mode) = std::env::var(CHILD) {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(run(&mode));
        return;
    }
    for mode in ["enabled", "disabled", "unwritable"] {
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("dumps");
        if mode == "unwritable" {
            std::fs::write(&dump, "a file, not a directory").unwrap();
        }
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "provider_http_dump::raw_http_dumps_local_transports",
            "--nocapture",
        ])
        .env_clear()
        .env(CHILD, mode)
        .env(DIR_ENV, &dump);
        if mode != "disabled" {
            cmd.env(DUMP_ENV, &dump);
        }
        #[cfg(windows)]
        for key in ["SystemRoot", "TEMP", "TMP"] {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // A wrong `--exact` name would run nothing and still exit 0.
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("running 1 test"),
            "{mode}: the child test did not run"
        );
    }
}

fn reply(model: &str) -> (StatusCode, &'static str, &'static str) {
    match model {
        "chat_sse" => (
            StatusCode::OK,
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"π plan\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ),
        "chat_partial" => (
            StatusCode::OK,
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"cut\"}}]}\n\ndata: {\"choices\":",
        ),
        "chat_error" => (
            StatusCode::BAD_REQUEST,
            "application/json",
            "{\"error\":{\"message\":\"synthetic\"}}",
        ),
        "messages_json" => (
            StatusCode::OK,
            "application/json",
            "{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}],\"stop_reason\":\"end_turn\",\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}",
        ),
        "responses_sse" => (
            StatusCode::OK,
            "text/event-stream",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}}\n\n",
        ),
        "chat_cancel" => (
            StatusCode::OK,
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"cancel\"}}]}\n\ndata: {",
        ),
        _ => (
            StatusCode::OK,
            "application/json",
            "{\"choices\":[{\"message\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1}}",
        ),
    }
}

async fn handle(State(cap): State<Captured>, headers: HeaderMap, bytes: Bytes) -> Response {
    // The mode is the model name; find it in the raw body instead of parsing it.
    let text = String::from_utf8_lossy(&bytes);
    let model = [
        "chat_sse",
        "chat_json",
        "chat_error",
        "chat_partial",
        "messages_json",
        "responses_sse",
        "chat_cancel",
    ]
    .into_iter()
    .find(|name| text.contains(&format!("\"{name}\"")))
    .expect("known mode name in the request")
    .to_owned();
    cap.lock()
        .unwrap()
        .push((model.clone(), headers, bytes.to_vec()));
    let (status, mime, raw) = reply(&model);
    let body = if model == "chat_cancel" {
        Body::from_stream(
            futures_util::stream::once(async move {
                Ok::<_, std::io::Error>(Bytes::from_static(raw.as_bytes()))
            })
            .chain(futures_util::stream::pending()),
        )
    } else {
        let chunks: Vec<_> = raw
            .as_bytes()
            .chunks(7)
            .map(|c| Ok::<_, std::io::Error>(Bytes::copy_from_slice(c)))
            .collect();
        Body::from_stream(futures_util::stream::iter(chunks))
    };
    (
        status,
        [
            ("content-type", mime),
            ("x-private-fixture", RESPONSE_HEADER),
        ],
        body,
    )
        .into_response()
}

async fn run(mode: &str) {
    let dir = PathBuf::from(std::env::var_os(DIR_ENV).unwrap());
    let cap: Captured = Arc::default();
    let app = Router::new()
        .route("/chat/completions", post(handle))
        .route("/messages", post(handle))
        .route("/responses", post(handle))
        .with_state(cap.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let chat: Arc<dyn Provider> = Arc::new(
        ChatCompletionsProvider::api_key(TOKEN, &base)
            .unwrap()
            .with_opencode_route(),
    );
    let msgs: Arc<dyn Provider> = Arc::new(MessagesProvider::api_key(TOKEN, &base).unwrap());
    let resp: Arc<dyn Provider> = Arc::new(ResponsesProvider::api_key(TOKEN, &base).unwrap());
    let models = [
        "chat_sse",
        "chat_json",
        "chat_error",
        "chat_partial",
        "messages_json",
        "responses_sse",
    ];
    futures_util::future::join_all(models.iter().map(|m| {
        let p = match *m {
            "messages_json" => msgs.clone(),
            "responses_sse" => resp.clone(),
            _ => chat.clone(),
        };
        async move {
            let (res, _) = capture_request_usage(
                "dump-fixture",
                None,
                RequestKind::SummaryFork,
                p.generate(req(m), Arc::new(|_| {}), CancellationToken::new()),
            )
            .await;
            assert_eq!(res.is_ok(), !matches!(*m, "chat_error" | "chat_partial"));
        }
    }))
    .await;
    if mode == "enabled" {
        verify_pairs(&dir, &cap, "summary_fork", models.len());
        let token = CancellationToken::new();
        let t2 = token.clone();
        let task = tokio::spawn(async move {
            chat.generate(req("chat_cancel"), Arc::new(|_| {}), t2)
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !std::fs::read_dir(&dir).unwrap().any(|e| {
                let p = e.unwrap().path();
                p.to_string_lossy().ends_with(".response.txt")
                    && std::fs::read(p).unwrap() == reply("chat_cancel").2.as_bytes()
            }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        token.cancel();
        assert!(task.await.unwrap().is_err());
        verify_pairs(&dir, &cap, "", models.len() + 1);
    } else if mode == "disabled" {
        assert!(!dir.exists());
    } else {
        assert_eq!(
            std::fs::read_to_string(&dir).unwrap(),
            "a file, not a directory"
        );
    }
    srv.abort();
}

fn req(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system_prompt: "Synthetic prompt \u{03c0}".into(),
        messages: vec![Message {
            id: "u".into(),
            session_id: "synthetic-session-header".into(),
            role: Role::User,
            content: bubblepaw_core::text_blocks("Go."),
            ..Default::default()
        }],
        session_id: "synthetic-session-header".into(),
        max_output_tokens: Some(100),
        ..Default::default()
    }
}

fn verify_pairs(dir: &Path, cap: &Captured, kind: &str, expected: usize) {
    let files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), expected * 2);
    let reqs = cap.lock().unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for path in files
        .iter()
        .filter(|p| p.to_string_lossy().ends_with(".request.json"))
    {
        let name = path.file_name().unwrap().to_str().unwrap();
        if !kind.is_empty() {
            assert!(name.contains(&format!("-{kind}-")), "{name}");
        }
        let bytes = std::fs::read(path).unwrap();
        let model = serde_json::from_slice::<Value>(&bytes).unwrap()["model"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(seen.insert(model.clone()));
        let (_, headers, wire) = reqs.iter().find(|(m, _, _)| m == &model).unwrap();
        assert_eq!(&bytes, wire);
        let expected_auth = if model == "messages_json" {
            TOKEN.to_owned()
        } else {
            format!("Bearer {TOKEN}")
        };
        assert_eq!(
            headers[if model == "messages_json" {
                "x-api-key"
            } else {
                "authorization"
            }],
            expected_auth.as_str()
        );
        let resp =
            std::fs::read(path.with_file_name(name.replace(".request.json", ".response.txt")))
                .unwrap();
        assert_eq!(resp, reply(&model).2.as_bytes());
        for content in [&bytes, &resp] {
            let text = String::from_utf8_lossy(content);
            for excluded in [
                TOKEN,
                RESPONSE_HEADER,
                "synthetic-session-header",
                "Authorization:",
                "x-api-key",
            ] {
                assert!(!text.contains(excluded), "leaked {excluded} in {name}");
            }
        }
    }
    assert_eq!(seen.len(), expected);
}
