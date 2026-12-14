//! Scripted real-tool acceptance of historical todo and pending-question forks.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ExecutionMode, Harness, HarnessConfig, ModelRequest, ModelResponse,
    Provider, Role, RunOptions, Store, StreamCallback, ToolContext, ToolRegistry,
};
use bubblepaw_runner::{
    artifacts::ArtifactStore, codemode::CodeMode, question::QuestionTools, rewind::rewind_session,
    todo, tools::WorkspaceTools,
};
use serde_json::{Value, json};
use std::{fs, sync::Arc, time::Duration};

struct NoModel;
#[async_trait]
impl Provider for NoModel {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        panic!("script must not call provider")
    }
}

async fn script(h: &Harness, sid: &str, code: &str) -> Result<()> {
    let opts = RunOptions {
        script: Some(code.into()),
        ..Default::default()
    };
    assert!(h.prompt(sid, "f", opts).await?.error.is_none());
    Ok(())
}

fn todos(s: &Store, sid: &str) -> Result<Value> {
    Ok(serde_json::to_value(todo::list(s, sid)?)?)
}

#[tokio::test]
async fn rewind_uses_target_todo_and_omits_ended_question_waiter_after_reopen() -> Result<()> {
    let (root, data) = (tempfile::tempdir()?, tempfile::tempdir()?);
    fs::write(root.path().join("a"), "original\n")?;
    let a = json!([{"text":"A","status":"pending"}]);
    let b = json!([{"text":"B","status":"done"}]);
    let (source, fork, pending) = {
        let store = Store::open_data_dir(data.path())?;
        let source = store.create_session("src")?.id;
        let qs = Arc::new(QuestionTools::new(store.clone(), Arc::default(), true));
        let mut tools = ToolRegistry::new();
        todo::register(&mut tools, store.clone())?;
        qs.register(&mut tools)?;
        WorkspaceTools::new(root.path())?.register(&mut tools, false, &store)?;
        let q_tool = tools.get("question").unwrap();
        let art = Arc::new(ArtifactStore::new(
            root.path(),
            data.path().join("artifacts"),
        )?);
        let repl = Arc::new(CodeMode::new(root.path().into(), art)?);
        repl.register(&mut tools, &store)?;
        let cfg = HarnessConfig {
            execution_mode: ExecutionMode::Js,
            ..Default::default()
        };
        let h = Harness::new(store.clone(), Arc::new(NoModel), tools, cfg);

        script(
            &h,
            &source,
            &format!("await tools.todo({{items:{a}}}); return 'ok';"),
        )
        .await?;
        let edit = json!({"path":"a","old_string":"original","new_string":"changed"});
        script(
            &h,
            &source,
            &format!("await tools.todo({{items:{b}}}); await tools.edit({edit}); return 'c';"),
        )
        .await?;
        let msgs = store.messages(&source)?;
        let changed_user = msgs
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .unwrap()
            .id
            .clone();
        let changed_res = msgs.last().unwrap().id.clone();

        let ctx = ToolContext {
            session_id: source.clone(),
            run_id: "q".into(),
            invocation_id: "q".into(),
            cancellation: CancellationToken::new(),
            extensions: Default::default(),
        };
        let waiter = tokio::spawn(async move { q_tool.invoke(ctx, json!({"text":"Keep?"})).await });
        let pending = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(q) = qs.pending(&source)? {
                    return Ok::<_, anyhow::Error>(q);
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        waiter.abort();
        assert!(
            waiter.await.unwrap_err().is_cancelled()
                && qs.pending(&source)? == Some(pending.clone())
        );

        let err = rewind_session(&store, root.path(), &source, &changed_res).unwrap_err();
        assert!(format!("{err:#}").contains("only the last message can be rewound"));
        let before = rewind_session(&store, root.path(), &source, &changed_user)?;
        let f_id = before.session_id.clone();
        assert!(
            before.conflicts.is_empty() && before.restored == ["a"] && todos(&store, &f_id)? == a
        );
        assert!(
            qs.pending(&f_id)?.is_none()
                && fs::read_to_string(root.path().join("a"))? == "original\n"
        );
        script(&h, &f_id, "await tools.todo({items:[]}); return 'cleared';").await?;
        repl.shutdown().await;
        h.shutdown(Duration::from_secs(2)).await?;
        (source, f_id, pending)
    };
    let store = Store::open_data_dir(data.path())?;
    let qs = QuestionTools::new(store.clone(), Arc::default(), true);
    assert!(todos(&store, &source)? == b && qs.pending(&source)? == Some(pending));
    assert!(qs.pending(&fork)?.is_none() && store.host_state(&fork, "question")?.is_none());
    assert_eq!(fs::read_to_string(root.path().join("a"))?, "original\n");
    Ok(())
}
