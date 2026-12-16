use crate::support::{ScriptProvider, reply};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, EventKind, Harness, HarnessConfig, ModelRequest, ModelResponse, Observation,
    ObservationMode, ObservationRecord, ObservationSink, Provider, QuotaReading, QuotaSource,
    QuotaWait, QuotaWaitChanged, Run, RunOptions, Store, StreamCallback, ToolRegistry,
    clear_current_quota_wait, set_quota_wait,
};
use rusqlite::{Connection, params};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

const DATE: &str = "2026-10-20T19:00:00Z";
const RESET: &str = "2026-10-21T00:00:00Z";
fn reading() -> QuotaReading {
    QuotaReading {
        provider: "p".into(),
        account: "work".into(),
        window: "weekly".into(),
        used_percent: 80.0,
        resets_at: Some(RESET.into()),
        observed_at: DATE.into(),
        source: QuotaSource::ResponseHeaders,
        balance: None,
    }
}

#[test]
fn quota_changes_dedup_and_reject_invalid_without_writes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("quota")?;
    let before = store.storage_stats()?;
    let first = reading();
    assert!(store.record_quota(&first)?);
    let after = store.storage_stats()?;
    assert_eq!(
        after.catalog_transaction_count - before.catalog_transaction_count,
        1
    );

    let mut repeated = first.clone();
    repeated.observed_at = "2026-10-20T20:00:00Z".into();
    assert!(!store.record_quota(&repeated)?);
    assert_eq!(
        store.storage_stats()?.transaction_count,
        after.transaction_count
    );

    let mut changed = repeated;
    changed.used_percent = 95.0;
    assert!(store.record_quota(&changed)?);
    assert!(!store.record_quota(&first)?, "cannot regress latest");

    let mut invalid = reading();
    invalid.used_percent = f64::NAN;
    assert!(store.record_quota(&invalid).is_err());

    let history = store.quota_history()?;
    store.serving_wipe()?;
    store.catalog_rebuild()?;
    store.delete_session(&session.id)?;
    assert_eq!(Store::read_quota_data_dir(dir.path(), false)?, history);
    drop(store);
    assert_eq!(Store::open_data_dir(dir.path())?.quota_history()?, history);
    Ok(())
}

struct WaitingProvider {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    fail: bool,
}
#[async_trait]
impl Provider for WaitingProvider {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        assert!(set_quota_wait(
            "work",
            "weekly",
            RESET,
            "all accounts exhausted"
        )?);
        self.entered.notify_one();
        self.release.notified().await;
        if self.fail {
            anyhow::bail!("synthetic failure after quota wait");
        }
        assert!(clear_current_quota_wait()?);
        Ok(reply("done"))
    }
}
fn waiting_harness(store: Store, fail: bool) -> (Harness, Arc<Notify>, Arc<Notify>) {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let engine = Harness::new(
        store,
        Arc::new(WaitingProvider {
            entered: entered.clone(),
            release: release.clone(),
            fail,
        }),
        ToolRegistry::new(),
        HarnessConfig {
            model: "p/m".into(),
            ..Default::default()
        },
    );
    (engine, entered, release)
}

#[tokio::test]
async fn quota_wait_lifecycle_and_continued_run_owner() -> Result<()> {
    for outcome in ["completed", "failed", "cancelled", "shutdown"] {
        let dir = tempfile::tempdir()?;
        let store = Store::open_data_dir(dir.path())?;
        let session = store.create_session(outcome)?;
        let (engine, entered, release) = waiting_harness(store.clone(), outcome == "failed");
        let mut events = engine.subscribe();
        let admitted = engine.start(&session.id, "accepted input", RunOptions::default())?;
        tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified()).await?;
        assert_eq!(store.run(&admitted.id)?.status, "waiting_for_quota");
        assert!(!store.archive_chat(&session.id)?);
        assert!(
            engine
                .start(&session.id, "second", RunOptions::default())
                .is_err()
        );
        if outcome == "cancelled" {
            let wait = store.quota_wait(&session.id)?.unwrap();
            assert!(engine.cancel(&session.id));
            assert!(store.quota_wait(&session.id)?.is_none());
            assert!(store.put_quota_wait(&wait).is_err());
        } else if outcome == "shutdown" {
            engine.shutdown(std::time::Duration::from_secs(3)).await?;
        } else {
            release.notify_one();
        }
        let finished = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            engine.wait_for_idle(&session.id),
        )
        .await??;
        assert_eq!(
            finished.status,
            if outcome == "shutdown" {
                "cancelled"
            } else {
                outcome
            }
        );
        assert!(store.pending_quota_waits()?.is_empty());
        assert!(
            std::iter::from_fn(|| events.try_recv().ok())
                .any(|e| matches!(e.kind, EventKind::RunWaitingForQuota { .. }))
        );
    }

    // Continued run owns the quota wait it parks.
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("continued")?;
    let (engine, entered, release) = waiting_harness(store.clone(), false);
    let first = engine.start(&session.id, "first", RunOptions::default())?;
    tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified()).await?;
    engine.followup(&session.id, "second")?;
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified()).await?;
    let wait = store.quota_wait(&session.id)?.unwrap();
    assert_ne!(wait.run_id, first.id);
    assert_eq!(store.run(&wait.run_id)?.status, "waiting_for_quota");
    release.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        engine.wait_for_idle(&session.id),
    )
    .await??;
    Ok(())
}

#[derive(Default)]
struct CancelObservations(Mutex<Vec<ObservationRecord>>);
impl ObservationSink for CancelObservations {
    fn record(&self, record: ObservationRecord) {
        self.0.lock().unwrap().push(record);
    }
}

#[test]
fn quota_cancel_process_helper() -> Result<()> {
    let Some(directory) = std::env::var_os("BUBBLEPAW_QUOTA_CANCEL_CHILD") else {
        return Ok(());
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let store = Store::open_data_dir(directory)?;
            let session = store.create_session("cancel then crash")?;
            let (engine, entered, _) = waiting_harness(store.clone(), false);
            engine.start(&session.id, "accepted input", RunOptions::default())?;
            entered.notified().await;
            assert!(engine.cancel(&session.id));
            assert!(store.quota_wait(&session.id)?.is_none());
            std::process::exit(0);
        })
}

#[tokio::test]
async fn quota_cancel_storage_failure_and_process_exit_recovery() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("cancel storage failure")?;
    let entered = Arc::new(Notify::new());
    let observations = Arc::new(CancelObservations::default());
    let engine = Harness::new(
        store.clone(),
        Arc::new(WaitingProvider {
            entered: entered.clone(),
            release: Arc::new(Notify::new()),
            fail: false,
        }),
        ToolRegistry::new(),
        HarnessConfig {
            model: "p/m".into(),
            observation: Some(Observation {
                sink: observations.clone(),
                mode: ObservationMode::Contents,
                max_payload_bytes: 2048,
            }),
            ..Default::default()
        },
    );
    let run = engine.start(&session.id, "accepted input", RunOptions::default())?;
    tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified()).await?;
    let marker = store.quota_wait(&session.id)?.unwrap();
    let conn = Connection::open(store.chat_path(&session.id)?.unwrap())?;
    conn.execute_batch(
        "CREATE TRIGGER reject_quota_cancel BEFORE DELETE ON metadata WHEN substr(OLD.key,1,11)='quota_wait:' BEGIN SELECT RAISE(ABORT,'synthetic storage failure'); END;",
    )?;
    assert!(!engine.cancel(&session.id));
    assert_eq!(store.quota_wait(&session.id)?, Some(marker));
    assert!(
        observations
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.kind == "quota_cancel_failed" && r.scope.run_id == run.id)
    );
    conn.execute_batch("DROP TRIGGER reject_quota_cancel;")?;
    assert!(engine.cancel(&session.id));
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        engine.wait_for_idle(&session.id),
    )
    .await??;

    // Cancel surviving immediate process exit before task finalization.
    let child_dir = tempfile::tempdir()?;
    let child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "quota::quota_cancel_process_helper",
            "--nocapture",
        ])
        .env("BUBBLEPAW_QUOTA_CANCEL_CHILD", child_dir.path())
        .output()?;
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    let reopened = Store::open_data_dir(child_dir.path())?;
    assert!(reopened.pending_quota_waits()?.is_empty());
    let s = reopened.list_sessions()?.remove(0);
    assert_eq!(reopened.runs(&s.id)?[0].status, "interrupted");
    Ok(())
}

fn interrupted_wait_at(store: &Store, session_id: &str, resume_at: &str) -> Result<QuotaWait> {
    let accepted = serde_json::from_value(serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(), "session_id": session_id,
        "role": "user", "content": "original accepted input", "created_at": DATE,
    }))?;
    store.append_batch(&[accepted])?;
    let run = Run {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session_id.into(),
        model: "p/m".into(),
        status: "running".into(),
        text: None,
        error: None,
        started_at: DATE.into(),
        ended_at: None,
        usage: None,
    };
    let conn = Connection::open(store.chat_path(session_id)?.unwrap())?;
    conn.execute(
        "INSERT INTO runs(id,session_id,status,data) VALUES(?1,?2,'running',?3)",
        params![run.id, session_id, serde_json::to_string(&run)?],
    )?;
    let wait = QuotaWait {
        session_id: session_id.into(),
        run_id: run.id,
        account: "work".into(),
        window: "weekly".into(),
        resume_at: resume_at.into(),
        reason: "all exhausted".into(),
    };
    store.put_quota_wait(&wait)?;
    Ok(wait)
}

#[tokio::test]
async fn quota_wait_survives_restart_and_requires_unchanged_due_marker() -> Result<()> {
    for change in ["cancel", "unchanged", "future", "changed_marker"] {
        let dir = tempfile::tempdir()?;
        let store = Store::open_data_dir(dir.path())?;
        let session = store.create_session(change)?;
        let reset = if change == "future" {
            (chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339()
        } else {
            (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339()
        };
        let wait = interrupted_wait_at(&store, &session.id, &reset)?;
        drop(store);
        let store = Store::open_data_dir(dir.path())?;
        assert!(!store.archive_chat(&session.id)?);
        store.serving_wipe()?;
        assert_eq!(store.pending_quota_waits()?, vec![wait.clone()]);
        let engine = Harness::new(
            store.clone(),
            ScriptProvider::new([reply("recovered")]),
            ToolRegistry::new(),
            HarnessConfig {
                model: "p/m".into(),
                ..Default::default()
            },
        );
        if change == "cancel" {
            assert!(engine.cancel(&session.id));
            assert_eq!(store.run(&wait.run_id)?.status, "cancelled");
        } else if change == "changed_marker" {
            let mut newer = wait.clone();
            newer.reason = "newer wait state".into();
            Connection::open(store.chat_path(&session.id)?.unwrap())?.execute(
                "UPDATE metadata SET value=?2 WHERE key=?1",
                params![
                    format!("quota_wait:{}", session.id),
                    serde_json::to_string(&newer)?
                ],
            )?;
        }
        let result = engine.start_quota_resume(&wait, RunOptions::default());
        if change == "unchanged" {
            let admitted = result?;
            assert_ne!(admitted.id, wait.run_id);
            assert_eq!(engine.wait_for_idle(&session.id).await?.status, "completed");
            assert!(store.quota_wait(&session.id)?.is_none());
        } else {
            let err = result.expect_err("stale or premature admission rejected");
            if change != "future" {
                assert!(err.downcast_ref::<QuotaWaitChanged>().is_some());
            }
        }
    }

    // Unresolved effect blocks park and discards restart hint cleanly.
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("unknown effect")?;
    let wait = interrupted_wait_at(&store, &session.id, RESET)?;
    Connection::open(store.chat_path(&session.id)?.unwrap())?.execute(
        "INSERT INTO effects(id,session_id,run_id,call_id,state) VALUES('effect',?1,?2,'call','dispatched')",
        params![session.id, wait.run_id],
    )?;
    assert!(store.put_quota_wait(&wait).is_err());
    drop(store);
    assert!(
        Store::open_data_dir(dir.path())?
            .pending_quota_waits()?
            .is_empty()
    );
    Ok(())
}
