use super::super::{add_usage, metering::record_model_result, with_retry};
use super::ProviderRegistry;
use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use bubblepaw_ai::FailedAttempts;
use bubblepaw_core::{
    Branch, BranchView, CancellationToken, Capabilities, ModelInfo, ModelRequest, ModelResponse,
    Provider, ProviderError, RequestKind, RequestUsage, StreamCallback,
};
use std::sync::{Mutex, atomic::AtomicBool};

#[async_trait]
impl Branch for ProviderRegistry {
    fn routes(&self, model: &str) -> Vec<String> {
        self.router.routes(model)
    }

    fn view(
        &self,
        request: &ModelRequest,
        count: &dyn Fn(&serde_json::Value) -> usize,
    ) -> BranchView {
        let routed = || {
            let (id, provider, model) = self.checked_route(&request.model)?;
            let mut routed = request.clone();
            routed.model = model;
            self.router.prepare_replay(&id, &mut routed);
            Ok::<_, anyhow::Error>((provider, routed))
        };
        match routed() {
            Ok((provider, routed)) => BranchView::of(provider.as_ref(), &routed, count),
            Err(error) => BranchView {
                mapping: Err(error),
                estimate: Err(routed()
                    .err()
                    .unwrap_or_else(|| anyhow::anyhow!("route changed"))),
            },
        }
    }

    async fn generate_branch(
        &self,
        mut request: ModelRequest,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        let session = request
            .messages
            .iter()
            .rev()
            .find(|message| !message.session_id.is_empty())
            .map(|message| message.session_id.clone())
            .unwrap_or_else(|| request.session_id.clone());
        self.auxiliary_usage(&session, RequestKind::SummaryFork, async {
            // The capture identifies the actual successful main route. Deliberately
            // bypass fallback/sticky-route bookkeeping and all main-session mirrors.
            let (id, provider, model) = self.checked_route(&request.model)?;
            ensure!(
                provider.branch(&model).is_some(),
                "Unsupported summary fork route"
            );
            request.model = model;
            request.session_id.clear();
            request.history = Default::default();
            self.router.prepare_replay(&id, &mut request);
            let account = self.account(&id);
            // Forks have no listener, so no attempt can be published.
            let published = AtomicBool::new(false);
            // Usage and quota of the attempts the policy repeated.
            let repeated = Mutex::new(FailedAttempts::default());
            let hosted_policy = self.hosted(self.router.retry_policy());
            let response = bubblepaw_core::with_request_usage_account(&account, async {
                bubblepaw_core::with_request_usage_provider(
                    &id,
                    self.quota_request(&id, &account, &request.model, cancellation.clone(), || {
                        with_retry(
                            &id,
                            &hosted_policy,
                            &cancellation,
                            &published,
                            || {
                                let id = id.clone();
                                let model = request.model.clone();
                                let request = request.clone();
                                let cancellation = cancellation.clone();
                                let provider = provider.clone();
                                async move {
                                    let record = RequestUsage::new(&id, &model);
                                    let before = bubblepaw_core::request_usage_count();
                                    let response =
                                        bubblepaw_core::with_request_usage_provider(&id, async {
                                            provider
                                                .branch(&model)
                                                .context("Unsupported summary fork route")?
                                                .generate_branch(request, cancellation)
                                                .await
                                        })
                                        .await;
                                    if bubblepaw_core::request_usage_count() == before {
                                        record_model_result(record, &response);
                                    }
                                    if response.is_err()
                                        && let Some(start) = before
                                    {
                                        bubblepaw_core::discard_request_usage_since(start);
                                    }
                                    response
                                }
                            },
                            |error| repeated.lock().unwrap().record(error),
                        )
                    }),
                )
                .await
            })
            .await;
            let FailedAttempts {
                usage: repeated_usage,
                quota: repeated_quota,
            } = repeated.into_inner().unwrap();
            let response = match response {
                Ok(mut response) => {
                    if let Some(usage) = &repeated_usage {
                        add_usage(&mut response.usage, usage);
                    }
                    if !repeated_quota.is_empty() {
                        let mut quota = repeated_quota;
                        quota.extend(response.quota);
                        response.quota = quota;
                    }
                    Ok(response)
                }
                Err(error) => {
                    let mut total = repeated_usage;
                    if let Some(usage) =
                        ProviderError::of(&error).and_then(|error| error.usage.as_ref())
                    {
                        add_usage(&mut total, usage);
                    }
                    let error = bubblepaw_ai::with_usage(error, total.as_ref(), false);
                    Err(super::super::retain_prior_quota(error, repeated_quota))
                }
            };
            let mut response = response?;
            self.router.record_origin(&id, &mut response);
            Ok(response)
        })
        .await
    }
}

#[async_trait]
impl Provider for ProviderRegistry {
    fn branch(&self, model: &str) -> Option<&dyn Branch> {
        self.checked_route(model)
            .is_ok_and(|(_, provider, model)| provider.branch(&model).is_some())
            .then_some(self as &dyn Branch)
    }

    fn estimate_input_tokens(
        &self,
        request: &ModelRequest,
        count: &dyn Fn(&serde_json::Value) -> usize,
    ) -> Result<Option<usize>> {
        self.router.estimate_input_tokens(request, count)
    }

    fn wire_shape(&self, request: &ModelRequest) -> Option<bubblepaw_core::WireShape> {
        self.router.wire_shape(request)
    }

    async fn generate_decision(
        &self,
        request: ModelRequest,
        on_text: StreamCallback,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        let session = request.session_id.clone();
        self.auxiliary_usage(
            &session,
            RequestKind::Decider,
            self.generate_routed(request, on_text, cancellation, true, None),
        )
        .await
    }

    fn models(&self) -> Vec<ModelInfo> {
        self.router.models()
    }

    fn capabilities(&self, model: &str) -> Capabilities {
        self.router.capabilities(model)
    }

    async fn generate(
        &self,
        request: ModelRequest,
        on_text: StreamCallback,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        let session = request.session_id.clone();
        self.auxiliary_usage(
            &session,
            RequestKind::Main,
            self.generate_routed(request, on_text, cancellation, false, None),
        )
        .await
    }

    async fn close_session(&self, session_id: &str) -> Result<()> {
        self.router.close_session(session_id).await
    }
}
