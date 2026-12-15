//! `bubblepaw delegate` with scripted models: checks, rework, failed resolutions, WAL bounds.
use crate::common::{SyncProvider, eventually, js_call, js_config, js_host_tools};
use bubblepaw_core::{CancellationToken, Harness, HarnessConfig, Provider, Role, Store};
use bubblepaw_runner::{
    delegate::{
        self, DelegateRun, assignment::Assignment, ledger::Ledger, metrics::Collector,
        routing::RouteChoice,
    },
    provider::{ScriptedProvider, ScriptedStep},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[cfg(windows)]
const CHECK: &str = r#"powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File .\delegate-check.ps1"#;
#[cfg(not(windows))]
const CHECK: &str = "test -f done.txt || { echo 'done.txt missing'; exit 1; }";
#[cfg(windows)]
const SLOW_CHECK: &str =
    "Out-File -FilePath started.txt -InputObject started; Start-Sleep -Seconds 300";
#[cfg(not(windows))]
const SLOW_CHECK: &str = "sleep 300 & echo $! > child.pid; echo started > started.txt; wait";

fn js(code: &str) -> ScriptedStep {
    ScriptedStep::Calls {
        calls: js_call(code).tool_calls,
    }
}
fn report(status: &str, claims: Value, questions: Value) -> ScriptedStep {
    let args = json!({"status": status, "summary": format!("worker says {status}"), "checks_claimed": claims, "open_questions": questions});
    js(&format!("await tools.submit_result({args});"))
}

struct Fixture {
    harness: Arc<Harness>,
    store: Store,
    collector: Arc<Collector>,
    _processes: Box<dyn std::any::Any>,
}
fn fixture(root: &Path, steps: Vec<ScriptedStep>) -> Fixture {
    fixture_with_provider(
        root,
        Arc::new(ScriptedProvider::with_steps(steps, "unused")),
    )
}
fn fixture_with_provider(root: &Path, provider: Arc<dyn Provider>) -> Fixture {
    #[cfg(windows)]
    std::fs::write(
        root.join("delegate-check.ps1"),
        "if (!(Test-Path done.txt)) { Write-Output 'done.txt missing'; exit 1 }\r\n",
    )
    .unwrap();
    let store = Store::in_memory().unwrap();
    let (tools, processes, _) = js_host_tools(root, &store, false).unwrap();
    let collector = Collector::new(None);
    let cfg = HarnessConfig {
        observation: Some(collector.observation()),
        ..js_config()
    };
    Fixture {
        harness: Arc::new(Harness::new(store.clone(), provider, tools, cfg)),
        store,
        collector,
        _processes: Box::new(processes),
    }
}
fn setup_ws() -> (
    tempfile::TempDir,
    PathBuf,
    PathBuf,
    Ledger,
    rusqlite::Connection,
) {
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().join("ws");
    std::fs::create_dir(&ws).unwrap();
    let db = root.path().join("delegations.db");
    let keep = rusqlite::Connection::open(&db).unwrap();
    keep.pragma_update(None, "journal_mode", "WAL").unwrap();
    (root, ws, db.clone(), Ledger::open(&db).unwrap(), keep)
}
fn assignment(rework: u32, extra: &str, checks: &[&str]) -> Assignment {
    let list: Vec<_> = checks
        .iter()
        .map(|c| toml::Value::String((*c).into()).to_string())
        .collect();
    Assignment::parse(&format!("+++\ncategory = \"implement\"\ntags = [\"test\"]\nchecks = [{}]\nrework = {rework}\n{extra}route = {{ class = \"small\" }}\n+++\nCreate done.txt.\n", list.join(", "))).unwrap()
}
fn run_req(ws: &Path, assignment: Assignment, collector: Option<&Arc<Collector>>) -> DelegateRun {
    DelegateRun {
        assignment,
        route: RouteChoice {
            model: "opencode/deepseek-v4.1-flash".into(),
            class: Some("small".into()),
            reason: "default".into(),
        },
        workspace: ws.to_owned(),
        title: "delegate test".into(),
        strategy: Default::default(),
        events: None,
        collector: collector.cloned(),
    }
}
fn wal_commits(db: &Path) -> usize {
    let wal = std::fs::read(db.with_extension("db-wal")).unwrap_or_default();
    if wal.len() < 32 {
        return 0;
    }
    let page = u32::from_be_bytes(wal[8..12].try_into().unwrap()) as usize;
    wal[32..]
        .chunks(24 + page)
        .filter(|f| f.len() == 24 + page && u32::from_be_bytes(f[4..8].try_into().unwrap()) != 0)
        .count()
}
fn attempt_rows(db: &Path) -> Vec<(String, String, i64)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut s = conn.prepare("SELECT run_status, final_status, rework_index FROM delegation_attempts ORDER BY rework_index").unwrap();
    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn failed_check_reworks_in_same_session_with_read_first_and_wal_bounds() {
    let (root, ws, db, mut ledger, _keep) = setup_ws();
    std::fs::create_dir_all(ws.join("notes")).unwrap();
    std::fs::write(
        ws.join("notes/brief.md"),
        "line one\nline two\nline three\n",
    )
    .unwrap();
    let cmd = format!(
        "await tools.exec({{command:{}}}); const r=await tools.exec({{command:{}}}); text(String(r.exitCode));",
        json!("echo ok > done.txt"),
        json!(CHECK)
    );
    let steps = vec![
        report(
            "done",
            json!([{"command": CHECK, "passed": true}]),
            json!([]),
        ),
        js(&cmd),
        report(
            "done",
            json!([{"command": CHECK, "passed": true}]),
            json!([]),
        ),
    ];
    let f = fixture(&ws, steps);
    let before = wal_commits(&db);
    let req = run_req(
        &ws,
        assignment(1, "read_first = [\"notes/brief.md:2-3\"]\n", &[CHECK]),
        Some(&f.collector),
    );
    let res = delegate::run(f.harness.clone(), &f.store, &mut ledger, req)
        .await
        .unwrap();
    assert!(
        res.status == "accepted"
            && res.attempts == 2
            && res.false_greens == 0
            && wal_commits(&db) - before == 2
    );

    let msgs = f.store.messages(&res.session_id).unwrap();
    let first_user = msgs
        .into_iter()
        .find(|m| m.role == Role::User)
        .unwrap()
        .text()
        .into_owned();
    assert!(
        first_user.contains("## Read first")
            && first_user.contains("line two\nline three")
            && !first_user.contains("line one")
    );
    assert_eq!(
        attempt_rows(&db),
        vec![
            ("completed".into(), "rework".into(), 0),
            ("completed".into(), "accepted".into(), 1)
        ]
    );
    assert_eq!(ledger.report().unwrap()["groups"][0]["accepted"], 1);

    std::fs::write(root.path().join("secret.md"), "outside\n").unwrap();
    let mut err_l = Ledger::open(&root.path().join("err.db")).unwrap();
    let bad = run_req(
        &ws,
        assignment(1, "read_first = [\"../secret.md\"]\n", &[CHECK]),
        None,
    );
    let err = delegate::run(fixture(&ws, vec![]).harness, &f.store, &mut err_l, bad)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("outside the workspace")
            && err_l.report().unwrap()["groups"]
                .as_array()
                .unwrap()
                .is_empty()
    );
}

#[tokio::test]
async fn exhausted_rework_and_cancelling_running_check_contracts() {
    let (_root, ws, _db, mut ledger, _keep) = setup_ws();
    let steps = vec![
        report("done", json!([]), json!([])),
        report(
            "blocked",
            json!([{"command": CHECK, "passed": false}]),
            json!(["Where?"]),
        ),
    ];
    let f = fixture(&ws, steps);
    let res = delegate::run(
        f.harness.clone(),
        &f.store,
        &mut ledger,
        run_req(&ws, assignment(1, "", &[CHECK]), Some(&f.collector)),
    )
    .await
    .unwrap();
    assert!(
        res.status == "failed"
            && res.attempts == 2
            && res.failing[0].tail.contains("done.txt missing")
    );

    let bogus = Assignment::parse("+++\ncategory = \"implement\"\nroute = { class = \"small\" }\nparent = \"nope\"\nreason = \"reframe\"\n+++\nRetry.\n").unwrap();
    assert!(
        delegate::run(
            fixture(&ws, vec![]).harness,
            &f.store,
            &mut ledger,
            run_req(&ws, bogus, None)
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("parent ledger id")
    );

    let (_r2, ws2, db2, mut l2, _k2) = setup_ws();
    let f2 = fixture(&ws2, vec![report("done", json!([]), json!([]))]);
    let (before2, tok, started_file) = (
        wal_commits(&db2),
        CancellationToken::new(),
        ws2.join("started.txt"),
    );
    let t2 = tok.clone();
    let req = run_req(
        &ws2,
        assignment(2, "", &[SLOW_CHECK, "echo later > later.txt"]),
        Some(&f2.collector),
    );
    let (res2, ()) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(
            delegate::run_with_control(f2.harness.clone(), &f2.store, &mut l2, req, tok, None),
            async {
                eventually(Duration::from_secs(30), || started_file.exists()).await;
                t2.cancel();
            }
        )
    })
    .await
    .unwrap();
    let res2 = res2.unwrap();
    assert!(
        res2.status == "failed"
            && res2.error.as_deref() == Some("cancelled during the acceptance checks")
    );
    assert!(
        res2.checks.is_empty()
            && !ws2.join("later.txt").exists()
            && wal_commits(&db2) - before2 == 1
    );
    assert_eq!(
        attempt_rows(&db2),
        vec![("cancelled".into(), "failed".into(), 0)]
    );
    #[cfg(unix)]
    {
        let pid: i32 = std::fs::read_to_string(ws2.join("child.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            (0..100).any(|_| {
                let z = std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
                    s.rsplit_once(") ")
                        .is_some_and(|(_, st)| st.starts_with('Z'))
                });
                if z || unsafe { libc::kill(pid, 0) } != 0 {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
                false
            }),
            "check child {pid} still running"
        );
    }
}

#[tokio::test]
async fn a_run_cancelled_before_its_model_call_records_one_attempt_and_calls_no_model() {
    let (_root, ws, db, mut ledger, _keep) = setup_ws();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let f = fixture_with_provider(
        &ws,
        Arc::new(SyncProvider(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("should not run")
        })),
    );
    let token = CancellationToken::new();
    token.cancel();
    let req = run_req(&ws, assignment(1, "", &[CHECK]), Some(&f.collector));
    let result =
        delegate::run_with_control(f.harness.clone(), &f.store, &mut ledger, req, token, None)
            .await
            .unwrap();
    assert!(
        result.status == "failed"
            && result.error.as_deref() == Some("cancelled before the model run")
            && calls.load(Ordering::SeqCst) == 0
    );
    assert_eq!(
        attempt_rows(&db),
        vec![("cancelled".to_owned(), "failed".to_owned(), 0)]
    );
}

#[path = "delegate/cli.rs"]
mod cli;
