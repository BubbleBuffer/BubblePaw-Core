use super::*;
use bubblepaw_core::ToolCall;

#[tokio::test]
async fn legacy_view_serves_its_frozen_system_prompt_and_prefix_unchanged() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::in_memory()?;
    let session = store.create_session("frozen inventory")?.id;
    let repl = Arc::new(crate::codemode::CodeMode::new(
        directory.path().to_owned(),
        Arc::new(crate::artifacts::ArtifactStore::new(
            directory.path(),
            directory.path().join("artifacts"),
        )?),
    )?);
    let notes = Arc::new(RuntimeNotes::without_processes(repl));
    let models = Arc::new(HttpEpisodeModels::from_registry(
        EpisodeModelConfig::default(),
        Arc::new(ProviderRegistry::new(
            "mock",
            Arc::new(crate::provider::ScriptedProvider::new("unused")),
        )),
        None,
    )?);
    let context = LcmContext::new(
        store.clone(),
        Arc::new(crate::provider::ScriptedProvider::new("unused")),
        models,
        SummaryConfig::default(),
        Some(notes as _),
    )?
    .with_auto_summarize(false);
    assert!(!has_inventory(
        &built_after_prepare(
            &context,
            Arc::new(crate::provider::ScriptedProvider::new("unused")),
            &store,
            &session,
        )
        .await?,
    ));
    let mut old = Message::new(
        &session,
        Role::User,
        "[host notice]\nCurrent volatile runtime facts: stale heap".into(),
    );
    old.origin = Some(bubblepaw_core::MessageOrigin::Generated);
    old.created_at = "2099-01-01T00:00:00Z".into();
    let mut assistant = Message::new(&session, Role::Assistant, String::new());
    assistant.tool_calls.push(ToolCall {
        id: "call".into(),
        name: "read".into(),
        arguments: json!({"path":"a"}),
    });
    let mut result = Message::new(&session, Role::Tool, "complete result".into());
    result.tool_call_id = Some("call".into());
    let history = vec![old.clone(), assistant.clone(), result.clone()];
    store.append_batch(&history)?;
    // A legacy view with frozen system prompt, inventory and lookup in its prefix.
    let mut inventory = Message::new(
        &session,
        Role::User,
        "[host notice]\nCurrent volatile runtime facts: frozen".into(),
    );
    inventory.origin = Some(bubblepaw_core::MessageOrigin::Generated);
    let lookup = Message::new(&session, Role::System, HISTORY_RETRIEVAL_INSTRUCTION.into());
    let view = ContextView {
        session_id: session.clone(),
        system_prompt: "stable system".into(),
        frontier: None,
        prefix: vec![lookup, inventory],
        masked_tool_output_ids: vec![],
        clipped_tool_call_ids: vec![],
        created_at: now(),
        threshold: 100000,
        budget: 50000,
        tokens: 0,
        blocks: Vec::new(),
        blocks_estimated: false,
    };
    store.save_context_view(&view)?;
    let mut later = old.clone();
    later.id = id();
    later.created_at = "1900-01-01T00:00:00Z".into();
    later.content = bubblepaw_core::text_blocks(
        "[host notice]\nCurrent volatile runtime facts: newer inventory",
    );
    let mut extended = history.clone();
    extended.push(later.clone());
    let mut expected = view.prefix.clone();
    expected.extend([old, assistant, result, later]);
    let request = ModelRequest {
        system_prompt: "current system".into(),
        messages: extended,
        ..Default::default()
    };
    let (_, frozen) = prepare_main(
        &context,
        Arc::new(crate::provider::ScriptedProvider::new("unused")),
        &session,
        request,
    )
    .await?;
    assert_eq!(frozen.request.system_prompt, "stable system");
    assert_eq!(frozen.request.messages, expected);
    assert_eq!(
        store.messages(&session)?,
        history,
        "canonical notices are retained intact"
    );
    let (state, hooked) = prepare_main(
        &context,
        Arc::new(crate::provider::ScriptedProvider::new("unused")),
        &session,
        ModelRequest {
            messages: store.messages(&session)?,
            ..Default::default()
        },
    )
    .await?;
    let cold = context.cold_message_indexes(&session, &hooked.request)?;
    let mut placed = hooked.request.clone();
    state.place_cold_notes(&mut placed, &session, "root", &cold);
    assert_eq!(
        placed.messages.len(),
        hooked.request.messages.len(),
        "legacy prefix keeps its lookup"
    );
    assert!(has_inventory(
        &built_after_prepare(
            &context,
            Arc::new(crate::provider::ScriptedProvider::new("unused")),
            &store,
            &session,
        )
        .await?,
    ));
    Ok(())
}
