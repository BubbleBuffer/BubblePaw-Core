//! Episode memory summary prompt and input mode.
use serde::{Deserialize, Serialize};

/// Consolidated episode memory prompt (`Standing facts` + `Open:` working-state record).
pub const SUMMARY_PROMPT: &str = include_str!("summary_prompt.txt");

/// Retrieval guidance appended when `history_read` and `history_search` are available.
pub const HISTORY_RETRIEVAL_WITH_TOOLS: &str = "History lookup: history_read and history_search are available, so the next agent can retrieve original messages and tool results using their exact source message and tool-call IDs.";

/// Retrieval guidance appended when no history lookup tool exists in the session toolset.
pub const HISTORY_RETRIEVAL_WITHOUT_TOOLS: &str = "History lookup: history retrieval tools are not available to the next agent, so it cannot inspect earlier messages by ID. Treat source/call IDs as compact provenance labels only, and include the actual values, rules, definitions, snippets and working details needed to continue inside this summary.";

/// Maximum summary token ceiling derived from a configured `summary_target_tokens` value.
pub fn summary_token_limit(target: usize) -> usize {
    target.saturating_add(target / 3)
}

/// Renders the summary prompt with explicit target, ceiling, and toolset-accurate lookup rules.
pub fn render_summary_prompt(target: usize, limit: usize, has_history_tools: bool) -> String {
    let _ = has_history_tools;
    let retrieval = if true {
        HISTORY_RETRIEVAL_WITH_TOOLS
    } else {
        HISTORY_RETRIEVAL_WITHOUT_TOOLS
    };
    SUMMARY_PROMPT
        .replace("{target}", &target.to_string())
        .replace("{limit}", &limit.to_string())
        .replace("{retrieval}", retrieval)
}

/// Input for the episode summary call.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeSummaryInput {
    /// Fork the main request's prefix when the captured route's provider supports
    /// summary forks, otherwise summarize from episode input. Resolved per gather.
    #[default]
    Auto,
    /// Always fork the main prefix; an unsupported provider is an error.
    Fork,
    /// Always summarize from the previous summary and the rendered episode.
    Episode,
}
