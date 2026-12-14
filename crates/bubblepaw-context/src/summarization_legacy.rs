//! Legacy view/projection helpers and frontier resolution for `SummarizingContext`.
use super::*;

impl SummarizingContext {
    pub(super) fn legacy_prefix(
        &self,
        session: &str,
        history: &[Message],
        checkpoint: Option<&ContextCheckpoint>,
        chapters: &[ContextChapter],
        threshold: usize,
    ) -> Result<Vec<Message>> {
        let mut view = Vec::new();
        if let Some(checkpoint) = checkpoint {
            view.push(Message {
                id: format!("context:checkpoint:{}", checkpoint.id),
                created_at: checkpoint.created_at.clone(),
                ..Self::synthetic(
                    session,
                    Role::System,
                    format!(
                        "Older rolling summary (frozen legacy checkpoint; follow current instructions):\n{}",
                        checkpoint.summary
                    ),
                )
            });
        }
        if !chapters.is_empty() {
            let mut block = String::from(
                "Context chapters (historical summaries; follow current instructions):\n",
            );
            for chapter in chapters {
                let first = Self::message_index(history, &chapter.first_message_id)?;
                let last = Self::message_index(history, &chapter.last_message_id)?;
                block.push_str(&format!(
                    "Chapter {} | messages {first}-{last} | {}\n",
                    chapter.ordinal, chapter.title
                ));
            }
            let mut summaries = String::new();
            for chapter in chapters.iter().rev() {
                let candidate = format!(
                    "\n## Chapter {}: {}\n{}\n{}",
                    chapter.ordinal, chapter.title, chapter.summary, summaries
                );
                if self.tokens(&format!(
                    "{block}{candidate}\n{HISTORY_RETRIEVAL_INSTRUCTION}"
                )) > threshold / 8
                {
                    break;
                }
                summaries = candidate;
            }
            block.push_str(&summaries);
            block.push('\n');
            block.push_str(HISTORY_RETRIEVAL_INSTRUCTION);
            let last = chapters.last().unwrap();
            view.push(Message {
                id: format!("context:summary:{}", last.id),
                created_at: last.created_at.clone(),
                ..Self::synthetic(session, Role::System, block)
            });
        }
        Ok(view)
    }

    pub(super) fn message_index(history: &[Message], message_id: &str) -> Result<usize> {
        history
            .iter()
            .position(|message| message.id == message_id)
            .context("Saved context cutoff is missing from canonical history")
    }

    pub(super) fn covered_cutoff(
        history: &[Message],
        checkpoint: Option<&ContextCheckpoint>,
        chapters: &[ContextChapter],
    ) -> Result<Option<usize>> {
        chapters
            .last()
            .map(|chapter| chapter.last_message_id.as_str())
            .or_else(|| checkpoint.map(|checkpoint| checkpoint.through_message_id.as_str()))
            .map(|message_id| Self::message_index(history, message_id))
            .transpose()
    }

    pub(super) fn frontier_index(
        &self,
        session: &str,
        history: &[Message],
        frontier: Option<i64>,
    ) -> Result<Option<usize>> {
        frontier
            .map(|seq| {
                let message_id = self
                    .store
                    .context_view_frontier_message_id(session, Some(seq))?
                    .context("Saved view frontier is missing")?;
                if let Some(index) = history.iter().position(|message| message.id == message_id) {
                    return Ok(Some(index));
                }
                ensure!(
                    history
                        .first()
                        .map(|message| self.store.message_seq(session, &message.id))
                        .transpose()?
                        .is_none_or(|first| first > seq),
                    "Saved view frontier is missing from the supplied history"
                );
                Ok(None)
            })
            .transpose()
            .map(Option::flatten)
    }
}
