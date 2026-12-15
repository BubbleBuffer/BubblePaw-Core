use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    Answer, AnswerKind, CancellationToken, DecisionProvider, DecisionRequest, DecisionResponse,
    DecisionUsage, Harness, HarnessConfig, ModelRequest, ModelResponse, Provider, ProviderError,
    ProviderErrorKind, RequestKind, RunOptions, Store, StreamCallback, ToolRegistry, Usage,
};
use bubblepaw_runner::{
    episode_models::{EpisodeModelConfig, EpisodeModels, HttpEpisodeModels, SummaryInput},
    model_roles::{ModelRole, ModelRoles},
    provider::{ProviderRegistry, RetryPolicy},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

struct Fixture(AtomicUsize, bool, bool);
fn usage() -> Usage {
    Usage {
        input_tokens: 19,
        output_tokens: 7,
        cache_read_tokens: 11,
        cache_creation_tokens: 3,
        reasoning_tokens: Some(2),
    }
}
fn transient() -> anyhow::Error {
    ProviderError::new(ProviderErrorKind::Transient, "fail")
        .with_usage(usage())
        .into()
}
#[async_trait]
impl Provider for Fixture {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        if self.2 {
            return Err(transient());
        }
        Ok(ModelResponse {
            text: "# Fix\nFacts.".into(),
            usage: Some(usage()),
            ..Default::default()
        })
    }
}
#[async_trait]
impl DecisionProvider for Fixture {
    async fn decide(&self, req: DecisionRequest, _: CancellationToken) -> Result<DecisionResponse> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 && self.1 {
            return Err(transient());
        }
        let kind = AnswerKind::Choice {
            choice: "none".into(),
            probabilities: vec![("none".into(), 1.0)],
        };
        Ok(DecisionResponse {
            model: req.model,
            answers: vec![Answer {
                name: "choice".into(),
                kind,
            }],
            usage: DecisionUsage::from(usage()),
        })
    }
}
fn registry(store: &Store, fail_first: bool) -> Result<(Arc<ProviderRegistry>, ModelRoles)> {
    let fix = Arc::new(Fixture(AtomicUsize::new(0), fail_first, false));
    let mut reg = ProviderRegistry::new("fixture", fix.clone());
    reg.insert_decision("decision", fix)?;
    reg.set_usage_store(store.clone());
    let mut r = ModelRoles::for_models("fixture/model".into());
    r.approver.models = vec!["decision/sample".into()];
    Ok((Arc::new(reg), r))
}

#[tokio::test]
async fn main_summary_decision_retries_and_fallback_write_separate_rows() -> Result<()> {
    let store = Store::in_memory()?;
    let sid = store.create_session("usage")?.id;
    let (reg, roles) = registry(&store, false)?;
    let cfg = HarnessConfig {
        model: "fixture/model".into(),
        ..Default::default()
    };
    Harness::new(store.clone(), reg.clone(), ToolRegistry::new(), cfg)
        .prompt(&sid, "retain", RunOptions::default())
        .await?;
    let mcfg = EpisodeModelConfig {
        roles: roles.clone(),
        retry_base_delay: Duration::ZERO,
    };
    HttpEpisodeModels::from_registry(mcfg, reg, None)?
        .summarize(SummaryInput {
            focus: None,
            session_id: sid.clone(),
            previous_summary: None,
            turn_request: None,
            episode_text: "fact".into(),
            cap: 100,
        })
        .await?;
    let rows = store.request_usage()?;
    assert!(rows.len() == 2 && rows[0].request_id != rows[1].request_id);
    for kind in [RequestKind::Main, RequestKind::SummaryFork] {
        let r = rows.iter().find(|r| r.kind == kind).unwrap();
        assert!(
            r.session_id == sid
                && r.usage == usage()
                && !r.failed
                && r.run_id.is_some() == (kind == RequestKind::Main)
        );
        assert!(r.provider == "fixture" && r.model == "model");
    }

    let s2 = Store::in_memory()?;
    let sid2 = s2.create_session("retries")?.id;
    let (reg2, roles2) = registry(&s2, true)?;
    let role = ModelRole {
        repeats: Some(2),
        ..roles2.approver
    };
    let dr = DecisionRequest {
        session_id: Some(sid2),
        ..Default::default()
    };
    let resp = role
        .decide_with_retry(
            &reg2,
            dr,
            CancellationToken::new(),
            Duration::ZERO,
            Arc::new(|_, _, _| {}),
        )
        .await?;
    let rows2 = s2.request_usage()?;
    assert!(
        rows2.len() == 3
            && rows2.iter().filter(|r| r.failed).count() == 1
            && resp.usage.input_tokens == 3 * usage().input_tokens
    );
    for r in rows2 {
        assert!(r.kind == RequestKind::Decider && r.provider == "decision" && r.model == "sample");
        assert_eq!(
            r.usage,
            if r.failed {
                usage()
            } else {
                Usage {
                    reasoning_tokens: None,
                    ..usage()
                }
            }
        );
    }

    let s3 = Store::in_memory()?;
    let sid3 = s3.create_session("fb")?.id;
    let mut reg3 = ProviderRegistry::new(
        "failed",
        Arc::new(Fixture(AtomicUsize::new(0), false, true)),
    );
    reg3.insert(
        "fallback",
        Arc::new(Fixture(AtomicUsize::new(0), false, false)),
    )?;
    reg3.set_model_fallbacks("failed/first".into(), vec!["fallback/second".into()])?;
    reg3.set_retry_policy(RetryPolicy::once());
    reg3.set_usage_store(s3.clone());
    let req = ModelRequest {
        session_id: sid3.clone(),
        model: "failed/first".into(),
        ..Default::default()
    };
    reg3.generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await?;
    let r3 = s3.request_usage()?;
    let (f, ok) = (
        r3.iter().find(|r| r.failed).unwrap(),
        r3.iter().find(|r| !r.failed).unwrap(),
    );
    assert!(
        r3.len() == 2
            && f.provider == "failed"
            && f.model == "first"
            && ok.provider == "fallback"
            && ok.model == "second"
    );
    assert!(
        r3.iter()
            .all(|r| r.session_id == sid3 && r.usage == usage())
    );
    Ok(())
}
