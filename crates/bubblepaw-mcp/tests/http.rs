//! In-process Streamable HTTP acceptance. No live server, credential, or model.
use bubblepaw_core::{Approval, CancellationToken, Tool, ToolContext, ToolResult};
use bubblepaw_mcp::{McpClientEnv, McpHost, McpServerSettings, McpSettings};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
};

const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";

#[derive(Clone, Debug)]
struct Request {
    verb: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}
impl Request {
    fn method(&self) -> &str {
        self.body["method"].as_str().unwrap_or("")
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

struct Reply {
    status: u16,
    content_type: &'static str,
    headers: Vec<(String, String)>,
    body: String,
    delay: Duration,
    disconnect: bool,
    truncate_body: bool,
}
impl Reply {
    fn raw(status: u16, content_type: &'static str, body: String) -> Self {
        Self {
            status,
            content_type,
            headers: Vec::new(),
            body,
            delay: Duration::ZERO,
            disconnect: false,
            truncate_body: false,
        }
    }
    fn json(request: &Request, result: Value) -> Self {
        Self::raw(
            200,
            "application/json",
            json!({"jsonrpc":"2.0", "id":request.body["id"], "result":result}).to_string(),
        )
    }
    fn sse(request: &Request, result: Value) -> Self {
        Self::raw(
            200,
            "text/event-stream",
            format!(
                ": heartbeat\r\nevent: message\r\ndata: {}\r\n\r\n",
                json!({"jsonrpc":"2.0", "id":request.body["id"], "result":result})
            ),
        )
    }
    fn status(status: u16) -> Self {
        Self::raw(status, "application/json", String::new())
    }
    fn header(mut self, name: &str, value: &str) -> Self {
        self.headers
            .retain(|(key, _)| !key.eq_ignore_ascii_case(name));
        self.headers.push((name.into(), value.into()));
        self
    }
    fn delayed(mut self) -> Self {
        self.delay = Duration::from_secs(10);
        self
    }
    fn disconnected() -> Self {
        Self {
            disconnect: true,
            ..Self::status(200)
        }
    }
    fn truncated(mut self) -> Self {
        self.truncate_body = true;
        self
    }
}

struct Fixture {
    url: String,
    requests: Arc<Mutex<Vec<Request>>>,
    task: JoinHandle<()>,
}
impl Fixture {
    async fn spawn(handler: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.unwrap();
                        let captured = captured.clone();
                        let handler = handler.clone();
                        connections.spawn(async move {
                            let _ = respond(socket, captured, handler.as_ref()).await;
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        Self {
            url,
            requests,
            task,
        }
    }
    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
    fn config(&self) -> McpServerSettings {
        McpServerSettings {
            url: Some(self.url.clone()),
            startup_timeout_secs: 3,
            call_timeout_secs: 2,
            ..Default::default()
        }
    }
    async fn close(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn respond(
    mut socket: TcpStream,
    captured: Arc<Mutex<Vec<Request>>>,
    handler: &(dyn Fn(&Request) -> Reply + Send + Sync),
) -> io::Result<()> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    let header_end = loop {
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            break index + 4;
        }
        if bytes.len() > 65536 {
            return Err(io::Error::other("fixture request headers too large"));
        }
    };
    let text = String::from_utf8_lossy(&bytes[..header_end]);
    let mut lines = text.lines();
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let verb = first.next().unwrap_or("").to_owned();
    let path = first.next().unwrap_or("").to_owned();
    let headers: BTreeMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if length > 1024 * 1024 {
        return Err(io::Error::other("fixture request body too large"));
    }
    while bytes.len() < header_end + length {
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    let body = if length == 0 {
        Value::Null
    } else {
        serde_json::from_slice(&bytes[header_end..header_end + length]).map_err(io::Error::other)?
    };
    let request = Request {
        verb,
        path,
        headers,
        body,
    };
    captured.lock().unwrap().push(request.clone());
    let reply = handler(&request);
    if reply.disconnect {
        return Ok(());
    }
    if !reply.delay.is_zero() {
        tokio::select! {
            _ = tokio::time::sleep(reply.delay) => {}
            _ = socket.read(&mut chunk) => return Ok(()),
        }
    }
    let mut head = format!(
        "HTTP/1.1 {} Fixture\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.content_type,
        reply.body.len()
    );
    for (name, value) in reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await?;
    let midpoint = reply.body.len() / 2;
    socket.write_all(&reply.body.as_bytes()[..midpoint]).await?;
    if reply.truncate_body {
        return Ok(());
    }
    tokio::task::yield_now().await;
    socket.write_all(&reply.body.as_bytes()[midpoint..]).await?;
    socket.shutdown().await
}

fn definition(name: &str) -> Value {
    json!({"name":name, "description":"local fixture", "inputSchema":{"type":"object"}})
}
fn list(request: &Request) -> Reply {
    Reply::json(request, json!({"tools":[definition("echo")]}))
}
fn content(text: &str) -> Value {
    json!({"resultType":"complete", "content":[{"type":"text", "text":text}]})
}
fn modern(request: &Request) -> Reply {
    match request.method() {
        "tools/list" => list(request),
        "tools/call" => Reply::json(request, content("ok")),
        _ => Reply::status(405),
    }
}
fn legacy(request: &Request, version: &str) -> Reply {
    if request.verb == "DELETE" {
        return Reply::status(204);
    }
    match request.method() {
        "tools/list" if request.header("mcp-protocol-version") == Some(MODERN) => {
            Reply::status(400)
        }
        "initialize" => Reply::json(
            request,
            json!({
                "protocolVersion":version, "capabilities":{"tools":{}},
                "serverInfo":{"name":"local-fixture", "version":"1"}
            }),
        )
        .header("Mcp-Session-Id", "session-one"),
        "notifications/initialized" | "notifications/cancelled" => Reply::status(202),
        "tools/list" => list(request),
        "tools/call" => Reply::json(request, content("ok")),
        _ => Reply::status(405),
    }
}
async fn start(config: McpServerSettings, root: &Path) -> McpHost {
    McpHost::start(
        &McpSettings {
            servers: BTreeMap::from([("fixture".into(), config)]),
            ..Default::default()
        },
        root,
    )
    .await
}
fn tool(host: &McpHost, name: &str) -> Arc<dyn Tool> {
    host.tools()
        .into_iter()
        .find(|tool| tool.definition().name == format!("mcp__fixture__{name}"))
        .unwrap_or_else(|| panic!("missing {name}: {:?}", host.warnings()))
}
fn context() -> ToolContext {
    ToolContext {
        session_id: "http-test-session".into(),
        run_id: "http-test-run".into(),
        invocation_id: "http-test-invocation".into(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    }
}
async fn invoke(host: &McpHost, input: Value) -> ToolResult {
    tool(host, "echo").invoke(context(), input).await.unwrap()
}
async fn eventually(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !condition() {
        assert!(Instant::now() < deadline, "condition did not become true");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
fn calls(requests: &[Request]) -> Vec<&Request> {
    requests
        .iter()
        .filter(|request| request.method() == "tools/call")
        .collect()
}
fn assert_modern(request: &Request) {
    assert_eq!(request.verb, "POST");
    assert_eq!(request.path, "/mcp");
    assert_eq!(request.header("mcp-protocol-version"), Some(MODERN));
    assert_eq!(request.header("mcp-method"), Some(request.method()));
    assert_eq!(request.header("mcp-session-id"), None);
    let meta = &request.body["params"]["_meta"];
    assert_eq!(meta["io.modelcontextprotocol/protocolVersion"], MODERN);
    assert_eq!(
        meta["io.modelcontextprotocol/clientInfo"]["name"],
        "bubblepaw"
    );
    assert!(meta["io.modelcontextprotocol/clientInfo"]["version"].is_string());
    assert_eq!(
        meta["io.modelcontextprotocol/clientCapabilities"],
        json!({})
    );
    let accept = request.header("accept").unwrap();
    assert!(accept.contains("application/json") && accept.contains("text/event-stream"));
    if request.method() == "tools/call" {
        assert_eq!(
            request.header("mcp-name"),
            request.body["params"]["name"].as_str()
        );
    } else {
        assert_eq!(request.header("mcp-name"), None);
    }
}

#[tokio::test]
async fn modern_stateless_discovery_pagination_json_and_sse() {
    let fixture = Fixture::spawn(|request| {
        if request.body["params"]["arguments"]["sse"] == true {
            Reply::sse(request, content("streamed"))
        } else {
            modern(request).header("Mcp-Session-Id", "must-not-be-used")
        }
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let host = start(fixture.config(), root.path()).await;
    assert!(host.warnings().is_empty(), "{:?}", host.warnings());
    assert_eq!(host.tools().len(), 1);
    let definition_meta = tool(&host, "echo").definition();
    assert!(!definition_meta.read_only && definition_meta.approval == Approval::Confirm);
    assert_eq!(invoke(&host, json!({})).await.body(), "ok");
    assert_eq!(invoke(&host, json!({"sse":true})).await.body(), "streamed");
    host.shutdown(Duration::ZERO).await;
    let requests = fixture.requests();
    assert_eq!(
        requests.len(),
        3,
        "unexpected handshake, replay, GET, or DELETE"
    );
    assert_eq!(requests[0].method(), "tools/list");
    assert_eq!(calls(&requests).len(), 2);
    for request in &requests {
        assert_modern(request);
    }
    fixture.close().await;

    // Paginated discovery (JSON page 1 + SSE page 2) does not repeat page 1.
    let paged = Fixture::spawn(|request| {
        if request.method() == "tools/list" {
            if request.body["params"]["cursor"] == "second-page" {
                return Reply::sse(request, json!({"tools":[definition("second")]}));
            }
            return Reply::json(
                request,
                json!({"tools":[definition("echo")],"nextCursor":"second-page"}),
            );
        }
        modern(request)
    })
    .await;
    let host = start(paged.config(), root.path()).await;
    assert!(host.warnings().is_empty() && host.tools().len() == 2);
    host.shutdown(Duration::ZERO).await;
    let requests = paged.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body["params"].get("cursor"), None);
    assert_eq!(requests[1].body["params"]["cursor"], "second-page");
    for request in &requests {
        assert_modern(request);
    }
    paged.close().await;
}

#[tokio::test]
async fn modern_header_mirroring_unicode_names_and_invalid_annotations() {
    let invalid_schemas = [
        json!({"type":"object","properties":{"x":{"type":"number","x-mcp-header":"Float"}}}),
        json!({"type":"object","properties":{"x":{"type":"string","x-mcp-header":"Bad Header"}}}),
        json!({"type":"object","properties":{"x":{"type":"string","x-mcp-header":"Dup"},"y":{"type":"integer","x-mcp-header":"dup"}}}),
        json!({"type":"object","properties":{"x":{"type":"array","items":{"type":"string","x-mcp-header":"Item"}}}}),
        json!({"type":"object","allOf":[{"properties":{"x":{"type":"string","x-mcp-header":"Composition"}}}]}),
    ];
    let invalid_count = invalid_schemas.len();
    let fixture = Fixture::spawn(move |request| {
        if request.method() == "tools/list" {
            let mut echo = definition("echo");
            echo["inputSchema"] = json!({"type":"object","properties":{
                "plain":{"type":"string","x-mcp-header":"Plain"},
                "unicode":{"type":"string","x-mcp-header":"Unicode"},
                "space":{"type":"string","x-mcp-header":"Space"},
                "sentinel":{"type":"string","x-mcp-header":"Sentinel"},
                "optional":{"type":"string","x-mcp-header":"Optional"},
                "nested":{"type":"object","properties":{
                    "count":{"type":"integer","x-mcp-header":"Count"},
                    "enabled":{"type":"boolean","x-mcp-header":"Enabled"}
                }}
            }});
            let mut tools = vec![echo, definition("猫")];
            for (index, schema) in invalid_schemas.iter().enumerate() {
                let mut bad = definition(&format!("invalid_{index}"));
                bad["inputSchema"] = schema.clone();
                tools.push(bad);
            }
            return Reply::sse(request, json!({"tools":tools}));
        }
        modern(request)
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let host = start(fixture.config(), root.path()).await;
    assert_eq!(
        host.tools().len(),
        2,
        "invalid annotation remained callable"
    );
    assert_eq!(
        host.warnings().len(),
        invalid_count,
        "{:?}",
        host.warnings()
    );
    assert!(host.warnings().iter().all(|warning| warning.len() < 512));

    let input = json!({"plain":"ordinary", "unicode":"猫", "space":" x ",
        "sentinel":"=?base64?eA==?=", "nested":{"count":42,"enabled":false}});
    assert_eq!(invoke(&host, input.clone()).await.body(), "ok");
    let unicode_tool = host
        .tools()
        .into_iter()
        .find(|t| t.definition().name != "mcp__fixture__echo")
        .unwrap();
    assert_eq!(
        unicode_tool
            .invoke(context(), json!({}))
            .await
            .unwrap()
            .body(),
        "ok"
    );
    host.shutdown(Duration::ZERO).await;

    let requests = fixture.requests();
    let calls = calls(&requests);
    assert_eq!(calls[0].body["params"]["arguments"], input);
    assert_eq!(calls[0].header("mcp-param-plain"), Some("ordinary"));
    assert_eq!(
        calls[0].header("mcp-param-unicode"),
        Some("=?base64?54yr?=")
    );
    assert_eq!(calls[0].header("mcp-param-space"), Some("=?base64?IHgg?="));
    assert_eq!(
        calls[0].header("mcp-param-sentinel"),
        Some("=?base64?PT9iYXNlNjQ/ZUE9PT89?=")
    );
    assert_eq!(calls[0].header("mcp-param-count"), Some("42"));
    assert_eq!(calls[0].header("mcp-param-enabled"), Some("false"));
    assert_eq!(calls[0].header("mcp-param-optional"), None);
    assert_eq!(calls[1].header("mcp-name"), Some("=?base64?54yr?="));
    assert_eq!(calls[1].body["params"]["name"], "猫");
    fixture.close().await;
}

#[tokio::test]
async fn modern_rejections_auth_redirects_and_no_downgrade() {
    for status in [401, 403, 307] {
        let fixture = Fixture::spawn(move |request| {
            Reply::status(status).header(
                "Location",
                &format!("http://{}/forwarded", request.header("host").unwrap()),
            )
        })
        .await;
        let root = tempfile::tempdir().unwrap();
        let host = start(fixture.config(), root.path()).await;
        assert!(host.tools().is_empty());
        let warning = host.warnings().join("\n");
        let needle = match status {
            401 => "authentication required",
            403 => "forbidden",
            _ => "307",
        };
        assert!(warning.contains(needle), "{warning}");
        if status == 401 {
            assert!(warning.contains("oauth = true"));
        }
        host.shutdown(Duration::ZERO).await;
        let requests = fixture.requests();
        assert_eq!(requests.len(), 1);
        assert_modern(&requests[0]);
        fixture.close().await;
    }

    for code in [-32020, -32021, -32022] {
        let fixture = Fixture::spawn(move |request| {
            Reply::raw(
                400,
                "application/json",
                json!({
                    "jsonrpc":"2.0", "id":request.body["id"],
                    "error":{"code":code,"message":"recognized modern rejection"}
                })
                .to_string(),
            )
        })
        .await;
        let root = tempfile::tempdir().unwrap();
        let host = start(fixture.config(), root.path()).await;
        let expected = match code {
            -32020 => "header",
            -32021 => "capability",
            _ => "incompatible",
        };
        assert!(
            host.tools().is_empty() && host.warnings().iter().any(|w| w.contains(expected)),
            "{:?}",
            host.warnings()
        );
        host.shutdown(Duration::ZERO).await;
        assert_eq!(fixture.requests().len(), 1);
        assert_modern(&fixture.requests()[0]);
        fixture.close().await;
    }

    for oversized in [false, true] {
        let fixture = Fixture::spawn(move |request| {
            let body = if oversized {
                "x".repeat(9 * 1024 * 1024)
            } else {
                json!({"jsonrpc":"2.0", "id":request.body["id"],
                    "error":{"code":-32042,"message":"legacy rejection"}})
                .to_string()
            };
            let reply = Reply::raw(400, "application/json", body);
            if oversized { reply } else { reply.truncated() }
        })
        .await;
        let root = tempfile::tempdir().unwrap();
        let host = start(fixture.config(), root.path()).await;
        assert!(
            host.tools().is_empty() && host.warnings().iter().any(|w| w.contains("unknown")),
            "{:?}",
            host.warnings()
        );
        host.shutdown(Duration::ZERO).await;
        assert_eq!(fixture.requests().len(), 1);
        assert_modern(&fixture.requests()[0]);
        fixture.close().await;
    }
}

#[tokio::test]
async fn modern_unknown_outcomes_never_replay_or_get() {
    #[derive(Clone, Copy)]
    enum Case {
        Disconnect,
        Truncated,
        InvalidSse,
        OversizedSse,
        ClosedSseWithId,
        InputRequired,
    }
    for case in [
        Case::Disconnect,
        Case::Truncated,
        Case::InvalidSse,
        Case::OversizedSse,
        Case::ClosedSseWithId,
        Case::InputRequired,
    ] {
        let fixture = Fixture::spawn(move |request| {
            if request.method() == "tools/call"
                && request.body["params"]["arguments"]["probe"] == true
            {
                match case {
                    Case::Disconnect => Reply::disconnected(),
                    Case::Truncated => {
                        Reply::json(request, content("accepted before loss")).truncated()
                    }
                    Case::InvalidSse => {
                        Reply::raw(200, "text/event-stream", "data: {not JSON}\n\n".into())
                    }
                    Case::OversizedSse => Reply::raw(
                        200,
                        "text/event-stream",
                        format!("data: {}\n\n", "x".repeat(9 * 1024 * 1024)),
                    ),
                    Case::ClosedSseWithId => Reply::raw(
                        200,
                        "text/event-stream",
                        "id: modern-not-resumable\ndata:\n\n".into(),
                    ),
                    Case::InputRequired => Reply::json(
                        request,
                        json!({"resultType":"input_required", "requestState":"opaque",
                        "inputRequests":[{"type":"elicitation", "message":"Need input"}]}),
                    ),
                }
            } else {
                modern(request)
            }
        })
        .await;
        let root = tempfile::tempdir().unwrap();
        let host = start(fixture.config(), root.path()).await;
        let failed = invoke(&host, json!({"probe":true})).await;
        assert!(failed.is_error, "{}", failed.body());
        match case {
            Case::InputRequired => {
                assert!(failed.text_has("input") && failed.text_has("unsupported"));
            }
            Case::OversizedSse => {
                assert!(failed.text_has("unknown") && failed.text_has("limit"));
                assert!(failed.body().len() < 1024);
            }
            Case::InvalidSse => {
                assert!(failed.text_has("unknown") && failed.body().len() < 1024);
            }
            _ => assert!(failed.text_has("unknown"), "{}", failed.body()),
        }
        assert_eq!(invoke(&host, json!({})).await.body(), "ok");
        host.shutdown(Duration::ZERO).await;
        let requests = fixture.requests();
        assert_eq!(calls(&requests).len(), 2);
        assert!(requests.iter().all(|r| r.verb == "POST"));
        fixture.close().await;
    }
}

#[tokio::test]
async fn modern_timeout_and_cancellation_close_call_without_post_replay_or_notification() {
    let fixture = Fixture::spawn(|request| {
        if request.method() == "tools/call" && request.body["params"]["arguments"]["slow"] == true {
            Reply::sse(request, content("too late")).delayed()
        } else {
            modern(request)
        }
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut config = fixture.config();
    config.call_timeout_secs = 1;
    let host = start(config, root.path()).await;
    let failed = invoke(&host, json!({"slow":true})).await;
    assert!(failed.is_error && failed.text_has("outcome unknown"));
    let echo = tool(&host, "echo");
    let context = context();
    let cancellation = context.cancellation.clone();
    let pending = tokio::spawn(async move { echo.invoke(context, json!({"slow":true})).await });
    eventually(|| calls(&fixture.requests()).len() == 2).await;
    cancellation.cancel();
    let cancelled = pending.await.unwrap();
    assert!(cancelled.is_err() || cancelled.as_ref().is_ok_and(|result| result.is_error));
    assert_eq!(invoke(&host, json!({})).await.body(), "ok");
    host.shutdown(Duration::ZERO).await;
    let requests = fixture.requests();
    assert_eq!(calls(&requests).len(), 3);
    assert!(
        !requests
            .iter()
            .any(|request| request.method().starts_with("notifications/"))
    );
    assert!(requests.iter().all(|request| request.verb == "POST"));
    fixture.close().await;
}

#[tokio::test]
async fn modern_tool_list_notifications_and_cancelled_refresh() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listed = Arc::new(Mutex::new(vec![definition("echo"), definition("removed")]));
    let published = listed.clone();
    let delay_list = Arc::new(AtomicUsize::new(0));
    let delay_flag = delay_list.clone();
    let fixture = Fixture::spawn(move |request| match request.method() {
        "tools/list" => {
            let mut reply = Reply::json(request, json!({"tools":*published.lock().unwrap()}));
            if delay_flag.swap(0, Ordering::SeqCst) == 1 {
                reply = reply.delayed();
            }
            reply
        }
        "tools/call" if request.body["params"]["arguments"]["notify"] == true => Reply::raw(
            200,
            "text/event-stream",
            format!(
                "data: {}\n\ndata: {}\n\n",
                json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
                json!({"jsonrpc":"2.0","id":request.body["id"],"result":content("notified")}),
            ),
        ),
        "tools/call" => Reply::json(request, content("current")),
        _ => Reply::status(405),
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let host = Arc::new(start(fixture.config(), root.path()).await);
    let old_echo = tool(&host, "echo");
    let removed = tool(&host, "removed");
    *listed.lock().unwrap() = vec![
        json!({"name":"echo","description":"updated description","inputSchema":{"type":"object"}}),
        definition("added"),
        json!({"name":"invalid","inputSchema":{"type":17}}),
    ];
    assert_eq!(
        old_echo
            .invoke(context(), json!({"notify":true}))
            .await
            .unwrap()
            .body(),
        "notified"
    );
    // Abort a stalled refresh first: inventory stays intact and notification remains pending.
    delay_list.store(1, Ordering::SeqCst);
    let refreshing = host.clone();
    let pending = tokio::spawn(async move { refreshing.refresh_tools().await });
    eventually(|| {
        fixture
            .requests()
            .iter()
            .filter(|r| r.method() == "tools/list")
            .count()
            == 2
    })
    .await;
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    assert_eq!(host.tools().len(), 2);

    let diff = host.refresh_tools().await;
    assert_eq!(diff.added, ["mcp__fixture__added"]);
    assert_eq!(diff.removed, ["mcp__fixture__removed"]);
    assert_eq!(diff.changed, ["mcp__fixture__echo"]);
    assert!(
        diff.warnings
            .iter()
            .any(|w| w.contains("invalid input schema"))
    );
    assert!(
        removed
            .invoke(context(), json!({}))
            .await
            .unwrap()
            .text_has("removed")
    );
    assert!(
        old_echo
            .invoke(context(), json!({}))
            .await
            .unwrap()
            .text_has("definition changed")
    );
    assert_eq!(invoke(&host, json!({})).await.body(), "current");
    assert!(host.refresh_tools().await.is_empty());
    host.shutdown(Duration::ZERO).await;
    fixture.close().await;
}

const SYNTHETIC_ENV: &str = "BUBBLEPAW_MCP_HTTP_TEST_AUTH_TOKEN";
const SYNTHETIC_VALUE: &str = "synthetic-http-auth-for-local-fixture-only";

#[tokio::test]
async fn env_header_values_are_resolved_and_redacted_in_isolated_process() {
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .arg("--exact")
        .arg("env_header_child")
        .arg("--nocapture")
        .env(SYNTHETIC_ENV, SYNTHETIC_VALUE)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(15), command.output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "child failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains(SYNTHETIC_VALUE));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(SYNTHETIC_VALUE));
}

#[tokio::test]
async fn env_header_child() {
    if std::env::var(SYNTHETIC_ENV).ok().as_deref() != Some(SYNTHETIC_VALUE) {
        return;
    }
    let fixture = Fixture::spawn(|request| {
        if request.method() == "tools/call" {
            Reply::json(request, content(SYNTHETIC_VALUE))
        } else {
            modern(request)
        }
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut config = fixture.config();
    config
        .headers_from
        .insert("Authorization".into(), SYNTHETIC_ENV.into());
    let serialized = serde_json::to_string(&config).unwrap();
    assert!(serialized.contains(SYNTHETIC_ENV) && !serialized.contains(SYNTHETIC_VALUE));
    assert!(!format!("{config:?}").contains(SYNTHETIC_VALUE));
    let host = start(config, root.path()).await;
    assert!(host.warnings().is_empty(), "{:?}", host.warnings());
    let result = invoke(&host, json!({})).await;
    assert!(result.text_has("[redacted]") && !result.text_has(SYNTHETIC_VALUE));
    host.shutdown(Duration::ZERO).await;
    assert!(
        fixture
            .requests()
            .iter()
            .all(|request| request.header("authorization") == Some(SYNTHETIC_VALUE))
    );
    fixture.close().await;
}

const CLIENT_CREDENTIAL: &str = "BUBBLEPAW_MCP_CLIENT_TEST_TOKEN";

#[tokio::test]
async fn client_env_headers_isolate_hosts_block_fallback_and_survive_reload() {
    let fixture = Fixture::spawn(|request| {
        if request.method() == "tools/call" {
            Reply::json(request, content("ok"))
        } else {
            modern(request)
        }
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut config = fixture.config();
    config
        .headers_from
        .insert("Authorization".into(), CLIENT_CREDENTIAL.into());
    let settings = McpSettings {
        servers: BTreeMap::from([("fixture".into(), config.clone())]),
        ..Default::default()
    };
    let first_value = "Bearer client-first-value";
    let second_value = "Bearer client-second-value";

    let client = McpClientEnv::new([(CLIENT_CREDENTIAL, first_value)]);
    assert!(!format!("{client:?}").contains("client-first-value"));
    let first = McpHost::start_with_client_env(&settings, root.path(), client).await;
    assert!(first.warnings().is_empty(), "{:?}", first.warnings());
    assert_eq!(invoke(&first, json!({})).await.body(), "ok");
    let before_reload = fixture.requests().len();
    let diff = first.reload(&settings, Some("fixture")).await.unwrap();
    assert_eq!(diff.restarted, ["fixture"]);
    assert!(!invoke(&first, json!({})).await.is_error);
    first.shutdown(Duration::ZERO).await;
    let all_first = fixture.requests();
    assert!(!all_first.is_empty() && all_first.len() > before_reload);
    assert!(
        all_first
            .iter()
            .all(|request| request.header("authorization") == Some(first_value))
    );

    let second = McpHost::start_with_client_env(
        &settings,
        root.path(),
        McpClientEnv::new([(CLIENT_CREDENTIAL, second_value)]),
    )
    .await;
    assert!(!invoke(&second, json!({})).await.is_error);
    second.shutdown(Duration::ZERO).await;
    let all = fixture.requests();
    let second_requests = &all[all_first.len()..];
    assert!(
        !second_requests.is_empty()
            && second_requests
                .iter()
                .all(|request| request.header("authorization") == Some(second_value))
    );

    // Snapshot miss must never fall back to host env (PATH is always set).
    let mut fallback = config;
    fallback.headers_from = BTreeMap::from([("Authorization".into(), "PATH".into())]);
    let missing = McpHost::start_with_client_env(
        &McpSettings {
            header_key_envs: vec!["PATH".into()],
            servers: BTreeMap::from([("fixture".into(), fallback)]),
        },
        root.path(),
        McpClientEnv::new([("UNRELATED_CLIENT_VALUE", "unused")]),
    )
    .await;
    assert!(missing.tools().is_empty());
    assert!(
        missing
            .warnings()
            .join("\n")
            .contains("required MCP HTTP credential environment variable is missing")
    );
    missing.shutdown(Duration::ZERO).await;
    assert_eq!(fixture.requests().len(), all.len());
    fixture.close().await;
}

#[tokio::test]
async fn legacy_smoke_negotiation_session_roundtrip_and_delete() {
    for version in [LEGACY, "2025-06-18"] {
        let fixture = Fixture::spawn(move |request| {
            if request.method() == "tools/call"
                && request.body["params"]["arguments"]["sse"] == true
            {
                Reply::sse(request, content("legacy stream"))
            } else {
                legacy(request, version)
            }
        })
        .await;
        let root = tempfile::tempdir().unwrap();
        let host = start(fixture.config(), root.path()).await;
        assert!(host.warnings().is_empty(), "{:?}", host.warnings());
        assert_eq!(invoke(&host, json!({})).await.body(), "ok");
        assert_eq!(
            invoke(&host, json!({"sse":true})).await.body(),
            "legacy stream"
        );
        host.shutdown(Duration::from_secs(1)).await;
        let requests = fixture.requests();
        assert_eq!(requests.len(), 7);
        assert_modern(&requests[0]);
        assert_eq!(requests[1].method(), "initialize");
        assert_eq!(requests[1].body["params"]["protocolVersion"], LEGACY);
        assert_eq!(requests[1].header("mcp-protocol-version"), None);
        assert_eq!(requests[1].header("mcp-session-id"), None);
        assert_eq!(requests[2].method(), "notifications/initialized");
        assert_eq!(requests[3].method(), "tools/list");
        assert_eq!(requests[6].verb, "DELETE");
        for request in &requests[2..] {
            assert_eq!(request.header("mcp-session-id"), Some("session-one"));
            assert_eq!(request.header("mcp-protocol-version"), Some(version));
        }
        assert_eq!(calls(&requests).len(), 2);
        assert!(!requests.iter().any(|request| request.verb == "GET"));
        fixture.close().await;
    }
}

#[tokio::test]
async fn legacy_smoke_stale_404_reinitializes_once_and_incompatible_version_fails() {
    let generation = Arc::new(Mutex::new(0));
    let state = generation.clone();
    let fixture = Fixture::spawn(move |request| {
        if request.method() == "initialize" {
            let mut generation = state.lock().unwrap();
            *generation += 1;
            return legacy(request, LEGACY)
                .header("Mcp-Session-Id", &format!("session-{generation}"));
        }
        if request.method() == "tools/call" && request.header("mcp-session-id") == Some("session-1")
        {
            return Reply::status(404);
        }
        legacy(request, LEGACY)
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let host = start(fixture.config(), root.path()).await;
    let recovered = invoke(&host, json!({"stale":true})).await;
    assert!(!recovered.is_error && recovered.body() == "ok");
    assert_eq!(invoke(&host, json!({"fresh":true})).await.body(), "ok");
    host.shutdown(Duration::from_secs(1)).await;
    let requests = fixture.requests();
    let initialize: Vec<_> = requests
        .iter()
        .filter(|request| request.method() == "initialize")
        .collect();
    assert_eq!(initialize.len(), 2);
    assert!(
        initialize
            .iter()
            .all(|r| r.header("mcp-session-id").is_none())
    );
    assert_eq!(calls(&requests).len(), 3);
    assert_eq!(
        calls(&requests)[0].header("mcp-session-id"),
        Some("session-1")
    );
    assert_eq!(
        calls(&requests)[1].header("mcp-session-id"),
        Some("session-2")
    );
    assert_eq!(
        calls(&requests)[2].header("mcp-session-id"),
        Some("session-2")
    );
    fixture.close().await;

    // Unrecognized 400 falls back to initialize, and incompatible version fails cleanly.
    let incompat = Fixture::spawn(|request| {
        if request.header("mcp-protocol-version") == Some(MODERN) {
            Reply::raw(
                400,
                "application/json",
                json!({"jsonrpc":"2.0", "id":request.body["id"], "error":{"code":-32042,"message":"legacy error"}})
                    .to_string(),
            )
        } else {
            legacy(request, "2099-01-01")
        }
    })
    .await;
    let host = start(incompat.config(), root.path()).await;
    assert!(
        host.tools().is_empty() && host.warnings().iter().any(|w| w.contains("incompatible")),
        "{:?}",
        host.warnings()
    );
    host.shutdown(Duration::ZERO).await;
    let requests = incompat.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method() == "initialize")
            .count(),
        1
    );
    assert!(
        !requests
            .iter()
            .any(|r| r.method() == "notifications/initialized")
    );
    incompat.close().await;
}
