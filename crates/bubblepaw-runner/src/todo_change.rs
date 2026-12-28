//! One change to the task list: what the model sent and how it applies.
use crate::todo::{
    MAX_TEXT_BYTES, MAX_TODO_ITEMS, TodoItem, TodoStatus, counts, numbers, one_line, unknown,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTask {
    text: String,
    #[serde(default)]
    start: bool,
    #[serde(default)]
    note: Option<String>,
    /// Not advertised: models used to other task lists write it.
    #[serde(default)]
    status: Option<TodoStatus>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    id: u32,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

pub(crate) struct Change {
    reset: bool,
    add: Vec<NewTask>,
    edit: Vec<Edit>,
    start: Vec<u32>,
    finish: Vec<u32>,
    drop: BTreeSet<u32>,
}

impl Change {
    /// Read the fields as advertised, and also one entry without its array and a
    /// task given as its bare text.
    pub(crate) fn parse(mut input: Map<String, Value>) -> Result<Self> {
        let reset = match input.remove("reset") {
            Some(reset) => serde_json::from_value(reset).context("reset")?,
            None => false,
        };
        let add = entries(&mut input, "add")
            .into_iter()
            .map(|task| match task {
                Value::String(text) => json!({ "text": text }),
                task => task,
            })
            .collect();
        let change = Self {
            reset,
            add: read("add", add)?,
            edit: read("edit", entries(&mut input, "edit"))?,
            start: read("start", entries(&mut input, "start"))?,
            finish: read("finish", entries(&mut input, "finish"))?,
            drop: read::<u32>("drop", entries(&mut input, "drop"))?
                .into_iter()
                .collect(),
        };
        if let Some(field) = input.keys().next() {
            bail!("unknown field `{field}`");
        }
        let texts = change.add.iter().map(|task| &task.text);
        for text in texts.chain(change.edit.iter().filter_map(|edit| edit.text.as_ref())) {
            ensure!(!text.trim().is_empty(), "task text must not be empty");
            ensure!(
                text.len() <= MAX_TEXT_BYTES,
                "task text must be at most {MAX_TEXT_BYTES} bytes"
            );
        }
        let notes = change.add.iter().filter_map(|task| task.note.as_ref());
        for note in notes.chain(change.edit.iter().filter_map(|edit| edit.note.as_ref())) {
            ensure!(
                note.len() <= MAX_TEXT_BYTES,
                "a note must be at most {MAX_TEXT_BYTES} bytes"
            );
        }
        Ok(change)
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.reset
            && self.add.is_empty()
            && self.edit.is_empty()
            && self.start.is_empty()
            && self.finish.is_empty()
            && self.drop.is_empty()
    }

    /// Apply to `items` and describe the result. `message` holds the call.
    pub(crate) fn apply(self, items: &mut Vec<TodoItem>, message: Option<usize>) -> Result<String> {
        // The latest mark before this call, taken before a reset clears the list.
        let previous = message.and_then(|message| {
            items
                .iter()
                .flat_map(|item| [item.from, item.to])
                .flatten()
                .filter(|&mark| mark < message)
                .max()
        });
        let was_empty = items.is_empty();
        if self.reset {
            items.clear();
        }
        let mut changed = BTreeSet::new();
        for task in self.add {
            let id = items.iter().map(|item| item.id).max().unwrap_or(0) + 1;
            let mut item = TodoItem::new(id, task.text, TodoStatus::Pending);
            item.note = task.note.filter(|note| !note.trim().is_empty());
            if task.status == Some(TodoStatus::Done) {
                item.finish(message);
                if !was_empty {
                    inherit_previous(&mut item, message, previous);
                }
            } else if task.start || task.status == Some(TodoStatus::InProgress) {
                item.start(message);
            }
            items.push(item);
            changed.insert(id);
        }
        for edit in self.edit {
            let item = find(items, edit.id)?;
            if let Some(text) = edit.text {
                item.text = text;
            }
            if let Some(note) = edit.note {
                item.note = Some(note).filter(|note| !note.trim().is_empty());
            }
            changed.insert(edit.id);
        }
        for id in self.start {
            find(items, id)?.start(message);
            changed.insert(id);
        }
        for id in self.finish {
            let item = find(items, id)?;
            let finished = item.status != TodoStatus::Done;
            item.finish(message);
            if finished {
                inherit_previous(item, message, previous);
            }
            changed.insert(id);
        }
        for id in &self.drop {
            find(items, *id)?;
        }
        let mut answer = String::new();
        for item in items.iter() {
            if self.drop.contains(&item.id) {
                answer.push_str(&format!(
                    "#{} [dropped] {}\n",
                    item.id,
                    one_line(&item.text)
                ));
            } else if changed.contains(&item.id) {
                answer.push_str(&item.line());
                answer.push('\n');
            }
        }
        items.retain(|item| !self.drop.contains(&item.id));
        if items.len() > MAX_TODO_ITEMS {
            let finished = numbers(items.iter().filter(|item| item.status == TodoStatus::Done));
            bail!(
                "todo supports at most {MAX_TODO_ITEMS} tasks; nothing was changed. {}",
                if finished.is_empty() {
                    "No task is finished; combine or drop some first.".into()
                } else {
                    format!("Finished tasks you can drop: {finished}")
                }
            );
        }
        answer.push_str(&counts(items));
        let next = items.iter().find(|item| item.status == TodoStatus::Pending);
        if let Some(next) = next.filter(|next| !changed.contains(&next.id)) {
            answer.push_str(&format!("\nNext: {}", next.line()));
        }
        Ok(answer)
    }
}

/// A task finished without a start, or started and finished in the same call,
/// covers the messages since the latest earlier mark.
fn inherit_previous(item: &mut TodoItem, message: Option<usize>, previous: Option<usize>) {
    if let Some(previous) = previous.filter(|_| item.from.is_none() || item.from == message) {
        item.from = Some(previous);
    }
}

/// The entries of one field; a single value counts as an array of one.
fn entries(input: &mut Map<String, Value>, field: &str) -> Vec<Value> {
    match input.remove(field) {
        None => Vec::new(),
        Some(Value::Array(entries)) => entries,
        Some(entry) => vec![entry],
    }
}

fn read<T: DeserializeOwned>(field: &'static str, entries: Vec<Value>) -> Result<Vec<T>> {
    serde_json::from_value(Value::Array(entries)).context(field)
}

fn find(items: &mut [TodoItem], id: u32) -> Result<&mut TodoItem> {
    match items.iter().position(|item| item.id == id) {
        Some(index) => Ok(&mut items[index]),
        None => Err(unknown(id as usize, items)),
    }
}
