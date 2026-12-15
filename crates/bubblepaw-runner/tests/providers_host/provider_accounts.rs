//! Account attribution follows the actual registry route for every request kind.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, DecisionProvider, DecisionRequest, DecisionResponse, DecisionUsage,
    ModelRequest, ModelResponse, Provider, ProviderError, ProviderErrorKind, RequestKind,
    RequestUsage, StreamCallback, Usage, capture_request_usage, record_request_usage,
};
use bubblepaw_runner::provider::ProviderRegistry;
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

struct Fixture {
    instrumented: bool,
    fail: bool,
}
impl Fixture {
    fn response(&self, model: &str) -> Result<ModelResponse> {
        let usage = Usage {
            input_tokens: 12,
            output_tokens: 3,
            ..Default::default()
        };
        if self.instrumented {
            let mut row = RequestUsage::new("wire-kind", model);
            row.usage = usage.clone();
            row.failed = self.fail;
            record_request_usage(row);
        }
        if self.fail {
            return Err(ProviderError::new(ProviderErrorKind::Auth, "fail")
                .with_usage(usage)
                .into());
        }
        Ok(ModelResponse {
            text: "done".into(),
            usage: Some(usage),
            ..Default::default()
        })
    }
}
#[async_trait]
impl bubblepaw_core::Branch for Fixture {
    fn view(
        &self,
        _: &ModelRequest,
        _: &dyn Fn(&serde_json::Value) -> usize,
    ) -> bubblepaw_core::BranchView {
        bubblepaw_core::BranchView {
            mapping: Ok(None),
            estimate: Ok(None),
        }
    }
    async fn generate_branch(
        &self,
        req: ModelRequest,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.response(&req.model)
    }
}
#[async_trait]
impl Provider for Fixture {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.response(&req.model)
    }
    fn branch(&self, _: &str) -> Option<&dyn bubblepaw_core::Branch> {
        Some(self)
    }
}
#[async_trait]
impl DecisionProvider for Fixture {
    async fn decide(&self, req: DecisionRequest, _: CancellationToken) -> Result<DecisionResponse> {
        let r = self.response(&req.model)?;
        Ok(DecisionResponse {
            answers: Vec::new(),
            model: req.model,
            usage: DecisionUsage::from(r.usage.unwrap()),
        })
    }
}
fn req(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        session_id: "s".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn account_scopes_fallback_and_omitted_default_track_actual_route() -> Result<()> {
    let fix = Arc::new(Fixture {
        instrumented: true,
        fail: false,
    });
    let mut reg = ProviderRegistry::new("chat", fix.clone());
    reg.insert("alias", fix.clone())?;
    reg.insert_decision("decision", fix)?;
    for p in ["chat", "alias", "decision"] {
        reg.set_account(p, "shared");
    }
    for route in [
        "chat",
        "alias/model",
        "llm/alias/model",
        "decision/model",
        "unqualified",
    ] {
        assert_eq!(reg.account(route), "shared");
    }
    let steps: [Pin<Box<dyn Future<Output = Result<()>> + '_>>; 5] = [
        Box::pin(async {
            reg.generate(req("chat/m"), Arc::new(|_| {}), CancellationToken::new())
                .await
                .map(|_| ())
        }),
        Box::pin(async {
            reg.generate_decision(req("alias/m"), Arc::new(|_| {}), CancellationToken::new())
                .await
                .map(|_| ())
        }),
        Box::pin(async {
            Box::pin(reg.generate_auxiliary(
                req("chat/m"),
                CancellationToken::new(),
                false,
                Duration::ZERO,
            ))
            .await
            .map(|_| ())
        }),
        Box::pin(async {
            bubblepaw_core::Branch::generate_branch(&reg, req("alias/m"), CancellationToken::new())
                .await
                .map(|_| ())
        }),
        Box::pin(async {
            reg.decide(
                DecisionRequest {
                    model: "decision/m".into(),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .map(|_| ())
        }),
    ];
    let mut rows = Vec::new();
    for op in steps {
        let (res, cap) = capture_request_usage("s", None, RequestKind::Main, op).await;
        res?;
        rows.extend(cap);
    }
    assert_eq!(
        rows.iter().map(|r| r.provider.as_str()).collect::<Vec<_>>(),
        ["chat", "alias", "chat", "alias", "decision"]
    );
    assert!(
        rows.iter()
            .all(|r| r.account == "shared" && r.usage.input_tokens == 12)
    );

    let mut reg2 = ProviderRegistry::new(
        "first",
        Arc::new(Fixture {
            instrumented: true,
            fail: true,
        }),
    );
    reg2.insert(
        "second",
        Arc::new(Fixture {
            instrumented: false,
            fail: false,
        }),
    )?;
    reg2.set_account("first", "first-acct");
    reg2.set_account("second", "second-acct");
    reg2.set_model_fallbacks("first/m".into(), vec!["second/m".into()])?;
    let (res, r2) = capture_request_usage(
        "s",
        None,
        RequestKind::Main,
        reg2.generate(req("first/m"), Arc::new(|_| {}), CancellationToken::new()),
    )
    .await;
    res?;
    assert!(
        r2.len() == 2 && r2[0].provider == "first" && r2[0].account == "first-acct" && r2[0].failed
    );
    assert!(r2[1].provider == "second" && r2[1].account == "second-acct" && !r2[1].failed);

    let f3 = Arc::new(Fixture {
        instrumented: true,
        fail: false,
    });
    let mut reg3 = ProviderRegistry::new("default", f3.clone());
    reg3.insert("other", f3)?;
    let (res, r3) = capture_request_usage(
        "s",
        None,
        RequestKind::Main,
        reg3.generate(req("other/m"), Arc::new(|_| {}), CancellationToken::new()),
    )
    .await;
    res?;
    assert!(r3.len() == 1 && r3[0].provider == "other" && r3[0].account == "other");
    Ok(())
}
