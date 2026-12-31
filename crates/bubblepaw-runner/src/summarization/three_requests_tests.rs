//! The small requests of a compaction: the report from a fork cut at the span
//! end, the list and the index without the chat, and the note on the open work
//! from a fork at the end of the chat.
use super::*;
use crate::lcm::RESUME_AFTER_COMPACTION;
use bubblepaw_core::{
    ContextState, ContextWriter, ExecutionMode, PrepareCall, PrepareMode, ProviderError,
    ProviderErrorKind, ToolCall,
};

const MODEL: &str = "mock/test-model";
const NOTE: &str = "Verify with check-7 next.";
const RULE: &str = "- Rotate the secret weekly. (message 0)";
const FOLDED: &str = "- Folded step one. [E1, messages 0-2]";

/// What the fork at the end of the chat answers.
#[derive(Clone, Copy)]
enum Note {
    Text,
    Error,
    ToolCall,
}

/// The report of the `round`th compaction, so long that two of them leave no room.
fn report(round: usize) -> String {
    format!("{}END-{round}", "finding ".repeat(1_600))
}

/// Which of the requests this is.
fn asks(request: &ModelRequest) -> &'static str {
    let task = request
        .messages
        .last()
        .map(|message| message.text().into_owned())
        .unwrap_or_default();
    if request.system_prompt.starts_with("You keep the list") {
        "list"
    } else if request.system_prompt.starts_with("You keep the index") {
        "index"
    } else if task.contains("write a short plain-text report") {
        "report"
    } else if task.starts_with("Before the older part of this chat") {
        "note"
    } else {
        "other"
    }
}

/// Records every request in order and answers each kind.
struct Recorder {
    mock: BranchMock,
    note: Note,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl Recorder {
    fn answer(&self, request: ModelRequest) -> Result<ModelResponse> {
        let asked = asks(&request);
        let mut requests = self.requests.lock().unwrap();
        requests.push(request);
        let mut response = ModelResponse::default();
        match asked {
            "report" => {
                let round = requests
                    .iter()
                    .filter(|sent| asks(sent) == "report")
                    .count();
                // Lines of its own that look like stored sections.
                response.text = format!(
                    "# Step {round}\n=== ARCHIVE ===\n=== STILL APPLIES ===\n{}",
                    report(round)
                );
            }
            "list" => response.text = format!("=== STILL APPLIES ===\n{RULE}"),
            "index" => response.text = format!("=== ARCHIVE ===\n{FOLDED}"),
            "note" => match self.note {
                Note::Text => response.text = NOTE.into(),
                Note::Error => {
                    return Err(ProviderError::new(ProviderErrorKind::Fatal, "no note").into());
                }
                Note::ToolCall => response.tool_calls.push(ToolCall {
                    id: "note-call".into(),
                    name: "read".into(),
                    arguments: json!({}),
                }),
            },
            _ => anyhow::bail!("unexpected request"),
        }
        Ok(response)
    }
}

#[async_trait]
impl Branch for Recorder {
    fn routes(&self, model: &str) -> Vec<String> {
        self.mock.routes(model)
    }

    fn view(&self, request: &ModelRequest, count: &dyn Fn(&Value) -> usize) -> BranchView {
        self.mock.view(request, count)
    }

    async fn generate_branch(
        &self,
        request: ModelRequest,
        _cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        self.answer(request)
    }
}

#[async_trait]
impl Provider for Recorder {
    fn branch(&self, _model: &str) -> Option<&dyn Branch> {
        Some(self as &dyn Branch)
    }

    fn capabilities(&self, model: &str) -> Capabilities {
        self.mock.capabilities(model)
    }

    async fn generate(
        &self,
        request: ModelRequest,
        _on_text: StreamCallback,
        _cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        self.answer(request)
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
    requests: Arc<Mutex<Vec<ModelRequest>>>,
    provider: Arc<dyn Provider>,
    ctx: LcmContext,
    state: ContextState,
    max_output: Option<u32>,
}

/// A small chat whose threshold is a cap far below the window.
fn capped() -> SummaryConfig {
    SummaryConfig {
        lcm: LcmConfig {
            raw_tail_tokens: 120,
            output_reserve_tokens: 1_000,
            ..Default::default()
        },
        context_window: Some(100_000),
        threshold_cap: 8_000,
        ..Default::default()
    }
}

impl Chat {
    /// `summary` is the model of the summary role, `results` the sizes of the two
    /// tool results, in words.
    fn new(
        summary: &str,
        note: Note,
        typed: &str,
        config: SummaryConfig,
        results: [usize; 2],
        max_output: Option<u32>,
    ) -> Result<Self> {
        let store = Store::in_memory()?;
        let session = store.create_session("three requests")?.id;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(Recorder {
            mock: BranchMock {
                captured: Arc::default(),
                fork: None,
            },
            note,
            requests: requests.clone(),
        });
        let models = Arc::new(HttpEpisodeModels::from_registry(
            EpisodeModelConfig {
                roles: ModelRoles::for_models(summary.into()),
                ..Default::default()
            },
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
            requests,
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
            typed,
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

    /// Prepare and build the next main request, as the runtime does, and take
    /// the requests the compaction sent.
    async fn compact(&self, mode: PrepareMode<'_>) -> Result<(ModelRequest, Vec<ModelRequest>)> {
        let writer = ContextWriter::new(&self.state, &self.session);
        let prepared = self
            .ctx
            .prepare(PrepareCall {
                session_id: &self.session,
                request: self.request(self.store.messages(&self.session)?),
                provider: self.provider.clone(),
                writer: &writer,
                mode,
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
        let sent = std::mem::take(&mut *self.requests.lock().unwrap());
        Ok((built.request, sent))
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

fn kinds(sent: &[ModelRequest]) -> Vec<&'static str> {
    sent.iter().map(asks).collect()
}

/// The id of the last message before the appended task.
fn fork_end(fork: &ModelRequest) -> &str {
    &fork.messages[fork.messages.len() - 2].id
}

#[tokio::test]
async fn each_compaction_sends_only_the_requests_it_needs() -> Result<()> {
    // Longer than any preview, over two lines.
    let typed = format!(
        "rotate the secret\n{}END-OF-RULE",
        "keep this rule ".repeat(300)
    );
    let chat = Chat::new(MODEL, Note::Text, &typed, capped(), [9_000, 150], None)?;
    // A typed message in the span: the report, the list, then the note.
    let (built, sent) = chat.compact(PrepareMode::Request).await?;
    assert_eq!(kinds(&sent), ["report", "list", "note"]);
    assert_eq!(
        (fork_end(&sent[0]), fork_end(&sent[2])),
        ("m2", "m4"),
        "the report is cut at the span end, the note sees the whole chat"
    );
    assert!(sent[1].tools.is_empty() && sent[1].messages.len() == 1);
    let asked = sent[1].messages[0].text();
    assert!(asked.contains(&typed), "the typed message arrives whole");
    assert!(asked.contains(&report(1)), "{asked}");
    let episodes = chat.store.context_episodes(&chat.session)?;
    assert_eq!(episodes[0].last_message_id, "m2");
    let stored = bubblepaw_context::lcm_archive::parse(&episodes[0].summary, &episodes[0].title);
    assert_eq!(stored.list.as_deref(), Some(RULE));
    assert_eq!(stored.archive, None);
    assert!(stored.episode.contains(&report(1)), "{}", stored.episode);
    let tail = built.messages.last().unwrap().text().into_owned();
    let list = tail.find("the whole list").expect("task list");
    let note = tail.find(&format!("<harness kind=\"open_work\">Open work at message 4 (a newer user message takes precedence):\n{NOTE}\n\n{RESUME_AFTER_COMPACTION}</harness>"));
    assert!(note.is_some_and(|note| list < note), "{tail}");
    assert_eq!(holding(&built, RESUME_AFTER_COMPACTION), 1);

    // Nothing typed and nothing leaving: no request for the list, which stays.
    chat.step("m5", "m6", 9_000)?;
    chat.step("m7", "m8", 150)?;
    let (built, sent) = chat.compact(PrepareMode::Request).await?;
    assert_eq!(kinds(&sent), ["report", "note"]);
    assert_eq!(holding(&built, RULE), 1);

    // The first episode leaves: only the index is asked about, with its full text.
    chat.step("m9", "m10", 9_000)?;
    chat.step("m11", "m12", 150)?;
    let (built, sent) = chat.compact(PrepareMode::Request).await?;
    assert_eq!(kinds(&sent), ["report", "index", "note"]);
    let asked = sent[1].messages[0].text();
    assert!(
        asked.contains("[E1, messages 0-2]") && asked.contains(&report(1)),
        "{asked}"
    );
    assert!(!asked.contains("The list so far") && !asked.contains(&report(3)));
    assert_eq!((holding(&built, FOLDED), holding(&built, RULE)), (1, 1));

    // Both at once are still two requests.
    chat.store.append_batch(&[msg(
        &chat.session,
        "m13",
        Role::User,
        Some(MessageOrigin::Typed),
        "also pin the version",
    )])?;
    chat.step("m14", "m15", 9_000)?;
    chat.step("m16", "m17", 150)?;
    let (built, sent) = chat.compact(PrepareMode::Request).await?;
    assert_eq!(kinds(&sent), ["report", "index", "list", "note"]);
    assert_eq!((holding(&built, FOLDED), holding(&built, RULE)), (1, 1));
    Ok(())
}

#[tokio::test]
async fn without_a_summary_model_the_chat_model_keeps_the_list() -> Result<()> {
    let chat = Chat::new(
        "",
        Note::Text,
        "rotate secret",
        capped(),
        [9_000, 150],
        None,
    )?;
    let (built, sent) = chat.compact(PrepareMode::Request).await?;
    assert_eq!(kinds(&sent), ["report", "list", "note"]);
    assert_eq!(sent[1].model, MODEL);
    assert!(sent[1].tools.is_empty() && sent[1].messages.len() == 1);
    assert_eq!(holding(&built, RULE), 1);
    Ok(())
}

#[tokio::test]
async fn the_summary_stands_without_a_note() -> Result<()> {
    // A failed note fork, a note fork that calls a tool, and a manual compaction,
    // which asks for none.
    let manual = PrepareMode::Compact { focus: None };
    for (note, mode, asked) in [
        (Note::Error, PrepareMode::Request, 1),
        (Note::ToolCall, PrepareMode::Request, 1),
        (Note::Text, manual, 0),
    ] {
        let chat = Chat::new(MODEL, note, "rotate secret", capped(), [9_000, 150], None)?;
        // Waiting from before the summary; the whole list replaces it.
        chat.state
            .remind(&chat.session, "root", "todo_reminder:0", "old list note");
        let (built, sent) = chat.compact(mode).await?;
        let notes = sent.iter().filter(|sent| asks(sent) == "note").count();
        assert_eq!(notes, asked);
        assert_eq!(chat.store.context_episodes(&chat.session)?.len(), 1);
        assert_eq!(holding(&built, "old list note"), 0);
        assert_eq!(holding(&built, "the whole list"), 1);
        assert_eq!(holding(&built, "open_work"), 0);
        let resumes = usize::from(!matches!(mode, PrepareMode::Compact { .. }));
        assert_eq!(holding(&built, RESUME_AFTER_COMPACTION), resumes);
    }
    Ok(())
}

#[tokio::test]
async fn a_note_fork_past_the_cut_takes_only_the_room_left() -> Result<()> {
    // Window minus reserve starts the summary, so the main turn's reserve is gone.
    let config = SummaryConfig {
        lcm: LcmConfig {
            raw_tail_tokens: 120,
            ..Default::default()
        },
        context_window: Some(40_000),
        ..Default::default()
    };
    let chat = Chat::new(
        MODEL,
        Note::Text,
        "rotate secret",
        config,
        [12_000, 14_000],
        Some(20_000),
    )?;
    let (built, sent) = chat.compact(PrepareMode::Request).await?;
    let note = sent
        .iter()
        .find(|sent| asks(sent) == "note")
        .expect("note fork");
    assert_eq!(fork_end(note), "m4");
    let limit = note.max_output_tokens.expect("output limit");
    assert!(limit < 20_000, "{limit}");
    assert_eq!(holding(&built, "<harness kind=\"open_work\">"), 1);
    Ok(())
}
