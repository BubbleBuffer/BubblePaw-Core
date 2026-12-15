//! View assembly: the cold tier's summary prefix and its lookup note.
//! The system prompt is never part of a view; only legacy views stored one.
use super::*;

impl SummarizingContext {
    // These immutable inputs describe one candidate over the same canonical snapshot.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn candidate_view(
        &self,
        session: &str,
        history: &[Message],
        legacy: &[Message],
        episodes: &[ContextEpisode],
        chapters: &[ContextSubjectChapter],
        cutoff: Option<usize>,
        threshold: usize,
        _tail_start: usize,
    ) -> Result<ContextView> {
        Ok(ContextView {
            session_id: session.into(),
            system_prompt: String::new(),
            frontier: cutoff
                .map(|index| self.store.message_seq(session, &history[index].id))
                .transpose()?,
            prefix: self.episode_prefix(
                session, history, legacy, episodes, chapters, cutoff, threshold,
            )?,
            masked_tool_output_ids: Vec::new(),
            clipped_tool_call_ids: Vec::new(),
            created_at: now(),
            threshold,
            budget: self.config.lcm.apply_target(threshold),
            tokens: 0,
            blocks: Vec::new(),
            blocks_estimated: false,
        })
    }

    #[doc(hidden)]
    pub fn render_cold_saved(
        &self,
        _session: &str,
        snapshot: &HistorySnapshot,
        view: &ContextView,
    ) -> Result<Vec<Message>> {
        let raw_start = view
            .frontier
            .map(|seq| {
                snapshot
                    .metadata
                    .iter()
                    .enumerate()
                    .find(|(index, _)| snapshot.seq(*index) == seq)
                    .map(|(index, _)| index + 1)
                    .context("Saved view frontier is missing from canonical history")
            })
            .transpose()?
            .unwrap_or(0);
        let masked = view
            .masked_tool_output_ids
            .iter()
            .map(String::as_str)
            .collect();
        let clipped = view
            .clipped_tool_call_ids
            .iter()
            .map(String::as_str)
            .collect();
        let mut messages = view.prefix.clone();
        snapshot.walk(raw_start, snapshot.metadata.len(), |_, mut message| {
            // Project before retaining the message. Old tool payloads and large
            // arguments never accumulate as an unprojected history Vec.
            Self::apply_projection(&mut message, &masked, &clipped);
            messages.push(message);
            Ok(())
        })?;
        Ok(messages)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn cold_candidate_view(
        &self,
        session: &str,
        snapshot: &HistorySnapshot,
        legacy: &[Message],
        episodes: &[ContextEpisode],
        chapters: &[ContextSubjectChapter],
        cutoff: Option<usize>,
        threshold: usize,
        _tail_start: usize,
    ) -> Result<ContextView> {
        let raw_start = cutoff.map_or(0, |index| index + 1);
        let history = snapshot.anchor_history(raw_start)?;
        let (prefix, mut blocks) = self.episode_prefix_with_blocks(
            session, &history, legacy, episodes, chapters, cutoff, threshold,
        )?;
        // Legacy groups keep their actual provenance when it is available.
        // Imported synthetic text has no trustworthy individual summary ID or
        // source range; leave those optional fields empty rather than inventing
        // a native summary identity or assigning the full new coverage to it.
        let checkpoint = self.store.context_checkpoint(session)?;
        let legacy_chapters = self.store.context_chapters(session)?;
        for (message, block) in legacy.iter().zip(&mut blocks) {
            if let Some(checkpoint) = &checkpoint
                && message.id == format!("context:checkpoint:{}", checkpoint.id)
            {
                block.id = Some(checkpoint.id.clone());
                block.first_message_id = history.first().map(|message| message.id.clone());
                block.last_message_id = Some(checkpoint.through_message_id.clone());
            } else if let (Some(first), Some(last)) =
                (legacy_chapters.first(), legacy_chapters.last())
                && message.id == format!("context:summary:{}", last.id)
            {
                block.id = (legacy_chapters.len() == 1).then(|| first.id.clone());
                block.first_message_id = Some(first.first_message_id.clone());
                block.last_message_id = Some(last.last_message_id.clone());
            }
        }
        Ok(ContextView {
            session_id: session.into(),
            system_prompt: String::new(),
            frontier: cutoff
                .map(|index| self.store.message_seq(session, &history[index].id))
                .transpose()?,
            prefix,
            // LCM replaces covered history with evidence-bearing summaries.
            // Uncovered history stays exact; masking it is not summarization.
            masked_tool_output_ids: Vec::new(),
            clipped_tool_call_ids: Vec::new(),
            created_at: now(),
            threshold,
            budget: self.config.lcm.apply_target(threshold),
            tokens: 0,
            blocks,
            blocks_estimated: true,
        })
    }
}

#[cfg(test)]
mod block_tests {
    use super::*;

    #[test]
    fn blocks_partition_shared_summary_messages_and_preserve_model_order() -> Result<()> {
        let context = SummarizingContext::new(
            Store::in_memory()?,
            Arc::new(bubblepaw_ai::adapter::ScriptedProvider::new("unused")),
            SummaryConfig::default(),
            None,
        )?;
        let session = "blocks";
        let history = (0..4)
            .map(|index| Message {
                id: format!("source-{index}"),
                ..SummarizingContext::synthetic(
                    session,
                    if index % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    format!("original {index}"),
                )
            })
            .collect::<Vec<_>>();
        let episodes = (1..=3)
            .map(|ordinal| ContextEpisode {
                id: format!("episode-{ordinal}"),
                session_id: session.into(),
                ordinal,
                first_message_id: history[ordinal - 1].id.clone(),
                last_message_id: history[ordinal - 1].id.clone(),
                source_tokens: 20,
                cap: 100,
                origin_request_id: None,
                title: format!("Title {ordinal}"),
                summary: format!("Retained 猫 {ordinal}: \"quoted\"\nNext line."),
                model: "scripted".into(),
                usage: None,
                reasoning: None,
                created_at: "now".into(),
                chapter_id: if ordinal == 1 { "closed" } else { "open" }.into(),
            })
            .collect::<Vec<_>>();
        let chapters = vec![
            ContextSubjectChapter {
                id: "closed".into(),
                session_id: session.into(),
                ordinal: 1,
                first_episode_ordinal: 1,
                last_episode_ordinal: 1,
                status: SubjectChapterStatus::Closed,
                description: Some("Navigation".into()),
                summary: Some("Closed memory.".into()),
                related_ids: vec![],
                related_evidence: vec![],
                decisions: None,
                sections: None,
                model: None,
                usage: None,
                reasoning: None,
            },
            ContextSubjectChapter {
                id: "open".into(),
                session_id: session.into(),
                ordinal: 2,
                first_episode_ordinal: 2,
                last_episode_ordinal: 3,
                status: SubjectChapterStatus::Open,
                description: None,
                summary: None,
                related_ids: vec![],
                related_evidence: vec![],
                decisions: None,
                sections: None,
                model: None,
                usage: None,
                reasoning: None,
            },
        ];
        let legacy = vec![SummarizingContext::synthetic(
            session,
            Role::System,
            "Legacy memory.".into(),
        )];
        let (prefix, blocks) = context.episode_prefix_with_blocks(
            session,
            &history,
            &legacy,
            &episodes,
            &chapters,
            Some(3),
            100_000,
        )?;
        assert_eq!(
            blocks.iter().map(|block| block.kind).collect::<Vec<_>>(),
            vec![
                ContextBlockKind::ChapterSummary,
                ContextBlockKind::Opening,
                ContextBlockKind::Anchors,
                ContextBlockKind::MemoryIndex,
                ContextBlockKind::ChapterSummary,
                ContextBlockKind::EpisodeSummary,
                ContextBlockKind::EpisodeSummary,
            ]
        );
        assert_eq!(
            blocks.iter().map(|block| block.tokens).sum::<u64>(),
            prefix
                .iter()
                .map(|message| context.message_tokens(message) as u64)
                .sum::<u64>()
        );
        assert_eq!(prefix[0].text(), "Legacy memory.");
        assert_eq!(prefix[1].id, history[0].id);
        assert_eq!(prefix[2].id, history[2].id);
        assert_eq!(
            prefix[4].text(),
            "Closed chapter summaries (historical):\n\n## Chapter 1 (closed)\n[ch-1]\nClosed memory.\n"
        );
        assert_eq!(
            prefix[5].text(),
            format!(
                "Open chapter episodes (historical):\n\n## Open chapter 2 (open)\nEpisode 2 (episode-2) | Title 2\n{}\nEpisode 3 (episode-3) | Title 3\n{}\n",
                episodes[1].summary, episodes[2].summary,
            )
        );
        for (block, episode) in blocks[5..].iter().zip(&episodes[1..]) {
            assert_eq!(block.id.as_deref(), Some(episode.id.as_str()));
            assert_eq!(
                block.first_message_id.as_deref(),
                Some(episode.first_message_id.as_str())
            );
            assert_eq!(
                block.last_message_id.as_deref(),
                Some(episode.last_message_id.as_str())
            );
            assert!(block.tokens > 0);
        }
        assert_eq!(blocks[4].id.as_deref(), Some("closed"));
        assert_eq!(blocks[4].first_message_id.as_deref(), Some("source-0"));
        assert_eq!(blocks[4].last_message_id.as_deref(), Some("source-0"));
        Ok(())
    }
}
