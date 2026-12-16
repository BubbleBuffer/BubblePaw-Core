//! Accepted disk reloads reach existing context consumers without rebuilding them.
use super::*;
use crate::{
    config::{EffectiveConfig, LoadOptions},
    provider::LiveProviderConfig,
};

#[tokio::test]
async fn reload_changes_threshold_auto_and_model_window_but_retains_lcm() -> Result<()> {
    let root = tempfile::tempdir()?;
    let file = root.path().join("config.toml");
    let write = |model: &str, controls: &str| -> Result<()> {
        std::fs::write(
            &file,
            format!("[model]\nmain='codex/{model}'\n[context]\n{controls}"),
        )?;
        Ok(())
    };
    std::fs::write(
        root.path().join("models_cache.json"),
        json!({"models":[
            {"slug":"first","context_window":120000},
            {"slug":"second","context_window":180000}
        ]})
        .to_string(),
    )?;
    std::fs::write(
        root.path().join("auth.json"),
        json!({"tokens":{"access_token":"synthetic","account_id":"fixture"}}).to_string(),
    )?;
    write("first", "compact_threshold_tokens=200000\n")?;
    let effective = EffectiveConfig::load(LoadOptions {
        workspace: root.path().into(),
        home: None,
        custom_file: Some(file.clone()),
        env: vec![(
            "CODEX_HOME".into(),
            root.path().to_string_lossy().into_owned(),
        )],
        cli: Vec::new(),
    })?;
    let live = Arc::new(LiveProviderConfig::new(effective)?);
    let store = Store::in_memory()?;
    let session = store.create_session("live context")?.id;
    let models = Arc::new(HttpEpisodeModels::from_live(
        EpisodeModelConfig::default(),
        live.clone(),
        None,
    )?);
    let context = crate::with_live_config(
        LcmContext::new(store, live.clone(), models, SummaryConfig::default(), None)?,
        live.clone(),
    );
    assert_eq!(
        context
            .config_for(&session, &live.main_model())
            .context_window,
        Some(120000)
    );
    assert_eq!(
        context.config_for(&session, &live.main_model()).threshold(),
        104000
    );
    write(
        "second",
        "compact_threshold_tokens=150000\nauto_summarize=false\n[context.lcm]\noutput_reserve_tokens=30000\n",
    )?;
    live.reload()?;
    let config = context.config_for(&session, &live.main_model());
    assert_eq!(live.main_model(), "codex/second");
    assert_eq!(config.context_window, Some(180000));
    assert_eq!(config.threshold(), 134000);
    assert_eq!(config.lcm.output_reserve_tokens, 16000);
    assert!(!context.automatic());
    let request = ModelRequest {
        model: live.main_model(),
        messages: vec![Message::new(&session, Role::User, "x ".repeat(200000))],
        ..Default::default()
    };
    // Automatic admission is skipped with the ordinary history left intact, but
    // a request over the known window is refused instead of sent or summarized.
    let (_, prepared) = prepare_main(&context, live.clone(), &session, request.clone()).await?;
    assert_eq!(prepared.request.messages, request.messages);
    let error = context
        .validate_final_request(&session, &request, live.clone())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("180000") && error.contains("Compact the session manually"),
        "{error}"
    );
    let small = ModelRequest {
        messages: vec![Message::new(&session, Role::User, "x ".repeat(1000))],
        ..request.clone()
    };
    context.validate_final_request(&session, &small, live.clone())?;
    write(
        "second",
        "window_tokens=100000\ncompact_threshold_tokens=90000\nauto_summarize=true\n",
    )?;
    live.reload()?;
    let config = context.config_for(&session, &live.main_model());
    assert_eq!(config.context_window, Some(100000));
    assert_eq!(config.threshold(), 74000);
    assert!(context.automatic());
    assert!(
        context
            .validate_final_request(&session, &request, live.clone())
            .is_err()
    );
    // Removing an explicit window resumes metadata lookup for the current model.
    write("second", "compact_threshold_tokens=190000\n")?;
    live.reload()?;
    assert_eq!(
        context
            .config_for(&session, &live.main_model())
            .context_window,
        Some(180000)
    );
    Ok(())
}

#[test]
fn image_attachments_count_once_toward_the_estimate() -> Result<()> {
    use crate::images::{ImageRef, blocks_with_images};
    let provider: Arc<dyn Provider> = Arc::new(
        crate::provider::ChatCompletionsProvider::without_key("http://127.0.0.1:1")?,
    );
    let models = Arc::new(HttpEpisodeModels::from_registry(
        EpisodeModelConfig::default(),
        Arc::new(ProviderRegistry::new("mock", provider.clone())),
        None,
    )?);
    let context = LcmContext::new(
        Store::in_memory()?,
        provider,
        models,
        SummaryConfig::default(),
        None,
    )?;
    let image = |n: usize| ImageRef {
        id: format!("image-{n:064x}"),
        session_id: "s".into(),
        mime_type: "image/png".into(),
        bytes: 1000,
    };
    let tool = |call: &str, images: &[ImageRef]| {
        let mut message = Message::new("s", Role::Tool, String::new());
        message.content = blocks_with_images("ok".into(), images);
        message.tool_call_id = Some(call.into());
        message
    };
    let estimate = |messages| {
        context.estimated_tokens(&ModelRequest {
            model: "test".into(),
            messages,
            ..Default::default()
        })
    };
    let plain = estimate(vec![tool("a", &[])]);
    let two = estimate(vec![tool("a", &[image(1), image(2)])]);
    let repeated = estimate(vec![
        tool("a", &[image(1), image(2)]),
        tool("b", &[image(2)]),
    ]);
    assert!(two > plain + 8_000, "{plain} {two}");
    assert!(repeated - two < 1_000, "{two} {repeated}");
    Ok(())
}
