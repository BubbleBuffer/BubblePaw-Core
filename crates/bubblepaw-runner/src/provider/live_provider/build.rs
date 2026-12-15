use super::super::{ProviderRegistry, extension_provider};
use super::default_route;
use crate::{
    config::{Settings, selected_main_provider},
    no_provider::NoProviderConfigured,
};
use anyhow::{Context, Result};
use bubblepaw_core::Provider;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub(super) fn configured_models(settings: &Settings) -> BTreeSet<String> {
    settings
        .providers
        .iter()
        .flat_map(|(id, provider)| {
            provider
                .models
                .iter()
                .map(move |model| format!("{id}/{}", model.id))
        })
        .collect()
}

pub(super) fn known_routes(settings: &Settings) -> BTreeSet<String> {
    settings
        .providers
        .iter()
        .filter(|(_, provider)| {
            matches!(
                provider.kind.as_deref().unwrap_or("chat-completions"),
                "codex" | "scripted" | "responses" | "chat-completions" | "anthropic-messages"
            )
        })
        .map(|(id, _)| id.clone())
        .chain(
            settings
                .extensions
                .iter()
                .map(|extension| extension.id.clone()),
        )
        .collect()
}

pub(super) fn startup_extensions(
    settings: &Settings,
    inherited: Option<Vec<(String, String)>>,
) -> BTreeMap<String, Arc<dyn Provider>> {
    settings
        .extensions
        .iter()
        .map(|extension| {
            let provider = extension_provider(extension.clone());
            let provider = match &inherited {
                Some(env) => provider.with_inherited_env(env.clone()),
                None => provider,
            };
            (
                extension.id.clone(),
                Arc::new(provider) as Arc<dyn Provider>,
            )
        })
        .collect()
}

pub fn build_provider_registry(settings: &Settings) -> Result<ProviderRegistry> {
    let (registry, unavailable) =
        build_registry(settings, &startup_extensions(settings, None), &|name| {
            std::env::var(name).ok()
        })?;
    match unavailable {
        Some(unavailable) => Err(unavailable.into()),
        None => Ok(registry),
    }
}

fn configure_routes(settings: &Settings, registry: &mut ProviderRegistry) {
    for (route, account) in settings.provider_accounts() {
        registry.set_account(route, account);
    }
    for id in registry.ids() {
        let endpoint = settings
            .providers
            .get(&id)
            .and_then(|provider| provider.base_url.as_deref())
            .map(|url| url.trim_end_matches('/').to_owned())
            .unwrap_or_else(|| "extension".into());
        let models = settings
            .providers
            .get(&id)
            .map(|provider| {
                provider
                    .models
                    .iter()
                    .map(|model| model.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        registry.configure_route(&id, endpoint, models);
        if let Some(provider) = settings.providers.get(&id) {
            for model in &provider.models {
                if let Some(enabled) = model.image_input {
                    registry.set_image_input(&id, &model.id, enabled);
                }
            }
        }
    }
}

pub(super) fn build_registry(
    settings: &Settings,
    extensions: &BTreeMap<String, Arc<dyn Provider>>,
    environment: &dyn Fn(&str) -> Option<String>,
) -> Result<(ProviderRegistry, Option<NoProviderConfigured>)> {
    settings.validate_provider_setup()?;
    let default = selected_main_provider(settings);
    let (default_provider, unavailable) = default_route(settings, extensions, environment)?;
    let mut registry = ProviderRegistry::new(default, default_provider).with_strict_routes();
    for extension in &settings.extensions {
        if extension.id != default {
            registry.insert(
                extension.id.clone(),
                extensions
                    .get(&extension.id)
                    .context("Missing startup extension")?
                    .clone(),
            )?;
        }
    }
    settings.register_providers_with_env(&mut registry, environment)?;
    configure_routes(settings, &mut registry);
    let primary = if settings.main_model.contains('/') {
        settings.main_model.clone()
    } else {
        format!("{}/{}", settings.main_provider, settings.main_model)
    };
    registry.set_model_fallbacks(primary, settings.main_fallbacks.clone())?;
    Ok((registry, unavailable))
}
