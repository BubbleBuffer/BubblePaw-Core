//! Atomic episode summary persistence.
use super::*;

impl Store {
    /// Append one immutable summary episode atomically, verifying coverage contiguity.
    pub fn save_episode(
        &self,
        episode: &ContextEpisode,
        expected_previous_coverage: Option<&str>,
    ) -> Result<()> {
        self.save_episode_with_events(episode, expected_previous_coverage, &[])
    }

    /// Append one immutable summary episode alongside its context events in one transaction.
    pub fn save_episode_with_events(
        &self,
        episode: &ContextEpisode,
        expected_previous_coverage: Option<&str>,
        events: &[ContextEvent],
    ) -> Result<()> {
        if let Some(store) = self.scoped(&episode.session_id)? {
            return store.save_episode_with_events(episode, expected_previous_coverage, events);
        }
        anyhow::ensure!(
            events
                .iter()
                .all(|event| event.kind != ContextEventKind::Applied),
            "Apply events require a context view"
        );
        anyhow::ensure!(!episode.id.trim().is_empty(), "Episode ID is empty");
        anyhow::ensure!(
            !episode.session_id.trim().is_empty(),
            "Episode session ID is empty"
        );
        anyhow::ensure!(
            !episode.title.trim().is_empty() && !episode.title.contains(['\r', '\n']),
            "Episode title must be nonempty and single-line"
        );
        anyhow::ensure!(
            !episode.summary.trim().is_empty(),
            "Episode summary must be nonempty"
        );
        anyhow::ensure!(!episode.model.trim().is_empty(), "Episode model is empty");
        anyhow::ensure!(
            !episode.created_at.trim().is_empty(),
            "Episode creation time is empty"
        );
        let ordinal = i64::try_from(episode.ordinal).context("Episode ordinal is too large")?;
        anyhow::ensure!(ordinal > 0, "Episode ordinal must be positive");
        self.write_context_events(&episode.session_id, events, true, |tx| {
            let (previous_ordinal, previous_last, token) =
                Self::episode_coverage(tx, &episode.session_id)?;
            anyhow::ensure!(
                token.as_deref() == expected_previous_coverage,
                "Stale episode coverage"
            );
            anyhow::ensure!(
                previous_ordinal.checked_add(1) == Some(ordinal),
                "Episode ordinal must follow previous coverage"
            );
            let first =
                Self::session_message_seq(tx, &episode.session_id, &episode.first_message_id)?;
            let last =
                Self::session_message_seq(tx, &episode.session_id, &episode.last_message_id)?;
            anyhow::ensure!(first <= last, "Episode range cannot regress");
            let next: Option<i64> = tx.query_row(
                "SELECT MIN(seq) FROM messages WHERE session_id=?1 AND seq>?2",
                params![episode.session_id, previous_last],
                |row| row.get(0),
            )?;
            anyhow::ensure!(
                next == Some(first),
                "Episode range must start at the next session message after existing coverage"
            );
            if let Some(request_id) = &episode.origin_request_id {
                let seq = Self::session_message_seq(tx, &episode.session_id, request_id)?;
                let message: String =
                    tx.query_row("SELECT data FROM messages WHERE seq=?1", [seq], |row| {
                        row.get(0)
                    })?;
                let anchor = Self::message_from_data(tx, &message)?;
                let is_task = is_typed_user(&anchor)
                    || (anchor.role == Role::User
                        && anchor.origin == Some(crate::MessageOrigin::ChildTask));
                anyhow::ensure!(
                    seq <= first && is_task,
                    "Episode origin request must be a preceding typed request or child task in the same session"
                );
            }

            let chapter_id = Self::ensure_episode_chapter_fk(tx, episode)?;
            let mut stored = episode.clone();
            stored.chapter_id = chapter_id.clone();
            let data = serde_json::to_string(&stored)?;
            tx.execute(
                "INSERT INTO context_episodes(id,session_id,ordinal,first_message_seq,last_message_seq,chapter_id,data) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![stored.id, stored.session_id, ordinal, first, last, chapter_id, data],
            )?;
            Self::insert_context_events_tx(tx, &stored.session_id, events)?;
            Ok(())
        })
    }

    pub(super) fn session_message_seq(
        conn: &Connection,
        session_id: &str,
        message_id: &str,
    ) -> Result<i64> {
        conn.query_row(
            "SELECT seq FROM messages WHERE session_id=?1 AND message_id=?2",
            params![session_id, message_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| anyhow::Error::new(StoreError::MessageNotInSession))
    }

    /// Schema 17 keeps `context_episodes.chapter_id REFERENCES context_subject_chapters(id)`.
    /// Extend an existing open row or insert one minimal placeholder row so old and new
    /// chats store summaries without schema changes or chapter logic.
    fn ensure_episode_chapter_fk(tx: &Connection, episode: &ContextEpisode) -> Result<String> {
        let open_data: Option<String> = tx
            .query_row(
                "SELECT data FROM context_subject_chapters WHERE session_id=?1 AND status='open'",
                [&episode.session_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(data) = open_data {
            let mut chapter: ContextSubjectChapter = serde_json::from_str(&data)?;
            chapter.last_episode_ordinal = chapter.last_episode_ordinal.max(episode.ordinal);
            tx.execute(
                "UPDATE context_subject_chapters SET last_episode_ordinal=?2,data=?3 WHERE id=?1 AND status='open'",
                params![
                    chapter.id,
                    i64::try_from(chapter.last_episode_ordinal)?,
                    serde_json::to_string(&chapter)?,
                ],
            )?;
            return Ok(chapter.id);
        }
        let previous_ordinal: i64 = tx.query_row(
            "SELECT COALESCE(MAX(ordinal),0) FROM context_subject_chapters WHERE session_id=?1",
            [&episode.session_id],
            |row| row.get(0),
        )?;
        let ordinal = usize::try_from(previous_ordinal + 1)?;
        let chapter = ContextSubjectChapter {
            id: format!("lcm-{}", id()),
            session_id: episode.session_id.clone(),
            ordinal,
            first_episode_ordinal: episode.ordinal,
            last_episode_ordinal: episode.ordinal,
            status: SubjectChapterStatus::Open,
            description: None,
            summary: None,
            decisions: None,
            sections: None,
            related_ids: Vec::new(),
            related_evidence: Vec::new(),
            model: None,
            usage: None,
            reasoning: None,
        };
        tx.execute(
            "INSERT INTO context_subject_chapters(id,session_id,ordinal,first_episode_ordinal,last_episode_ordinal,status,data) VALUES(?1,?2,?3,?4,?5,'open',?6)",
            params![
                chapter.id,
                chapter.session_id,
                i64::try_from(chapter.ordinal)?,
                i64::try_from(chapter.first_episode_ordinal)?,
                i64::try_from(chapter.last_episode_ordinal)?,
                serde_json::to_string(&chapter)?,
            ],
        )?;
        Ok(chapter.id)
    }
}
