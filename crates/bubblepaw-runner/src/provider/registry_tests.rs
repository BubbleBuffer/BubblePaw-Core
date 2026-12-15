use super::*;
use crate::provider::MessagesProvider;
use async_trait::async_trait;
use bubblepaw_core::{
    Branch, BranchView, Harness, HarnessConfig, LastRequestUsage, ProviderError, ProviderErrorKind,
    Question, QuestionKind, Role, RunOptions, ToolRegistry, Usage,
};
use serde_json::json;
use std::collections::VecDeque;

struct ForkOnly {
    requests: Mutex<Vec<ModelRequest>>,
}
#[async_trait]
impl Branch for ForkOnly {
    fn view(&self, _: &ModelRequest, _: &dyn Fn(&serde_json::Value) -> usize) -> BranchView {
        BranchView {
            mapping: Ok(None),
            estimate: Ok(None),
        }
    }
    async fn generate_branch(
        &self,
        request: ModelRequest,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.requests.lock().unwrap().push(request);
        Err(ProviderError::new(ProviderErrorKind::Auth, "branch rejected").into())
    }
}
#[async_trait]
impl Provider for ForkOnly {
    fn branch(&self, _: &str) -> Option<&dyn Branch> {
        Some(self)
    }
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        panic!("fork must use its isolated dispatch boundary");
    }
}

#[derive(Clone, Copy)]
enum Step {
    Auth,
    Transient,
    Published,
    Cancelled,
    Success,
}
struct Fixture {
    name: &'static str,
    steps: Mutex<VecDeque<Step>>,
    calls: Arc<Mutex<Vec<String>>>,
}
#[async_trait]
impl Provider for Fixture {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        self.calls.lock().unwrap().push(self.name.into());
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected retry");
        let usage = Usage {
            input_tokens: if matches!(step, Step::Success) { 11 } else { 3 },
            output_tokens: 1,
            ..Default::default()
        };
        if matches!(step, Step::Success) {
            return Ok(ModelResponse {
                text: "done".into(),
                usage: Some(usage),
                ..Default::default()
            });
        }
        if matches!(step, Step::Cancelled) {
            cancellation.cancel();
        }
        let mut error = ProviderError::new(
            if matches!(step, Step::Auth) {
                ProviderErrorKind::Auth
            } else {
                ProviderErrorKind::Transient
            },
            if matches!(step, Step::Cancelled) {
                "cancelled"
            } else {
                "fixture failure"
            },
        );
        error.published = matches!(step, Step::Published);
        error.usage = Some(usage);
        Err(error.into())
    }
}

fn fixture(
    name: &'static str,
    steps: impl IntoIterator<Item = Step>,
    calls: &Arc<Mutex<Vec<String>>>,
) -> Arc<dyn Provider> {
    Arc::new(Fixture {
        name,
        steps: Mutex::new(steps.into_iter().collect()),
        calls: calls.clone(),
    })
}

fn request() -> ModelRequest {
    ModelRequest {
        model: "opencode-free/flash-free".into(),
        messages: vec![bubblepaw_core::Message {
            id: "source".into(),
            session_id: "fixture".into(),
            role: Role::User,
            content: bubblepaw_core::text_blocks("summarize"),
            created_at: "now".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn registry(
    paid: impl IntoIterator<Item = Step>,
    calls: &Arc<Mutex<Vec<String>>>,
) -> ProviderRegistry {
    let mut reg = ProviderRegistry::new("opencode-free", fixture("free", [Step::Auth], calls));
    reg.insert("opencode", fixture("go", paid, calls)).unwrap();
    reg.set_model_fallbacks(
        "opencode-free/flash-free".into(),
        vec!["opencode/flash".into()],
    )
    .unwrap();
    reg
}

#[tokio::test]
async fn fork_error_does_not_touch_main_route_or_try_fallbacks() -> Result<()> {
    let exact = Arc::new(ForkOnly {
        requests: Mutex::new(Vec::new()),
    });
    let other = Arc::new(ForkOnly {
        requests: Mutex::new(Vec::new()),
    });
    let mut reg = ProviderRegistry::new("free", exact.clone());
    reg.insert("go", other.clone())?;
    reg.set_model_fallbacks("free/flash-free".into(), vec!["go/flash".into()])?;
    assert_eq!(
        reg.routes("free/flash-free"),
        vec!["free/flash-free", "go/flash"]
    );
    assert_eq!(reg.routes("go/flash"), vec!["go/flash"]);
    let mut req = request();
    req.model = "free/flash-free".into();
    req.history = bubblepaw_core::HistoryCursor::fresh();
    assert!(
        reg.generate_branch(req, CancellationToken::new())
            .await
            .is_err()
    );
    assert!(other.requests.lock().unwrap().is_empty());
    let reqs = exact.requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].model, "flash-free");
    assert!(reqs[0].session_id.is_empty());
    assert_eq!(reqs[0].history, bubblepaw_core::HistoryCursor::default());
    assert_eq!(
        reg.routes("free/flash-free"),
        vec!["free/flash-free", "go/flash"]
    );
    Ok(())
}

#[tokio::test]
async fn auxiliary_fallback_retry_sticky_and_no_retry_guards() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let reg = registry(
        [
            Step::Transient,
            Step::Success,
            Step::Transient,
            Step::Success,
        ],
        &calls,
    );
    let first = reg
        .generate_auxiliary(request(), CancellationToken::new(), false, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(calls.lock().unwrap().as_slice(), ["free", "go", "go"]);
    assert_eq!(first.usage.as_ref().unwrap().input_tokens, 17);
    assert_eq!(
        first.last_request_usage.as_ref().unwrap().input_tokens,
        Some(11)
    );
    assert_eq!(
        ProviderRegistry::selected_model(&first),
        Some("opencode/flash")
    );
    let second = reg
        .generate_auxiliary(request(), CancellationToken::new(), false, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["free", "go", "go", "go", "go"]
    );
    assert_eq!(second.usage.as_ref().unwrap().input_tokens, 14);

    let calls = Arc::new(Mutex::new(Vec::new()));
    let exhausted = registry([Step::Transient; 4], &calls);
    let err = exhausted
        .generate_auxiliary(request(), CancellationToken::new(), false, Duration::ZERO)
        .await
        .unwrap_err();
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["free", "go", "go", "go", "go"]
    );
    assert_eq!(
        ProviderError::of(&err)
            .unwrap()
            .usage
            .as_ref()
            .unwrap()
            .input_tokens,
        15
    );

    for step in [Step::Published, Step::Cancelled] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let r = registry([step], &calls);
        assert!(
            r.generate_auxiliary(request(), CancellationToken::new(), false, Duration::ZERO)
                .await
                .is_err()
        );
        assert_eq!(calls.lock().unwrap().as_slice(), ["free", "go"]);
    }

    let calls = Arc::new(Mutex::new(Vec::new()));
    let r = registry([Step::Transient, Step::Published], &calls);
    assert!(
        r.generate(request(), Arc::new(|_| {}), CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(calls.lock().unwrap().as_slice(), ["free", "go", "go"]);
}

struct IdentityFixture {
    fail: bool,
    seen: Arc<Mutex<Vec<String>>>,
}
#[async_trait]
impl Provider for IdentityFixture {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.seen.lock().unwrap().push(req.model);
        if self.fail {
            return Err(ProviderError::new(ProviderErrorKind::Auth, "free unavailable").into());
        }
        Ok(ModelResponse {
            text: "{\"safe\":true}".into(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn llm_decisions_report_raw_selected_model_without_changing_routed_dispatch() {
    for fallback in [false, true] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut reg = ProviderRegistry::new(
            "main",
            Arc::new(IdentityFixture {
                fail: fallback,
                seen: seen.clone(),
            }),
        );
        if fallback {
            reg.insert(
                "opencode",
                Arc::new(IdentityFixture {
                    fail: false,
                    seen: seen.clone(),
                }),
            )
            .unwrap();
            reg.set_model_fallbacks(
                "main/vendor/raw-model".into(),
                vec!["opencode/vendor/fallback-model".into()],
            )
            .unwrap();
        }
        let resp = reg
            .decide_with_reasoning(
                DecisionRequest {
                    model: "llm/main/vendor/raw-model".into(),
                    input: "synthetic".into(),
                    questions: vec![Question {
                        name: "safe".into(),
                        instructions: "Safe?".into(),
                        kind: QuestionKind::Predicate,
                    }],
                    session_id: Some("fixture".into()),
                    reasoning_effort: Default::default(),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap()
            .0;
        let expected = if fallback {
            "vendor/fallback-model"
        } else {
            "vendor/raw-model"
        };
        assert_eq!(resp.model, expected);
        assert_eq!(seen.lock().unwrap()[0], "vendor/raw-model");
        if fallback {
            assert_eq!(seen.lock().unwrap()[1], expected);
        }
    }
}

#[test]
fn messages_token_estimate_through_a_route_drops_foreign_signed_thinking() -> Result<()> {
    let provider = Arc::new(MessagesProvider::api_key(
        "synthetic-key",
        "http://127.0.0.1:1",
    )?);
    let mut assistant = bubblepaw_core::Message {
        id: "fixture-message".into(),
        session_id: "fixture-session".into(),
        role: Role::Assistant,
        content: bubblepaw_core::text_blocks("done"),
        ..Default::default()
    };
    assistant.provider_state = Some(bubblepaw_core::with_provider_state_origin(
        json!({"adapter":"anthropic-messages","content":[{"type":"thinking","thinking":"readable thought","signature":"opaque"},{"type":"text","text":"done"}]}),
        "anthropic-messages",
        Some("test"),
        "native",
    )?);
    assistant.provider_state.as_mut().unwrap()["_bubblepaw_route_origin"] =
        json!({"provider": "route", "endpoint": "http://127.0.0.1:2"});
    let req = ModelRequest {
        model: "route/test".into(),
        system_prompt: "stable".into(),
        messages: vec![
            request().messages.remove(0),
            assistant,
            request().messages.remove(0),
        ],
        ..Default::default()
    };
    let mut reg = ProviderRegistry::new("route", provider);
    reg.configure_route("route", "http://127.0.0.1:1".into(), Default::default());
    assert_eq!(
        reg.estimate_input_tokens(&req, &|v| {
            assert!(!v.to_string().contains("readable thought"));
            456
        })?,
        Some(456)
    );
    Ok(())
}

struct MeteredRounds {
    outputs: Vec<Option<u64>>,
    reject_after_metering: bool,
}
#[async_trait]
impl Provider for MeteredRounds {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let mut total = Usage::default();
        for output in &self.outputs {
            let response = ModelResponse {
                text: "partial".into(),
                usage: Some(Usage {
                    output_tokens: output.unwrap_or(0),
                    ..Default::default()
                }),
                last_request_usage: Some(LastRequestUsage {
                    input_tokens: None,
                    output_tokens: *output,
                }),
                ..Default::default()
            };
            let mut meter = crate::provider::PhysicalRequest::new("adapter", &req.model);
            meter.finish_response(&response);
            total.add(response.usage.as_ref().unwrap());
        }
        if self.reject_after_metering {
            return Err(ProviderError::new(ProviderErrorKind::Auth, "rejected").into());
        }
        Ok(ModelResponse {
            text: "joined".into(),
            usage: Some(total),
            last_request_usage: Some(LastRequestUsage {
                input_tokens: None,
                output_tokens: self.outputs.last().copied().flatten(),
            }),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn physical_metering_discards_rejected_reply_and_distinguishes_omitted_vs_zero() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("metered fallback")?;
    let mut reg = ProviderRegistry::new(
        "primary",
        Arc::new(MeteredRounds {
            outputs: vec![Some(11)],
            reject_after_metering: true,
        }),
    )
    .with_retry_policy(RetryPolicy::once());
    reg.insert(
        "fallback",
        Arc::new(MeteredRounds {
            outputs: vec![Some(7)],
            reject_after_metering: false,
        }),
    )?;
    reg.set_model_fallbacks("primary/model".into(), vec!["fallback/model".into()])?;
    let harness = Harness::new(
        store.clone(),
        Arc::new(reg),
        ToolRegistry::new(),
        HarnessConfig {
            model: "primary/model".into(),
            ..Default::default()
        },
    );
    let run = harness
        .prompt(&session.id, "hello", RunOptions::default())
        .await?;
    assert_eq!(run.status, "completed");
    assert_eq!(
        store.reported_message_tokens(&session.id, 0..=i64::MAX)?[1].tokens,
        Some(7)
    );
    let billing = store.request_usage()?;
    assert_eq!(billing.len(), 2);
    assert!(billing.iter().all(|r| !r.failed));
    assert!(
        billing
            .iter()
            .any(|r| r.provider == "primary" && r.usage.output_tokens == 11)
    );
    assert!(
        billing
            .iter()
            .any(|r| r.provider == "fallback" && r.usage.output_tokens == 7)
    );

    for (outputs, expected) in [
        (vec![None, Some(7)], None),
        (vec![Some(0), Some(7)], Some(7)),
        (vec![Some(0), Some(0)], Some(0)),
    ] {
        let s = store.create_session("omitted vs zero")?;
        let r = ProviderRegistry::new(
            "native",
            Arc::new(MeteredRounds {
                outputs,
                reject_after_metering: false,
            }),
        )
        .with_retry_policy(RetryPolicy::once());
        let h = Harness::new(
            store.clone(),
            Arc::new(r),
            ToolRegistry::new(),
            HarnessConfig {
                model: "native/model".into(),
                ..Default::default()
            },
        );
        assert_eq!(
            h.prompt(&s.id, "hello", RunOptions::default())
                .await?
                .status,
            "completed"
        );
        assert_eq!(
            store.reported_message_tokens(&s.id, 0..=i64::MAX)?[1].tokens,
            expected
        );
    }
    Ok(())
}
