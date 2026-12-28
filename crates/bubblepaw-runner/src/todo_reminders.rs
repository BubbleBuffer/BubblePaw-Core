//! Reminds a root chat of a missing or stale task list, after the tool results of a
//! step. The count comes from the stored messages, so it holds across a restart.
use crate::todo::{TodoItem, TodoStatus, list};
use anyhow::Result;
use bubblepaw_core::{CODE_TOOL, Message, Reminder, Role, Store, ToolCall, is_typed_user};
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::{Arc, Mutex},
};

const KIND: &str = "todo_reminder";
const LISTED: usize = 10;

/// Whether a session's model is offered `todo` directly.
pub(crate) type Offered = Arc<dyn Fn(&str) -> Result<bool> + Send + Sync>;

pub(crate) struct TodoReminders {
    store: Store,
    offered: Offered,
    /// Tool calls before the first reminder without an open task, and with one. 0 is off.
    missing: usize,
    stale: usize,
    watched: Mutex<HashMap<String, Watch>>,
}

/// The model's tool calls since the last user request, `todo` call or reminder.
#[derive(Default)]
struct Watch {
    /// The last message read.
    seq: i64,
    /// The message the count starts at.
    since: i64,
    calls: usize,
    /// Reminders since the last user request or `todo` call.
    ignored: u32,
    /// `todo` calls without a result yet.
    open: HashSet<String>,
}

impl Watch {
    fn read(&mut self, seq: i64, message: &Message) {
        self.seq = seq;
        match message.role {
            Role::Assistant => {
                for call in &message.tool_calls {
                    if is_todo(call) {
                        self.open.insert(call.id.clone());
                    } else {
                        self.calls += 1;
                    }
                }
            }
            Role::Tool => {
                let id = message.tool_call_id.as_deref().unwrap_or_default();
                if self.open.remove(id) && !message.is_error {
                    self.ignored = 0;
                    self.restart(seq);
                }
            }
            Role::User if is_typed_user(message) => {
                self.ignored = 0;
                self.restart(seq);
            }
            Role::User if is_reminder(message) => {
                self.ignored += 1;
                self.restart(seq);
            }
            _ => {}
        }
    }
    fn restart(&mut self, seq: i64) {
        self.since = seq;
        self.calls = 0;
    }
}

/// In JS mode the model reaches the tool from a cell.
fn is_todo(call: &ToolCall) -> bool {
    call.name == "todo"
        || call.name == CODE_TOOL
            && call.arguments["code"]
                .as_str()
                .is_some_and(|code| code.contains("tools.todo("))
}

fn is_reminder(message: &Message) -> bool {
    message.text().contains(&format!("<harness kind=\"{KIND}:"))
}

impl TodoReminders {
    pub(crate) fn new(store: Store, missing: usize, stale: usize, offered: Offered) -> Self {
        Self {
            store,
            offered,
            missing,
            stale,
            watched: Mutex::default(),
        }
    }

    /// The reminder due before the session's next model request.
    pub(crate) fn due(&self, session: &str) -> Option<Reminder> {
        self.check(session).unwrap_or_else(|error| {
            tracing::warn!(%error, "Could not check the task list");
            None
        })
    }

    fn check(&self, session: &str) -> Result<Option<Reminder>> {
        let off = self.missing == 0 && self.stale == 0;
        if off || self.store.session(session)?.parent_session_id.is_some() {
            return Ok(None);
        }
        let (since, calls, ignored) = self.count(session)?;
        let items = list(&self.store, session)?;
        let open: Vec<_> = items
            .iter()
            .filter(|item| item.status != TodoStatus::Done)
            .collect();
        let limit = if open.is_empty() {
            self.missing
        } else {
            self.stale
        };
        // Each reminder that changes nothing doubles the wait for the next one.
        let limit = limit.saturating_mul(1 << ignored.min(16));
        if limit == 0 || calls < limit || !(self.offered)(session)? {
            return Ok(None);
        }
        // The queue sends an unchanged text once per kind, so each count has its own.
        Ok(Some(Reminder::new(
            format!("{KIND}:{since}"),
            text(&open, calls),
        )))
    }

    fn count(&self, session: &str) -> Result<(i64, usize, u32)> {
        let mut watched = self.watched.lock().unwrap();
        let watch = match watched.entry(session.into()) {
            Entry::Occupied(watch) => watch.into_mut(),
            Entry::Vacant(new) => {
                // Nothing before the last request counts, so its bodies stay unread.
                let mut watch = Watch::default();
                self.store.for_each_message_header(session, |seq, header| {
                    if is_typed_user(&header) {
                        watch.seq = seq;
                        watch.since = seq;
                    }
                    Ok(())
                })?;
                new.insert(watch)
            }
        };
        for (seq, message) in self.store.messages_after(session, watch.seq)? {
            watch.read(seq, &message);
        }
        Ok((watch.since, watch.calls, watch.ignored))
    }
}

fn text(open: &[&TodoItem], calls: usize) -> String {
    if open.is_empty() {
        return "No task list for this work yet. Add its steps with todo.".into();
    }
    let mut text = format!("Task list unchanged for {calls} tool calls. Open:\n");
    for item in open.iter().take(LISTED) {
        text.push_str(&item.line());
        text.push('\n');
    }
    if open.len() > LISTED {
        text.push_str(&format!("and {} more\n", open.len() - LISTED));
    }
    text + "Update it with todo if it no longer matches your work."
}
