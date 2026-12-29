use crate::test_support::assert_budget;
use bubblepaw_core::{
    ContextEpisode, ContextSubjectChapter, Message, Role, Store, SubjectChapterStatus, ToolCall,
    ToolRegistry,
};
use bubblepaw_runner::tools::register_history_tools;
use serde_json::{Value, json};

struct Fixture {
    _root: tempfile::TempDir,
    store: Store,
    session: String,
    registry: ToolRegistry,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().join("history.sqlite")).unwrap();
        let session = store.create_session("history").unwrap().id;
        let mut registry = ToolRegistry::new();
        register_history_tools(&mut registry, store.clone()).unwrap();
        Self {
            _root: root,
            store,
            session,
            registry,
        }
    }
    fn msg(&self, text: &str) -> Message {
        let m = Message {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: self.session.clone(),
            role: Role::User,
            content: bubblepaw_core::text_blocks(text),
            tool_calls: vec![],
            tool_call_id: None,
            created_at: "2026-10-06T00:00:00Z".into(),
            ..Default::default()
        };
        self.store.append_batch(std::slice::from_ref(&m)).unwrap();
        m
    }
    fn episode(&self, ord: usize, messages: &[Message], title: &str, summary: &str) -> String {
        let cid = format!("{}:c:{}", self.session, ord);
        let id = format!("{}:e:{}", self.session, ord);
        let chapter = ContextSubjectChapter {
            id: cid.clone(),
            session_id: self.session.clone(),
            ordinal: ord,
            first_episode_ordinal: ord,
            last_episode_ordinal: ord,
            status: SubjectChapterStatus::Closed,
            description: Some("D".into()),
            summary: Some("L".into()),
            related_ids: vec![],
            related_evidence: vec![],
            decisions: None,
            sections: None,
            model: Some("f".into()),
            usage: None,
            reasoning: None,
        };
        let episode = ContextEpisode {
            id: id.clone(),
            session_id: self.session.clone(),
            ordinal: ord,
            first_message_id: messages[0].id.clone(),
            last_message_id: messages.last().unwrap().id.clone(),
            source_tokens: 32000,
            cap: 2000,
            origin_request_id: None,
            title: title.into(),
            summary: summary.into(),
            model: "f".into(),
            usage: None,
            reasoning: None,
            created_at: messages.last().unwrap().created_at.clone(),
            chapter_id: cid,
        };
        let conn =
            rusqlite::Connection::open(self.store.chat_path(&self.session).unwrap().unwrap())
                .unwrap();
        let seq = |message_id: &str| {
            conn.query_row(
                "SELECT seq FROM messages WHERE session_id=?1 AND message_id=?2",
                rusqlite::params![self.session.as_str(), message_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let first_seq = seq(&episode.first_message_id);
        let last_seq = seq(&episode.last_message_id);
        conn.execute(
            "INSERT INTO context_subject_chapters(id,session_id,ordinal,first_episode_ordinal,last_episode_ordinal,status,data) VALUES(?1,?2,?3,?4,?5,'closed',?6)",
            rusqlite::params![
                chapter.id,
                chapter.session_id,
                ord as i64,
                ord as i64,
                ord as i64,
                serde_json::to_string(&chapter).unwrap()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO context_episodes(id,session_id,ordinal,first_message_seq,last_message_seq,chapter_id,data) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            rusqlite::params![
                episode.id,
                episode.session_id,
                ord as i64,
                first_seq,
                last_seq,
                episode.chapter_id,
                serde_json::to_string(&episode).unwrap()
            ],
        )
        .unwrap();
        id
    }
    async fn call(&self, name: &str, input: Value) -> Value {
        let r = self
            .registry
            .get_host(name)
            .unwrap()
            .invoke(crate::test_support::ctx(&self.session), input)
            .await
            .unwrap();
        assert!(!r.is_error && !r.pending);
        assert_budget(&r.body(), 9_000);
        serde_json::from_str(&r.body()).unwrap()
    }
    async fn err(&self, name: &str, input: Value) -> String {
        self.registry
            .get_host(name)
            .unwrap()
            .invoke(crate::test_support::ctx(&self.session), input)
            .await
            .unwrap_err()
            .to_string()
    }
    async fn search(&self, input: Value) -> Value {
        self.call("history_search", input).await
    }
}

#[tokio::test]
async fn excerpt_centers_closest_words_and_strips_quotes() {
    let long = format!(
        "a first line\n{}\nFor a post the previous one is the older.",
        "x".repeat(400)
    );
    let cases = [
        (
            "For a post the previous one is the older",
            long.as_str(),
            "For a post the previous one is the older.",
        ),
        (
            "\"previous\" 'older' `note`",
            "The previous older note is here.",
            "previous older note",
        ),
        ("older ...", "The older note.", "older note"),
    ];
    for (query, text, expected) in cases {
        let f = Fixture::new();
        f.msg(text);
        let result = f.search(json!({"query": query})).await;
        let snippet = result["matches"][0]["snippet"].as_str().unwrap();
        assert!(snippet.contains(expected), "{query}: {snippet}");
        assert!(snippet.chars().count() <= 300);
    }
}

#[tokio::test]
async fn search_returns_newest_first_and_limit_cuts_oldest() {
    let f = Fixture::new();
    for i in 0..5 {
        f.msg(&format!("needle {i}"));
    }
    let result = f.search(json!({"query": "needle", "limit": 2})).await;
    let matches = result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0]["index"], 4);
    assert_eq!(matches[1]["index"], 3);
    assert_eq!(result["more"], true);
}

#[tokio::test]
async fn search_returns_summaries_and_filters_them_by_range() {
    let f = Fixture::new();
    let early: Vec<_> = (0..2).map(|_| f.msg("plain early message")).collect();
    let ep1 = f.episode(1, &early, "Early episode", "secretfact early only");
    let late: Vec<_> = (0..2).map(|_| f.msg("plain late message")).collect();
    let ep2 = f.episode(2, &late, "Late episode", "secretfact later");
    let result = f.search(json!({"query": "secretfact"})).await;
    assert!(result["matches"].as_array().unwrap().is_empty());
    let summaries = result["summaries"].as_array().unwrap();
    assert_eq!(summaries.len(), 2);
    assert!(summaries[0]["id"] == ep2 && summaries[1]["id"] == ep1);
    assert_eq!(summaries[0]["episode"], 2);
    assert_eq!(summaries[1]["episode"], 1);
    assert!(summaries[1]["title"] == "Early episode");
    assert_eq!(summaries[1]["from"], 0);
    assert_eq!(summaries[1]["to"], 1);
    assert!(
        summaries[1]["snippet"]
            .as_str()
            .unwrap()
            .contains("secretfact early")
    );
    f.store
        .update_host_state(&f.session, "", "todo", |_| {
            Ok(json!([{"id":1,"text":"work","status":"done","from":2,"to":3}]))
        })
        .unwrap();
    let filtered = f.search(json!({"query": "secretfact", "task": 1})).await;
    let summaries = filtered["summaries"].as_array().unwrap();
    assert_eq!(summaries.len(), 1);
    assert!(summaries[0]["id"] == ep2);
    assert_eq!(summaries[0]["episode"], 2);
    let omitted = f.search(json!({"query": "early only", "task": 1})).await;
    assert!(omitted.get("summaries").is_none());
}

#[tokio::test]
async fn episode_number_forms_open_the_same_episode_as_its_id() {
    let f = Fixture::new();
    let first: Vec<_> = (0..2).map(|i| f.msg(&format!("first {i}"))).collect();
    let _first_id = f.episode(1, &first, "First", "one");
    let second: Vec<_> = (0..2).map(|i| f.msg(&format!("payload {i}"))).collect();
    let second_id = f.episode(2, &second, "Second", "two");
    let by_id = f.call("history_read", json!({"episode": second_id})).await;
    let indices: Vec<_> = by_id["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["index"].as_u64().unwrap())
        .collect();
    assert_eq!(indices, vec![2, 3]);
    for form in [json!(2), json!("2"), json!("E2")] {
        assert_eq!(
            f.call("history_read", json!({"episode": form.clone()}))
                .await,
            by_id
        );
        let search = f.search(json!({"query": "payload", "episode": form})).await;
        assert!(search.get("summaries").is_none());
        let matches = search["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 2);
        assert!(matches.iter().all(|m| m["episode"] == 2));
    }
    let error = f.err("history_read", json!({"episode": 3})).await;
    assert!(error.contains('1') && error.contains('2'), "{error}");
}

#[tokio::test]
async fn episode_read_returns_summary_before_messages() {
    let f = Fixture::new();
    let messages: Vec<_> = (0..2).map(|i| f.msg(&format!("detail {i}"))).collect();
    f.episode(1, &messages, "Title", "stored summary");
    let result = f.call("history_read", json!({"episode": 1})).await;
    assert_eq!(
        result["summary"],
        json!({"title": "Title", "text": "stored summary"})
    );
    assert_eq!(result["messages"].as_array().unwrap().len(), 2);
    assert_eq!(result["messages"][0]["index"], 0);
    assert!(result["note"].is_null());
}

#[tokio::test]
async fn oversized_summary_returns_alone_with_a_note_to_messages() {
    let f = Fixture::new();
    let messages: Vec<_> = (0..2).map(|i| f.msg(&format!("m{i}"))).collect();
    let summary = " ".repeat(61_300);
    f.episode(1, &messages, "Ep 1", &summary);
    let result = f.call("history_read", json!({"episode": 1})).await;
    assert_eq!(result["summary"]["title"], "Ep 1");
    assert_eq!(
        result["summary"]["text"].as_str().unwrap().chars().count(),
        61_300
    );
    assert!(result["messages"].as_array().unwrap().is_empty());
    assert_eq!(result["next"], 0);
    assert!(
        result["note"]
            .as_str()
            .unwrap()
            .contains("messages begin at index 0")
    );
}

#[tokio::test]
async fn view_frontier_skips_visible_messages_but_not_summarized_ones() {
    let f = Fixture::new();
    let early: Vec<_> = (0..2).map(|_| f.msg("shared token")).collect();
    f.episode(1, &early, "Early", "remembered token");
    let frontier = f.store.message_seq(&f.session, &early[1].id).unwrap();
    let late: Vec<_> = (0..2).map(|_| f.msg("shared token late")).collect();
    f.episode(2, &late, "Late", "stored token");
    f.store
        .save_context_view(&bubblepaw_core::ContextView {
            session_id: f.session.clone(),
            frontier: Some(frontier),
            system_prompt: String::new(),
            prefix: Vec::new(),
            masked_tool_output_ids: Vec::new(),
            clipped_tool_call_ids: Vec::new(),
            created_at: "2026-10-06T00:00:00Z".into(),
            threshold: 1,
            budget: 1,
            tokens: 0,
            blocks: Vec::new(),
            blocks_estimated: true,
        })
        .unwrap();
    let result = f.search(json!({"query": "shared token"})).await;
    let indices: Vec<_> = result["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["index"].as_u64().unwrap())
        .collect();
    assert_eq!(indices, vec![1, 0]);
    assert!(
        result["matches"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["episode"] == 1)
    );
    assert_eq!(
        result["not_searched"],
        "messages 2 and later are still in your context"
    );
    let selected = f
        .search(json!({"query": "shared token", "episode": 2}))
        .await;
    let indices: Vec<_> = selected["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["index"].as_u64().unwrap())
        .collect();
    assert_eq!(indices, vec![3, 2]);
    assert!(selected.get("not_searched").is_none());
    let summaries = f.search(json!({"query": "stored token"})).await;
    assert_eq!(summaries["summaries"][0]["episode"], 2);
}

#[tokio::test]
async fn excerpt_centers_on_the_rarest_word() {
    let f = Fixture::new();
    f.msg(&format!("{}rareword", "common ".repeat(200)));
    let result = f.search(json!({"query": "common rareword"})).await;
    let snippet = result["matches"][0]["snippet"].as_str().unwrap();
    assert!(snippet.contains("rareword"), "{snippet}");
}

#[tokio::test]
async fn earlier_searches_are_not_found() {
    let f = Fixture::new();
    let found = f.msg("the needle");
    let call = Message {
        id: "earlier-search".into(),
        role: Role::Assistant,
        content: vec![],
        tool_calls: vec![ToolCall {
            id: "search-call".into(),
            name: "history_search".into(),
            arguments: json!({"query": "needle"}),
        }],
        ..found.clone()
    };
    let result = Message {
        id: "earlier-result".into(),
        role: Role::Tool,
        content: bubblepaw_core::text_blocks("1 match: the needle"),
        tool_call_id: Some("search-call".into()),
        ..found
    };
    f.store.append_batch(&[call, result]).unwrap();
    let matches = f.search(json!({"query": "needle"})).await["matches"].clone();
    assert_eq!(matches.as_array().unwrap().len(), 1);
    assert_eq!(matches[0]["index"], 0);
}

#[tokio::test]
async fn a_full_result_keeps_both_summaries_and_messages() {
    let f = Fixture::new();
    let long = format!("needle {}", "漢".repeat(400));
    for ordinal in 1..=20 {
        let message = f.msg(&long);
        f.episode(ordinal, &[message], "Part", &long);
    }
    let result = f.search(json!({"query": "needle"})).await;
    assert_eq!(result["matches"][0]["index"], 19);
    assert_eq!(result["summaries"][0]["from"], 19);
    assert_eq!(result["more"], true);
}

#[tokio::test]
async fn read_accepts_message_numbers_and_resolves_combinations() {
    let f = Fixture::new();
    let zero = Message {
        id: "1".into(),
        session_id: f.session.clone(),
        role: Role::Assistant,
        content: bubblepaw_core::text_blocks("zero"),
        tool_calls: vec![ToolCall {
            id: "call-x".into(),
            name: "js".into(),
            arguments: json!({}),
        }],
        ..Default::default()
    };
    f.store.append_batch(std::slice::from_ref(&zero)).unwrap();
    let ep = f.episode(1, &[f.msg("one"), f.msg("two")], "Title", "summary");
    let ch = format!("{}:c:1", f.session);
    f.msg("three");
    f.msg("abc😀");
    f.store
        .update_host_state(&f.session, "", "todo", |_| {
            Ok(json!([{"id":1,"text":"work","status":"done","from":2,"to":3}]))
        })
        .unwrap();
    const NUMBER: &str = "message_id must be the ID or the number of a message in this session";
    const FROM: &str = "from is required unless chapter, episode or task is supplied";
    enum E {
        I(Vec<u64>),
        T(&'static str),
        R(&'static str),
    }
    let cases = vec![
        (json!({"message_id": "1"}), E::I(vec![0])),
        (json!({"message_id": 1}), E::I(vec![1])),
        (json!({"message_id": "3"}), E::I(vec![3])),
        (json!({"message_id": 5}), E::R(NUMBER)),
        (json!({"message_id": "9"}), E::R(NUMBER)),
        (
            json!({"message_id": 1, "count": 2, "from": 4, "chapter": ch, "episode": ep, "task": 1}),
            E::I(vec![1, 2]),
        ),
        (
            json!({"message_id": 1, "from": 4, "chapter": ch, "episode": ep, "task": 1}),
            E::I(vec![1]),
        ),
        (
            json!({"message_id": 1, "tool_call_id": "call-x"}),
            E::I(vec![1]),
        ),
        (
            json!({"message_id": 99, "tool_call_id": "call-x"}),
            E::I(vec![0]),
        ),
        (
            json!({"message_id": 1, "tool_call_id": "missing"}),
            E::I(vec![1]),
        ),
        (
            json!({"tool_call_id": "call-x", "count": 2, "from": 4, "chapter": ch}),
            E::I(vec![0]),
        ),
        (json!({"from": 4, "offset": 2}), E::T("c😀")),
        (json!({"offset": 0}), E::R(FROM)),
        (json!({"chapter": ch, "offset": 0}), E::I(vec![1, 2])),
        (json!({"from": 3, "chapter": ch}), E::I(vec![3, 4])),
        (json!({"from": 4, "task": 1}), E::I(vec![4])),
        (
            json!({"message_id": null, "tool_call_id": "", "from": 1, "count": 2}),
            E::I(vec![1, 2]),
        ),
        (json!({"from": 1, "offset": ""}), E::I(vec![1, 2, 3, 4])),
    ];
    for (input, expect) in cases {
        match expect {
            E::R(text) => {
                let error = f.err("history_read", input.clone()).await;
                assert!(error.contains(text), "{input}: {error}");
            }
            E::I(want) => {
                let result = f.call("history_read", input.clone()).await;
                let got: Vec<_> = result["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|message| message["index"].as_u64().unwrap())
                    .collect();
                assert_eq!(got, want, "{input}");
            }
            E::T(text) => {
                let result = f.call("history_read", input.clone()).await;
                assert_eq!(result["messages"][0]["text"], text, "{input}");
            }
        }
    }
}
