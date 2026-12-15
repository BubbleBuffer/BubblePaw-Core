//! One immutable provider/config generation per request, replaced as a unit.
use super::ProviderRegistry;
#[cfg(feature = "net")]
use crate::net::{NetBackendSnapshot, build_snapshot};
use crate::{
    config::{EffectiveConfig, LoadOptions, Settings},
    no_provider::NoProviderConfigured,
};
use anyhow::Result;
use bubblepaw_core::{
    CursorResets, ModelRequest, Provider, ProviderError, ProviderErrorKind, Store,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

#[path = "../live_context.rs"]
mod context_binding;
#[path = "../live_credentials.rs"]
mod credentials;
#[path = "../default_route.rs"]
mod default_route;

mod bound;
mod build;

use bound::BoundProvider;
pub use build::build_provider_registry;
use build::{build_registry, configured_models, known_routes, startup_extensions};
use default_route::default_route;

pub struct ProviderGeneration {
    pub registry: Arc<ProviderRegistry>,
    pub effective: EffectiveConfig,
    pub settings: Settings,
    #[cfg(feature = "net")]
    pub net: Arc<NetBackendSnapshot>,
    id: u64,
    removed_models: BTreeSet<String>,
    known_routes: BTreeSet<String>,
    unavailable: Option<NoProviderConfigured>,
}

impl ProviderGeneration {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Why the main model's route cannot serve a request, or `None` when it can.
    /// An unavailable generation still answers configuration and read methods.
    pub fn unavailable(&self) -> Option<&NoProviderConfigured> {
        self.unavailable.as_ref()
    }
}

/// A fully validated candidate, including credential-bound clients. No provider
/// requests or extension processes are started while preparing it.
pub struct PreparedProviderConfig {
    generation: ProviderGeneration,
}

impl PreparedProviderConfig {
    pub fn main_model(&self) -> &str {
        &self.generation.settings.main_model
    }

    /// Why the candidate's main route cannot serve a request, or `None`.
    pub fn unavailable(&self) -> Option<&NoProviderConfigured> {
        self.generation.unavailable()
    }
}

pub struct LiveProviderConfig {
    /// Owner of the model/provider section: one whole generation per publication.
    active: tokio::sync::watch::Sender<Arc<ProviderGeneration>>,
    hub: crate::settings_hub::SettingsHub,
    startup: EffectiveConfig,
    extensions: BTreeMap<String, Arc<dyn Provider>>,
    updates: Mutex<()>,
    next_id: AtomicU64,
    session_generations: Mutex<HashMap<String, u64>>,
    resets: CursorResets,
    image_store: Option<Store>,
    quota_host: Option<Arc<crate::quota::QuotaHost>>,
}

impl LiveProviderConfig {
    pub fn new(effective: EffectiveConfig) -> Result<Self> {
        let mut settings = effective.settings()?;
        settings.validate_provider_setup()?;
        let extensions = startup_extensions(&settings, Some(effective.runtime_environment()));
        let (registry, unavailable) =
            build_registry(&settings, &extensions, &|name| effective.environment(name))?;
        let (provider, _, model) = registry.route(&settings.main_model);
        let canonical = format!("{provider}/{model}");
        registry.checked_route(&canonical)?;
        settings = effective.settings_for_main(Some(&canonical))?;
        settings.main_model = canonical;
        #[cfg(feature = "net")]
        let net = build_snapshot(&settings, &effective)?;
        Ok(Self {
            hub: crate::settings_hub::SettingsHub::new(&settings),
            active: tokio::sync::watch::channel(Arc::new(ProviderGeneration {
                registry: Arc::new(registry),
                effective: effective.clone(),
                settings: settings.clone(),
                #[cfg(feature = "net")]
                net,
                id: 0,
                removed_models: BTreeSet::new(),
                known_routes: known_routes(&settings),
                unavailable,
            }))
            .0,
            startup: effective,
            extensions,
            updates: Mutex::new(()),
            next_id: AtomicU64::new(1),
            session_generations: Mutex::default(),
            resets: CursorResets::new(),
            image_store: None,
            quota_host: None,
        })
    }

    pub fn snapshot(&self) -> Arc<ProviderGeneration> {
        self.active.borrow().clone()
    }

    /// Bind the concrete model and provider before asynchronous context
    /// preparation. Every operation on the returned provider retains this
    /// generation even if another configuration is published in the meantime.
    pub fn request_binding(self: &Arc<Self>) -> (String, Arc<dyn Provider>) {
        let generation = self.snapshot();
        let model = generation.settings.main_model.clone();
        (
            model,
            Arc::new(BoundProvider {
                live: self.clone(),
                generation,
            }),
        )
    }

    /// Hosts hold this from prepare through durable file replacement and publish.
    pub fn lock_update(&self) -> Result<MutexGuard<'_, ()>> {
        self.updates
            .lock()
            .map_err(|_| anyhow::anyhow!("provider configuration update lock poisoned"))
    }

    fn prepare_inner(
        &self,
        effective: EffectiveConfig,
        credentials_changed: bool,
    ) -> Result<PreparedProviderConfig> {
        let candidate = effective.settings()?;
        // Validate disk settings even when the host keeps a nonlive startup field.
        candidate.validate_provider_setup()?;
        let projected = self.startup.with_live_from(&effective);
        let mut settings = projected.settings()?;
        anyhow::ensure!(
            settings
                .context_window_tokens
                .is_none_or(|window| window > settings.lcm.output_reserve_tokens),
            "Model context window must exceed the configured output reserve"
        );
        anyhow::ensure!(
            settings.compact_threshold_tokens > settings.lcm.output_reserve_tokens,
            "Context summarization threshold must exceed the configured output reserve"
        );
        let previous = self.snapshot();
        let mut known = known_routes(&settings);
        if let Some((prefix, _)) = settings.main_model.split_once('/')
            && previous.known_routes.contains(prefix)
            && !known.contains(prefix)
        {
            return Err(ProviderError::new(
                ProviderErrorKind::Fatal,
                format!("Selected main provider route {prefix} is unavailable or was removed"),
            )
            .into());
        }
        known.extend(previous.known_routes.iter().cloned());
        let configured = configured_models(&settings);
        let mut removed = previous.removed_models.clone();
        removed.extend(
            configured_models(&previous.settings)
                .difference(&configured)
                .cloned(),
        );
        removed.retain(|model| !configured.contains(model));
        let (mut registry, unavailable) = build_registry(&settings, &self.extensions, &|name| {
            effective.environment(name)
        })?;
        // An applied candidate must not replace a working route with an unusable
        // one; only a host that has none yet may accept a configuration step
        // (such as saving a provider) that still leaves the main route open.
        if let Some(unavailable) = &unavailable
            && previous.unavailable.is_none()
            && !credentials_changed
        {
            return Err(anyhow::Error::new(unavailable.clone()));
        }
        registry.inherit_context_from(&previous.registry);
        if let Some(store) = &self.image_store {
            registry.set_usage_store(store.clone());
        }
        if let Some(host) = &self.quota_host {
            registry.set_quota_host(host.clone());
        }
        registry.set_removed_models(removed.clone());
        let (provider, _, model) = registry.route(&settings.main_model);
        let canonical = format!("{provider}/{model}");
        registry.checked_route(&canonical)?;
        settings = projected.settings_for_main(Some(&canonical))?;
        settings.main_model = canonical;
        #[cfg(feature = "net")]
        let net = build_snapshot(&settings, &effective)?;
        Ok(PreparedProviderConfig {
            generation: ProviderGeneration {
                registry: Arc::new(registry),
                effective,
                settings,
                #[cfg(feature = "net")]
                net,
                id: self.next_id.fetch_add(1, Ordering::Relaxed),
                removed_models: removed,
                known_routes: known,
                unavailable,
            },
        })
    }

    /// Infallible publication after any file write. The host must hold
    /// `lock_update()` across prepare, durable write, and this operation.
    pub fn apply_prepared(&self, candidate: PreparedProviderConfig) -> Arc<ProviderGeneration> {
        let generation = Arc::new(candidate.generation);
        self.hub.publish(&generation.settings);
        self.active.send_replace(generation.clone());
        generation
    }

    pub fn load_options(&self) -> LoadOptions {
        self.startup.load_options()
    }

    pub fn startup_config(&self) -> &EffectiveConfig {
        &self.startup
    }

    fn prepare_cursor(&self, generation: &ProviderGeneration, request: &mut ModelRequest) {
        if request.session_id.is_empty() {
            return;
        }
        let previous = self
            .session_generations
            .lock()
            .expect("provider session lock poisoned")
            .insert(request.session_id.clone(), generation.id);
        if previous.is_some_and(|previous| previous != generation.id) {
            // Shared extensions keep their process, but a new serving generation
            // must rebuild any mirror. Publication never closes an in-flight
            // provider; the next step's cursor communicates the rebuild.
            self.resets.reset(&request.session_id, &mut request.history);
        } else {
            self.resets.apply(&request.session_id, &mut request.history);
        }
    }
}

#[cfg(test)]
#[path = "../live_binding_tests.rs"]
mod binding_tests;
