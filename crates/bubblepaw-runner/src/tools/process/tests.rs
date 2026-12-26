use super::*;
use serde_json::json;

#[test]
fn process_wait_defaults_to_ten_minutes_and_honors_any_explicit_duration() {
    assert_eq!(process_wait_ms(&json!({})).unwrap(), 600_000);
    for timeout in [0, 5, 900_001, u64::MAX] {
        assert_eq!(
            process_wait_ms(&json!({"timeoutMs": timeout})).unwrap(),
            timeout
        );
    }
}

/// Hosts sharing a data directory each sweep stale spools on startup; a sweep
/// must never remove a spool another host has created but not yet locked.
#[test]
fn concurrent_hosts_keep_their_own_spools() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let start = Arc::new(std::sync::Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (root, data, start) = (root.path().to_owned(), data.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                (0..20)
                    .map(|_| {
                        ProcessTools::with_config(
                            WorkspaceTools::new(&root).unwrap(),
                            ExecConfig::default(),
                            &data,
                        )
                        .unwrap()
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let hosts: Vec<_> = threads
        .into_iter()
        .flat_map(|thread| thread.join().unwrap())
        .collect();
    for host in &hosts {
        assert!(host.spool_root.as_ref().unwrap().join(".lock").exists());
    }
}

/// Prints the two markers: a client-only value, then HOME (host-only on this test's
/// host, absent from the snapshot). `unset` means the variable is not in the environment.
#[cfg(unix)]
const ENV_SCRIPT: &str = r##"printf '%s|%s' "${CLIENT_ONLY-unset}" "${HOME-unset}""##;

#[cfg(unix)]
#[tokio::test]
async fn exec_sees_exactly_the_inherited_snapshot_and_host_inheritance_returns_on_none() {
    let root = tempfile::tempdir().unwrap();
    let processes = ProcessTools::new(WorkspaceTools::new(root.path()).unwrap());
    let context = ToolContext {
        session_id: "session".into(),
        run_id: String::new(),
        invocation_id: uuid::Uuid::new_v4().to_string(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    };

    processes.set_inherited_env(Some(vec![
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("CLIENT_ONLY".into(), "from-client".into()),
    ]));
    let value = processes
        .execute(
            "exec",
            context.clone(),
            json!({"command": ENV_SCRIPT}),
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        value["stdout"].as_str(),
        Some("from-client|unset"),
        "{value}"
    );

    // Without a snapshot the command inherits the host environment as before.
    processes.set_inherited_env(None);
    let value = processes
        .execute("exec", context, json!({"command": ENV_SCRIPT}), false)
        .await
        .unwrap();
    let home = std::env::var("HOME").unwrap_or_else(|_| "unset".into());
    assert_eq!(
        value["stdout"].as_str(),
        Some(format!("unset|{home}").as_str()),
        "{value}"
    );
}

#[test]
fn explicit_exec_windows_are_not_clamped_and_zero_yield_still_wins() {
    assert_eq!(exec_yield_ms(&json!({}), 300_000).unwrap(), 300_000);
    assert_eq!(
        exec_yield_ms(&json!({"timeoutMs": 100}), 1000).unwrap(),
        1000
    );
    assert_eq!(
        exec_yield_ms(&json!({"timeoutMs": 900_001}), 1000).unwrap(),
        900_001
    );
    assert_eq!(
        exec_yield_ms(&json!({"yieldMs": 900_001}), 1000).unwrap(),
        900_001
    );
    assert_eq!(
        exec_yield_ms(&json!({"yieldMs": 0, "timeoutMs": 900_001}), 1000).unwrap(),
        0
    );
}

/// Deleting a conversation removes its row before its jobs are cancelled, so the
/// killed job's completion notice has no owner left to attach to. That is not a
/// failure worth printing.
#[cfg(unix)]
#[tokio::test]
async fn deleting_a_session_with_a_running_job_prints_no_notice_error() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::in_memory().unwrap();
    let owner = store.create_session("owner").unwrap().id;
    let processes = ProcessTools::new(WorkspaceTools::new(root.path()).unwrap());
    processes.set_store(store.clone());
    let (sender, mut records) = tokio::sync::mpsc::channel(16);
    processes.set_diagnostics(crate::cli_output::Output::remote(
        sender,
        CancellationToken::new(),
    ));
    let context = ToolContext {
        session_id: owner.clone(),
        run_id: String::new(),
        invocation_id: uuid::Uuid::new_v4().to_string(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    };
    processes
        .execute(
            "exec",
            context,
            json!({"command": "sleep 30", "background": true}),
            false,
        )
        .await
        .unwrap();
    store.delete_session(&owner).unwrap();
    processes.cancel_owner(&owner).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    while let Ok(record) = records.try_recv() {
        if let crate::cli_output::Record::Text { text, .. } = record {
            assert!(!text.contains("Could not persist"), "{text}");
        }
    }
}
