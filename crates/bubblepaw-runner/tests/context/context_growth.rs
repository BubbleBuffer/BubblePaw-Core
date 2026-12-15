#[allow(unused_imports)]
use crate::episode_fixture;
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, Message, ModelRequest, ModelResponse, Provider,
    Role, RunOptions, Store, StreamCallback, ToolCall, ToolRegistry, Usage,
};
use bubblepaw_runner::{
    artifacts::ArtifactStore,
    codemode::CodeMode,
    episode_models::{EpisodeModels, SummaryInput, SummaryResult},
    episode_worker::EpisodeWorker,
    summarization::{SUMMARY_PROMPT, SummarizingContext, SummaryConfig},
};
use episode_fixture::new_episode_worker;
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct OfflineActions {
    plans: Mutex<VecDeque<Vec<Value>>>,
    acted_on: Mutex<HashSet<String>>,
    requests: Mutex<Vec<ModelRequest>>,
}
impl OfflineActions {
    fn schedule(&self, cells: &[&str]) {
        self.plans
            .lock()
            .unwrap()
            .push_back(cells.iter().map(|code| json!({"code":code})).collect());
    }
    fn schedule_with_limit(&self, cells: &[&str], max_output_tokens: usize) {
        self.plans.lock().unwrap().push_back(
            cells
                .iter()
                .map(|code| json!({"code":code,"maxOutputTokens":max_output_tokens}))
                .collect(),
        );
    }
    fn summary_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.system_prompt == SUMMARY_PROMPT)
            .count()
    }
}
#[async_trait]
impl Provider for OfflineActions {
    async fn generate(
        &self,
        request: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let summary = request.system_prompt == SUMMARY_PROMPT;
        self.requests.lock().unwrap().push(request.clone());
        if summary {
            return Ok(ModelResponse { text: "# Completed JS action\nThe bounded JS action finished; retain its findings and continue the literal latest user request.".into(), ..Default::default() });
        }
        let user = request
            .messages
            .iter()
            .rfind(|m| m.role == Role::User)
            .unwrap();
        let first_request = self.acted_on.lock().unwrap().insert(user.id.clone());
        if first_request && let Some(cells) = self.plans.lock().unwrap().pop_front() {
            return Ok(ModelResponse {
                tool_calls: cells
                    .into_iter()
                    .map(|arguments| ToolCall {
                        id: uuid::Uuid::new_v4().to_string(),
                        name: "js".into(),
                        arguments,
                    })
                    .collect(),
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            text: "Continued after the action.".into(),
            ..Default::default()
        })
    }
}

struct FakeEpisodes;
#[async_trait]
impl EpisodeModels for FakeEpisodes {
    async fn summarize(&self, _: SummaryInput) -> Result<SummaryResult> {
        Ok(SummaryResult {
            title: "Completed action".into(),
            summary: "Evidence retained; continue.".into(),
            model: "fake".into(),
            usage: Usage::default(),
            reasoning: None,
        })
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    store: Store,
    harness: Harness,
    provider: Arc<OfflineActions>,
    policy: Arc<SummarizingContext>,
    session: String,
    _worker: Arc<EpisodeWorker>,
}

fn estimated_output_tokens(text: &str) -> Result<usize> {
    Ok(
        tiktoken_rs::bpe_for_tokenizer(tiktoken_rs::tokenizer::Tokenizer::O200kBase)?
            .encode_ordinary(text)
            .len(),
    )
}

fn spilled_response(fixture: &Fixture, receipt: &Value) -> Result<String> {
    let path = receipt["fullOutput"]["path"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Truncation receipt has no spill path"))?;
    let path = Path::new(path);
    assert!(path.is_absolute());
    let directory = fixture
        .store
        .data_dir()
        .unwrap()
        .join("spill")
        .join(&fixture.session);
    assert_eq!(path.parent(), Some(directory.as_path()));
    assert_eq!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("txt")
    );
    let full = std::fs::read_to_string(path)?;
    assert_eq!(
        receipt["fullOutput"]["bytes"].as_u64(),
        Some(full.len() as u64)
    );
    Ok(full)
}
impl Fixture {
    fn new(cap: usize, window: Option<usize>) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let store = Store::open(root.path().join("archive.sqlite"))?;
        let session = store.create_session("adversarial growth")?.id;
        let artifacts = Arc::new(ArtifactStore::new(
            root.path(),
            store.data_dir().unwrap().join("artifacts"),
        )?);
        let manager = Arc::new(CodeMode::new(root.path().to_owned(), artifacts)?);
        let mut tools = ToolRegistry::new();
        manager.register(&mut tools, &store)?;
        let provider = Arc::new(OfflineActions::default());
        let policy = Arc::new(SummarizingContext::new(
            store.clone(),
            provider.clone(),
            SummaryConfig {
                threshold_cap: cap,
                lcm: bubblepaw_runner::summarization::LcmConfig {
                    // This fixture's caps are synthetic input-only budgets.
                    output_reserve_tokens: 0,
                    ..Default::default()
                },
                context_window: window,
                ..Default::default()
            },
            None,
        )?);
        let worker = new_episode_worker(store.clone(), Arc::new(FakeEpisodes), policy.clone());
        policy.set_episode_worker(&worker);
        let harness = Harness::new(
            store.clone(),
            provider.clone(),
            tools,
            HarnessConfig {
                execution_mode: bubblepaw_core::ExecutionMode::Js,
                context: policy.clone(),
                ..Default::default()
            },
        );
        Ok(Self {
            _root: root,
            store,
            harness,
            provider,
            policy,
            session,
            _worker: worker,
        })
    }
    async fn prompt(&self, input: &str) -> Result<bubblepaw_core::Run> {
        tokio::time::timeout(
            Duration::from_secs(30),
            self.harness
                .prompt(&self.session, input, RunOptions::default()),
        )
        .await?
    }
    fn seed(&self, text: String) -> Result<Vec<Message>> {
        let chars: Vec<_> = text.chars().collect();
        let turns = chars.chunks(40000).flat_map(|chunk| {
            [
                (Role::User, chunk.iter().collect::<String>()),
                (Role::Assistant, "Previous work retained.".into()),
            ]
        });
        let messages: Vec<_> = turns
            .map(|(role, content)| Message {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: self.session.clone(),
                role,
                content: bubblepaw_core::text_blocks(content),
                tool_calls: vec![],
                tool_call_id: None,
                origin: None,
                provider_state: None,
                created_at: "2026-10-01T00:00:00Z".into(),
                ..Default::default()
            })
            .collect();
        self.store.append_batch(&messages)?;
        self.store.messages(&self.session)
    }

    fn assert_summarized_continuation(
        &self,
        original: &[Message],
        latest: &str,
        outputs: &[String],
        threshold: usize,
        summarize_latest_group: bool,
    ) -> Result<()> {
        let archive = self.store.messages(&self.session)?;
        assert_eq!(
            serde_json::to_value(&archive[..original.len()])?,
            serde_json::to_value(original)?
        );
        let tools: Vec<_> = archive.iter().filter(|m| m.role == Role::Tool).collect();
        assert_eq!(tools.len(), outputs.len(), "Every action ran exactly once");
        for (tool, output) in tools.iter().zip(outputs) {
            assert!(!tool.is_error);
            assert_eq!(tool.text(), serde_json::to_string(output)?);
        }
        let groups: Vec<_> = archive
            .iter()
            .filter(|m| !m.tool_calls.is_empty())
            .collect();
        assert_eq!(groups.len(), 1, "One assistant action group was executed");
        assert_eq!(groups[0].tool_calls.len(), outputs.len());
        let call_ids: HashSet<_> = groups[0].tool_calls.iter().map(|call| &call.id).collect();
        assert_eq!(
            call_ids,
            tools
                .iter()
                .map(|tool| tool.tool_call_id.as_ref().unwrap())
                .collect()
        );
        let publications = self.store.outputs(&self.session, 32)?;
        for index in 0..outputs.len() {
            let marker = format!("growth-action-{index}");
            assert_eq!(
                publications
                    .iter()
                    .filter(
                        |output| output.output["type"] == "text" && output.output["text"] == marker
                    )
                    .count(),
                1,
                "Completed publication {marker} must not be replayed"
            );
        }
        let view = self.store.context_view(&self.session)?.unwrap();
        assert!(view.masked_tool_output_ids.is_empty());
        assert!(view.clipped_tool_call_ids.is_empty());
        let frontier = view.frontier.expect("Actual summary coverage was applied");
        let group_start = self.store.message_seq(&self.session, &groups[0].id)?;
        let group_end = self
            .store
            .message_seq(&self.session, &tools.last().unwrap().id)?;
        assert!(
            frontier < group_start || frontier >= group_end,
            "The view must not split a call/result group"
        );
        if summarize_latest_group {
            assert!(
                frontier >= group_end,
                "The complete oversized group is summarized"
            );
        }
        let requests = self.provider.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "Actions followed by one natural continuation"
        );
        let resumed = requests.last().unwrap();
        assert!(self.policy.estimated_tokens(resumed) < threshold);
        let anchor = archive
            .iter()
            .find(|m| bubblepaw_core::is_typed_user(m) && m.text() == latest)
            .unwrap();
        assert_eq!(
            serde_json::to_value(resumed.messages.iter().find(|m| m.id == anchor.id).unwrap())?,
            serde_json::to_value(anchor)?,
            "The actual latest typed instruction stays byte-exact"
        );
        let episodes = self.store.context_episodes(&self.session)?;
        assert!(
            episodes.iter().any(|episode| {
                episode.summary == "Evidence retained; continue."
                    && self
                        .store
                        .message_seq(&self.session, &episode.last_message_id)
                        .unwrap()
                        <= frontier
                    && resumed
                        .messages
                        .iter()
                        .any(|m| m.text().contains(&episode.summary))
            }),
            "The continuation serves a saved episode summary, not just a smaller masked view"
        );
        for message in groups.iter().copied().chain(tools.iter().copied()) {
            if self.store.message_seq(&self.session, &message.id)? <= frontier {
                assert!(resumed.messages.iter().all(|m| m.id != message.id));
            } else {
                assert_eq!(
                    serde_json::to_value(
                        resumed
                            .messages
                            .iter()
                            .find(|m| m.id == message.id)
                            .unwrap()
                    )?,
                    serde_json::to_value(message)?,
                    "Uncovered call/result messages remain exact"
                );
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn small_threshold_summarizes_ready_coverage_without_discarding_completed_effects()
-> Result<()> {
    let f = Fixture::new(8000, Some(40000))?;
    let original = f.seed("old evidence ".repeat(1700))?;
    f.provider
        .schedule(&["text('growth-action-0'); return 'piece '.repeat(6000);"]);
    let latest = "Inspect the large report, preserve my exact instruction, and continue.";
    let run = f.prompt(latest).await?;
    assert_eq!(run.status, "completed", "{:?}", run.error);
    f.assert_summarized_continuation(&original, latest, &["piece ".repeat(6000)], 8000, false)?;
    Ok(())
}
#[tokio::test]
async fn default_272k_window_bounds_one_two_five_or_ten_large_results_then_summarizes_older_prefix()
-> Result<()> {
    for cell_count in [1, 5] {
        let f = Fixture::new(256000, Some(272000))?;
        let original = f.seed("x ".repeat(247000))?;
        let code = "return 'x '.repeat(30000);";
        f.provider.schedule(&vec![code; cell_count]);
        let latest = "Keep this exact latest instruction and continue after the large actions.";
        let run = f.prompt(latest).await?;
        assert_eq!(run.status, "completed", "{:?}", run.error);
        assert!(f.store.context_view(&f.session)?.is_some());
        assert_eq!(f.provider.summary_count(), 0);
        let archive = f.store.messages(&f.session)?;
        assert_eq!(
            serde_json::to_value(&archive[..original.len()])?,
            serde_json::to_value(original)?
        );
        let tools = archive
            .iter()
            .filter(|m| m.role == Role::Tool)
            .collect::<Vec<_>>();
        assert_eq!(tools.len(), cell_count);
        let mut result_tokens = 0;
        for tool in &tools {
            assert!(!tool.is_error);
            let tokens = estimated_output_tokens(&tool.text())?;
            assert!(tokens <= 10000, "Result has {tokens} estimated tokens");
            result_tokens += tokens;
            let receipt: Value = serde_json::from_str(&tool.text())?;
            assert_eq!(receipt["truncated"], true);
            assert_eq!(spilled_response(&f, &receipt)?.len(), 60002);
        }
        assert!(result_tokens <= cell_count * 10000);
        let requests = f.provider.requests.lock().unwrap();
        let first = requests.first().unwrap();
        let before = f.policy.estimated_tokens(first);
        assert!((247000..256000).contains(&before));
        let resumed = requests.last().unwrap();
        assert_eq!(
            resumed
                .messages
                .iter()
                .filter(|m| m.role == Role::Tool)
                .count(),
            cell_count
        );
        assert!(
            resumed
                .messages
                .iter()
                .any(|m| m.role == Role::User && m.text() == latest)
        );
        let after = f.policy.estimated_tokens(resumed);
        assert!(after < 256000);
        let frontier = f
            .store
            .context_view_frontier_message_id(
                &f.session,
                f.store.context_view(&f.session)?.unwrap().frontier,
            )?
            .unwrap();
        assert_ne!(frontier, tools.last().unwrap().id);
        eprintln!(
            "default272k, {cell_count} dense JS result(s): pre-request {before}, combined bounded outputs {result_tokens}, prepared after summary {after} estimated tokens; latest complete tool group retained"
        );
    }
    Ok(())
}

#[path = "context_growth/chapter_compat.rs"]
mod chapter_compat;

#[path = "context_growth/small_window.rs"]
mod small_window;

// These tests exercise gathering/apply with deterministic episode-only models.
// Fork transport is covered separately by captured-request adapter tests.
