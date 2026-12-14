use crate::test_support::assert_budget;
use bubblepaw_core::{
    ContextChapter, ContextCheckpoint, ContextEpisode, ContextSubjectChapter, EpisodeBatch,
    Message, Role, RunOptions, Store, SubjectChapterStatus, ToolCall, ToolRegistry,
};
use bubblepaw_runner::tools::register_history_tools;
use serde_json::{Value, json};

struct Fixture {
    root: tempfile::TempDir,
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
            root,
            store,
            session,
            registry,
        }
    }
    fn insert(
        &self,
        sess: &str,
        role: Role,
        text: &str,
        calls: Vec<ToolCall>,
        link: Option<&str>,
    ) -> Message {
        let m = Message {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: sess.into(),
            role,
            content: bubblepaw_core::text_blocks(text),
            tool_calls: calls,
            tool_call_id: link.map(str::to_owned),
            created_at: "2026-10-06T00:00:00Z".into(),
            ..Default::default()
        };
        self.store.append_batch(std::slice::from_ref(&m)).unwrap();
        m
    }
    fn msg(&self, text: &str) -> Message {
        self.insert(&self.session, Role::User, text, vec![], None)
    }
    fn chapter(&self, ord: usize, first: &Message, last: &Message, title: &str) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let c = ContextChapter {
            id: id.clone(),
            session_id: self.session.clone(),
            ordinal: ord,
            first_message_id: first.id.clone(),
            last_message_id: last.id.clone(),
            title: title.into(),
            summary: "L".into(),
            model: "s".into(),
            usage: None,
            created_at: first.created_at.clone(),
        };
        self.store.save_context_chapter(&c).unwrap();
        id
    }
    fn batch(&self, sess: &str, ord: usize, r: &[Message], ch: usize) -> EpisodeBatch {
        let cid = format!("{sess}:s:{ch}");
        let open = ContextSubjectChapter {
            id: cid.clone(),
            session_id: sess.into(),
            ordinal: ch,
            first_episode_ordinal: ord,
            last_episode_ordinal: ord,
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
        let close = Some(ContextSubjectChapter {
            status: SubjectChapterStatus::Closed,
            description: Some("D".into()),
            summary: Some("L".into()),
            model: Some("f".into()),
            ..open.clone()
        });
        let ep = ContextEpisode {
            id: format!("{sess}:e:{ord}"),
            session_id: sess.into(),
            ordinal: ord,
            first_message_id: r[0].id.clone(),
            last_message_id: r.last().unwrap().id.clone(),
            source_tokens: 32000,
            cap: 2000,
            origin_request_id: None,
            title: format!("Ep {ord}"),
            summary: "L".into(),
            model: "f".into(),
            usage: None,
            reasoning: None,
            created_at: r.last().unwrap().created_at.clone(),
            chapter_id: cid,
        };
        EpisodeBatch {
            episode: ep,
            decisions: vec![],
            open_chapter: open,
            closed_chapter: None,
            close_after_episode: close,
            expected_previous_coverage: self.store.episode_coverage_token(sess).unwrap(),
        }
    }
    async fn c(&self, name: &str, input: Value) -> Value {
        self.call(&self.session, name, input).await
    }
    async fn call(&self, sess: &str, name: &str, input: Value) -> Value {
        let r = self
            .registry
            .get_host(name)
            .unwrap()
            .invoke(crate::test_support::ctx(sess), input)
            .await
            .unwrap();
        assert!(!r.is_error && !r.pending);
        assert_budget(&r.body(), 9_000);
        serde_json::from_str(&r.body()).unwrap()
    }
    async fn err(&self, sess: &str, name: &str, input: Value) -> String {
        self.registry
            .get_host(name)
            .unwrap()
            .invoke(crate::test_support::ctx(sess), input)
            .await
            .unwrap_err()
            .to_string()
    }
}

fn tc(id: &str, arguments: Value) -> Vec<ToolCall> {
    vec![ToolCall {
        id: id.into(),
        name: "js".into(),
        arguments,
    }]
}

#[tokio::test]
async fn episode_index_search_id_lookup_forks_and_js_readonly() {
    let f = Fixture::new();
    let legacy = f.msg("match legacy");
    let legacy_id = f.chapter(1, &legacy, &legacy, "Old");
    let h = [f.msg("match orig 0"), f.msg("match orig 1")];
    let b1 = f.batch(&f.session, 1, &h, 1);
    let (ch1, ep1) = (b1.open_chapter.id.clone(), b1.episode.id.clone());
    f.store.save_episode_batch(&b1).unwrap();
    f.msg("match tail");

    let before = f.store.storage_stats().unwrap().transaction_count;
    let idx = f.c("history_chapters", json!({})).await;
    let chs = idx["chapters"].as_array().unwrap();
    assert!(chs.len() == 2 && chs[0]["kind"] == "legacy");
    assert!(chs[1]["id"] == ch1 && chs[1]["status"] == "closed");

    let search = f.c("history_search", json!({"query":"match"})).await;
    let m = &search["matches"];
    assert!(
        m[0]["chapter_id"] == legacy_id
            && m[1]["episode_id"] == ep1
            && m[3]["chapter_id"].is_null()
    );
    assert!(
        f.err(&f.session, "history_read", json!({"episode":ep1,"from":0}))
            .await
            .contains("outside the requested")
    );
    let p2 = f
        .c("history_read", json!({"count":1,"episode":ep1,"from":2}))
        .await;
    assert_eq!(p2["messages"][0]["index"], 2);
    assert_eq!(f.store.storage_stats().unwrap().transaction_count, before);

    let args = json!({"code":"original-arg"});
    let call_msg = f.insert(
        &f.session,
        Role::Assistant,
        "orig asst",
        tc("orig-call", args.clone()),
        None,
    );
    let by_msg = f.c("history_read", json!({"message_id":call_msg.id})).await;
    let by_call = f
        .c("history_read", json!({"tool_call_id":"orig-call"}))
        .await;
    assert!(by_msg == by_call && by_msg["messages"][0]["tool_calls"][0]["arguments"] == args);

    let foreign = f.store.create_session("foreign").unwrap();
    let f_msg = f.insert(
        &foreign.id,
        Role::Assistant,
        "priv",
        tc("f-call", json!({})),
        None,
    );
    assert!(
        f.err(
            &f.session,
            "history_search",
            json!({"query":"x","chapter":ch1,"episode":ep1})
        )
        .await
        .contains("mutually exclusive")
            && f.err(&f.session, "history_read", json!({"message_id":f_msg.id}))
                .await
                .contains("calling session")
    );

    f.insert(&f.session, Role::Tool, "", vec![], Some("orig-call"));
    let fork = f.store.fork(&f.session, "fork").unwrap();
    for t in ["a", "b"] {
        f.insert(&f.session, Role::Assistant, t, tc("dup", json!({})), None);
    }
    assert!(
        f.err(&f.session, "history_read", json!({"tool_call_id":"dup"}))
            .await
            .contains("ambiguous")
    );
    let fork_msgs = f.store.messages(&fork.id).unwrap();
    assert_eq!(
        f.call(
            &fork.id,
            "history_read",
            json!({"message_id":fork_msgs[4].id})
        )
        .await["messages"][0]["text"],
        "orig asst"
    );
    assert!(
        !f.err(&fork.id, "history_read", json!({"episode":ep1}))
            .await
            .is_empty()
    );

    let mut reg = f.registry.read_only();
    let repl = crate::test_support::codemode(f.root.path(), &mut reg, &f.store);
    let code = "const ch=await tools.history_chapters({}); const fd=await tools.history_search({query:'orig asst'}); const pg=await tools.history_read({from:fd.matches[0].index,count:1}); text(JSON.stringify({t:pg.messages[0].text,c:ch.chapters.length}));";
    let h = crate::test_support::js_harness(
        f.store.clone(),
        crate::test_support::JsCells::new(false),
        reg,
    );
    assert_eq!(
        h.prompt(
            &f.session,
            json!({"code":code}).to_string(),
            RunOptions::default()
        )
        .await
        .unwrap()
        .status,
        "completed"
    );
    let text = f
        .store
        .outputs(&f.session, 10)
        .unwrap()
        .into_iter()
        .find_map(|o| o.output["text"].as_str().map(str::to_owned))
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({"t":"orig asst","c":2})
    );
    repl.shutdown().await;
}

#[tokio::test]
async fn search_order_legacy_cutoff_pagination_and_validation() {
    let f = Fixture::new();
    let first = f.msg("ExactIdentifier ÖMEGA");
    let call = ToolCall {
        id: "call-1".into(),
        name: "ignored".into(),
        arguments: json!({"project":"ExactIdentifier","choice":"ÖMEGA"}),
    };
    let second = f.insert(
        &f.session,
        Role::Assistant,
        "Other",
        vec![call.clone()],
        None,
    );
    f.chapter(1, &first, &second, "Original");
    let r1 = f
        .call(
            &f.session,
            "history_search",
            json!({"query":"  exactidentifier\tömega  "}),
        )
        .await;
    let rd = f
        .call(&f.session, "history_read", json!({"chapter":1,"count":50}))
        .await;
    assert!(
        r1["matches"].as_array().unwrap().len() == 2
            && rd["messages"][1]["tool_calls"] == json!([call])
    );

    let lf = Fixture::new();
    let (m0, m1) = (lf.msg("Legacy"), lf.msg("One"));
    let cp = ContextCheckpoint {
        id: "legacy".into(),
        session_id: lf.session.clone(),
        through_message_id: m0.id,
        model: "old".into(),
        summary: "Old".into(),
        files_touched: vec![],
        created_at: m0.created_at,
        usage: None,
    };
    lf.store.save_context_checkpoint(&cp).unwrap();
    let cid = lf.chapter(1, &m1, &m1, "First");
    let chapters = lf.call(&lf.session, "history_chapters", json!({})).await;
    assert!(chapters["legacy_cutoff"] == 0 && chapters["chapters"][0]["id"] == cid);

    let cancelled = crate::test_support::ctx(&f.session);
    cancelled.cancellation.cancel();
    assert!(
        f.registry
            .get_host("history_read")
            .unwrap()
            .invoke(cancelled, json!({"from":0}))
            .await
            .is_err()
    );

    let s = Fixture::new();
    for _ in 0..55 {
        s.msg(&format!("needle{}", "x".repeat(4500)));
    }
    let page = s
        .call(&s.session, "history_read", json!({"from":0,"count":100}))
        .await;
    let msgs = page["messages"].as_array().unwrap();
    assert!(
        !msgs.is_empty()
            && msgs.len() < 50
            && page["next"] == msgs.len()
            && msgs.iter().all(|e| e["truncated"] == true)
    );
    let m20 = s
        .call(&s.session, "history_search", json!({"query":"NEEDLE"}))
        .await;
    assert!(m20["matches"].as_array().unwrap().len() == 20 && m20["more"] == true);
}
