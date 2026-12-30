//! The summary requests: the report a fork of the running chat writes, the update
//! of the list and the index that follows it, the note on the open work, and the
//! one-piece request of a fresh conversation.

use crate::episode_models::SummaryInput;
use std::{collections::HashMap, sync::OnceLock};

pub const SUMMARY_PROMPT: &str = include_str!("summary_prompt.txt");

/// A part of the prompt file: the one-piece request comes first, without a name,
/// then the parts after their `@@ name` lines.
fn part(name: &str) -> &'static str {
    static PARTS: OnceLock<HashMap<String, String>> = OnceLock::new();
    let parts = PARTS.get_or_init(|| {
        // A Windows checkout can hold CRLF line ends.
        let prompt = SUMMARY_PROMPT.replace("\r\n", "\n");
        let mut chunks = prompt.split("@@ ");
        // The one-piece request and the archive form keep their line ends.
        let mut parts = HashMap::from([(String::new(), chunks.next().unwrap().to_owned())]);
        for chunk in chunks {
            let (name, text) = chunk.split_once('\n').unwrap();
            let text = if name == "archive_form" {
                text
            } else {
                text.trim_end_matches('\n')
            };
            parts.insert(name.to_owned(), text.to_owned());
        }
        parts
    });
    &parts[name]
}

fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let key = &rest[start..=start + end];
        if let Some((_, value)) = values.iter().find(|(name, _)| *name == key) {
            out.push_str(value);
        } else {
            out.push_str(key);
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

fn or_empty(text: &str) -> &str {
    let text = text.trim();
    if text.is_empty() { "(empty)" } else { text }
}

fn with_focus(mut prompt: String, input: &SummaryInput) -> String {
    if let Some(focus) = input
        .focus
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        prompt.push_str(&format!(
            "\n\nFor this manual compaction, preserve the details needed for this user focus while retaining the summary requirements above:\n{focus}"
        ));
    }
    prompt
}

/// The one-piece request of a fresh conversation: report, list and index together.
pub fn render_summary_prompt(input: &SummaryInput) -> String {
    let first = input.first.to_string();
    let last = input.last.to_string();
    let episode = input.episode.to_string();
    let episode_tokens = input.episode_tokens.to_string();
    let list_tokens = input.list_tokens.to_string();
    let archive_tokens = input.archive_tokens.to_string();
    let opening = fill(part("fresh"), &[("{first}", &first), ("{last}", &last)]);
    let running = if input.running {
        fill(part("running"), &[("{last}", &last)])
    } else {
        String::new()
    };
    let (archive_task, archive_form) = if input.leaving.trim().is_empty() {
        Default::default()
    } else {
        let task = fill(
            part("archive_task"),
            &[
                ("{leaving}", input.leaving.trim()),
                ("{archive_tokens}", &archive_tokens),
                ("{index_rules}", part("index_rules")),
                ("{archive}", or_empty(&input.archive)),
                (
                    "{leaving_text}",
                    &format!(
                        "Leaving episodes that are not in the memory above:\n{}",
                        input.leaving_text
                    ),
                ),
            ],
        );
        (format!("\n{task}"), part("archive_form"))
    };
    let prompt = fill(
        part(""),
        &[
            ("{opening}", &opening),
            ("{users}", input.typed_users().unwrap_or("(none)")),
            ("{episode}", &episode),
            ("{episode_tokens}", &episode_tokens),
            ("{running}", &running),
            ("{list_tokens}", &list_tokens),
            ("{list}", or_empty(&input.list)),
            ("{archive_task}", &archive_task),
            ("{archive_form}", archive_form),
        ],
    );
    with_focus(prompt, input)
}

/// What a fork of the running chat is asked: a plain report on the span.
pub fn render_report_prompt(input: &SummaryInput) -> String {
    let prompt = fill(
        part("report"),
        &[
            ("{first}", &input.first.to_string()),
            ("{last}", &input.last.to_string()),
            ("{episode_tokens}", &input.episode_tokens.to_string()),
        ],
    );
    with_focus(prompt, input)
}

/// The request without the chat that updates the list and the index after
/// `report`: its system prompt and its message. Each holds only the parts that
/// can change: the list after typed messages, the index when episodes leave.
pub fn render_memory_prompt(input: &SummaryInput, report: &str) -> (String, String) {
    let mut items = Vec::new();
    let mut forms = String::new();
    let mut blocks = Vec::new();
    let users = input.typed_users();
    let leaving = input.leaving.trim();
    if users.is_some() {
        items.push(fill(
            part("memory_list"),
            &[("{list_tokens}", &input.list_tokens.to_string())],
        ));
    }
    if !leaving.is_empty() {
        items.push(fill(
            part("memory_index"),
            &[
                ("{archive_tokens}", &input.archive_tokens.to_string()),
                ("{leaving}", leaving),
                ("{index_rules}", part("index_rules")),
            ],
        ));
        forms.push_str(part("archive_form"));
    }
    if let Some(users) = users {
        forms.push_str(part("list_form"));
        blocks.push(fill(
            part("memory_typed"),
            &[
                ("{list}", or_empty(&input.list)),
                ("{first}", &input.first.to_string()),
                ("{last}", &input.last.to_string()),
                ("{users}", users),
                ("{episode}", &input.episode.to_string()),
                ("{report}", report.trim()),
            ],
        ));
    }
    if !leaving.is_empty() {
        blocks.push(fill(
            part("memory_leaving"),
            &[
                ("{archive}", or_empty(&input.archive)),
                ("{leaving_text}", &input.leaving_text),
            ],
        ));
    }
    let system = fill(
        part("memory"),
        &[
            ("{items}", &items.join("\n")),
            ("{forms}", forms.trim_end()),
        ],
    );
    (system, blocks.join("\n\n"))
}

/// What a fork at the end of the chat is asked while its work is open.
pub fn render_note_prompt(input: &SummaryInput) -> String {
    fill(
        part("note"),
        &[("{notes_tokens}", &input.list_tokens.to_string())],
    )
}
