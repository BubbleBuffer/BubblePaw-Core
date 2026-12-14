//! The idle completion notice stays durable without chunk transactions.
use super::*;
use bubblepaw_core::{ExecutionMode, Harness, HarnessConfig, MessageOrigin, RunOptions, Store};

#[tokio::test]
async fn idle_completion_notice_is_durable_once_and_chatty_output_has_no_chunk_transactions() {
    let f = Fixture::new(ExecConfig {
        max_output_bytes: 65_536,
        ..ExecConfig::default()
    });
    let store = Store::open_data_dir(f.data.path()).unwrap();
    f.processes.set_store(store.clone());
    let sid = store.create_session("chatty process").unwrap().id;
    let mut registry = f.registry.clone();
    let repl = crate::test_support::codemode(f._ws.path(), &mut registry, &store);
    #[cfg(windows)]
    let command = windows_command::powershell_file(
        f._ws.path(),
        "idle-chatty.ps1",
        "Start-Sleep -Seconds 1; [Console]::Out.Write(('a' * 2000000)); [Console]::Error.Write(('b' * 2000000))",
    );
    #[cfg(not(windows))]
    let command = r"sleep 1; head -c 2000000 /dev/zero | tr '\000' a; head -c 2000000 /dev/zero | tr '\000' b >&2";
    let code = format!(
        "const job = await tools.exec({}); return {{handle:job.handle,status:job.status}};",
        json!({"command":command,"background":true})
    );
    let harness = Harness::new(
        store.clone(),
        Arc::new(NoticeProvider {
            code,
            requests: Default::default(),
        }),
        registry.clone(),
        HarnessConfig {
            execution_mode: ExecutionMode::Js,
            ..Default::default()
        },
    );
    assert_eq!(
        harness
            .prompt(&sid, "launch", RunOptions::default())
            .await
            .unwrap()
            .status,
        "completed"
    );

    let handle = f.processes.jobs(&sid).unwrap()["jobs"][0]["handle"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = store.storage_stats().unwrap();
    let chat_path = f.data.path().join("chats").join(format!("{sid}.db"));
    let chat_before = chat_measure(&chat_path);
    assert_eq!(
        crate::test_support::invoke_json(
            &registry,
            &sid,
            "wait",
            json!({"handle":handle,"timeoutMs":60000})
        )
        .await["status"],
        "exited"
    );
    crate::test_support::wait_until(|| store.pending_effects(&sid).unwrap().is_empty()).await;
    let after = store.storage_stats().unwrap();
    let tx_delta = after
        .transaction_count
        .saturating_sub(before.transaction_count);
    let db_delta = after.database_bytes.saturating_sub(before.database_bytes);
    let wal_delta = after.wal_bytes.saturating_sub(before.wal_bytes);
    let chat_after = chat_measure(&chat_path);
    assert!(chat_before.1 >= 1 && chat_after.0 == chat_before.0 && chat_after.1 == chat_before.1);
    assert!(after.message_count == before.message_count && tx_delta <= 3);
    assert!(db_delta <= 128 * 1024 && wal_delta <= 256 * 1024);
    assert_eq!(spool_size(&f.data.path().join("jobs")), 65_536);
    assert!(
        !store
            .messages(&sid)
            .unwrap()
            .iter()
            .any(|m| m.text().starts_with("<harness "))
    );

    assert_eq!(
        harness
            .prompt(&sid, "check", RunOptions::default())
            .await
            .unwrap()
            .status,
        "completed"
    );
    let notices: Vec<_> = store
        .messages(&sid)
        .unwrap()
        .into_iter()
        .filter(|m| m.text().starts_with("<harness "))
        .collect();
    assert!(notices.len() == 1 && notices[0].origin == Some(MessageOrigin::Generated));
    assert!(
        notices[0].text().contains(&handle)
            && notices[0]
                .text()
                .contains("stdout 2000000 bytes, stderr 2000000 bytes")
    );
    assert_eq!(
        harness
            .prompt(&sid, "again", RunOptions::default())
            .await
            .unwrap()
            .status,
        "completed"
    );
    assert_eq!(
        store
            .messages(&sid)
            .unwrap()
            .iter()
            .filter(|m| m.text().starts_with("<harness "))
            .count(),
        1
    );
    crate::test_support::invoke_json(&registry, &sid, "poll", json!({"handle":handle})).await;
    assert_eq!(spool_size(&f.data.path().join("jobs")), 0);
    repl.shutdown().await;
    f.processes.shutdown().await;
}
