use super::*;

#[tokio::test]
async fn extension_wire_tools_and_deferred_js_match_execution_mode() {
    for mode in [ExecutionMode::Js, ExecutionMode::Native] {
        let root = tempfile::tempdir().unwrap();
        let store = Store::in_memory().unwrap();
        let sid = store.create_session("surface").unwrap().id;
        let art = Arc::new(ArtifactStore::new(root.path(), root.path().join("art")).unwrap());
        let repl = Arc::new(CodeMode::new(root.path().to_owned(), art).unwrap());
        let mut tools = ToolRegistry::new();
        tools.register_host(Arc::new(Named("echo"))).unwrap();
        repl.register(&mut tools, &store).unwrap();
        let prov = Arc::new(fake());
        prov.start().await.unwrap();
        let cfg = HarnessConfig {
            model: "code-model".into(),
            execution_mode: mode,
            ..Default::default()
        };
        let h = Harness::new(store.clone(), prov, tools, cfg);
        let exp: Vec<_> = h
            .effective_tool_definitions(&sid, &RunOptions::default())
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(
            exp.iter().any(|n| n == "echo"),
            mode == ExecutionMode::Native
        );
        assert_eq!(exp.iter().any(|n| n == "js"), mode == ExecutionMode::Js);
        let run = h
            .prompt(&sid, "text ready", RunOptions::default())
            .await
            .unwrap();
        assert_eq!(run.status, "completed");
        let msgs = store.messages(&sid).unwrap();
        let st = msgs
            .iter()
            .find(|m| m.role == Role::Assistant)
            .unwrap()
            .provider_state
            .as_ref()
            .unwrap();
        assert_eq!(st["tools"], json!(exp));
        repl.shutdown().await;
    }
}
