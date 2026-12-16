use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, MessageOrigin, ModelRequest, ModelResponse,
    Provider, Role, Store, StreamCallback, ToolContext, ToolRegistry, is_typed_user,
};
use bubblepaw_runner::agents::AgentTools;
use serde_json::json;
use std::sync::Arc;

struct ImmediateProvider;

#[async_trait]
impl Provider for ImmediateProvider {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: "completed".into(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn actual_child_spawn_marks_unwrapped_and_wrapped_prompts_as_child_task() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("archive.sqlite")).unwrap();
    let child = Harness::new(
        store.clone(),
        Arc::new(ImmediateProvider),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    let manager = AgentTools::new(store.clone(), child, None);
    let parent = store.create_session("parent").unwrap();
    let owner = ToolContext {
        session_id: parent.id,
        run_id: "parent-run".into(),
        invocation_id: "spawn-invocation".into(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    };
    for input in [
        json!({"task":"plain child"}),
        json!({"task":"wrapped child", "context":{"note":"supplied context"}}),
    ] {
        let started = manager.start(&owner, input.clone()).unwrap();
        let result = manager
            .wait(
                &owner.session_id,
                started["handle"].as_str().unwrap(),
                Some(2_000),
            )
            .await
            .unwrap();
        assert_eq!(result["status"], "completed");
        let history = store
            .messages(started["sessionId"].as_str().unwrap())
            .unwrap();
        let prompt = &history[0];
        assert_eq!(prompt.role, Role::User);
        assert_eq!(prompt.origin, Some(MessageOrigin::ChildTask));
        assert!(!is_typed_user(prompt));
        if input.get("context").is_some() {
            assert!(prompt.text().starts_with("Task:\nwrapped child"));
        } else {
            assert_eq!(prompt.text(), "plain child");
        }
    }
    manager.shutdown().await.unwrap();
}
