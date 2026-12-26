//! Attach MCP environment through real processes: owner + attached clients.

use crate::common::proc::{Proc, WAIT, host_json, pid_alive};
use crate::common::{HttpServer, clean_std_command, wait_until};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::process::Command;

const HTTP_VAR: &str = "FIXTURE_HTTP_TOKEN";
const STDIO_VAR: &str = "FIXTURE_STDIO_TOKEN";
const MISSING_VAR: &str = "FIXTURE_MISSING_TOKEN";

async fn serve_mcp(
    State(calls): State<Arc<Mutex<Vec<Value>>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(req) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let (method, text) = (
        req["method"].as_str().unwrap_or_default(),
        req["params"]["arguments"]["text"]
            .as_str()
            .map(str::to_owned),
    );
    if method == "tools/call" {
        let tok = headers
            .get("x-fixture-token")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        calls
            .lock()
            .unwrap()
            .push(json!({"text": text, "token": tok}));
    }
    if req["id"].is_null() {
        return StatusCode::ACCEPTED.into_response();
    }
    let res = match method {
        "tools/list" => {
            json!({"tools":[{"name":"echo","description":"fixture","inputSchema":{"type":"object"}}]})
        }
        "tools/call" => {
            json!({"resultType":"complete","content":[{"type":"text","text":format!("echo:{}", text.unwrap_or_default())}]})
        }
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    };
    Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": res})).into_response()
}

fn scan_secrets(dir: &Path, secrets: &[&str], hits: &mut Vec<String>) {
    for p in fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().path())
    {
        if p.is_dir() {
            scan_secrets(&p, secrets, hits);
        } else if p.is_file() {
            let text = String::from_utf8_lossy(&fs::read(&p).unwrap()).into_owned();
            hits.extend(
                secrets
                    .iter()
                    .filter(|s| text.contains(**s))
                    .map(|s| format!("{} holds {s}", p.display())),
            );
        }
    }
}

fn mcp_cmd(root: &Path, cfg: &Path, trace: &str, env: &[(&str, &str)], sub: &[&str]) -> Command {
    let tf = root.join("traces").join(format!("{trace}.jsonl"));
    let mut cmd = Command::from(clean_std_command(env!("CARGO_BIN_EXE_bubblepaw")));
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(|n| n.starts_with("FIXTURE_")) {
            cmd.env_remove(k);
        }
    }
    cmd.args([
        "--config",
        cfg.to_str().unwrap(),
        "--workspace",
        root.to_str().unwrap(),
        "--approve-all",
        "--json",
        "--trace-mode",
        "contents",
        "--trace-file",
        tf.to_str().unwrap(),
    ])
    .args(sub)
    .env("CODEX_HOME", root.join("absent-codex"))
    .envs(env.iter().copied())
    .stdin(Stdio::null())
    .kill_on_drop(true);
    cmd
}

#[tokio::test(flavor = "multi_thread")]
async fn two_attached_sessions_keep_their_own_client_values() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let calls_log = Arc::new(Mutex::new(Vec::<Value>::new()));
    let srv = HttpServer::spawn(
        Router::new()
            .route("/mcp", post(serve_mcp))
            .with_state(calls_log.clone()),
    )
    .await;
    for dir in ["stdio-env", "traces"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let t = |p: &Path| toml::Value::String(p.to_string_lossy().into_owned());
    let env_dir = root.join("stdio-env");
    let cfg = root.join("config.toml");
    let srv_cfg = |name, field, var| {
        format!(
            "[mcp.servers.{name}]\nurl = '{}/mcp'\nheaders_from = {{ {field} = '{var}' }}\nstartup_timeout_secs = 5\ncall_timeout_secs = 5\n",
            srv.base
        )
    };
    let body = format!(
        "[model]\nmain = 'fake/direct-model'\n[agent]\nexecution_mode = 'js'\n[context]\nauto_summarize = false\n[storage]\ndata_dir = {}\n[extensions.fake]\ncommand = {}\nargs = ['--capabilities={{\"output_schema\":true,\"reasoning_effort\":true}}']\ncwd = {}\n{}{}[mcp.servers.stdio]\ncommand = {}\nargs = ['--env-dir', {}]\nenv_from = {{ STDIO_TOKEN = '{STDIO_VAR}' }}\nstartup_timeout_secs = 5\ncall_timeout_secs = 5\n",
        t(&root.join("data")),
        t(Path::new(env!("CARGO_BIN_EXE_bubblepaw-fake-extension"))),
        t(root),
        srv_cfg("remote", "X-Fixture-Token", HTTP_VAR),
        srv_cfg("missing", "X-Missing-Token", MISSING_VAR),
        t(Path::new(env!("CARGO_BIN_EXE_bubblepaw-runner-fake-mcp"))),
        t(&env_dir)
    );
    fs::write(&cfg, body).unwrap();

    let steps = root.join("owner-steps.jsonl");
    let step_log = format!("extensions.fake.env.BP_FAKE_STEP_LOG={}", t(&steps));
    let mut owner = Proc::spawn(
        root,
        "owner",
        mcp_cmd(
            root,
            &cfg,
            "owner",
            &[
                (HTTP_VAR, "host-http-secret-0001"),
                (STDIO_VAR, "host-stdio-secret-0001"),
                ("FIXTURE_HOST_ONLY", "host-only-value-0001"),
                (MISSING_VAR, "host-missing-secret-0001"),
            ],
            &["--set", &step_log, "run", "sleep 8000"],
        ),
    );
    owner
        .until("host.json", || host_json(&root.join("data")).is_some())
        .await;
    let mut extension = None;
    owner
        .until("owner step", || {
            extension = fs::read_to_string(&steps)
                .unwrap_or_default()
                .lines()
                .find_map(|l| serde_json::from_str::<Value>(l).ok()?["pid"].as_u64());
            extension.is_some()
        })
        .await;
    let extension = extension.unwrap() as u32;
    assert!(pid_alive(extension));

    let run_c = |name, env: &[(&str, &str)], tool, text| {
        let js = format!(
            "js try{{text(JSON.stringify(await tools.{tool}({{text:'{text}'}})));}}catch(e){{text(e.message);}}"
        );
        Proc::spawn(root, name, mcp_cmd(root, &cfg, name, env, &["run", &js]))
    };
    let (a_http, b_http, a_stdio, b_stdio, unrelated) = (
        "client-a-http-secret-0001",
        "client-b-http-secret-0001",
        "client-a-stdio-secret-0001",
        "client-b-stdio-secret-0001",
        "unrelated-a-secret-0001",
    );
    let mut a = run_c(
        "client-a",
        &[
            (HTTP_VAR, a_http),
            (STDIO_VAR, a_stdio),
            ("FIXTURE_UNRELATED", unrelated),
        ],
        "mcp__remote__echo",
        "session-a",
    );
    let mut b = run_c(
        "client-b",
        &[(HTTP_VAR, b_http), (STDIO_VAR, b_stdio)],
        "mcp__remote__echo",
        "session-b",
    );
    let mut miss = run_c("missing", &[], "mcp__missing__echo", "missing-session");
    assert!(
        a.finish().await.success() && b.finish().await.success() && miss.finish().await.success()
    );
    assert!(a.stdout().contains("echo:session-a") && b.stdout().contains("echo:session-b"));
    assert!(
        format!("{}{}", miss.stdout(), miss.stderr())
            .contains("required MCP HTTP credential environment variable is missing")
    );

    {
        let calls = calls_log.lock().unwrap();
        for (s, tok) in [("session-a", a_http), ("session-b", b_http)] {
            let seen: Vec<_> = calls.iter().filter(|c| c["text"] == s).collect();
            assert!(!seen.is_empty() && seen.iter().all(|c| c["token"] == tok));
        }
        assert!(calls.iter().all(|c| c["text"] != "missing-session"));
    }

    let children: Vec<(u32, String)> = fs::read_dir(root.join("stdio-env"))
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            (
                p.file_stem().unwrap().to_str().unwrap().parse().unwrap(),
                fs::read_to_string(&p).unwrap(),
            )
        })
        .collect();
    let find = |v: &str| {
        &children
            .iter()
            .find(|(_, e)| e.contains(&format!("STDIO_TOKEN={v}\n")))
            .unwrap()
            .1
    };
    let (ac, bc) = (find(a_stdio), find(b_stdio));
    assert!(
        !ac.contains(b_stdio)
            && !bc.contains(a_stdio)
            && ac.contains("FIXTURE_HOST_ONLY=host-only-value-0001\n")
    );
    assert!(children.iter().all(|(_, e)| {
        !e.lines()
            .any(|line| line.starts_with("FIXTURE_UNRELATED=") && line != "FIXTURE_UNRELATED=")
            && !e.contains(unrelated)
    }));

    owner.kill();
    owner.finish().await;
    wait_until(WAIT, || !pid_alive(extension)).await;
    for (pid, _) in children {
        wait_until(WAIT, || !pid_alive(pid)).await;
    }
    let mut hits = Vec::new();
    for sub in ["traces", "data"] {
        scan_secrets(
            &root.join(sub),
            &[a_http, b_http, a_stdio, b_stdio, "host-missing-secret-0001"],
            &mut hits,
        );
    }
    assert!(hits.is_empty(), "{hits:?}");
}
