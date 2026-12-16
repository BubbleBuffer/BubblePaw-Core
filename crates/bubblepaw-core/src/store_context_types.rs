//! Context chapter, episode and decision record types.
use super::*;

/// An immutable summary of a contiguous range of canonical session messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextChapter {
    pub id: String,
    pub session_id: String,
    /// One-based append order within this session.
    pub ordinal: usize,
    pub first_message_id: String,
    pub last_message_id: String,
    pub title: String,
    pub summary: String,
    pub model: String,
    pub usage: Option<Usage>,
    pub created_at: String,
}

/// A write-once summary of a consecutive range of canonical messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextEpisode {
    pub id: String,
    pub session_id: String,
    pub ordinal: usize,
    pub first_message_id: String,
    pub last_message_id: String,
    pub source_tokens: usize,
    /// A summary length target, not an enforced output limit.
    pub cap: usize,
    pub origin_request_id: Option<String>,
    pub title: String,
    pub summary: String,
    pub model: String,
    pub usage: Option<Usage>,
    #[serde(default)]
    pub reasoning: Option<String>,
    pub created_at: String,
    pub chapter_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubjectChapterStatus {
    Open,
    Closed,
}

/// Exact request or delegated-task words offered for a related chapter link.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelatedEvidence {
    pub quote: String,
    #[serde(default)]
    pub related_quote_matched: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<crate::MessageOrigin>,
}

impl From<String> for RelatedEvidence {
    fn from(quote: String) -> Self {
        Self {
            quote,
            related_quote_matched: None,
            origin: None,
        }
    }
}

impl From<&str> for RelatedEvidence {
    fn from(quote: &str) -> Self {
        Self::from(quote.to_owned())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    Split,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextDecision {
    pub id: String,
    pub session_id: String,
    pub kind: DecisionKind,
    pub episode_ordinal: usize,
    pub option_message_ids: Vec<String>,
    /// In option order, followed by the probability of choosing none.
    pub probabilities: Vec<f64>,
    pub choice: Option<String>,
    pub model: String,
    pub usage: Option<Usage>,
    #[serde(default)]
    pub reasoning: Option<String>,
    pub created_at: String,
}

/// A named contiguous range of legacy chapter episode ordinals.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChapterSection {
    pub name: String,
    pub first_episode: usize,
    pub last_episode: usize,
}

/// Legacy subject chapter metadata preserved for reading existing chats.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSubjectChapter {
    pub id: String,
    pub session_id: String,
    pub ordinal: usize,
    pub first_episode_ordinal: usize,
    pub last_episode_ordinal: usize,
    pub status: SubjectChapterStatus,
    pub description: Option<String>,
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decisions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<ChapterSection>>,
    pub related_ids: Vec<String>,
    pub related_evidence: Vec<RelatedEvidence>,
    pub model: Option<String>,
    pub usage: Option<Usage>,
    #[serde(default)]
    pub reasoning: Option<String>,
}

impl ContextSubjectChapter {
    /// Stable within a session because chapter ordinals never change.
    pub fn short_id(&self) -> String {
        format!("ch-{}", self.ordinal)
    }
}
