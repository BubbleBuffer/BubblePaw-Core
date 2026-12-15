use super::*;
use crate::test_support::ScriptProvider;
use crate::{EventKind, HarnessEvent};

fn harness(store: &Store) -> crate::Harness {
    crate::Harness::new(
        store.clone(),
        ScriptProvider::new(vec![]),
        crate::ToolRegistry::new(),
        crate::HarnessConfig::default(),
    )
}
fn running(session: &str) -> Run {
    Run {
        id: id(),
        session_id: session.into(),
        model: "rec".into(),
        status: "running".into(),
        text: None,
        error: None,
        started_at: now(),
        ended_at: None,
        usage: None,
    }
}
fn events(store: &Store) -> Result<Vec<HarnessEvent>> {
    harness(store).events_after(0, None, 1000)
}
fn assert_interrupted_parent_event(event: &HarnessEvent, parent: &str, run: &Run) {
    assert!(event.durable && event.session_id == parent && event.run_id == run.id);
    assert!(
        matches!(&event.kind, EventKind::ChildRunStateChanged { child_session_id, state } if child_session_id == &run.session_id && state == "interrupted")
    );
}

#[test]
fn reopen_recovers_child_root_and_hidden_runs_without_re_emitting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (parent, child_run, root_run, hidden_run, old_seq) = {
        let store = Store::open_data_dir(dir.path())?;
        let parent = store.create_session("parent")?;
        let child = store.create_session_with_parent(
            "child",
            ContextStrategy::default(),
            Some(&parent.id),
        )?;
        let hidden = store.create_session_with_visibility(
            "hidden",
            ContextStrategy::default(),
            Some(&parent.id),
            true,
        )?;
        let (c, r, h) = (running(&child.id), running(&parent.id), running(&hidden.id));
        store.start_run(&c)?;
        store.start_run(&r)?;
        store.start_run(&h)?;
        (parent.id, c, r, h, store.runtime().log.last())
    };
    let first_seq = {
        let store = Store::open_data_dir(dir.path())?;
        for run in [&child_run, &root_run, &hidden_run] {
            assert_eq!(store.run(&run.id)?.status, "interrupted");
        }
        let evs = events(&store)?;
        assert_eq!(evs.len(), 1);
        assert_interrupted_parent_event(&evs[0], &parent, &child_run);
        assert!(evs[0].sequence > old_seq);
        assert!(store.storage_stats()?.chat_transaction_count <= 4);
        store.flush_serving()?;
        evs[0].sequence
    };
    let reopened = Store::open_data_dir(dir.path())?;
    let evs = events(&reopened)?;
    assert_eq!((evs.len(), evs[0].sequence), (1, first_seq));
    Ok(())
}

#[test]
fn directory_restart_invalidates_cursors_if_queued_recovery_was_lost() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (run, old_seq) = {
        let store = Store::open_data_dir(dir.path())?;
        let parent = store.create_session("parent")?;
        let child = store.create_session_with_parent(
            "child",
            ContextStrategy::default(),
            Some(&parent.id),
        )?;
        let run = running(&child.id);
        store.start_run(&run)?;
        store
            .0
            .layout
            .as_ref()
            .unwrap()
            .recovery
            .ready
            .store(false, Ordering::Release);
        store.scoped(&child.id)?.unwrap().recover()?;
        assert!(events(&store)?.is_empty());
        (run, store.runtime().log.last())
    };
    let store = Store::open_data_dir(dir.path())?;
    assert_eq!(store.run(&run.id)?.status, "interrupted");
    let h = harness(&store);
    assert!(
        h.last_sequence() > old_seq && h.pruned_through() > old_seq && !h.can_resume_from(old_seq)
    );
    Ok(())
}
