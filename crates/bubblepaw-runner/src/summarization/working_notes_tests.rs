//! The summary fork from the end of the chat and the working notes it returns.
use super::*;
use crate::lcm::RESUME_AFTER_COMPACTION;
use bubblepaw_core::{
    ContextState, ContextWriter, ExecutionMode, PrepareCall, PrepareMode, ProviderError,
    ProviderErrorKind, ToolCall,
};

const PLAIN: &str = "# Auth\nSecret rotated.\n\n=== STILL APPLIES ===\nunchanged";
// Its report has a heading named like the notes.
const NOTES: &str = "# Auth\nSecret rotated.\n\n## Open work\nThe audit.\n\n=== STILL APPLIES ===\nunchanged\n\n=== OPEN WORK ===\nVerify with check-7 next.";

struct Notetaker {
    mock: BranchMock,
    /// Answer the first fork as too large for the model.
    refuse_first: bool,
}

#[async_trait]
impl Branch for Notetaker {
    fn routes(&self, model: &str) -> Vec<String> {
        self.mock.routes(model)
    }

    fn view(&self, request: &ModelRequest, count: &dyn Fn(&Value) -> usize) -> BranchView {
        self.mock.view(request, count)
    }

    async fn generate_branch(
        &self,
        request: ModelRequest,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        let response = self.mock.generate_branch(request, cancellation).await;
        if self.refuse_first && self.mock.captured.lock().unwrap().len() == 1 {
            return Err(
                ProviderError::new(ProviderErrorKind::Context, "prompt is too long").into(),
            );
        }
        response
    }
}

#[async_trait]
impl Provider for Notetaker {
    fn branch(&self, _model: &str) -> Option<&dyn Branch> {
        Some(self as &dyn Branch)
    }

    fn capabilities(&self, model: &str) -> Capabilities {
        self.mock.capabilities(model)
    }

    async fn generate(
        &self,
        request: ModelRequest,
        on_text: StreamCallback,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        self.mock.generate(request, on_text, cancellation).await
    }
}

struct Inventory;
impl crate::RuntimeInventory for Inventory {
    fn note(&self, _: &str, _: ExecutionMode) -> String {
        "inventory".into()
    }
    fn live_note(&self, _: &str, _: ExecutionMode) -> String {
        "inventory".into()
    }
}

/// A chat in the middle of its work, whose last dispatched request ended with
/// the first tool result.
struct Chat {
    store: Store,
    session: String,
    forks: Arc<Mutex<Vec<ModelRequest>>>,
    provider: Arc<dyn Provider>,
    ctx: LcmContext,
    state: ContextState,
    max_output: Option<u32>,
}

impl Chat {
    /// A small chat whose threshold is a cap far below the window.
    fn new(reply: &'static str, refuse_first: bool) -> Result<Self> {
        let config = SummaryConfig {
            lcm: LcmConfig {
                raw_tail_tokens: 120,
                output_reserve_tokens: 1_000,
                ..Default::default()
            },
            context_window: Some(100_000),
            threshold_cap: 3_000,
            ..Default::default()
        };
        Self::with(reply, refuse_first, config, [2_500, 150], None)
    }

    /// `results` are the sizes of the two tool results, in words.
    fn with(
        reply: &'static str,
        refuse_first: bool,
        config: SummaryConfig,
        results: [usize; 2],
        max_output: Option<u32>,
    ) -> Result<Self> {
        let store = Store::in_memory()?;
        let session = store.create_session("working notes")?.id;
        let forks = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(Notetaker {
            mock: BranchMock {
                captured: forks.clone(),
                fork: Some(reply),
            },
            refuse_first,
        });
        let models = Arc::new(HttpEpisodeModels::from_registry(
            EpisodeModelConfig::default(),
            Arc::new(ProviderRegistry::new("mock", provider.clone())),
            None,
        )?);
        let ctx = LcmContext::new(
            store.clone(),
            provider.clone(),
            models,
            config,
            Some(Arc::new(Inventory) as _),
        )?
        .with_task_list(Arc::new(|_: &str, _: bool| {
            Ok(Some("the whole list".into()))
        }));
        let chat = Self {
            store,
            session,
            forks,
            provider,
            ctx,
            state: ContextState::default(),
            max_output,
        };
        chat.store.append_batch(&[msg(
            &chat.session,
            "m0",
            Role::User,
            Some(MessageOrigin::Typed),
            "rotate secret",
        )])?;
        chat.step("m1", "m2", results[0])?;
        chat.dispatched(chat.store.messages(&chat.session)?);
        chat.step("m3", "m4", results[1])?;
        Ok(chat)
    }

    fn step(&self, call: &str, result: &str, words: usize) -> Result<()> {
        let mut asked = msg(&self.session, call, Role::Assistant, None, "");
        asked.tool_calls.push(ToolCall {
            id: call.into(),
            name: "read".into(),
            arguments: json!({}),
        });
        let output = "evidence ".repeat(words);
        let mut answered = msg(&self.session, result, Role::Tool, None, &output);
        answered.tool_call_id = Some(call.into());
        self.store.append_batch(&[asked, answered])?;
        Ok(())
    }

    fn request(&self, messages: Vec<Message>) -> ModelRequest {
        ModelRequest {
            model: "mock/test-model".into(),
            session_id: self.session.clone(),
            messages,
            max_output_tokens: self.max_output,
            ..Default::default()
        }
    }

    fn dispatched(&self, messages: Vec<Message>) {
        let request = self.request(messages);
        self.ctx
            .observe_request(&self.session, &request, self.provider.clone());
        self.ctx
            .observe_response(&self.session, &ModelResponse::default());
    }

    /// Prepare and build the next main request, as the runtime does.
    async fn next_request(&self) -> Result<ModelRequest> {
        let writer = ContextWriter::new(&self.state, &self.session);
        let prepared = self
            .ctx
            .prepare(PrepareCall {
                session_id: &self.session,
                request: self.request(self.store.messages(&self.session)?),
                provider: self.provider.clone(),
                writer: &writer,
                mode: PrepareMode::Request,
                cancellation: CancellationToken::new(),
            })
            .await?;
        self.ctx.take_prefix_change(&self.session);
        let built = self.state.build_persisted(
            prepared.request,
            &self.session,
            "root",
            &[],
            &self.store,
            |_| Ok(()),
        )?;
        self.dispatched(built.request.messages.clone());
        Ok(built.request)
    }
}

/// How many messages of `request` hold `text`.
fn holding(request: &ModelRequest, text: &str) -> usize {
    request
        .messages
        .iter()
        .filter(|message| message.text().contains(text))
        .count()
}

/// The id of the last message before the appended summary request.
fn fork_end(fork: &ModelRequest) -> &str {
    &fork.messages[fork.messages.len() - 2].id
}

#[tokio::test]
async fn working_notes_from_the_end_of_the_chat_reach_the_tail_once() -> Result<()> {
    let chat = Chat::new(NOTES, false)?;
    let built = chat.next_request().await?;
    {
        let forks = chat.forks.lock().unwrap();
        assert_eq!(forks.len(), 1);
        assert_eq!(fork_end(&forks[0]), "m4");
        let asked = forks[0].messages.last().unwrap().text();
        assert!(asked.starts_with("This chat has grown long. After this reply, messages 0-2 leave your context and messages 3-4 stay verbatim."), "{asked}");
        assert!(asked.contains("=== OPEN WORK ==="), "{asked}");
    }
    let episodes = chat.store.context_episodes(&chat.session)?;
    assert_eq!(episodes[0].last_message_id, "m2");
    assert!(episodes[0].summary.contains("check-7"));
    let tail = built.messages.last().unwrap().text().into_owned();
    let list = tail.find("the whole list").expect("task list");
    let notes = tail.find(&format!("<harness kind=\"open_work\">Open work at message 4 (a newer user message takes precedence):\nVerify with check-7 next.\n\n{RESUME_AFTER_COMPACTION}</harness>"));
    assert!(notes.is_some_and(|notes| list < notes), "{tail}");
    assert_eq!(holding(&built, "check-7"), 1);
    assert_eq!(holding(&built, RESUME_AFTER_COMPACTION), 1);

    chat.step("m5", "m6", 2_500)?;
    chat.step("m7", "m8", 150)?;
    let built = chat.next_request().await?;
    assert_eq!(chat.store.context_episodes(&chat.session)?.len(), 2);
    let memory = built
        .messages
        .iter()
        .find(|message| message.text().contains("kind=\"lcm_memory\""))
        .expect("memory block");
    assert!(!memory.text().contains("check-7"));
    assert_eq!(holding(&built, "check-7"), 1);
    Ok(())
}

#[tokio::test]
async fn a_chat_at_the_default_trigger_gets_notes_if_the_summary_has_room() -> Result<()> {
    // Window minus reserve starts the summary, so the main turn's reserve is gone.
    // A large episode target leaves less room than the reply needs.
    for (episode_target, end) in [(0, "m4"), (8_000, "m2")] {
        let config = SummaryConfig {
            lcm: LcmConfig {
                raw_tail_tokens: 120,
                summary_target_tokens: episode_target,
                ..Default::default()
            },
            context_window: Some(40_000),
            ..Default::default()
        };
        let chat = Chat::with(NOTES, false, config, [12_000, 14_000], Some(20_000))?;
        let built = chat.next_request().await?;
        let forks = chat.forks.lock().unwrap();
        assert_eq!(forks.iter().map(fork_end).collect::<Vec<_>>(), [end]);
        // Past the cut, the output limit is cut to the room left.
        let limit = forks[0].max_output_tokens.expect("output limit");
        assert_eq!(limit < 20_000, end == "m4", "{limit}");
        let noted = holding(&built, "<harness kind=\"open_work\">");
        assert_eq!(noted, usize::from(end == "m4"));
    }
    Ok(())
}

#[tokio::test]
async fn without_notes_the_tail_ends_with_the_plain_instruction_to_go_on() -> Result<()> {
    // A refused fork at the end goes back to the cut; a reply may also lack notes.
    for (refuse_first, ends) in [(true, vec!["m4", "m2"]), (false, vec!["m4"])] {
        let chat = Chat::new(PLAIN, refuse_first)?;
        // Waiting from before the summary; the whole list replaces it.
        chat.state
            .remind(&chat.session, "root", "todo_reminder:0", "old list note");
        let built = chat.next_request().await?;
        let forks = chat.forks.lock().unwrap();
        assert_eq!(forks.iter().map(fork_end).collect::<Vec<_>>(), ends);
        let asked = forks.last().unwrap().messages.last().unwrap().text();
        assert_eq!(asked.contains("OPEN WORK"), !refuse_first, "{asked}");
        assert_eq!(holding(&built, "old list note"), 0);
        assert_eq!(holding(&built, "the whole list"), 1);
        assert_eq!(holding(&built, RESUME_AFTER_COMPACTION), 1);
        assert_eq!(holding(&built, "open_work"), 0);
    }
    Ok(())
}
