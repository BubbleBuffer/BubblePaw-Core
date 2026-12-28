//! The reminder of a missing or stale task list, and the prompt's line on `todo`.
use super::*;
use bubblepaw_runner::root_prompt::root_system_prompt;
use serde_json::Value;
use std::collections::VecDeque;

type Step = Vec<(&'static str, Value)>;

/// One model step per entry, then a final answer.
#[derive(Default)]
struct Steps {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<ModelRequest>>,
}
#[async_trait]
impl Provider for Steps {
    async fn generate(
        &self,
        request: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.requests.lock().unwrap().push(request);
        let Some(step) = self.steps.lock().unwrap().pop_front() else {
            return Ok(ModelResponse {
                text: "done".into(),
                ..Default::default()
            });
        };
        let call = |(name, arguments): (&str, Value)| ToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.into(),
            arguments,
        };
        Ok(ModelResponse {
            tool_calls: step.into_iter().map(call).collect(),
            ..Default::default()
        })
    }
}

async fn boot(agent: &str, mode: ExecutionMode, steps: Vec<Step>) -> (Fixture, Arc<Steps>) {
    let provider = Arc::new(Steps {
        steps: Mutex::new(steps.into()),
        ..Default::default()
    });
    let text = config(&format!(
        "[agent]\n{agent}\n[agents]\nauto_wake=false\n[toolsets.plain]\ntools=['category:commands']\n"
    ));
    let root = tempfile::tempdir().unwrap();
    let f = Fixture::boot(root, &text, None, mode, Some(provider.clone())).await;
    (f, provider)
}

/// The requests that end with a reminder, by index, and its text.
fn reminders(provider: &Steps) -> Vec<(usize, String)> {
    let requests = provider.requests.lock().unwrap();
    let last = requests.iter().map(|r| r.messages.last().unwrap().text());
    last.enumerate()
        .filter(|(_, text)| text.contains("<harness kind=\"todo_reminder"))
        .map(|(index, text)| (index, text.into_owned()))
        .collect()
}

#[tokio::test]
async fn a_missing_and_a_stale_list_are_reminded_after_the_tool_results() {
    let jobs = || ("jobs", json!({}));
    // The second reminder waits twice as long, until a `todo` call starts over.
    let mut native = vec![vec![jobs()]; 16];
    let tasks: Vec<_> = (1..=12).map(|n| format!("task {n}")).collect();
    native.push(vec![("todo", json!({"add":tasks,"start":[1]})), jobs()]);
    native.extend(vec![vec![jobs()]; 9]);
    native.push(vec![jobs(), jobs()]);
    let (f, provider) = boot("", ExecutionMode::Native, native).await;
    f.turn("work").await;
    let sent = reminders(&provider);
    let at: Vec<_> = sent.iter().map(|(index, _)| *index).collect();
    assert_eq!(at, [5, 15, 27], "{sent:?}");
    let missing = "No task list for this work yet. Add its steps with todo.</harness>";
    assert!(sent[0].1.ends_with(missing) && sent[1].1.ends_with(missing));
    let stale = &sent[2].1;
    assert!(
        stale.contains("Task list unchanged for 11 tool calls. Open:\n#1 [in_progress]")
            && stale.ends_with(
                "\n#10 [pending] task 10\nand 2 more\nUpdate it with todo if it no longer matches your work.</harness>"
            ),
        "{stale}"
    );
    // Every request only appends to the one before it.
    let requests = provider.requests.lock().unwrap().clone();
    for pair in requests.windows(2) {
        assert_eq!(pair[0].messages, pair[1].messages[..pair[0].messages.len()]);
    }
    f.shutdown().await;

    let cell = |code: &str| vec![("js", json!({ "code": code }))];
    let mut js = vec![cell("return 1;"); 4];
    js.push(cell("return await tools.todo({});"));
    js.extend(vec![cell("return 1;"); 5]);
    let (f, provider) = boot("", ExecutionMode::Js, js).await;
    f.turn("work").await;
    let sent = reminders(&provider);
    assert!(sent.len() == 1 && sent[0].0 == 10, "{sent:?}");
    f.shutdown().await;
}

#[tokio::test]
async fn only_a_root_chat_that_is_offered_todo_is_told_to_use_it() {
    for (agent, child, line) in [
        ("todo_remind_missing=0", false, true),
        ("declared_tools=['jobs']", false, false),
        ("toolset='plain'", false, false),
        ("", true, true),
    ] {
        let steps = vec![vec![("jobs", json!({}))]; 6];
        let (mut f, provider) = boot(agent, ExecutionMode::Native, steps).await;
        if child {
            let strategy = ContextStrategy::default();
            let child = f
                .store
                .create_session_with_parent("child", strategy, Some(&f.session));
            f.session = child.unwrap().id;
        }
        f.turn("work").await;
        assert_eq!(provider.requests.lock().unwrap().len(), 7, "{agent}");
        assert!(reminders(&provider).is_empty(), "{agent}");

        let mut config = HarnessConfig::default();
        f.live.configure_harness(&mut config);
        let base = root_system_prompt(f._root.path(), None, ExecutionMode::Native);
        let prompt = config.system_prompt_resolver.unwrap()(&f.session, &base).unwrap();
        assert_eq!(prompt.contains("its steps to todo"), line, "{agent}");
        f.shutdown().await;
    }
}
