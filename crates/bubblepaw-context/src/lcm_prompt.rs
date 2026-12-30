//! The summary prompt: one template for the fork of the running chat and for the
//! fresh conversation, which differ in their first paragraph.

use crate::episode_models::SummaryInput;
use std::sync::OnceLock;

pub const SUMMARY_PROMPT: &str = include_str!("summary_prompt.txt");

fn prompt_template() -> &'static [String; 6] {
    static TEMPLATE: OnceLock<[String; 6]> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        // A Windows checkout can hold CRLF line ends.
        let prompt = SUMMARY_PROMPT.replace("\r\n", "\n");
        let (base, rest) = prompt.split_once("@@ chat\n").unwrap();
        let (chat, rest) = rest.split_once("@@ fresh\n").unwrap();
        let (fresh, rest) = rest.split_once("@@ running\n").unwrap();
        let (running, rest) = rest.split_once("@@ archive_task\n").unwrap();
        let (task, form) = rest.split_once("@@ archive_form\n").unwrap();
        [
            base,
            chat.trim_end_matches('\n'),
            fresh.trim_end_matches('\n'),
            running.trim_end_matches('\n'),
            task.trim_end_matches('\n'),
            form,
        ]
        .map(str::to_owned)
    })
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

/// The summary request. `chat_numbers` is given by a fork of the running chat,
/// with the numbered overview of the span or an empty string; a fresh
/// conversation gives none.
pub fn render_summary_prompt(input: &SummaryInput, chat_numbers: Option<&str>) -> String {
    let [base, chat_tpl, fresh_tpl, running_tpl, task_tpl, form_tpl] = prompt_template();
    let first = input.first.to_string();
    let last = input.last.to_string();
    let episode = input.episode.to_string();
    let episode_tokens = input.episode_tokens.to_string();
    let list_tokens = input.list_tokens.to_string();
    let numbers = match chat_numbers {
        Some(numbers) if !numbers.is_empty() => format!("\n\n{numbers}"),
        _ => String::new(),
    };
    let opening = fill(
        if chat_numbers.is_some() {
            chat_tpl
        } else {
            fresh_tpl
        },
        &[
            ("{first}", &first),
            ("{last}", &last),
            ("{numbers}", &numbers),
        ],
    );
    let running = if input.running {
        fill(running_tpl, &[("{last}", &last)])
    } else {
        String::new()
    };
    let has_archive = !input.leaving.trim().is_empty();
    let archive_task = if has_archive {
        let archive = if input.archive.trim().is_empty() {
            "(empty)"
        } else {
            input.archive.trim()
        };
        let archive_tokens = input.archive_tokens.to_string();
        let leaving_text = if input.leaving_text.is_empty() {
            "The leaving episodes stand in the memory above under their numbers.".to_owned()
        } else {
            format!(
                "Leaving episodes that are not in the memory above:\n{}",
                input.leaving_text
            )
        };
        let task = fill(
            task_tpl,
            &[
                ("{leaving}", input.leaving.trim()),
                ("{archive_tokens}", &archive_tokens),
                ("{archive}", archive),
                ("{leaving_text}", &leaving_text),
            ],
        );
        format!("\n{task}")
    } else {
        String::new()
    };
    let archive_form = if has_archive { form_tpl } else { "" };
    let users = if input.users.trim().is_empty() {
        "(none)"
    } else {
        input.users.trim()
    };
    let list = if input.list.trim().is_empty() {
        "(empty)"
    } else {
        input.list.trim()
    };
    let mut prompt = fill(
        base,
        &[
            ("{opening}", &opening),
            ("{users}", users),
            ("{episode}", &episode),
            ("{episode_tokens}", &episode_tokens),
            ("{list_tokens}", &list_tokens),
            ("{list}", list),
            ("{running}", &running),
            ("{archive_task}", &archive_task),
            ("{archive_form}", archive_form),
        ],
    );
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
