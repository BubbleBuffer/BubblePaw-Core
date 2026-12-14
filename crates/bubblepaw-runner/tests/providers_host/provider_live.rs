//! Live provider qualification; ordinary runs make no network calls.
use bubblepaw_core::{CancellationToken, ModelRequest, Provider};
use bubblepaw_runner::{
    config::{EffectiveConfig, LoadOptions},
    provider::build_provider_registry,
};

#[tokio::test]
#[ignore = "live: paid model calls"]
async fn live_provider_smoke_check() {
    let Ok(model) = std::env::var("BP_LIVE_MODEL") else {
        return;
    };
    let opts = LoadOptions {
        workspace: std::env::current_dir().unwrap(),
        home: None,
        custom_file: None,
        env: vec![],
        cli: vec![],
    };
    let mut cfg = EffectiveConfig::load(opts).unwrap().settings().unwrap();
    cfg.main_model = model;
    let reg = build_provider_registry(&cfg).unwrap();
    let req = ModelRequest {
        model: cfg.main_model,
        ..Default::default()
    };
    let resp = reg
        .generate(req, std::sync::Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap();
    assert!(!resp.text.is_empty());
}
