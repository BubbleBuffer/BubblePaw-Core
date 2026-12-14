use bubblepaw_core::{CancellationToken, ModelRequest, Provider};
use bubblepaw_runner::{
    config::{EffectiveConfig, LoadOptions, ProviderSettings},
    provider::{ChatCompletionsProvider, ProviderRegistry, ScriptedProvider},
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[test]
fn llama_server_chat_config_accepts_default_url_without_a_key() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("config.toml");
    std::fs::write(&file, "[model]\nmain = \"llama/local\"\n[providers.llama]\nkind = \"chat-completions\"\nbase_url = \"http://127.0.0.1:8080/v1\"\nreasoning = {}\n").unwrap();
    let cfg = EffectiveConfig::load(LoadOptions {
        workspace: root.path().to_path_buf(),
        home: None,
        custom_file: Some(file),
        env: vec![],
        cli: vec![],
    })
    .unwrap();
    let mut settings = cfg.settings().unwrap();
    settings.storage.data_dir = root.path().join("data");
    let remote: ProviderSettings =
        toml::from_str("kind='chat-completions'\nbase_url='https://example.com/v1'").unwrap();
    remote.validate("remote").unwrap();
    settings.providers.insert("remote".into(), remote);
    settings.validate_provider_setup().unwrap();
    assert!(settings.providers["llama"].key_env.is_none());
    let mut reg = ProviderRegistry::new("demo", Arc::new(ScriptedProvider::demo(false)));
    settings
        .register_providers_with_env(&mut reg, &|_| None)
        .unwrap();
    assert!(reg.get("llama").is_some() && reg.get("remote").is_none());
}

#[tokio::test]
async fn keyless_chat_sends_no_authorization_to_local_fake() {
    use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
    let seen = Arc::new(AtomicBool::new(false));
    let app = Router::new().route("/v1/chat/completions", post(|State(s): State<Arc<AtomicBool>>, h: HeaderMap| async move {
        assert!(!h.contains_key("authorization"));
        s.store(true, Ordering::SeqCst);
        Json(serde_json::json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}))
    })).with_state(seen.clone());
    let (base, srv) = crate::serve(app).await;
    let prov = ChatCompletionsProvider::without_key(format!("{base}/v1")).unwrap();
    let req = ModelRequest {
        model: "local".into(),
        system_prompt: "Test".into(),
        ..Default::default()
    };
    let resp = prov
        .generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap();
    srv.abort();
    assert!(resp.text == "ok" && seen.load(Ordering::SeqCst));
    assert!(ChatCompletionsProvider::without_key("https://example.com/v1").is_err());
}
