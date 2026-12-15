//! Internal workers reuse ordinary child runs. All provider work is scripted.
use crate::common::{insert_interrupted_effect, owner_ctx, ro_profile, sid, text_resp};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, ModelRequest, ModelResponse, Provider, Store, StreamCallback,
    ToolContext, ToolRegistry,
};
use bubblepaw_runner::{
    agents::{AgentProfile, AgentTools},
    config::Agents,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

enum Step {
    Success,
    Failure,
}
struct Probe {
    steps: Mutex<VecDeque<Step>>,
    closed: Mutex<Vec<String>>,
}
#[async_trait]
impl Provider for Probe {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        match self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("script exhausted")
        {
            Step::Success => Ok(text_resp("worker answer")),
            Step::Failure => bail!("scripted worker failure"),
        }
    }
    async fn close_session(&self, id: &str) -> Result<()> {
        self.closed.lock().unwrap().push(id.into());
        Ok(())
    }
}
struct Fixture {
    dir: tempfile::TempDir,
    store: Store,
    mgr: AgentTools,
    prof: AgentProfile,
    owner: ToolContext,
    probe: Arc<Probe>,
}
impl Fixture {
    fn new(steps: Vec<Step>, limits: Agents) -> Result<Self> {
        let (dir, probe) = (
            tempfile::tempdir()?,
            Arc::new(Probe {
                steps: Mutex::new(steps.into()),
                closed: Mutex::default(),
            }),
        );
        let store = Store::open_data_dir(dir.path())?;
        let parent = store.create_session("parent")?;
        let h = Arc::new(Harness::new(
            store.clone(),
            probe.clone(),
            ToolRegistry::new(),
            Default::default(),
        ));
        let prof = ro_profile("internal-test", h, Some(4), None);
        let mgr = AgentTools::from_profiles(store.clone(), vec![prof.clone()])?.with_limits(limits);
        let mut owner = owner_ctx(&parent.id);
        owner.run_id = "parent-run".into();
        Ok(Self {
            dir,
            store,
            mgr,
            prof,
            owner,
            probe,
        })
    }
    fn start(&self, task: &str) -> Result<Value> {
        self.mgr
            .start_worker(&self.owner, self.prof.clone(), json!({"task": task}))
    }
    async fn wait(&self, w: &Value) -> Result<Value> {
        let r = self
            .mgr
            .wait(
                &self.owner.session_id,
                sid(w),
                Some(crate::eventually::wait_ms()),
            )
            .await?;
        assert_ne!(r["status"], "timeout");
        Ok(r)
    }
    async fn ack(&self, id: &str) -> Result<()> {
        self.mgr
            .acknowledge_worker(&self.owner.session_id, id)
            .await
    }
    fn age(&self, w: &Value) -> Result<()> {
        let conn =
            rusqlite::Connection::open(self.store.chat_path(&self.owner.session_id)?.unwrap())?;
        let rid = w["runId"].as_str().context("run id")?;
        let sql = "UPDATE attachments SET metadata=json_set(metadata,'$.finished_at','2000-01-01T00:00:00Z') WHERE session_id=?1 AND id=?2 AND json_extract(metadata,'$.run_id')=?3";
        assert_eq!(
            conn.execute(
                sql,
                rusqlite::params![sid(w), format!("bubblepaw-worker-finished-v1:{rid}"), rid]
            )?,
            1
        );
        Ok(())
    }
}

#[tokio::test]
async fn successful_worker_is_hidden_readable_then_deleted_only_by_explicit_ack() -> Result<()> {
    let f = Fixture::new(vec![Step::Success], Agents::default())?;
    let owner = &f.owner.session_id;
    let w = f.start("ok")?;
    let (id, run_id) = (sid(&w), w["runId"].as_str().unwrap());
    assert!(f.store.session(id)?.hidden && f.store.list_visible_sessions()?.len() == 1);
    assert!(
        f.mgr.status(owner, &json!({}))?["children"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(f.ack(id).await.is_err());
    assert_eq!(f.wait(&w).await?["text"], "worker answer");
    assert_eq!(f.probe.closed.lock().unwrap().as_slice(), [id.to_owned()]);
    assert!(
        f.mgr
            .send(&f.owner, json!({"sessionId": id, "text": "x"}))
            .is_err()
    );
    assert!(f.mgr.acknowledge_worker("other", id).await.is_err());
    assert!(
        f.mgr
            .acknowledge_worker_turn(owner, id, "stale")
            .await
            .unwrap_err()
            .to_string()
            .contains("run does not match")
    );
    f.mgr.acknowledge_worker_turn(owner, id, run_id).await?;
    assert!(f.store.session(id).is_err() && f.probe.closed.lock().unwrap().len() == 1);
    f.ack(id).await?;
    f.mgr.shutdown().await
}

#[tokio::test]
async fn retention_keep_all_and_nested_worker_cleanup() -> Result<()> {
    for (keep_all, expected_left, expected_sessions) in [(false, 1, 1), (true, 0, 2)] {
        let cfg = Agents {
            worker_retention_days: u32::from(!keep_all) * 7,
            worker_keep_all: keep_all,
            ..Default::default()
        };
        let f = Fixture::new(vec![Step::Failure], cfg)?;
        let failed = f.start("fail")?;
        assert_eq!(f.wait(&failed).await?["status"], "failed");
        f.ack(sid(&failed)).await?;
        assert!(f.store.session(sid(&failed)).is_ok() && f.mgr.cleanup_workers()? == 0);
        f.age(&failed)?;
        assert!(
            f.mgr.cleanup_workers()? == expected_left
                && f.store.list_sessions()?.len() == expected_sessions
        );
        f.mgr.shutdown().await?;
    }

    let fnest = Fixture::new(vec![Step::Success, Step::Success], Agents::default())?;
    let outer = fnest.start("outer")?;
    assert_eq!(fnest.wait(&outer).await?["status"], "completed");
    let oid = sid(&outer);
    let owner = ToolContext {
        session_id: oid.into(),
        invocation_id: "nested".into(),
        ..fnest.owner.clone()
    };
    let inner = fnest
        .mgr
        .start_worker(&owner, fnest.prof.clone(), json!({"task": "nested"}))?;
    assert_eq!(
        fnest.mgr.wait(oid, sid(&inner), None).await?["status"],
        "completed"
    );
    assert_eq!(
        fnest.mgr.cancel(oid, sid(&inner)).await?["status"],
        "cancelled"
    );
    assert!(
        fnest
            .ack(oid)
            .await
            .unwrap_err()
            .to_string()
            .contains("cancelled children")
    );
    fnest.age(&inner)?;
    assert!(fnest.mgr.cleanup_workers()? == 1 && fnest.store.session(sid(&inner)).is_err());
    fnest.mgr.shutdown().await
}

#[tokio::test]
async fn binding_rejection_restart_recovery_and_unknown_effects_block_deletion() -> Result<()> {
    let (dir, owner, id) = {
        let f = Fixture::new(vec![Step::Success], Agents::default())?;
        let w2 = f.start("ok")?;
        assert_eq!(f.wait(&w2).await?["status"], "completed");
        f.mgr.shutdown().await?;
        (f.dir, f.owner, sid(&w2).to_owned())
    };
    let store = Store::open_data_dir(dir.path())?;
    let p = Arc::new(bubblepaw_runner::provider::ScriptedProvider::new("unused"));
    let mgr = AgentTools::new(
        store.clone(),
        Harness::new(store.clone(), p, ToolRegistry::new(), Default::default()),
        None,
    );
    assert_eq!(
        mgr.wait(&owner.session_id, &id, None).await?["text"],
        "worker answer"
    );
    mgr.acknowledge_worker(&owner.session_id, &id).await?;
    assert!(store.session(&id).is_err());
    mgr.shutdown().await?;

    let f2 = Fixture::new(vec![Step::Success], Agents::default())?;
    let w3 = f2.start("ok")?;
    assert_eq!(f2.wait(&w3).await?["status"], "completed");
    let child = f2.store.create_session_with_parent(
        "internal descendant",
        Default::default(),
        Some(sid(&w3)),
    )?;
    insert_interrupted_effect(
        &f2.store.chat_path(sid(&w3))?.unwrap(),
        &child.id,
        "frozen-run",
        "uncertain",
        "effect",
    )?;
    assert!(f2.ack(sid(&w3)).await.is_err());
    assert!(
        f2.store
            .delete_session_preserving_effects(sid(&w3))
            .is_err()
            && f2.mgr.cleanup_workers()? == 0
    );
    let conn = rusqlite::Connection::open(f2.store.chat_path(&f2.owner.session_id)?.unwrap())?;
    conn.execute_batch("CREATE TRIGGER reject_worker_binding BEFORE INSERT ON attachments WHEN NEW.id='bubblepaw-agent-binding-v1' BEGIN SELECT RAISE(ABORT,'scripted binding write rejection'); END;")?;
    let before = f2.store.list_sessions()?.len();
    assert!(
        f2.start("blocked")
            .unwrap_err()
            .to_string()
            .contains("scripted binding write rejection")
    );
    assert_eq!(f2.store.list_sessions()?.len(), before);
    f2.mgr.shutdown().await
}

#[tokio::test]
async fn twenty_short_workers_reclaim_transcripts_and_bound_database_and_wal_growth() -> Result<()>
{
    let f = Fixture::new((0..20).map(|_| Step::Success).collect(), Agents::default())?;
    f.store.idle_checkpoint()?;
    let before = f.store.storage_stats()?;
    for _ in 0..20 {
        let w = f.start("ok")?;
        assert_eq!(f.wait(&w).await?["status"], "completed");
        f.ack(sid(&w)).await?;
    }
    let mid = f.store.storage_stats()?;
    assert!(f.store.list_sessions()?.len() == 1 && mid.message_count == 0);
    assert!(
        mid.wal_bytes <= 8 * 1024 * 1024
            && mid.database_bytes <= before.database_bytes + 1024 * 1024
    );
    f.store.idle_checkpoint()?;
    let after = f.store.storage_stats()?;
    assert!(after.wal_bytes == 0 && after.database_bytes <= before.database_bytes + 512 * 1024);
    assert_eq!(f.probe.closed.lock().unwrap().len(), 20);
    f.mgr.shutdown().await
}
