//! Quota host drives transport retry on main turns and exhausts route attempts before fallback.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ModelRequest, ModelResponse, Provider, ProviderError, ProviderErrorKind,
    Store, StreamCallback,
};
use bubblepaw_runner::{
    provider::{ProviderRegistry, RetryPolicy},
    quota::QuotaHost,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

struct AlwaysRateLimited(Arc<AtomicUsize>);
#[async_trait]
impl Provider for AlwaysRateLimited {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(ProviderError::new(ProviderErrorKind::RateLimit { resets_at: None }, "rejected").into())
    }
}
struct Replies(&'static str);
#[async_trait]
impl Provider for Replies {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: self.0.into(),
            ..Default::default()
        })
    }
}
fn reg_with(calls: Arc<AtomicUsize>, fallback: Option<&'static str>) -> Result<ProviderRegistry> {
    let mut reg = ProviderRegistry::new("p", Arc::new(AlwaysRateLimited(calls)));
    reg.set_account("p", "shared");
    let pol = RetryPolicy {
        max_attempts: 3,
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_secs(1),
        yield_rate_limits: false,
    };
    reg.set_retry_policy(pol);
    if let Some(reply) = fallback {
        reg.insert("q", Arc::new(Replies(reply)))?;
        reg.set_model_fallbacks("p/model".into(), vec!["q/model".into()])?;
    }
    reg.set_quota_host(Arc::new(QuotaHost::new(
        Store::in_memory()?,
        Duration::ZERO,
    )?));
    Ok(reg)
}

#[tokio::test]
async fn rate_limited_main_turn_and_fallback_respect_quota_host_attempts() -> Result<()> {
    let req = ModelRequest {
        model: "p/model".into(),
        ..Default::default()
    };
    let c1 = Arc::new(AtomicUsize::new(0));
    let err = reg_with(c1.clone(), None)?
        .generate(req.clone(), Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap_err();
    let kind = &ProviderError::of(&err).unwrap().kind;
    assert!(matches!(kind, ProviderErrorKind::RateLimit { .. }) && c1.load(Ordering::SeqCst) == 4);

    let c2 = Arc::new(AtomicUsize::new(0));
    let reply = reg_with(c2.clone(), Some("from q"))?
        .generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await?;
    assert!(
        c2.load(Ordering::SeqCst) == 4
            && reply.text == "from q"
            && reply.route.unwrap().selected == "q/model"
    );
    Ok(())
}
