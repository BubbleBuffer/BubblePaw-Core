//! Main-request prefix capture and fork construction for `LcmContext`.
use super::*;
use crate::{episode_models::EpisodeFork, history_snapshot::HistorySnapshot};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapturePhase {
    Candidate,
    Pending,
    Completed,
}

#[derive(Clone)]
pub(crate) struct CapturedRequest {
    pub(super) request: ModelRequest,
    pub(super) cold_messages: Vec<Message>,
    pub(super) provider: Arc<dyn Provider>,
    pub(super) phase: CapturePhase,
    pub(super) frontier: Option<i64>,
    pub(super) previous: Option<Arc<CapturedRequest>>,
}

impl CapturedRequest {
    pub(super) fn confirmed_route(&self) -> Option<String> {
        match self.phase {
            CapturePhase::Completed => Some(self.request.model.clone()),
            CapturePhase::Pending => self
                .previous
                .as_ref()
                .map(|previous| previous.request.model.clone()),
            CapturePhase::Candidate => None,
        }
    }
}

impl LcmContext {
    pub(super) fn capture_request(
        &self,
        session: &str,
        request: &ModelRequest,
        provider: Arc<dyn Provider>,
        dispatched: bool,
    ) {
        let frontier = self
            .store
            .context_view(session)
            .ok()
            .flatten()
            .and_then(|view| view.frontier);
        let mut captures = self.captures.lock().unwrap();
        if !dispatched
            && captures
                .get(session)
                .is_some_and(|saved| saved.phase != CapturePhase::Candidate)
        {
            return;
        }
        let previous = if dispatched {
            captures.get(session).and_then(|saved| match saved.phase {
                CapturePhase::Completed => Some(saved.clone()),
                CapturePhase::Pending => saved.previous.clone(),
                CapturePhase::Candidate => None,
            })
        } else {
            None
        };
        captures.insert(
            session.into(),
            Arc::new(CapturedRequest {
                cold_messages: self
                    .saved_view_cold_indexes(session, request)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|index| request.messages.get(index).cloned())
                    .collect(),
                request: request.clone(),
                provider,
                phase: if dispatched {
                    CapturePhase::Pending
                } else {
                    CapturePhase::Candidate
                },
                frontier,
                previous,
            }),
        );
    }

    pub(super) fn observe_capture_route(&self, session: &str, response: &ModelResponse) {
        let selected = response.selected_route();
        let mut captures = self.captures.lock().unwrap();
        if let Some(saved) = captures.get_mut(session) {
            let saved = Arc::make_mut(saved);
            if let Some(selected) = selected {
                saved.request.model = selected.into();
            }
            if saved.phase == CapturePhase::Pending {
                saved.phase = CapturePhase::Completed;
                saved.previous = None;
            }
        }
    }

    pub(super) fn build_fork(
        &self,
        session: &str,
        snapshot: &HistorySnapshot,
        first: &str,
        last: &str,
        end: &str,
        config: &SummaryConfig,
    ) -> Result<Option<(EpisodeFork, Vec<usize>)>> {
        let Some(saved) = self.captures.lock().unwrap().get(session).cloned() else {
            return Ok(None);
        };
        let saved = if saved.phase == CapturePhase::Pending {
            let Some(previous) = saved.previous.clone() else {
                return Ok(None);
            };
            previous
        } else {
            saved
        };
        let first_index = snapshot.position(first)?;
        let end_index = snapshot.position(end)?;
        if first_index > snapshot.position(last)?
            || snapshot.position(last)? > end_index
            || saved
                .frontier
                .is_some_and(|frontier| frontier >= snapshot.seq(first_index))
        {
            return Ok(None);
        }
        let positions: HashMap<_, _> = snapshot
            .metadata
            .iter()
            .enumerate()
            .map(|(index, message)| (message.id.as_str(), index))
            .collect();
        let mut request = saved.request.clone();
        let future = request
            .messages
            .iter()
            .position(|message| {
                positions
                    .get(message.id.as_str())
                    .is_some_and(|index| *index > end_index)
            })
            .unwrap_or(request.messages.len());
        let through_end = request
            .messages
            .iter()
            .position(|message| message.id == end)
            .map_or(request.messages.len(), |index| index + 1);
        request.messages.truncate(future.min(through_end));
        let Some(captured_end) = request
            .messages
            .iter()
            .filter_map(|message| positions.get(message.id.as_str()).copied())
            .max()
        else {
            return Ok(None);
        };
        let mut source = HashMap::new();
        let mut previous = None;
        for message in &request.messages {
            if let Some(&index) = positions.get(message.id.as_str())
                && index >= first_index
            {
                if previous.is_some_and(|previous| previous >= index) {
                    return Ok(None);
                }
                previous = Some(index);
                if source.insert(index, message).is_some() {
                    return Ok(None);
                }
            }
        }
        // Requests carry the model-facing form; the store also keeps `details`.
        let mut exact = true;
        snapshot.walk(
            first_index,
            (captured_end + 1).min(end_index + 1),
            |index, message| {
                let message = message.without_details();
                exact &= source.get(&index).is_some_and(|saved| **saved == message);
                Ok(())
            },
        )?;
        if !exact {
            return Ok(None);
        }
        snapshot.walk(captured_end + 1, end_index + 1, |_, message| {
            request.messages.push(message.without_details());
            Ok(())
        })?;
        if !complete_tool_groups(&request.messages) {
            return Ok(None);
        }
        let cold = request
            .messages
            .iter()
            .enumerate()
            .filter(|(_, message)| saved.cold_messages.contains(message))
            .map(|(index, _)| index)
            .collect();
        Ok(Some((
            EpisodeFork {
                request,
                first_message_id: first.into(),
                last_message_id: last.into(),
                end_message_id: end.into(),
                provider: saved.provider.clone(),
                max_request_bytes: config.max_request_bytes,
                context_window: config.context_window,
                output_reserve_tokens: config.lcm.output_reserve_tokens,
                dispatched: saved.phase == CapturePhase::Completed,
            },
            cold,
        )))
    }
}

fn complete_tool_groups(messages: &[Message]) -> bool {
    let mut pending = HashSet::new();
    for message in messages {
        if let Some(call) = &message.tool_call_id
            && !pending.remove(call.as_str())
        {
            return false;
        }
        for call in &message.tool_calls {
            if !pending.insert(call.id.as_str()) {
                return false;
            }
        }
        if message.tool_call_id.is_none() && message.tool_calls.is_empty() && !pending.is_empty() {
            return false;
        }
    }
    pending.is_empty()
}
