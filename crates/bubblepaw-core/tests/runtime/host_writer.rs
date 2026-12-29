//! The host preparation hook writes per-request context through ContextWriter.
//! Reminders land at the tail; hooks and later resolver values cannot replace
//! the chat's persisted system prompt.
use crate::support::{RecordedObservations, ScriptProvider, reply};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bubblepaw_core::{
    ContextPreparation, Harness, HarnessConfig, ModelRequest, Observation, ObservationMode,
    PrepareCall, PrepareMode, PreparedContext, Provider, RunOptions, Store, ToolRegistry,
};
use std::sync::{Arc, Mutex};

/// A host hook with one live fact: either mutates `system_prompt` directly
/// (blocked after session creation) or writes a `project` reminder.
#[derive(Default)]
struct Host {
    project: Mutex<String>,
    edit_prompt: bool,
}
#[async_trait]
impl ContextPreparation for Host {
    async fn prepare(&self, call: PrepareCall<'_>) -> Result<PreparedContext> {
        let mut request = call.request;
        let project = self.project.lock().unwrap().clone();
        if self.edit_prompt {
            request
                .system_prompt
                .push_str(&format!("\nCurrent project: {project}"));
        } else {
            call.writer
                .remind("project", &format!("Current project: {project}"));
        }
        Ok(PreparedContext {
            request,
            notice: None,
            usage: None,
        })
    }
}

/// Writes the manual compaction focus as a reminder, the way a host would.
#[derive(Default)]
struct FocusHost;
#[async_trait]
impl ContextPreparation for FocusHost {
    async fn prepare(&self, call: PrepareCall<'_>) -> Result<PreparedContext> {
        if let PrepareMode::Compact { focus } = call.mode {
            call.writer
                .remind("compaction_focus", focus.unwrap_or("none"));
        }
        Ok(PreparedContext {
            request: call.request,
            notice: None,
            usage: None,
        })
    }
}

struct Fixture {
    harness: Harness,
    provider: Arc<ScriptProvider>,
    records: Arc<RecordedObservations>,
    session: String,
}
fn fixture_with(
    context: Arc<dyn ContextPreparation>,
    resolver: Option<bubblepaw_core::SystemPromptResolver>,
    replies: usize,
) -> Result<Fixture> {
    let store = Store::in_memory()?;
    let session = store.create_session("host writer")?.id;
    let provider = ScriptProvider::new((0..replies).map(|_| reply("ok")));
    let records = Arc::new(RecordedObservations::default());
    let harness = Harness::new(
        store,
        provider.clone(),
        ToolRegistry::new(),
        HarnessConfig {
            context,
            system_prompt_resolver: resolver,
            observation: Some(Observation {
                sink: records.clone(),
                mode: ObservationMode::Metadata,
                max_payload_bytes: 0,
            }),
            ..Default::default()
        },
    );
    Ok(Fixture {
        harness,
        provider,
        records,
        session,
    })
}
impl Fixture {
    async fn prompt(&self, text: &str) -> Result<()> {
        let run = self
            .harness
            .prompt(&self.session, text, RunOptions::default())
            .await?;
        if run.status != "completed" {
            return Err(anyhow!("run ended {}", run.status));
        }
        Ok(())
    }
    fn builds(&self) -> Vec<serde_json::Value> {
        self.records
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.kind == "context_built")
            .map(|r| r.metrics.clone())
            .collect()
    }
}

#[tokio::test]
async fn hook_reminders_land_at_tail_dedup_and_cannot_replace_chat_prefix_or_resolver() -> Result<()>
{
    let host = Arc::new(Host::default());
    *host.project.lock().unwrap() = "alpha".into();
    let f = fixture_with(host.clone(), None, 3)?;
    f.prompt("one").await?;
    f.prompt("two").await?;
    *host.project.lock().unwrap() = "beta".into();
    f.prompt("three").await?;
    let requests = f.provider.requests();
    let tail = |i: usize| requests[i].messages.last().unwrap().text().into_owned();
    assert_eq!(
        tail(0),
        "<harness kind=\"project\">Current project: alpha</harness>"
    );
    assert_eq!(tail(1), "two");
    assert_eq!(
        tail(2),
        "<harness kind=\"project\">Current project: beta</harness>"
    );
    assert!(
        requests
            .iter()
            .all(|r| r.system_prompt == requests[0].system_prompt)
    );
    assert!(f.builds().iter().all(|b| b.get("frozen_writer").is_none()));

    // Direct prompt mutation and later resolver bumps stay frozen per chat; new chats pick up v2.
    let version = Arc::new(Mutex::new(1));
    let rv = version.clone();
    let resolver: bubblepaw_core::SystemPromptResolver =
        Arc::new(move |_, base| Ok(format!("{base}\nMemory v{}", rv.lock().unwrap())));
    let edit_host = Arc::new(Host {
        edit_prompt: true,
        project: Mutex::new("alpha".into()),
    });
    let f2 = fixture_with(edit_host.clone(), Some(resolver), 4)?;
    f2.prompt("one").await?;
    *edit_host.project.lock().unwrap() = "beta".into();
    *version.lock().unwrap() = 2;
    f2.prompt("two").await?;
    let r2 = f2.provider.requests();
    assert_eq!(r2[0].system_prompt, r2[1].system_prompt);
    assert!(!r2[0].system_prompt.contains("Current project:"));
    assert!(r2[1].system_prompt.ends_with("Memory v1"));
    let fresh = f2.harness.store().create_session("fresh")?.id;
    assert_eq!(
        f2.harness
            .prompt(&fresh, "fresh", RunOptions::default())
            .await?
            .status,
        "completed"
    );
    assert!(
        f2.provider
            .requests()
            .last()
            .unwrap()
            .system_prompt
            .ends_with("Memory v2")
    );
    Ok(())
}

#[tokio::test]
async fn compaction_focus_written_by_the_hook_reaches_the_next_request_tail() -> Result<()> {
    let f = fixture_with(Arc::new(FocusHost), None, 1)?;
    f.harness
        .compact_session(&f.session, Some("Keep the schema decisions"))
        .await?;
    f.prompt("after compaction").await?;
    let requests = f.provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].messages.last().unwrap().text(),
        "<harness kind=\"compaction_focus\">Keep the schema decisions</harness>"
    );
    Ok(())
}

#[tokio::test]
async fn budget_recovery_without_frontier_progress_stops_without_delivering_reminders() -> Result<()>
{
    #[derive(Default)]
    struct StalledHost(Mutex<Vec<PrepareMode<'static>>>);
    #[async_trait]
    impl ContextPreparation for StalledHost {
        async fn prepare(&self, call: PrepareCall<'_>) -> Result<PreparedContext> {
            let mode = match call.mode {
                PrepareMode::Request => PrepareMode::Request,
                PrepareMode::Pressure {
                    additional_tokens,
                    additional_bytes,
                } => PrepareMode::Pressure {
                    additional_tokens,
                    additional_bytes,
                },
                PrepareMode::Compact { .. } => unreachable!(),
            };
            self.0.lock().unwrap().push(mode);
            call.writer.remind("fixture", "pending until admitted");
            Ok(PreparedContext {
                request: call.request,
                notice: None,
                usage: None,
            })
        }
        fn validate_prepared_request(
            &self,
            _: &str,
            _: &ModelRequest,
            _: Arc<dyn Provider>,
        ) -> Result<()> {
            Err(bubblepaw_core::ContextBudgetExceeded {
                additional_tokens: 7,
                additional_bytes: 23,
                message: "Prepared request including harness reminders exceeds the context budget (101 > 100 tokens)".into(),
            }.into())
        }
    }
    let host = Arc::new(StalledHost::default());
    let f = fixture_with(host.clone(), None, 0)?;
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        f.harness
            .prompt(&f.session, "stay bounded", RunOptions::default()),
    )
    .await??;
    assert_eq!(run.status, "failed");
    assert_eq!(
        *host.0.lock().unwrap(),
        vec![
            PrepareMode::Request,
            PrepareMode::Request,
            PrepareMode::Pressure {
                additional_tokens: 7,
                additional_bytes: 23
            }
        ]
    );
    assert!(f.provider.requests().is_empty());
    assert!(f.builds().is_empty());
    assert_eq!(f.harness.store().messages(&f.session)?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn pressure_preparation_is_spent_before_recovering_after_a_reminder_refresh() -> Result<()> {
    #[derive(Default)]
    struct PressureOnce {
        modes: Mutex<Vec<PrepareMode<'static>>>,
        frontier: Mutex<i64>,
        rejected: Mutex<bool>,
    }
    #[async_trait]
    impl ContextPreparation for PressureOnce {
        async fn prepare(&self, call: PrepareCall<'_>) -> Result<PreparedContext> {
            let mode = match call.mode {
                PrepareMode::Request => PrepareMode::Request,
                PrepareMode::Pressure {
                    additional_tokens,
                    additional_bytes,
                } => PrepareMode::Pressure {
                    additional_tokens,
                    additional_bytes,
                },
                PrepareMode::Compact { .. } => unreachable!(),
            };
            self.modes.lock().unwrap().push(mode);
            if matches!(call.mode, PrepareMode::Pressure { .. }) {
                *self.frontier.lock().unwrap() += 1;
                call.writer.remind("compaction", "context compacted");
            }
            Ok(PreparedContext {
                request: call.request,
                notice: None,
                usage: None,
            })
        }
        fn history_frontier(&self, _: &str) -> Result<Option<i64>> {
            Ok(Some(*self.frontier.lock().unwrap()))
        }
        fn validate_prepared_request(
            &self,
            _: &str,
            _: &ModelRequest,
            _: Arc<dyn Provider>,
        ) -> Result<()> {
            let mut rejected = self.rejected.lock().unwrap();
            if !*rejected {
                *rejected = true;
                return Err(bubblepaw_core::ContextBudgetExceeded {
                    additional_tokens: 7,
                    additional_bytes: 23,
                    message: "Prepared request exceeds the context budget".into(),
                }
                .into());
            }
            Ok(())
        }
    }
    let host = Arc::new(PressureOnce::default());
    let f = fixture_with(host.clone(), None, 1)?;
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        f.harness
            .prompt(&f.session, "compact once", RunOptions::default()),
    )
    .await??;
    assert_eq!(run.status, "completed", "{:?}", run.error);
    assert_eq!(
        *host.modes.lock().unwrap(),
        vec![
            PrepareMode::Request,
            PrepareMode::Pressure {
                additional_tokens: 7,
                additional_bytes: 23
            },
            PrepareMode::Request,
        ]
    );
    assert_eq!(f.provider.requests().len(), 1);
    Ok(())
}
