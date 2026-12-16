use super::*;
use crate::test_support::{FakeTool, ScriptProvider, answer, call, calls_reply};
use crate::{
    Approval, CancellationToken, Decision, HarnessConfig, ModelRequest, ModelResponse, Provider,
    RunOptions, StreamCallback, StreamEvent, ToolRegistry, ToolResult,
};
use async_trait::async_trait;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

struct Talk {
    rounds: usize,
    round: AtomicUsize,
    gate: Option<(Arc<Notify>, Arc<Notify>)>,
}
fn talk(rounds: usize) -> Arc<Talk> {
    Arc::new(Talk {
        rounds,
        round: AtomicUsize::new(0),
        gate: None,
    })
}
#[async_trait]
impl Provider for Talk {
    async fn generate(
        &self,
        _: ModelRequest,
        on_text: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let r = self.round.fetch_add(1, Ordering::SeqCst);
        on_text(StreamEvent::TextDelta("First paragraph.\n\n"));
        if let Some((entered, release)) = &self.gate {
            entered.notify_one();
            release.notified().await;
        }
        on_text(StreamEvent::TextDelta("Second paragraph.\n\n"));
        let text = "First paragraph.\n\nSecond paragraph.".to_string();
        if r < self.rounds {
            return Ok(ModelResponse {
                text,
                tool_calls: vec![call(
                    &format!("call-{}-{r}", self.rounds),
                    "echo",
                    serde_json::json!({}),
                )],
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            text,
            ..Default::default()
        })
    }
}

struct Hang;
#[async_trait]
impl Provider for Hang {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        c: CancellationToken,
    ) -> Result<ModelResponse> {
        c.cancelled().await;
        anyhow::bail!("cancelled")
    }
}

fn tools(name: &'static str, approval: Approval) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    let t = FakeTool {
        name: name.into(),
        description: "echo".into(),
        read_only: approval == Approval::None,
        approval,
        schema: serde_json::json!({"type":"object"}),
        output: "echoed".into(),
        calls: Arc::default(),
    };
    reg.register(Arc::new(t)).unwrap();
    reg
}
fn harness(store: &Store, provider: Arc<dyn Provider>, config: HarnessConfig) -> Harness {
    Harness::new(
        store.clone(),
        provider,
        tools("echo", Approval::None),
        HarnessConfig {
            event_capacity: 4096,
            ..config
        },
    )
}
fn drain(events: &mut broadcast::Receiver<HarnessEvent>) -> Vec<HarnessEvent> {
    std::iter::from_fn(|| events.try_recv().ok()).collect()
}
fn durable(events: &[HarnessEvent]) -> Vec<u64> {
    events
        .iter()
        .filter(|e| e.durable)
        .map(|e| e.sequence)
        .collect()
}
fn client(id: &str) -> Option<ClientInfo> {
    Some(ClientInfo {
        id: id.into(),
        name: Some(format!("{id} device")),
    })
}
async fn until<F: Fn(&HarnessEvent) -> bool>(
    events: &mut broadcast::Receiver<HarnessEvent>,
    matches: F,
) -> HarnessEvent {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let e = events.recv().await.unwrap();
            if matches(&e) {
                return e;
            }
        }
    })
    .await
    .expect("event")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_seq_and_follow_have_no_gap_or_duplicate() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.sqlite");
    let (session, first_last) = {
        let store = Store::open(&path)?;
        let s = store.create_session("s")?;
        let agent = harness(&store, talk(1), HarnessConfig::default());
        let mut ev = agent.subscribe();
        agent.prompt(&s.id, "go", RunOptions::default()).await?;
        let live = drain(&mut ev);
        assert_eq!(
            live.iter()
                .filter(|e| matches!(e.kind, EventKind::Paragraph { .. }))
                .count(),
            4
        );
        assert!(
            agent
                .events_after(0, Some(&s.id), 1000)?
                .iter()
                .all(|e| !matches!(e.kind, EventKind::Paragraph { .. }))
        );
        (s, agent.last_sequence())
    };
    let store = Store::open(&path)?;
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let agent = harness(
        &store,
        Arc::new(Talk {
            rounds: 3,
            round: AtomicUsize::new(0),
            gate: Some((entered.clone(), release.clone())),
        }),
        HarnessConfig::default(),
    );
    assert!(agent.last_sequence() > first_last && !agent.can_resume_from(first_last));
    agent.start(&session.id, "again", RunOptions::default())?;
    let mut readers = Vec::new();
    for _ in 0..4 {
        entered.notified().await;
        let sub = agent.subscribe();
        let (msgs, pos) = agent.snapshot_with(&session.id, || store.messages(&session.id))?;
        readers.push((sub, msgs, pos));
        release.notify_one();
    }
    agent.wait_for_idle(&session.id).await?;
    let last = agent.last_sequence();
    let log = agent.events_after(0, None, 1000)?;
    for (mut ev, msgs, pos) in readers {
        let followed: Vec<u64> = drain(&mut ev)
            .iter()
            .filter(|e| e.durable && e.sequence > pos.seq)
            .map(|e| e.sequence)
            .collect();
        assert_eq!(followed, (pos.seq + 1..=last).collect::<Vec<_>>());
        for e in log.iter().filter(|e| e.sequence <= pos.seq) {
            if let EventKind::ToolFinished { call_id, .. } = &e.kind {
                assert!(
                    msgs.iter()
                        .any(|m| m.tool_call_id.as_deref() == Some(call_id))
                );
            }
        }
    }
    assert!(
        agent.events_after(0, Some("other"), 1000)?.is_empty()
            && agent.events_after(last, None, 1000)?.is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn retention_prunes_old_events_and_delete_drops_session_events() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.sqlite");
    {
        let store = Store::open(&path)?;
        let s = store.create_session("s")?;
        let agent = harness(&store, talk(1), HarnessConfig::default());
        agent.prompt(&s.id, "go", RunOptions::default()).await?;
        store.write(|tx| {
            tx.execute(
                "UPDATE events SET created_at='2000-01-01T00:00:00+00:00' WHERE seq<=3",
                [],
            )?;
            Ok(())
        })?;
        let pruning = harness(
            &store,
            talk(0),
            HarnessConfig {
                event_retention_days: Some(30),
                ..Default::default()
            },
        );
        assert_eq!(
            (
                pruning.events_after(0, None, 1000)?[0].sequence,
                pruning.pruned_through()
            ),
            (4, 3)
        );
        assert!(!pruning.can_resume_from(2) && pruning.can_resume_from(3));
    }
    let store = Store::open(&path)?;
    let agent = harness(&store, talk(0), HarnessConfig::default());
    assert!(agent.pruned_through() >= 3 && !agent.can_resume_from(3));
    let bare = store.create_session("bare")?;
    agent.emit(&bare.id, "r", EventKind::followup_queued("x"));
    assert_eq!(agent.events_after(0, Some(&bare.id), 1000)?.len(), 1);
    store.delete_session(&bare.id)?;
    assert!(agent.events_after(0, Some(&bare.id), 1000)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn failed_journal_append_rolls_back_and_content_refs_hydrate_live_and_replay() -> Result<()> {
    // 1. Trigger failure rolls back state and sequence.
    let store = Store::in_memory()?;
    let s1 = store.create_session("atomic")?;
    let a1 = harness(&store, talk(0), HarnessConfig::default());
    store.write(|tx| { tx.execute_batch("CREATE TRIGGER reject_ev BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT,'journal fail'); END;")?; Ok(()) })?;
    assert!(
        a1.start(&s1.id, "hi", RunOptions::default())
            .unwrap_err()
            .to_string()
            .contains("journal fail")
    );
    assert!(store.messages(&s1.id)?.is_empty() && a1.last_sequence() == 0);

    // 2. Consumed input & approval refs replay identically without duplicating raw content; legacy full event coexists.
    let store = Store::in_memory()?;
    let s2 = store.create_session("refs")?;
    let old = HarnessEvent {
        sequence: 1,
        durable: true,
        origin: client("old"),
        session_id: s2.id.clone(),
        run_id: "leg".into(),
        created_at: now(),
        kind: EventKind::ToolFinished {
            call_id: "oc".into(),
            name: "ot".into(),
            result: ToolResult::text("legacy"),
        },
    };
    store.write(|tx| {
        tx.execute("INSERT INTO events(seq,session_id,run_id,created_at,kind,data) VALUES(?1,?2,?3,?4,?5,?6)",
            params![1i64, old.session_id, old.run_id, old.created_at, "tool_finished", serde_json::to_string(&old)?])?;
        Ok(())
    })?;
    store.runtime().log.seed(1, 0);
    let agent = harness(&store, Arc::new(Hang), HarnessConfig::default());
    let mut all = agent.subscribe();
    agent.start(
        &s2.id,
        "start",
        RunOptions {
            client: client("desk"),
            ..Default::default()
        },
    )?;
    agent.steer_from(&s2.id, "steer payload", client("steerer"))?;
    agent.followup_from(&s2.id, "followup payload", client("follower"))?;
    agent.cancel_from(&s2.id, client("phone"));
    agent.wait_for_idle(&s2.id).await?;
    harness(&store, talk(0), HarnessConfig::default())
        .resume(&s2.id, RunOptions::default())
        .await?;
    let live_ids: Vec<u64> = durable(&drain(&mut all));
    let replay = agent.events_after(0, Some(&s2.id), 1000)?;
    assert_eq!(
        serde_json::to_value(&replay[0])?,
        serde_json::to_value(&old)?
    );
    assert_eq!(
        replay[1..].iter().map(|e| e.sequence).collect::<Vec<_>>(),
        live_ids
    );
    let raw_events: String = store.read(|c| {
        Ok(c.query_row(
            "SELECT group_concat(data) FROM events WHERE session_id=?1",
            [&s2.id],
            |r| r.get(0),
        )?)
    })?;
    assert!(!raw_events.contains("steer payload") && !raw_events.contains("followup payload"));

    // 3. Approval ref replay preserves snapshot without duplicating args/reason.
    let ap_agent = Harness::new(
        store.clone(),
        ScriptProvider::new(vec![
            calls_reply(vec![call("w1", "write", serde_json::json!({}))]),
            answer("done"),
        ]),
        tools("write", Approval::Confirm),
        HarnessConfig::default(),
    );
    let mut ctrl = ap_agent.subscribe();
    let s3 = store.create_session("ap refs")?;
    ap_agent.start(&s3.id, "write", RunOptions::default())?;
    let EventKind::ApprovalRequested { approval } = until(&mut ctrl, |e| {
        matches!(e.kind, EventKind::ApprovalRequested { .. })
    })
    .await
    .kind
    else {
        unreachable!()
    };
    ap_agent.decide_from(
        &approval.id,
        Decision::Deny {
            reason: Some("unique denial reason".into()),
        },
        client("owner"),
    )?;
    ap_agent.wait_for_idle(&s3.id).await?;
    let ap_rows: Vec<String> = store.read(|c| Ok(c.prepare("SELECT data FROM events WHERE session_id=?1 AND kind IN ('approval_requested','approval_resolved')")?.query_map([&s3.id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?))?;
    assert!(ap_rows.len() == 2 && ap_rows.iter().all(|d| !d.contains("unique denial reason")));
    Ok(())
}

#[tokio::test]
async fn rejected_tool_journal_boundaries_prevent_replay() -> Result<()> {
    for (rejected_kind, dispatched) in [("tool_started", false), ("tool_finished", true)] {
        let store = Store::in_memory()?;
        let session = store.create_session(rejected_kind)?;
        let echo = FakeTool::new("echo", false);
        let mut reg = ToolRegistry::new();
        reg.register(echo.clone())?;
        let agent = Harness::new(
            store.clone(),
            ScriptProvider::new(vec![
                calls_reply(vec![call("c1", "echo", serde_json::json!({}))]),
                answer("done"),
            ]),
            reg,
            HarnessConfig::default(),
        );
        store.write(|tx| {
            tx.execute_batch(&format!("CREATE TRIGGER reject_boundary BEFORE INSERT ON events WHEN NEW.kind='{rejected_kind}' BEGIN SELECT RAISE(ABORT,'journal failure'); END;"))?;
            Ok(())
        })?;
        let run = agent
            .prompt(&session.id, "go", RunOptions::default())
            .await?;
        assert_eq!(
            (run.status.as_str(), echo.count()),
            ("failed", usize::from(dispatched))
        );
        let msgs = store.messages(&session.id)?;
        if dispatched {
            assert!(msgs[2].is_error && msgs[2].text().contains("outcome unknown"));
            assert_eq!(store.pending_effects(&session.id)?[0]["state"], "unknown");
        } else {
            assert_eq!(msgs.len(), 1);
            assert!(store.pending_effects(&session.id)?.is_empty());
        }
        agent.resume(&session.id, RunOptions::default()).await?;
        assert_eq!(echo.count(), usize::from(dispatched));
    }
    Ok(())
}
