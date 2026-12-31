//! The task list of a chat: host state the model changes task by task. It is not
//! part of the system prompt; it returns to the model after a compaction.
use crate::todo_change::Change;
use crate::todo_reminders::TodoReminders;
use anyhow::{Result, anyhow, bail, ensure};
use async_trait::async_trait;
use bubblepaw_core::{
    Reminder, Store, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

pub const MAX_TODO_ITEMS: usize = 50;
pub(crate) const MAX_TEXT_BYTES: usize = 400;
/// The limit of the whole-list form, which older chats still call.
const MAX_LIST_TEXT_BYTES: usize = 1024;
const DESCRIPTION: &str = "Maintain this chat's task list, which returns when older messages are summarized. Pass any of these fields; they apply in this order in one transaction: reset (true clears the list and restarts the numbers; use it for a new unrelated request), add ([{text, start?: true, note?}]), edit ([{id, text?, note?}]; an empty note clears it), start ([id]; reopens finished tasks), finish ([id]), drop ([id]). Start and finish record each task's message range, so batch updates with your other tool calls as work begins and ends, e.g. {finish:[1],start:[2]}. Use note for brief decisions or findings to keep. Returns the changed tasks, the counts and the next pending task; pass {} for the whole list. At most 50 tasks, 400 bytes per text or note.";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    #[serde(alias = "completed")]
    Done,
}

impl TodoStatus {
    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Done => "done",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TodoItem {
    /// The number the model names the task by. Lists stored without numbers get
    /// their positions, counted from 1, when they are read.
    #[serde(default)]
    pub id: u32,
    pub text: String,
    pub status: TodoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// 0-based index of the message whose call started the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<usize>,
    /// 0-based index of the message whose call finished the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<usize>,
}

impl TodoItem {
    pub(crate) fn new(id: u32, text: String, status: TodoStatus) -> Self {
        Self {
            id,
            text,
            status,
            note: None,
            from: None,
            to: None,
        }
    }
    pub(crate) fn start(&mut self, message: Option<usize>) {
        self.status = TodoStatus::InProgress;
        self.from = self.from.or(message);
        self.to = None;
    }
    pub(crate) fn finish(&mut self, message: Option<usize>) {
        if self.status != TodoStatus::Done {
            self.status = TodoStatus::Done;
            self.to = message;
        }
    }
    /// The task as the model reads it: one line, and its note on a second one.
    pub(crate) fn line(&self) -> String {
        let range = match (self.from, self.to) {
            (Some(from), Some(to)) => format!(" (messages {from}..{to})"),
            (Some(from), None) => format!(" (messages {from}..)"),
            (None, Some(to)) => format!(" (messages {to}..{to})"),
            (None, None) => String::new(),
        };
        let (id, state, text) = (self.id, self.status.name(), one_line(&self.text));
        let mut line = format!("#{id} [{state}]{range} {text}");
        if let Some(note) = &self.note {
            line.push_str("\n  note: ");
            line.push_str(&one_line(note));
        }
        line
    }
}

pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn lines(items: &[TodoItem]) -> String {
    items.iter().map(|item| item.line() + "\n").collect()
}

pub(crate) fn counts(items: &[TodoItem]) -> String {
    let count = |status| items.iter().filter(|item| item.status == status).count();
    format!(
        "{} done, {} in progress, {} pending",
        count(TodoStatus::Done),
        count(TodoStatus::InProgress),
        count(TodoStatus::Pending)
    )
}

fn decode(stored: Option<Value>) -> Result<Vec<TodoItem>> {
    let mut items: Vec<TodoItem> = stored
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    for (item, position) in items.iter_mut().zip(1..) {
        if item.id == 0 {
            item.id = position;
        }
    }
    Ok(items)
}

pub fn list(store: &Store, session: &str) -> Result<Vec<TodoItem>> {
    decode(store.host_state(session, "todo")?)
}

/// The inclusive message range a task was worked on in, for a session with
/// `messages` stored messages. An unfinished task runs to the end.
pub(crate) fn task_range(
    store: &Store,
    session: &str,
    id: usize,
    messages: usize,
) -> Result<(usize, usize)> {
    let items = list(store, session)?;
    let item = items
        .iter()
        .find(|item| item.id as usize == id)
        .ok_or_else(|| unknown(id, &items))?;
    let last = messages.saturating_sub(1);
    match (item.from, item.to) {
        (from, Some(to)) => Ok((from.unwrap_or(to), to.min(last))),
        (Some(from), None) => Ok((from, last)),
        (None, None) => {
            bail!("task {id} has no message range: it was not started or finished with todo")
        }
    }
}

/// The current list for the model once older messages were summarized; nothing
/// for an empty list.
pub fn after_compaction(store: Store) -> crate::lcm_context::TaskList {
    Arc::new(move |session, history| {
        let items = list(&store, session)?;
        if items.is_empty() {
            return Ok(None);
        }
        let mut text = format!(
            "Task list as last updated with todo ({}):\n{}",
            counts(&items),
            lines(&items)
        );
        if history {
            text.push_str(HISTORY_HINT);
        }
        Ok(Some(text.trim_end().to_owned()))
    })
}

const HISTORY_HINT: &str =
    "Use history_read with task (for example task: 1) to open a task's original messages.";

pub(crate) fn numbers<'a>(items: impl Iterator<Item = &'a TodoItem>) -> String {
    items
        .map(|item| item.id.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn unknown(id: usize, items: &[TodoItem]) -> anyhow::Error {
    if items.is_empty() {
        anyhow!("there is no task {id}: the list is empty")
    } else {
        let existing = numbers(items.iter());
        anyhow!("there is no task {id}; the tasks are {existing}")
    }
}

/// Apply one call and return the tool's answer.
fn call(store: &Store, context: &ToolContext, input: Value) -> Result<String> {
    let input = match input {
        Value::Object(mut object) if object.len() == 1 && object.contains_key("items") => {
            return replace(store, context, object.remove("items").unwrap_or_default());
        }
        Value::Object(object) => object,
        other => return replace(store, context, other),
    };
    let change = Change::parse(input)?;
    let session = &context.session_id;
    if change.is_empty() {
        let items = list(store, session)?;
        return Ok(lines(&items) + &counts(&items));
    }
    let message = match context.model_message_id() {
        Some(id) => store.message_index(session, id)?,
        None => None,
    };
    let mut answer = String::new();
    store.update_host_state_snapshot(session, &context.run_id, "todo", |stored| {
        let mut items = decode(stored)?;
        answer = change.apply(&mut items, message)?;
        Ok(serde_json::to_value(items)?)
    })?;
    Ok(answer)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListedTask {
    text: String,
    status: TodoStatus,
}

/// The form chats declared before tasks had numbers still call: `{items: [...]}`,
/// or a bare array from JavaScript, replaces the whole list and returns it.
fn replace(store: &Store, context: &ToolContext, tasks: Value) -> Result<String> {
    let tasks: Vec<ListedTask> = serde_json::from_value(tasks)?;
    ensure!(
        tasks.len() <= MAX_TODO_ITEMS,
        "todo supports at most {MAX_TODO_ITEMS} items"
    );
    for task in &tasks {
        ensure!(
            !task.text.trim().is_empty() && task.text.len() <= MAX_LIST_TEXT_BYTES,
            "todo text must be nonempty and at most {MAX_LIST_TEXT_BYTES} bytes"
        );
    }
    let answer = serde_json::to_value(&tasks)?.to_string();
    let items: Vec<_> = tasks
        .into_iter()
        .zip(1..)
        .map(|(task, id)| TodoItem::new(id, task.text, task.status))
        .collect();
    store.update_host_state_snapshot(&context.session_id, &context.run_id, "todo", |_| {
        Ok(serde_json::to_value(items)?)
    })?;
    Ok(answer)
}

pub fn register(registry: &mut ToolRegistry, store: Store) -> Result<()> {
    register_with(registry, store, None)
}

pub(crate) fn register_with(
    registry: &mut ToolRegistry,
    store: Store,
    reminders: Option<TodoReminders>,
) -> Result<()> {
    registry.register_host(Arc::new(TodoTool { store, reminders }))
}

struct TodoTool {
    store: Store,
    reminders: Option<TodoReminders>,
}
#[async_trait]
impl Tool for TodoTool {
    fn definition(&self) -> ToolDefinition {
        let id = json!({"type":"integer","minimum":1});
        let ids = json!({"type":"array","items":id});
        let text = json!({"type":"string","minLength":1,"maxLength":MAX_TEXT_BYTES});
        let note = json!({"type":"string","maxLength":MAX_TEXT_BYTES});
        ToolDefinition {
            name: "todo".into(),
            description: DESCRIPTION.into(),
            input_schema: json!({"type":"object","properties":{
                "reset":{"type":"boolean"},
                "add":{"type":"array","items":{"type":"object","properties":{"text":text,"start":{"type":"boolean"},"note":note},"required":["text"],"additionalProperties":false}},
                "edit":{"type":"array","items":{"type":"object","properties":{"id":id,"text":text,"note":note},"required":["id"],"additionalProperties":false}},
                "start":ids,"finish":ids,"drop":ids
            },"additionalProperties":false}),
            // Session-local bookkeeping has no external effect to replay. It
            // remains available in read-only workspace profiles.
            read_only: true,
            approval: Default::default(),
        }
    }

    /// Only the field names: `items` stays valid for older chats, and the call
    /// itself reads single values leniently and names the field that is wrong.
    fn validation_schema(&self) -> Option<Value> {
        Some(json!({"type":"object","properties":{
            "reset":{},"add":{},"edit":{},"start":{},"finish":{},"drop":{},"items":{}
        },"additionalProperties":false}))
    }

    fn take_reminders(&self, session: &str) -> Vec<Reminder> {
        let due = self.reminders.as_ref().and_then(|own| own.due(session));
        due.into_iter().collect()
    }

    async fn invoke(&self, context: ToolContext, input: Value) -> Result<ToolResult> {
        if context.cancellation.is_cancelled() {
            return Ok(ToolResult::error("Execution cancelled"));
        }
        Ok(match call(&self.store, &context, input) {
            Ok(answer) => ToolResult::text(answer),
            Err(error) => ToolResult::error(format!("{error:#}")),
        })
    }
}

#[cfg(test)]
#[path = "todo_tests.rs"]
mod tests;
