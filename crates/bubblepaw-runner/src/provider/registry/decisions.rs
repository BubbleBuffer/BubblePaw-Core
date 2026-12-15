use super::super::with_retry;
use super::ProviderRegistry;
use anyhow::{Result, ensure};
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, DecisionProvider, DecisionRequest, DecisionResponse, DecisionUsage,
    ProviderError, ProviderErrorKind, RequestKind, RequestUsage,
};
use std::sync::{Mutex, atomic::AtomicBool};

impl ProviderRegistry {
    pub async fn decide_with_reasoning(
        &self,
        request: DecisionRequest,
        cancellation: CancellationToken,
    ) -> Result<(DecisionResponse, Option<String>)> {
        let session = request.session_id.clone().unwrap_or_default();
        self.auxiliary_usage(
            &session,
            RequestKind::Decider,
            // Native and LLM routes share a large future. Keep it off nested
            // role/accounting wrapper stacks, including the default test stack.
            Box::pin(self.decide_with_reasoning_inner(request, cancellation)),
        )
        .await
    }

    async fn decide_with_reasoning_inner(
        &self,
        mut request: DecisionRequest,
        cancellation: CancellationToken,
    ) -> Result<(DecisionResponse, Option<String>)> {
        let (id, model) = request
            .model
            .split_once('/')
            .ok_or_else(|| anyhow::anyhow!("Decision model needs an adapter prefix"))?;
        let id = id.to_owned();
        let model = model.to_owned();
        if id == "llm" {
            ensure!(
                self.llm_available(&model),
                "Missing LLM provider for {model}"
            );
            let reported_model = self.checked_route(&model)?.2;
            request.model = model;
            return super::super::LlmDecisions::decide_using(
                self,
                request,
                cancellation,
                Some(&reported_model),
                &self.context_route,
            )
            .await;
        }
        if self.router.is_removed(&format!("{id}/{model}")) {
            return Err(ProviderError::new(
                ProviderErrorKind::Fatal,
                format!("Model {id}/{model} was removed from provider configuration"),
            )
            .into());
        }
        request.model = model.clone();
        let provider = self.get_decision(&id).ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::Fatal,
                format!("Missing decision provider: {id}"),
            )
        })?;
        let account = self.account(&id);
        let published = AtomicBool::new(false);
        // Usage of the attempts the policy repeated; the final result carries it.
        let repeated = Mutex::new(DecisionUsage::default());
        let response = bubblepaw_core::with_request_usage_account(&account, async {
            let response = with_retry(
                &id,
                self.router.retry_policy(),
                &cancellation,
                &published,
                || {
                    let request = request.clone();
                    let cancellation = cancellation.clone();
                    let provider = provider.clone();
                    let id = id.clone();
                    let model = model.clone();
                    async move {
                        let mut record = RequestUsage::new(&id, &model);
                        let before = bubblepaw_core::request_usage_count();
                        let response = bubblepaw_core::with_request_usage_provider(
                            &id,
                            provider.decide(request, cancellation),
                        )
                        .await;
                        if bubblepaw_core::request_usage_count() == before {
                            record.failed = response.is_err();
                            record.usage = match &response {
                                Ok(response) => response.usage.clone().into(),
                                Err(error) => ProviderError::of(error)
                                    .and_then(|error| error.usage.clone())
                                    .or_else(|| failed_decision_usage(error).map(Into::into))
                                    .unwrap_or_default(),
                            };
                            bubblepaw_core::record_request_usage(record);
                        }
                        response
                    }
                },
                |error| {
                    if let Some(usage) = failed_decision_usage(error) {
                        repeated.lock().unwrap().add(&usage);
                    }
                },
            )
            .await;
            let repeated = repeated.lock().unwrap().clone();
            match response {
                Ok(mut response) => {
                    response.usage.add(&repeated);
                    Ok(response)
                }
                Err(error) if repeated == DecisionUsage::default() => Err(error),
                Err(error) => {
                    let mut total = repeated;
                    if let Some(usage) = failed_decision_usage(&error) {
                        total.add(&usage);
                    }
                    Err(super::super::with_decision_usage(error, total))
                }
            }
        })
        .await;
        Ok((response?, None))
    }
}

/// Usage a failed decision attempt reports, from its decision metadata or its provider error.
fn failed_decision_usage(error: &anyhow::Error) -> Option<DecisionUsage> {
    super::super::decision_error_usage(error).or_else(|| {
        ProviderError::of(error)
            .and_then(|error| error.usage.as_ref())
            .map(DecisionUsage::from)
    })
}

#[async_trait]
impl DecisionProvider for ProviderRegistry {
    async fn decide(
        &self,
        request: DecisionRequest,
        cancellation: CancellationToken,
    ) -> Result<DecisionResponse> {
        self.decide_with_reasoning(request, cancellation)
            .await
            .map(|(response, _)| response)
    }
}
