use super::*;
use crate::config::Override;
use bubblepaw_core::{CancellationToken, ToolDefinition};
use serde_json::json;
use std::path::Path;

fn scripted_config(workspace: &Path, provider: &str, model: &str) -> EffectiveConfig {
    let providers: toml::Value =
        toml::from_str(&format!("[{provider}]\nkind='scripted'\n")).unwrap();
    EffectiveConfig::load(LoadOptions {
        workspace: workspace.to_owned(),
        home: None,
        custom_file: None,
        env: Vec::new(),
        cli: vec![
            Override::replace("providers", providers),
            Override::set(&format!("model.main={model}")).unwrap(),
            Override::set(&format!("model.provider={provider}")).unwrap(),
            Override::set("approvals.read_only=true").unwrap(),
        ],
    })
    .unwrap()
}

fn scripted_request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.to_owned(),
        tools: vec![ToolDefinition {
            name: "js".into(),
            description: "Synthetic tool".into(),
            input_schema: json!({"type": "object"}),
            read_only: true,
            approval: Default::default(),
        }],
        ..Default::default()
    }
}

fn apply(live: &LiveProviderConfig, next: EffectiveConfig) {
    let _u = live.lock_update().unwrap();
    live.apply_prepared(live.prepare(next).unwrap());
}

#[tokio::test]
async fn retained_request_binding_and_account_reload_preserve_generation_and_attribution() {
    let dir = tempfile::tempdir().unwrap();
    let live =
        Arc::new(LiveProviderConfig::new(scripted_config(dir.path(), "demo", "first")).unwrap());
    let (old_model, old_p) = live.request_binding();
    assert_eq!(old_model, "demo/first");

    apply(&live, scripted_config(dir.path(), "replacement", "second"));
    let (new_model, new_p) = live.request_binding();
    assert_eq!(new_model, "replacement/second");
    assert_eq!(
        (old_p.models()[0].id.as_str(), new_p.models()[0].id.as_str()),
        ("demo/scripted", "replacement/scripted")
    );

    let noop = Arc::new(|_| {});
    assert_eq!(
        old_p
            .generate(
                scripted_request(&old_model),
                noop.clone(),
                CancellationToken::new()
            )
            .await
            .unwrap()
            .tool_calls
            .len(),
        1
    );
    let err = live
        .generate(
            scripted_request(&old_model),
            noop.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        ProviderError::of(&err).map(|e| &e.kind),
        Some(&ProviderErrorKind::Fatal)
    );
    assert_eq!(
        new_p
            .generate(
                scripted_request(&new_model),
                noop.clone(),
                CancellationToken::new()
            )
            .await
            .unwrap()
            .tool_calls
            .len(),
        1
    );

    let mut opts = scripted_config(dir.path(), "demo", "model").load_options();
    opts.cli
        .push(Override::set("providers.demo.account=original").unwrap());
    let live =
        Arc::new(LiveProviderConfig::new(EffectiveConfig::load(opts.clone()).unwrap()).unwrap());
    let (model, old) = live.request_binding();
    opts.cli
        .push(Override::set("providers.demo.account=replacement").unwrap());
    apply(&live, EffectiveConfig::load(opts).unwrap());
    let (_, new) = live.request_binding();
    let (res, rows) = bubblepaw_core::capture_request_usage(
        "session",
        None,
        bubblepaw_core::RequestKind::Main,
        async {
            old.generate(
                scripted_request(&model),
                noop.clone(),
                CancellationToken::new(),
            )
            .await?;
            new.generate(scripted_request(&model), noop, CancellationToken::new())
                .await?;
            Ok::<_, anyhow::Error>(())
        },
    )
    .await;
    res.unwrap();
    assert_eq!(
        (
            rows.len(),
            rows[0].account.as_str(),
            rows[1].account.as_str()
        ),
        (2, "original", "replacement")
    );
    assert!(rows.iter().all(|r| r.provider == "demo"));
}

#[tokio::test]
async fn vendor_namespace_canonicalization_and_removed_main_route_guard() {
    let dir = tempfile::tempdir().unwrap();
    let live = Arc::new(
        LiveProviderConfig::new(scripted_config(dir.path(), "demo", "vendor/model")).unwrap(),
    );
    let (model, provider) = live.request_binding();
    assert_eq!(model, "demo/vendor/model");
    assert!(
        live.snapshot()
            .settings
            .roles
            .summary
            .models
            .contains(&model)
    );
    assert!(live.snapshot().settings.roles.approver.models.is_empty());
    let noop = Arc::new(|_| {});
    provider
        .generate(
            scripted_request(&model),
            noop.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

    apply(
        &live,
        scripted_config(dir.path(), "replacement", "vendor/next"),
    );
    let (model, provider) = live.request_binding();
    assert_eq!(model, "replacement/vendor/next");
    assert!(
        live.snapshot()
            .settings
            .roles
            .summary
            .models
            .contains(&model)
    );
    provider
        .generate(
            scripted_request(&model),
            noop.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let err = live
        .generate(
            scripted_request("vendor/next"),
            noop,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        ProviderError::of(&err).map(|e| &e.kind),
        Some(&ProviderErrorKind::Fatal)
    );

    let live = LiveProviderConfig::new(scripted_config(dir.path(), "demo", "first")).unwrap();
    apply(&live, scripted_config(dir.path(), "replacement", "second"));
    let removed_main = scripted_config(dir.path(), "replacement", "demo/first");
    let serving = live.snapshot();
    let err = live.prepare(removed_main.clone()).err().unwrap();
    assert_eq!(
        ProviderError::of(&err).map(|e| &e.kind),
        Some(&ProviderErrorKind::Fatal)
    );
    assert!(err.to_string().contains("route demo") && Arc::ptr_eq(&serving, &live.snapshot()));
    apply(&live, scripted_config(dir.path(), "replacement", "third"));
    assert!(live.prepare(removed_main).is_err());
    assert!(
        live.prepare(scripted_config(dir.path(), "demo", "first"))
            .is_ok()
    );
}
