//! Phase B acceptance: the disposable serving file is never the only copy of a record.
use crate::support;

use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    Approval, CancellationToken, ContextCheckpoint, ContextEpisode, ContextStrategy,
    ContextSubjectChapter, ContextView, EpisodeBatch, Harness, HarnessConfig, InputKind,
    ModelRequest, ModelResponse, Provider, Role, RunOptions, Store, StreamCallback,
    SubjectChapterStatus, Tool, ToolCall, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use support::stored_message;
const DATE: &str = "2026-10-12T00:00:00Z";
fn chat_path(store: &Store, session: &str) -> Result<PathBuf> {
    Ok(store
        .chat_path(session)?
        .expect("persistent chat has a file"))
}

fn has_table(path: &Path, table: &str) -> Result<bool> {
    Ok(Connection::open(path)?.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )?)
}

fn rows(path: &Path, table: &str) -> Result<i64> {
    Ok(
        Connection::open(path)?.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })?,
    )
}

struct Effect(Arc<AtomicUsize>);
#[async_trait]
impl Tool for Effect {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "effect".into(),
            description: "scripted external effect".into(),
            input_schema: json!({"type":"object"}),
            read_only: false,
            approval: Approval::None,
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(ToolResult::text("done"))
    }
}

/// Deterministic low-compressibility bytes make reclamation measurable even
/// though each blob is compressed.
fn unique_payload(seed: usize, len: usize) -> String {
    let mut content = String::with_capacity(len);
    let mut n = 0usize;
    while content.len() < len {
        content.push_str(&bubblepaw_core::fingerprint(
            format!("{seed}:{n}").as_bytes(),
        ));
        n += 1;
    }
    content.truncate(len);
    content
}

#[test]
fn parent_child_grandchild_share_chat_and_delete_reclaims_unique_blobs() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (original, paths) = {
        let store = Store::open_data_dir(directory.path())?;
        let root = store.create_session("root")?;
        let child = store.create_session_with_parent(
            "child",
            ContextStrategy::Classical,
            Some(&root.id),
        )?;
        let grandchild = store.create_session_with_parent(
            "grandchild",
            ContextStrategy::Lcm,
            Some(&child.id),
        )?;
        let unrelated = store.create_session("unrelated")?;
        let paths = [
            chat_path(&store, &root.id)?,
            chat_path(&store, &child.id)?,
            chat_path(&store, &grandchild.id)?,
            chat_path(&store, &unrelated.id)?,
        ];
        assert_eq!(paths[0], paths[1]);
        assert_eq!(paths[1], paths[2]);
        assert_ne!(paths[0], paths[3]);
        assert_eq!(
            paths[0].file_name().unwrap(),
            format!("{}.db", root.id).as_str()
        );
        assert_eq!(child.parent_session_id.as_deref(), Some(root.id.as_str()));
        assert_eq!(
            grandchild.parent_session_id.as_deref(),
            Some(child.id.as_str())
        );
        let mut sessions = store.list_sessions()?;
        sessions.sort_by(|a, b| a.id.cmp(&b.id));
        let original = serde_json::to_value(sessions)?;
        (original, paths)
    };
    std::fs::remove_file(directory.path().join("catalog.db"))?;
    let store = Store::open_data_dir(directory.path())?;
    let mut sessions = store.list_sessions()?;
    sessions.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(serde_json::to_value(sessions)?, original);
    assert_eq!(store.catalog_rebuild()?, 4);
    assert_eq!(rows(&paths[0], "sessions")?, 3);

    // Blob reclamation while preserving shared content and unrelated roots.
    let shared = unique_payload(0, 96 * 1024);
    let root_id = store
        .list_sessions()?
        .into_iter()
        .find(|s| s.title == "root")
        .unwrap()
        .id;
    let child_id = store
        .list_sessions()?
        .into_iter()
        .find(|s| s.title == "child")
        .unwrap()
        .id;
    let grandchild_id = store
        .list_sessions()?
        .into_iter()
        .find(|s| s.title == "grandchild")
        .unwrap()
        .id;
    let unrelated_id = store
        .list_sessions()?
        .into_iter()
        .find(|s| s.title == "unrelated")
        .unwrap()
        .id;
    let retained = stored_message(&root_id, "retained-shared", Role::Tool, &shared);
    let copied = stored_message(&child_id, "child-shared", Role::Tool, &shared);
    store.append_batch(&[retained.clone(), copied])?;
    let mut doomed: Vec<_> = (1..=48)
        .map(|i| {
            stored_message(
                &child_id,
                &format!("u-{i}"),
                Role::Tool,
                &unique_payload(i, 48 * 1024),
            )
        })
        .collect();
    doomed.push(stored_message(
        &grandchild_id,
        "gc-u",
        Role::Tool,
        &unique_payload(99, 128 * 1024),
    ));
    store.append_batch(&doomed)?;
    let untouched = stored_message(
        &unrelated_id,
        "untouched",
        Role::User,
        "another root survives",
    );
    store.append_batch(std::slice::from_ref(&untouched))?;
    store.idle_checkpoint()?;
    let before = std::fs::metadata(&paths[0])?.len();
    assert_eq!(rows(&paths[0], "blobs")?, 50);
    store.delete_session(&child_id)?;
    store.idle_checkpoint()?;
    assert!(store.session(&child_id).is_err());
    assert!(store.session(&grandchild_id).is_err());
    assert_eq!(store.messages(&root_id)?, vec![retained]);
    assert_eq!(store.messages(&unrelated_id)?, vec![untouched]);
    assert_eq!(rows(&paths[0], "blobs")?, 1);
    assert!(std::fs::metadata(&paths[0])?.len() < before / 2);
    store.delete_session(&root_id)?;
    assert!(!paths[0].exists());
    assert!(paths[3].exists());
    Ok(())
}

#[test]
fn deleting_serving_keeps_classical_and_lcm_derived_records_and_original_history() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (classical, lcm, original_classical, original_lcm, checkpoint, episode, chapter) = {
        let store = Store::open_data_dir(directory.path())?;
        let classical =
            store.create_session_with_strategy("classical", ContextStrategy::Classical)?;
        let lcm = store.create_session("lcm")?;
        let original_classical = vec![stored_message(
            &classical.id,
            "classical-source",
            Role::User,
            "classical canonical words 猫",
        )];
        let original_lcm = vec![stored_message(
            &lcm.id,
            "lcm-source",
            Role::User,
            "lcm canonical words 猫",
        )];
        store.append_batch(&original_classical)?;
        store.append_batch(&original_lcm)?;
        let checkpoint = ContextCheckpoint {
            id: "classical-summary".into(),
            session_id: classical.id.clone(),
            through_message_id: original_classical[0].id.clone(),
            model: "synthetic".into(),
            summary: "saved classical decision\nUnicode 猫".into(),
            files_touched: vec!["src/main.rs".into()],
            created_at: DATE.into(),
            usage: None,
        };
        store.save_context_checkpoint(&checkpoint)?;
        let chapter = ContextSubjectChapter {
            id: "lcm-chapter".into(),
            session_id: lcm.id.clone(),
            ordinal: 1,
            first_episode_ordinal: 1,
            last_episode_ordinal: 1,
            status: SubjectChapterStatus::Open,
            description: None,
            summary: None,
            related_ids: vec![],
            related_evidence: vec![],
            decisions: None,
            sections: None,
            model: None,
            usage: None,
            reasoning: None,
        };
        let episode = ContextEpisode {
            id: "lcm-episode".into(),
            session_id: lcm.id.clone(),
            ordinal: 1,
            first_message_id: original_lcm[0].id.clone(),
            last_message_id: original_lcm[0].id.clone(),
            source_tokens: 100,
            cap: 50,
            origin_request_id: None,
            title: "saved episode".into(),
            summary: "saved LCM decision\nUnicode 猫".into(),
            model: "synthetic".into(),
            usage: None,
            reasoning: Some("saved decision reasoning".into()),
            created_at: DATE.into(),
            chapter_id: chapter.id.clone(),
        };
        store.save_episode_batch(&EpisodeBatch {
            episode: episode.clone(),
            decisions: vec![],
            open_chapter: chapter.clone(),
            closed_chapter: None,
            close_after_episode: None,
            expected_previous_coverage: None,
        })?;
        for (session, summary) in [
            (&classical, checkpoint.summary.as_str()),
            (&lcm, episode.summary.as_str()),
        ] {
            let view = ContextView {
                session_id: session.id.clone(),
                frontier: Some(
                    store.message_seq(&session.id, &store.messages(&session.id)?[0].id)?,
                ),
                system_prompt: "saved serving instructions".into(),
                prefix: vec![stored_message(
                    &session.id,
                    &format!("{}-render", session.id),
                    Role::System,
                    summary,
                )],
                masked_tool_output_ids: vec![],
                clipped_tool_call_ids: vec![],
                created_at: DATE.into(),
                threshold: 200,
                budget: 100,
                tokens: 42,
                blocks: Vec::new(),
                blocks_estimated: true,
            };
            store.save_context_view(&view)?;
            assert!(store.context_view(&session.id)?.is_some());
            assert!(!has_table(
                &chat_path(&store, &session.id)?,
                "context_views"
            )?);
        }
        store.idle_checkpoint()?;
        (
            classical,
            lcm,
            original_classical,
            original_lcm,
            checkpoint,
            episode,
            chapter,
        )
    };
    std::fs::remove_file(directory.path().join("serving.db"))?;
    let store = Store::open_data_dir(directory.path())?;
    assert_eq!(store.messages(&classical.id)?, original_classical);
    assert_eq!(store.messages(&lcm.id)?, original_lcm);
    assert_eq!(
        serde_json::to_vec(&store.context_checkpoint(&classical.id)?.unwrap())?,
        serde_json::to_vec(&checkpoint)?
    );
    let durable_episode = ContextEpisode {
        reasoning: None,
        usage: None,
        ..episode
    };
    assert_eq!(
        serde_json::to_vec(&store.context_episodes(&lcm.id)?)?,
        serde_json::to_vec(&vec![durable_episode])?
    );
    assert_eq!(
        serde_json::to_vec(&store.context_subject_chapters(&lcm.id)?)?,
        serde_json::to_vec(&vec![chapter])?
    );
    // Hosts rebuild serving views from the preserved strategy records. The core
    // does not resurrect arbitrary disposable view settings.
    assert!(store.context_view(&classical.id)?.is_none());
    assert!(store.context_view(&lcm.id)?.is_none());
    Ok(())
}

struct ReusedCall;
#[async_trait]
impl Provider for ReusedCall {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            tool_calls: vec![ToolCall {
                id: "unknown-call".into(),
                name: "effect".into(),
                arguments: json!({"value":"must not run"}),
            }],
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn pending_input_approval_record_and_unknown_effect_survive_serving_loss_without_replay()
-> Result<()> {
    let directory = tempfile::tempdir()?;
    let queued_text = "pending accepted user text\n猫\\\"".repeat(500);
    let (session, chat, original, input) = {
        let store = Store::open_data_dir(directory.path())?;
        let session = store.create_session("interrupted")?;
        let mut call = stored_message(
            &session.id,
            "unknown-assistant",
            Role::Assistant,
            "before effect",
        );
        call.tool_calls.push(ToolCall {
            id: "unknown-call".into(),
            name: "effect".into(),
            arguments: json!({"value":"must not run"}),
        });
        store.append_batch(&[call])?;
        let input = store.queue(&session.id, InputKind::Followup, &queued_text)?;
        store.idle_checkpoint()?;
        (
            session.clone(),
            chat_path(&store, &session.id)?,
            store.messages(&session.id)?,
            input,
        )
    };
    // A crash fixture at the durable dispatch boundary: no complete result was
    // stored. This avoids performing or interrupting any real external effect.
    let conn = Connection::open(&chat)?;
    let run = json!({"id":"crashed-run","session_id":session.id,"model":"synthetic","status":"running","text":null,"error":null,"started_at":DATE,"ended_at":null,"usage":null});
    conn.execute(
        "INSERT INTO runs(id,session_id,status,data) VALUES('crashed-run',?1,'running',?2)",
        params![session.id, run.to_string()],
    )?;
    conn.execute("INSERT INTO effects(id,session_id,run_id,call_id,state,detail) VALUES('unknown-effect',?1,'crashed-run','unknown-call','dispatched',?2)", params![session.id, json!({"id":"unknown-call","name":"effect","arguments":{"value":"must not run"}}).to_string()])?;
    conn.execute("INSERT INTO approvals(id,session_id,run_id,call_id,tool,arguments,state,created_at) VALUES('pending-approval',?1,'crashed-run','approval-call','effect',?2,'pending',?3)", params![session.id, json!({"value":"exact approval arguments 猫"}).to_string(), DATE])?;
    conn.execute(
        "INSERT INTO approval_rules(session_id,tool) VALUES(?1,'effect')",
        [&session.id],
    )?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(conn);
    std::fs::remove_file(directory.path().join("serving.db"))?;
    let store = Store::open_data_dir(directory.path())?;
    let recovered = store.messages(&session.id)?;
    assert_eq!(&recovered[..original.len()], original.as_slice());
    assert_eq!(recovered.len(), original.len() + 1);
    assert_eq!(
        recovered.last().unwrap().tool_call_id.as_deref(),
        Some("unknown-call")
    );
    assert!(recovered.last().unwrap().is_error);
    assert!(recovered.last().unwrap().text().contains("outcome unknown"));
    assert_eq!(
        serde_json::to_vec(&store.queued_inputs(&session.id)?[0])?,
        serde_json::to_vec(&input)?
    );
    assert_eq!(store.queued_inputs(&session.id)?[0].text(), queued_text);
    assert_eq!(store.run("crashed-run")?.status, "interrupted");
    let effects = store.pending_effects(&session.id)?;
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0]["state"], "unknown");
    assert_eq!(
        effects[0]["call"]["arguments"],
        json!({"value":"must not run"})
    );
    store.flush_serving()?;
    let approval_path = if rows(&chat, "approvals")? == 0 {
        directory.path().join("serving.db")
    } else {
        chat.clone()
    };
    let conn = Connection::open(approval_path)?;
    let (approval_state, reason, arguments): (String, String, String) = conn.query_row(
        "SELECT state,reason,arguments FROM approvals WHERE id='pending-approval'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(approval_state, "expired");
    assert_eq!(reason, "restart");
    assert_eq!(
        serde_json::from_str::<Value>(&arguments)?,
        json!({"value":"exact approval arguments 猫"})
    );
    assert_eq!(rows(&chat, "approval_rules")?, 1);
    drop(conn);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(Effect(calls.clone())))?;
    let agent = Harness::new(
        store.clone(),
        Arc::new(ReusedCall),
        tools,
        HarnessConfig::default(),
    );
    let run = agent.resume(&session.id, RunOptions::default()).await?;
    assert_eq!(run.status, "failed");
    assert!(run.error.as_deref().unwrap().contains("reused"));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let resumed = store.messages(&session.id)?;
    assert_eq!(&resumed[..recovered.len()], recovered.as_slice());
    assert_eq!(resumed.len(), recovered.len() + 1);
    assert_eq!(resumed.last().unwrap().role, Role::User);
    assert_eq!(resumed.last().unwrap().text(), queued_text);
    assert!(
        store
            .queued_inputs(&session.id)?
            .iter()
            .all(|input| input.state != "pending")
    );
    assert_eq!(store.pending_effects(&session.id)?[0]["state"], "unknown");
    Ok(())
}
