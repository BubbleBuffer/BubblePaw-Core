use super::*;
use crate::{
    CancellationToken, HarnessConfig, ModelRequest, ModelResponse, Provider, RunOptions,
    StreamCallback, ToolRegistry,
};
use async_trait::async_trait;
use std::{sync::Arc, time::Duration};

struct Model;
#[async_trait]
impl Provider for Model {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        c: CancellationToken,
    ) -> Result<ModelResponse> {
        if req.messages.iter().any(|m| m.text() == "fail") {
            anyhow::bail!("scripted failure");
        }
        if req.messages.iter().any(|m| m.text() == "hang") {
            c.cancelled().await;
            anyhow::bail!("cancelled");
        }
        Ok(ModelResponse {
            text: "done".into(),
            ..Default::default()
        })
    }
}
fn harness(store: &Store) -> Harness {
    Harness::new(
        store.clone(),
        Arc::new(Model),
        ToolRegistry::new(),
        HarnessConfig::default(),
    )
}
fn parent_states(
    harness: &Harness,
    parent: &str,
    child: &str,
    cursor: u64,
) -> Result<Vec<HarnessEvent>> {
    Ok(harness.events_after(cursor, Some(parent), 100)?.into_iter().filter(|e| {
        matches!(&e.kind, EventKind::ChildRunStateChanged { child_session_id, .. } if child_session_id == child)
    }).collect())
}

#[tokio::test]
async fn directory_parent_run_events_track_child_states_and_hide_workers() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let parent = store.create_session("parent")?.id;
    let child = store
        .create_session_with_parent("child", Default::default(), Some(&parent))?
        .id;
    let hidden = store
        .create_session_with_visibility("worker", Default::default(), Some(&parent), true)?
        .id;
    let h = harness(&store);
    let cursor = h.last_sequence();
    let before_root = store.storage_stats()?;
    h.prompt(&parent, "complete", RunOptions::default()).await?;
    let after_root = store.storage_stats()?;
    let before_child = store.storage_stats()?;
    let completed = h.prompt(&child, "complete", RunOptions::default()).await?;
    let after_child = store.storage_stats()?;
    assert_eq!(
        after_child.chat_transaction_count - before_child.chat_transaction_count,
        after_root.chat_transaction_count - before_root.chat_transaction_count
    );
    let evs = parent_states(&h, &parent, &child, cursor)?;
    assert_eq!(evs.len(), 2);
    assert!(
        matches!(&evs[1].kind, EventKind::ChildRunStateChanged { state, .. } if state == "completed")
    );
    assert_eq!(
        serde_json::to_string(&evs[1])?
            .matches("\"run_id\"")
            .count(),
        1
    );

    h.prompt(&hidden, "complete", RunOptions::default()).await?;
    assert!(
        parent_states(&h, &parent, &hidden, cursor)?.is_empty()
            && !h.events_after(cursor, Some(&hidden), 100)?.is_empty()
    );

    for (label, text) in [("failed", "fail"), ("cancelled", "hang")] {
        let c = store
            .create_session_with_parent(label, Default::default(), Some(&parent))?
            .id;
        let cur = h.last_sequence();
        h.start(&c, text, RunOptions::default())?;
        if label == "cancelled" {
            assert!(h.cancel(&c));
        }
        let _ = h.wait_for_idle(&c).await;
        let st = parent_states(&h, &parent, &c, cur)?;
        assert!(
            matches!(&st[1].kind, EventKind::ChildRunStateChanged { state, .. } if state == label)
        );
    }
    let _ = completed;
    h.shutdown(Duration::from_secs(2)).await?;
    Ok(())
}

#[test]
fn snapshot_preloads_lazy_recovery_before_holding_the_event_lock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let parent = store.create_session("parent")?.id;
    let child = store
        .create_session_with_parent("child", Default::default(), Some(&parent))?
        .id;
    let path = store.chat_path(&child)?.expect("canonical child db");
    assert!(store.archive_chat(&parent)? && !path.exists());
    let archive = std::path::PathBuf::from(format!("{}.zst", path.display()));
    let fixture = dir.path().join("interrupted-fixture.db");
    std::fs::write(
        &fixture,
        zstd::stream::decode_all(std::fs::File::open(&archive)?)?,
    )?;
    let run = crate::Run {
        id: crate::id(),
        session_id: child.clone(),
        model: "rec".into(),
        status: "running".into(),
        text: None,
        error: None,
        started_at: crate::now(),
        ended_at: None,
        usage: None,
    };
    {
        let conn = rusqlite::Connection::open(&fixture)?;
        conn.execute(
            "INSERT INTO runs(id,session_id,status,data) VALUES(?1,?2,'running',?3)",
            params![run.id, child, serde_json::to_string(&run)?],
        )?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    }
    std::fs::write(
        &archive,
        zstd::stream::encode_all(std::fs::File::open(&fixture)?, 9)?,
    )?;

    let h = harness(&store);
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = {
        let (h, s, c) = (h.clone(), store.clone(), child.clone());
        std::thread::spawn(move || {
            let _ = tx.send(h.snapshot_with(&c, || s.runs(&c)));
        })
    };
    let (runs, pos) = rx
        .recv_timeout(Duration::from_secs(5))
        .context("snapshot deadlocked")??;
    worker.join().map_err(|_| anyhow::anyhow!("panicked"))?;
    assert_eq!((runs.len(), runs[0].status.as_str()), (1, "interrupted"));
    let evs = parent_states(&h, &parent, &child, 0)?;
    assert_eq!(evs.len(), 1);
    assert!(
        evs[0].sequence <= pos.seq
            && matches!(&evs[0].kind, EventKind::ChildRunStateChanged { state, .. } if state == "interrupted")
    );
    Ok(())
}
