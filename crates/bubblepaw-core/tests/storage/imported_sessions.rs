//! Sessions imported by an earlier release keep working: only the import command is gone,
//! the stored summary and its provenance are still read.
use crate::support::stored_message;
use anyhow::Result;
use bubblepaw_core::{
    ContextEpisode, ContextSubjectChapter, ContextView, EpisodeBatch, Role, Store,
    SubjectChapterStatus,
};
use rusqlite::{Connection, params};
use serde_json::json;

const DATE: &str = "2026-10-12T00:00:00Z";
const SUMMARY: &str = "IMPORTED SUMMARY of the covered source transcript";

#[test]
fn imported_session_serves_summary_plus_tail_exports_provenance_and_compacts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("imported")?;
    let messages: Vec<_> = (0..6)
        .map(|i| {
            let role = if i % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            };
            stored_message(
                &session.id,
                &format!("m{i}"),
                role,
                &format!("raw message {i}"),
            )
        })
        .collect();
    store.append_batch(&messages)?;
    // The table and its rows are what the retired import command left behind.
    let derived = json!({"id":"d1","session_id":session.id,"source_line":9,"source_kind":"codex_compaction",
        "through_message_id":"m3","content":{"message":SUMMARY},"created_at":DATE,"origin":"codex"});
    let conn = Connection::open(store.chat_path(&session.id)?.unwrap())?;
    conn.execute_batch("CREATE TABLE imported_derived(id TEXT PRIMARY KEY,session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,source_line INTEGER NOT NULL,kind TEXT NOT NULL,boundary_seq INTEGER,data TEXT NOT NULL)")?;
    conn.execute(
        "INSERT INTO imported_derived VALUES('d1',?1,9,'codex_compaction',?2,?3)",
        params![
            session.id,
            store.message_seq(&session.id, "m3")?,
            derived.to_string()
        ],
    )?;
    drop(conn);

    let served = store.serving_messages(&session.id)?;
    assert_eq!(
        served.len(),
        3,
        "summary plus the two messages after the boundary"
    );
    assert_eq!(served[0].id, "import-summary:d1");
    assert!(served[0].text().contains(SUMMARY));
    assert_eq!(served[1].id, "m4");

    // A view embeds the summary by reference, and a native episode compacts the tail.
    let chapter = ContextSubjectChapter {
        id: "c1".into(),
        session_id: session.id.clone(),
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
    store.save_episode_batch(&EpisodeBatch {
        episode: ContextEpisode {
            id: "e1".into(),
            session_id: session.id.clone(),
            ordinal: 1,
            first_message_id: "m4".into(),
            last_message_id: "m5".into(),
            source_tokens: 10,
            cap: 100,
            origin_request_id: None,
            title: "tail".into(),
            summary: "native summary of the tail".into(),
            model: "fake".into(),
            usage: None,
            reasoning: None,
            created_at: DATE.into(),
            chapter_id: chapter.id.clone(),
        },
        decisions: vec![],
        open_chapter: chapter,
        closed_chapter: None,
        close_after_episode: None,
        expected_previous_coverage: store.episode_coverage_token(&session.id)?,
    })?;
    let captured = ContextView {
        session_id: session.id.clone(),
        frontier: Some(store.message_seq(&session.id, "m5")?),
        system_prompt: "frozen".into(),
        prefix: vec![served[0].clone()],
        masked_tool_output_ids: vec![],
        clipped_tool_call_ids: vec![],
        created_at: DATE.into(),
        threshold: 200,
        budget: 100,
        tokens: 20,
        blocks: Vec::new(),
        blocks_estimated: true,
    };
    store.save_context_view(&captured)?;
    store.flush_serving()?;
    let stored: String = Connection::open(dir.path().join("serving.db"))?.query_row(
        "SELECT data FROM context_views",
        [],
        |row| row.get(0),
    )?;
    assert!(!stored.contains(SUMMARY) && stored.contains("imported_derived"));
    assert_eq!(
        serde_json::to_vec(&store.context_view(&session.id)?.unwrap())?,
        serde_json::to_vec(&captured)?
    );

    let mut export = Vec::new();
    store.export_jsonl(&session.id, &mut export)?;
    let export = String::from_utf8(export)?;
    assert!(export.contains("\"kind\":\"import_derived\"") && export.contains(SUMMARY));
    Ok(())
}
