//! Qualified `provider/model` routes share one harness provider; unqualified models use the default.
//! Explicit missing prefixes fail at dispatch instead of falling back.
use super::{RetryPolicy, metering::record_model_result};
use anyhow::{Result, ensure};
use bubblepaw_ai::Router;
use bubblepaw_core::{
    CancellationToken, DecisionProvider, DecisionRequest, ModelRequest, ModelResponse, Provider,
    RequestKind, Store, StreamCallback,
};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};

#[path = "../registry_context.rs"]
mod context_binding;
#[path = "../registry_hooks.rs"]
mod hooks;

mod decisions;
mod traits;

pub struct ProviderRegistry {
    router: Router,
    decisions: Vec<(String, Arc<dyn DecisionProvider>)>,
    usage_store: Mutex<Option<Store>>,
    quota_host: Mutex<Option<Arc<crate::quota::QuotaHost>>>,
    accounts: HashMap<String, String>,
    context_route: crate::context_routes::ContextRoute,
}

impl ProviderRegistry {
    pub fn new(default_id: impl Into<String>, provider: Arc<dyn Provider>) -> Self {
        Self {
            router: Router::new(default_id, provider),
            decisions: Vec::new(),
            usage_store: Mutex::default(),
            quota_host: Mutex::default(),
            accounts: HashMap::new(),
            context_route: Default::default(),
        }
    }

    /// One policy for every call this registry makes: main turns, decisions,
    /// auxiliary role calls and summary forks.
    pub fn set_retry_policy(&mut self, policy: RetryPolicy) {
        self.router.set_retry_policy(policy);
    }

    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.router.set_retry_policy(policy);
        self
    }

    /// Live configured hosts reject missing explicit route prefixes. Plain library
    /// registries retain their existing vendor/model default-route compatibility.
    pub fn with_strict_routes(mut self) -> Self {
        self.router.set_strict_routes();
        self
    }

    pub fn insert(&mut self, id: impl Into<String>, provider: Arc<dyn Provider>) -> Result<()> {
        self.router.insert(id, provider)
    }

    pub fn default_id(&self) -> &str {
        self.router.default_id()
    }

    /// Assign a stable account to a configured provider or decision route.
    pub fn set_account(&mut self, route: impl Into<String>, account: impl Into<String>) {
        self.accounts.insert(route.into(), account.into());
    }

    /// Account for a route name, qualified model or `llm/` decision model.
    /// Unqualified models use the default provider. Unmapped routes use their name.
    pub fn account(&self, model: &str) -> String {
        let model = model.strip_prefix("llm/").unwrap_or(model);
        let route = model
            .split_once('/')
            .map(|(route, _)| route)
            .unwrap_or(model);
        let route = if self.accounts.contains_key(route)
            || self.get(route).is_some()
            || self.get_decision(route).is_some()
        {
            route
        } else {
            self.router.default_id()
        };
        self.accounts
            .get(route)
            .map_or(route, String::as_str)
            .to_owned()
    }

    /// Hosts bind the authoritative chat store independently of provider generations.
    pub fn set_usage_store(&self, store: Store) {
        *self.usage_store.lock().unwrap() = Some(self.attach_context_log(store));
    }

    pub fn set_quota_host(&self, host: Arc<crate::quota::QuotaHost>) {
        *self.quota_host.lock().unwrap() = Some(host);
    }

    /// A per-call copy of `policy` that yields rate limits exactly when a quota
    /// host will wrap the call.
    fn hosted(&self, policy: &RetryPolicy) -> RetryPolicy {
        RetryPolicy {
            yield_rate_limits: self.quota_host.lock().unwrap().is_some(),
            ..policy.clone()
        }
    }

    async fn quota_request<F, Fut>(
        &self,
        provider: &str,
        account: &str,
        model: &str,
        cancellation: CancellationToken,
        mut call: F,
    ) -> Result<ModelResponse>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<ModelResponse>>,
    {
        let host = self.quota_host.lock().unwrap().clone();
        match host {
            Some(host) => {
                host.execute(provider, account, model, cancellation, call)
                    .await
            }
            None => call().await,
        }
    }

    /// Only explicitly configured alternatives may be attempted. New registry
    /// generations start without sticky selections after a config reload.
    pub fn set_model_fallbacks(
        &mut self,
        primary: String,
        alternatives: Vec<String>,
    ) -> Result<()> {
        self.router.set_model_fallbacks(primary, alternatives)
    }

    pub fn selected_model(response: &ModelResponse) -> Option<&str> {
        response.selected_route()
    }

    /// Exact configured model capability; no model-name inference or fallback.
    pub fn set_image_input(&mut self, provider: &str, model: &str, enabled: bool) {
        self.router.set_image_input(provider, model, enabled);
    }

    pub fn insert_decision(
        &mut self,
        id: impl Into<String>,
        provider: Arc<dyn DecisionProvider>,
    ) -> Result<()> {
        let id = id.into();
        ensure!(
            !id.is_empty() && !id.contains('/') && id != "llm",
            "Invalid decision provider id: {id:?}"
        );
        ensure!(
            self.get_decision(&id).is_none(),
            "Duplicate decision provider id: {id}"
        );
        self.decisions.push((id, provider));
        Ok(())
    }

    pub fn get_decision(&self, id: &str) -> Option<Arc<dyn DecisionProvider>> {
        self.decisions
            .iter()
            .find(|(known, _)| known == id)
            .map(|(_, provider)| provider.clone())
    }

    pub fn decision_available(&self, model: &str) -> bool {
        match model.split_once('/') {
            Some(("llm", model)) => self.llm_available(model),
            Some((id, _)) => self.get_decision(id).is_some() && !self.router.is_removed(model),
            None => false,
        }
    }

    /// Model name forwarded to a selected decision adapter.
    pub fn decision_model_name(&self, model: &str) -> String {
        match model.split_once('/') {
            Some(("llm", model)) => self.route(model).2,
            Some((_, model)) => model.into(),
            None => model.into(),
        }
    }

    pub fn decision_uses_llm(&self, model: &str) -> bool {
        model.starts_with("llm/")
    }

    /// Wire shape of the chat request an `llm/` decision candidate sends, for
    /// prompt-cache accounting. Dedicated decision adapters have no shape.
    pub fn decision_wire_shape(
        &self,
        candidate: &str,
        request: &DecisionRequest,
    ) -> Option<bubblepaw_core::WireShape> {
        let model = candidate.strip_prefix("llm/")?;
        let mut request = request.clone();
        request.model = model.to_owned();
        self.wire_shape(&super::LlmDecisions::model_request(&request).ok()?)
    }

    /// Auxiliary role work retries the actual candidate route, rather than
    /// restarting an unavailable primary and its entire fallback chain.
    pub async fn generate_auxiliary(
        &self,
        request: ModelRequest,
        cancellation: CancellationToken,
        decision: bool,
        retry_base_delay: Duration,
    ) -> Result<ModelResponse> {
        let session = request
            .messages
            .iter()
            .rev()
            .find(|message| !message.session_id.is_empty())
            .map(|message| message.session_id.clone())
            .unwrap_or_else(|| request.session_id.clone());
        self.auxiliary_usage(
            &session,
            RequestKind::SummaryFork,
            self.generate_routed(
                request,
                Arc::new(|_| {}),
                cancellation,
                decision,
                Some(retry_base_delay),
            ),
        )
        .await
    }

    pub fn llm_available(&self, model: &str) -> bool {
        model
            .split_once('/')
            .is_none_or(|(id, _)| self.get(id).is_some())
            && self.checked_route(model).is_ok()
    }

    pub fn ids(&self) -> Vec<String> {
        self.router.ids()
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn Provider>> {
        self.router.get(id)
    }

    /// Bind replay provenance to an exact configured route and endpoint.
    pub fn configure_route(&mut self, id: &str, endpoint: String, models: BTreeSet<String>) {
        self.router.configure_route(id, endpoint, models);
    }

    pub fn set_removed_models(&mut self, models: BTreeSet<String>) {
        self.router.set_removed_models(models);
    }

    /// Configured live hosts never remap missing explicit routes to the default.
    pub fn checked_route(&self, model: &str) -> Result<(String, Arc<dyn Provider>, String)> {
        self.router.checked_route(model)
    }

    /// Provider id, provider, and the model name to forward.
    pub fn route(&self, model: &str) -> (String, Arc<dyn Provider>, String) {
        self.router.route(model)
    }

    async fn generate_routed(
        &self,
        request: ModelRequest,
        on_text: StreamCallback,
        cancellation: CancellationToken,
        decision: bool,
        retry_base_delay: Option<Duration>,
    ) -> Result<ModelResponse> {
        let hooks = hooks::Hooks::new(self);
        self.router
            .generate_routed(
                request,
                on_text,
                cancellation,
                decision,
                retry_base_delay,
                &hooks,
            )
            .await
    }
}

#[cfg(test)]
#[path = "../registry_tests.rs"]
mod auxiliary_retry_tests;
