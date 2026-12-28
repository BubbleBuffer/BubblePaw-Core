//! Transport-independent host commands. Adapters own framing and presentation;
//! authorization, admission, validation and effects belong here.
macro_rules! methods {
    ($($name:literal => ($profile:ident, $feature:expr, $kind:ident $func:ident)),* $(,)?) => {
        pub(super) const METHODS: &[$crate::host_api::Method] = &[
            $(methods!(@method $name, $profile, $feature, $kind $func)),*
        ];
    };
    (@method $name:literal, $profile:ident, $feature:expr, blocking $func:ident) => {
        $crate::host_api::Method {
            name: $name,
            profile: $crate::host_api::Profile::$profile,
            feature: $feature,
            handler: |ctx, _profile, params| {
                let ctx = ctx.clone();
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        let input = $crate::host_api::decode(params)?;
                        let value = $func(&ctx, input)?;
                        $crate::host_api::encode(value)
                    })
                    .await
                    .map_err(|error| $crate::host_api::HostError::internal(error.to_string()))?
                })
            },
        }
    };
    (@method $name:literal, $profile:ident, $feature:expr, future $func:ident) => {
        $crate::host_api::Method {
            name: $name,
            profile: $crate::host_api::Profile::$profile,
            feature: $feature,
            handler: |ctx, _profile, params| {
                Box::pin(async move {
                    let input = $crate::host_api::decode(params)?;
                    let value = $func(ctx, input).await?;
                    $crate::host_api::encode(value)
                })
            },
        }
    };
    (@method $name:literal, $profile:ident, $feature:expr, raw $func:ident) => {
        $crate::host_api::Method {
            name: $name,
            profile: $crate::host_api::Profile::$profile,
            feature: $feature,
            handler: |ctx, profile, params| Box::pin($func(ctx, profile, params)),
        }
    };
}
#[cfg(test)]
mod approval_tests;
pub mod approvals;
pub mod catalog;
pub mod config;
pub mod context;
mod error;
pub mod events;
pub mod mcp;
pub mod panels;
mod params;
mod read_scope;
pub use read_scope::ReadScope;
#[cfg(test)]
mod panel_tests;
pub mod providers;
pub mod questions;
#[cfg(test)]
mod read_scope_tests;
pub mod remote_settings;
pub mod rpc;
pub mod runs;
mod runtime;
mod services;
#[cfg(test)]
mod session_open_tests;
mod session_ops;
#[cfg(test)]
mod session_row_tests;
pub mod sessions;
#[cfg(test)]
mod tests;
pub mod trust;
pub mod workspace;
#[cfg(test)]
mod workspace_tests;

use bubblepaw_core::{ContextStrategy, Harness, RootStoragePolicy, Store};
pub use error::HostError;
pub use params::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};

pub use crate::profile::Profile;

#[derive(Clone)]
pub struct HostCtx {
    pub harness: Arc<Harness>,
    pub store: Store,
    pub workspace: PathBuf,
    pub read_scope: ReadScope,
    pub scope: crate::session_scope::SessionScope,
    pub context_strategy: ContextStrategy,
    pub storage_policy: Option<RootStoragePolicy>,
    /// One-shot CLI requests keep the root leased through their cleanup.
    pub hold_admission: bool,
    /// Tunnel callers: `session.open` accepts only a workspace the host knows.
    pub known_workspaces_only: bool,
    /// An admitted remote device, including one forwarded through local attach.
    pub remote_caller: bool,
    /// Live sharing state registered by this host's remote server.
    pub remote_share: Arc<std::sync::Mutex<Option<crate::remote::ShareStateHandle>>>,
    pub input_limits: crate::input_files::InputLimits,
    pub usage: crate::usage::UsageSettings,
    /// The adapter supplies its resolved launch metadata, never credentials.
    pub config: Value,
    pub providers: Option<crate::provider_setup::ProviderSetup>,
    /// Active runtime metadata remains readable when the disk config is invalid.
    pub provider_config: Option<Arc<crate::provider::LiveProviderConfig>>,
    pub live_config: Option<Arc<crate::live_config::LiveConfig>>,
    pub agents: Option<Arc<crate::agents::AgentTools>>,
    pub repl: Option<Arc<crate::codemode::CodeMode>>,
    pub input_files: Option<Arc<crate::input_files::InputFiles>>,
    pub processes: Option<Arc<crate::tools::ProcessTools>>,
    pub questions: Option<Arc<crate::question::QuestionTools>>,
    pub wake: Option<Arc<crate::wake::WakeCoordinator>>,
}

impl HostCtx {
    /// Store-only commands need neither credentials nor tool registration.
    pub fn for_store(store: Store, workspace: impl Into<PathBuf>) -> Self {
        let harness = Harness::new(
            store.clone(),
            Arc::new(crate::provider::ScriptedProvider::new("")),
            Default::default(),
            Default::default(),
        );
        Self::new(Arc::new(harness), store, workspace)
    }
    pub fn new(harness: Arc<Harness>, store: Store, workspace: impl Into<PathBuf>) -> Self {
        let workspace = workspace.into();
        Self {
            harness,
            store,
            read_scope: ReadScope::Workspace(workspace.clone()),
            workspace,
            scope: crate::session_scope::SessionScope::all(),
            context_strategy: ContextStrategy::default(),
            storage_policy: None,
            hold_admission: false,
            known_workspaces_only: false,
            remote_caller: false,
            remote_share: Arc::new(std::sync::Mutex::new(None)),
            input_limits: Default::default(),
            usage: Default::default(),
            config: json!({}),
            providers: None,
            provider_config: None,
            live_config: None,
            agents: None,
            repl: None,
            input_files: None,
            processes: None,
            questions: None,
            wake: None,
        }
    }
    pub(crate) fn active_providers(&self) -> Option<&Arc<crate::provider::LiveProviderConfig>> {
        self.provider_config.as_ref().or_else(|| {
            self.providers
                .as_ref()
                .and_then(|setup| setup.0.live.as_ref())
        })
    }
    /// Refuse model work while the main model's route has no usable provider.
    /// Hosts without live provider configuration resolve their model per call.
    pub fn require_model(&self) -> Result<(), HostError> {
        match self.active_providers() {
            Some(active) => match active.snapshot().unavailable() {
                Some(unavailable) => Err(HostError::no_provider(unavailable.clone())),
                None => Ok(()),
            },
            None => Ok(()),
        }
    }
    pub(crate) fn usage_settings(&self) -> crate::usage::UsageSettings {
        match self.active_providers() {
            Some(active) => {
                let generation = active.snapshot();
                // Typed settings retain frozen LCM values when disk requests a restart.
                let mut usage = crate::usage::UsageSettings::from_settings(&generation.settings);
                usage.codex_models_cache = generation.effective.codex_models_cache();
                usage
            }
            None => self.usage.clone(),
        }
    }
    pub fn control(&self) -> crate::session_control::SessionControl {
        crate::session_control::SessionControl::new(
            self.harness.clone(),
            self.store.clone(),
            self.workspace.clone(),
        )
        .with_live_config(self.live_config.clone())
        .with_questions(self.questions.clone())
        .with_agents(self.agents.clone())
        .with_wake(self.wake_coordinator())
    }
    pub fn wake_coordinator(&self) -> Option<Arc<crate::wake::WakeCoordinator>> {
        self.wake
            .clone()
            .or_else(|| self.agents.as_ref().map(|agents| agents.wake_coordinator()))
            .or_else(|| {
                self.processes
                    .as_ref()
                    .map(|processes| processes.wake_coordinator())
            })
    }
    pub fn ensure_session(&self, id: &str) -> Result<(), HostError> {
        self.control().ensure_workspace(id).map_err(Into::into)
    }
    pub fn ensure_read_session(&self, id: &str) -> Result<(), HostError> {
        self.read_scope.ensure(&self.store, id)
    }
}

pub type Handler = for<'a> fn(
    &'a HostCtx,
    Profile,
    Value,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Value, HostError>> + Send + 'a>,
>;
pub struct Method {
    pub name: &'static str,
    pub profile: Profile,
    pub feature: Option<&'static str>,
    handler: Handler,
}

pub fn methods() -> impl Iterator<Item = &'static Method> {
    [
        config::METHODS,
        providers::METHODS,
        mcp::METHODS,
        remote_settings::METHODS,
        trust::METHODS,
        sessions::METHODS,
        runtime::METHODS,
        events::METHODS,
        context::METHODS,
        runs::METHODS,
        panels::METHODS,
        approvals::METHODS,
        questions::METHODS,
        catalog::METHODS,
        workspace::METHODS,
        services::METHODS,
    ]
    .into_iter()
    .flatten()
}

/// Dispatch the same method table for every transport. Profile checks precede
/// parameter decoding and service lookup, so unavailable services cannot bypass it.
pub async fn dispatch(
    ctx: &HostCtx,
    profile: Profile,
    name: &str,
    params: Value,
) -> Result<Value, HostError> {
    let method = methods()
        .find(|method| method.name == name)
        .ok_or_else(|| HostError::unknown(name))?;
    if profile < method.profile {
        return Err(HostError::denied(name));
    }
    (method.handler)(ctx, profile, params).await
}

pub(crate) fn required<'a, T>(service: &'a Option<Arc<T>>, name: &str) -> Result<&'a T, HostError> {
    service
        .as_deref()
        .ok_or_else(|| HostError::unavailable(format!("{name} not available in this host")))
}
pub(crate) fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|e| HostError::invalid(e.to_string()))
}
pub(crate) fn encode(value: impl Serialize) -> Result<Value, HostError> {
    serde_json::to_value(value).map_err(|e| HostError::internal(e.to_string()))
}
