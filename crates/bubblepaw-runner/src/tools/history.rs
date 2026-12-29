use super::history_match::{excerpt, query_terms};
use super::history_record::{bounded_record, fits};
use super::workspace::{string, unsigned, validate_fields};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use bubblepaw_core::{Store, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

#[path = "history_scope.rs"]
mod history_scope;

use self::history_scope::{ChapterRange, EpisodeRange, selected_range};

/// Session archive reads, including in read-only mode.
pub fn register_history_tools(registry: &mut ToolRegistry, store: Store) -> Result<()> {
    for name in ["history_chapters", "history_search", "history_read"] {
        registry.register_host(Arc::new(HistoryTool {
            store: store.clone(),
            name,
        }))?;
    }
    Ok(())
}

struct HistoryTool {
    store: Store,
    name: &'static str,
}

pub(super) fn present(input: &Value, key: &str) -> bool {
    let Some(value) = input.get(key) else {
        return false;
    };
    !value.is_null() && value.as_str() != Some("")
}
fn integer(input: &Value, key: &str) -> Result<Option<usize>> {
    if !present(input, key) {
        return Ok(None);
    }
    unsigned(input, key, None)?
        .map(|value| usize::try_from(value).context(format!("{key} is too large")))
        .transpose()
}
fn count(input: &Value, key: &str) -> Result<usize> {
    let count = integer(input, key)?.unwrap_or(20);
    ensure!(count > 0, "{key} must be positive");
    Ok(count.min(50))
}
fn optional_id<'a>(input: &'a Value, key: &str) -> Result<Option<&'a str>> {
    if !present(input, key) {
        return Ok(None);
    }
    Ok(Some(string(input, key)?))
}
/// A message ID, or a 0-based message number as an integer or numeric string.
fn message_position(
    input: &Value,
    indexes: &HashMap<&str, usize>,
    len: usize,
) -> Result<Option<usize>> {
    let Some(value) = input.get("message_id") else {
        return Ok(None);
    };
    if value.is_null() || value.as_str() == Some("") {
        return Ok(None);
    }
    if let Some(text) = value.as_str()
        && let Some(&index) = indexes.get(text)
    {
        return Ok(Some(index));
    }
    let number = match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.parse::<u64>().ok(),
        _ => None,
    };
    Ok(number
        .and_then(|number| usize::try_from(number).ok())
        .filter(|&index| index < len))
}

/// Search argument keys and values as written, not JSON-escaped (paths, quotes, code).
fn push_values(out: &mut String, value: &Value) {
    match value {
        Value::String(text) => {
            out.push('\n');
            out.push_str(text);
        }
        Value::Array(items) => items.iter().for_each(|item| push_values(out, item)),
        Value::Object(map) => {
            for (key, item) in map {
                out.push('\n');
                out.push_str(key);
                push_values(out, item);
            }
        }
        Value::Null => {}
        other => {
            out.push('\n');
            out.push_str(&other.to_string());
        }
    }
}

impl HistoryTool {
    fn task(
        &self,
        context: &ToolContext,
        input: &Value,
        messages: usize,
    ) -> Result<Option<(usize, usize)>> {
        integer(input, "task")?
            .map(|id| crate::todo::task_range(&self.store, &context.session_id, id, messages))
            .transpose()
    }
    fn execute(&self, context: &ToolContext, input: Value) -> Result<Value> {
        validate_fields(
            &input,
            match self.name {
                "history_chapters" => &[],
                "history_search" => &["query", "chapter", "episode", "task", "limit"],
                _ => &[
                    "from",
                    "count",
                    "chapter",
                    "episode",
                    "task",
                    "message_id",
                    "tool_call_id",
                    "offset",
                ],
            },
        )?;
        self.store
            .session(&context.session_id)
            .context("calling session does not exist")?;
        let mut message_index = Vec::new();
        self.store
            .for_each_message_index(&context.session_id, |seq, id| {
                message_index.push((seq, id.to_owned()));
                Ok(())
            })?;
        let indexes: HashMap<_, _> = message_index
            .iter()
            .enumerate()
            .map(|(index, (_, id))| (id.as_str(), index))
            .collect();
        let legacy = self
            .store
            .context_chapters(&context.session_id)?
            .into_iter()
            .map(|chapter| {
                let from = *indexes
                    .get(chapter.first_message_id.as_str())
                    .context("chapter start is missing from the calling session")?;
                let to = *indexes
                    .get(chapter.last_message_id.as_str())
                    .context("chapter end is missing from the calling session")?;
                ensure!(from <= to, "chapter range is invalid");
                Ok(ChapterRange { chapter, from, to })
            })
            .collect::<Result<Vec<_>>>()?;
        let chapters = self.store.context_subject_chapters(&context.session_id)?;
        let episodes = self
            .store
            .context_episodes(&context.session_id)?
            .into_iter()
            .map(|episode| {
                let from = *indexes
                    .get(episode.first_message_id.as_str())
                    .context("episode start is missing from the calling session")?;
                let to = *indexes
                    .get(episode.last_message_id.as_str())
                    .context("episode end is missing from the calling session")?;
                ensure!(from <= to, "episode range is invalid");
                Ok(EpisodeRange { episode, from, to })
            })
            .collect::<Result<Vec<_>>>()?;
        match self.name {
            "history_chapters" => {
                let legacy_cutoff = self
                    .store
                    .context_checkpoint(&context.session_id)?
                    .map(|checkpoint| {
                        indexes
                            .get(checkpoint.through_message_id.as_str())
                            .copied()
                            .context("legacy cutoff is missing from the calling session")
                    })
                    .transpose()?;
                let mut entries: Vec<_> = legacy.iter().map(|range| json!({"id":range.chapter.id,"kind":"legacy","status":"legacy","ordinal":range.chapter.ordinal,"title":range.chapter.title,"description":range.chapter.title,"from":range.from,"to":range.to})).collect();
                entries.extend(chapters.iter().map(|chapter| {
                    let members: Vec<_> = episodes.iter().filter(|range| range.episode.chapter_id == chapter.id).map(|range| json!({"id":range.episode.id,"ordinal":range.episode.ordinal,"title":range.episode.title,"from":range.from,"to":range.to})).collect();
                    json!({"id":chapter.id,"short_id":chapter.short_id(),"kind":"subject","ordinal":chapter.ordinal,"status":chapter.status,"description":chapter.description.as_deref().unwrap_or("open"),"first_episode_ordinal":chapter.first_episode_ordinal,"last_episode_ordinal":chapter.last_episode_ordinal,"related_ids":chapter.related_ids,"episodes":members})
                }));
                let result = json!({"chapters":entries,"legacy_cutoff":legacy_cutoff});
                ensure!(
                    fits(&result)?,
                    "complete chapter index exceeds the history output limit (60 KiB / 9,000 tokens)"
                );
                Ok(result)
            }
            "history_search" => {
                let query = string(&input, "query")?;
                let terms = query_terms(query)?;
                let limit = count(&input, "limit")?;
                let task = self.task(context, &input, message_index.len())?;
                let selected = selected_range(&input, task, &legacy, &chapters, &episodes)?;
                let first_visible = if selected.is_none() {
                    self.store
                        .context_view(&context.session_id)?
                        .and_then(|view| view.frontier)
                        .map(|frontier| message_index.partition_point(|(seq, _)| *seq <= frontier))
                } else {
                    None
                };
                let mut summaries = Vec::new();
                let mut more = false;
                for range in episodes.iter().rev().filter(|range| {
                    selected.as_ref().is_none_or(|selection| {
                        range.from <= selection.to && range.to >= selection.from
                    })
                }) {
                    ensure!(!context.cancellation.is_cancelled(), "cancelled");
                    let text = format!("{}\n{}", range.episode.title, range.episode.summary);
                    let Some(snippet) = excerpt(&text, &terms) else {
                        continue;
                    };
                    if summaries.len() == limit {
                        more = true;
                        break;
                    }
                    summaries.push(json!({"id":range.episode.id,"episode":range.episode.ordinal,"title":range.episode.title,"from":range.from,"to":range.to,"snippet":snippet}));
                }
                let mut matches = VecDeque::new();
                // Searches contain the words they look for, so they would find themselves.
                let mut searches = HashSet::new();
                let (start, end) = selected
                    .as_ref()
                    .map_or((0, message_index.len()), |selection| {
                        (selection.from, selection.to + 1)
                    });
                let end = first_visible.map_or(end, |first| end.min(first));
                let bounds = if start < end {
                    message_index.get(start).zip(message_index.get(end - 1))
                } else {
                    None
                };
                if let Some(((first, _), (last, _))) = bounds {
                    self.store.for_each_message_range_while(&context.session_id, *first, *last, |_, message| {
                    let index = indexes[message.id.as_str()];
                    ensure!(!context.cancellation.is_cancelled(), "cancelled");
                    if context.model_message_id() == Some(message.id.as_str())
                        || message.tool_call_id.as_ref().is_some_and(|id| searches.contains(id))
                    {
                        return Ok(true);
                    }
                    let mut searchable = message.text().into_owned();
                    for call in &message.tool_calls {
                        if call.name == self.name {
                            searches.insert(call.id.clone());
                        } else {
                            push_values(&mut searchable, &call.arguments);
                        }
                    }
                    let Some(snippet) = excerpt(&searchable, &terms) else {
                        return Ok(true);
                    };
                    let legacy_chapter = legacy
                        .iter()
                        .find(|range| index >= range.from && index <= range.to)
                        .map(|range| &range.chapter);
                    let episode = episodes
                        .iter()
                        .find(|range| index >= range.from && index <= range.to)
                        .map(|range| &range.episode);
                    let subject = episode.and_then(|episode| {
                        chapters
                            .iter()
                            .find(|chapter| chapter.id == episode.chapter_id)
                    });
                    matches.push_back(json!({"index":index,"message_id":message.id,"role":message.role,"chapter":legacy_chapter.map(|chapter| chapter.ordinal),"chapter_id":subject.map(|chapter| &chapter.id).or_else(|| legacy_chapter.map(|chapter| &chapter.id)),"chapter_description":subject.map(|chapter| chapter.description.as_deref().unwrap_or("open")).or_else(|| legacy_chapter.map(|chapter| chapter.title.as_str())),"episode_id":episode.map(|episode| &episode.id),"episode":episode.map(|episode| episode.ordinal),"episode_title":episode.map(|episode| &episode.title),"snippet":snippet}));
                    if matches.len() > limit {
                        matches.pop_front();
                        more = true;
                    }
                    Ok(true)
                })?;
                }
                let mut result = json!({"matches":[],"summaries":[],"more":false});
                if let Some(first) = first_visible {
                    result["not_searched"] = json!(format!(
                        "messages {first} and later are still in your context"
                    ));
                }
                // Taking turns keeps either list from using up the whole result.
                let mut summaries = summaries.into_iter();
                let mut matches = matches.into_iter().rev();
                'fill: loop {
                    let next = [("summaries", summaries.next()), ("matches", matches.next())];
                    if next.iter().all(|(_, record)| record.is_none()) {
                        break;
                    }
                    for (key, record) in next {
                        let Some(record) = record else { continue };
                        result[key].as_array_mut().unwrap().push(record);
                        if !fits(&result)? {
                            result[key].as_array_mut().unwrap().pop();
                            more = true;
                            break 'fill;
                        }
                    }
                }
                if result["summaries"].as_array().unwrap().is_empty() {
                    result.as_object_mut().unwrap().remove("summaries");
                }
                result["more"] = json!(more);
                Ok(result)
            }
            "history_read" => {
                let tool_call_id = optional_id(&input, "tool_call_id")?;
                let offset = integer(&input, "offset")?;
                let mut lookup = message_position(&input, &indexes, message_index.len())?
                    .map(|index| (index, true));
                if lookup.is_none()
                    && let Some(id) = tool_call_id
                {
                    let mut owner = None;
                    self.store.for_each_message_range_while(&context.session_id, 0, i64::MAX, |_, message| {
                        if message.tool_calls.iter().any(|call| call.id == id) {
                            ensure!(owner.is_none(), "tool_call_id is ambiguous in the calling session; use message_id");
                            owner = Some(indexes[message.id.as_str()]);
                        }
                        Ok(true)
                    })?;
                    lookup = Some((
                        owner.context("tool_call_id must identify an original tool call in the calling session")?,
                        false,
                    ));
                } else if lookup.is_none() && present(&input, "message_id") {
                    bail!("message_id must be the ID or the number of a message in this session");
                }
                let from = if lookup.is_none() {
                    let from = integer(&input, "from")?;
                    if offset.is_some()
                        && let Some(from) = from
                        && from < message_index.len()
                    {
                        lookup = Some((from, true));
                    }
                    from
                } else {
                    None
                };
                if let Some((index, range_capable)) = lookup
                    && !(range_capable && present(&input, "count"))
                {
                    let seq = message_index[index].0;
                    let message = self
                        .store
                        .messages_range(&context.session_id, seq, seq, 1)?
                        .pop()
                        .context("message disappeared during history lookup")?
                        .1;
                    return Ok(
                        json!({"messages":[bounded_record(&message, index, None, offset.unwrap_or(0), None)?],"next":null}),
                    );
                }
                let count = count(&input, "count")?;
                let selected = if lookup.is_some() {
                    None
                } else {
                    let task = self.task(context, &input, message_index.len())?;
                    selected_range(&input, task, &legacy, &chapters, &episodes)?
                };
                let summary_requested = selected.is_some()
                    && present(&input, "episode")
                    && ["from", "count", "offset", "message_id", "tool_call_id"]
                        .iter()
                        .all(|key| !present(&input, key));
                let from = if let Some((index, _)) = lookup {
                    index
                } else {
                    from.or(selected.as_ref().map(|selection| selection.from))
                        .context("from is required unless chapter, episode or task is supplied")?
                };
                let end = match &selected {
                    Some(selection) if from >= selection.from && from <= selection.to => {
                        selection.to + 1
                    }
                    _ => message_index.len(),
                };
                ensure!(
                    from < message_index.len() || (from == 0 && message_index.is_empty()),
                    "from must be an existing 0-based message index"
                );
                let mut result = json!({"messages":[],"next":null});
                if summary_requested
                    && let Some(episode) = selected
                        .as_ref()
                        .and_then(|selection| selection.episode.as_ref())
                {
                    result["summary"] = json!({"title":episode.title,"text":episode.summary});
                }
                let rows = if from < end {
                    self.store.messages_range(
                        &context.session_id,
                        message_index[from].0,
                        message_index[end - 1].0,
                        count,
                    )?
                } else {
                    Vec::new()
                };
                for (_, message) in rows {
                    let index = indexes[message.id.as_str()];
                    ensure!(!context.cancellation.is_cancelled(), "cancelled");
                    let next = (index + 1 < end).then_some(index + 1);
                    let record = match bounded_record(&message, index, next, 0, Some(4000)) {
                        Ok(record) => record,
                        Err(_) if !result["messages"].as_array().unwrap().is_empty() => {
                            result["next"] = json!(index);
                            break;
                        }
                        Err(error) => return Err(error),
                    };
                    result["messages"].as_array_mut().unwrap().push(record);
                    result["next"] = json!(next);
                    if !fits(&result)? {
                        result["messages"].as_array_mut().unwrap().pop();
                        if summary_requested && result["messages"].as_array().unwrap().is_empty() {
                            result["next"] = json!(from);
                            result["note"] =
                                json!(format!("summary alone; messages begin at index {from}"));
                            break;
                        }
                        result["next"] = json!(index);
                        break;
                    }
                }
                Ok(result)
            }
            _ => bail!("unknown history tool"),
        }
    }
}

#[async_trait]
impl Tool for HistoryTool {
    fn definition(&self) -> ToolDefinition {
        let chapter =
            json!({"oneOf":[{"type":"integer","minimum":1},{"type":"string","minLength":1}]});
        let episode =
            json!({"oneOf":[{"type":"integer","minimum":1},{"type":"string","minLength":1}]});
        let identifier = json!({"type":"string","minLength":1});
        let message_id =
            json!({"oneOf":[{"type":"integer","minimum":0},{"type":"string","minLength":1}]});
        let count = json!({"type":"integer","minimum":1});
        let (description, properties, required) = match self.name {
            "history_chapters" => (
                "List subject chapters (ID, status, description or open, episode ordinal range, related IDs) with their episodes (ID, title, 0-based inclusive message range). V4 chapters are legacy message ranges. Includes legacy_cutoff; summaries omitted.",
                json!({}),
                vec![],
            ),
            "history_search" => (
                "Search session text and original tool arguments for all case-insensitive whitespace terms. Matches name covered episode and chapter, with snippets <=300 characters, newest first; more says that something was left out. The summaries of earlier parts are searched too and listed in summaries, with the message range they cover. chapter accepts a chapter ID or legacy numeric ordinal; episode accepts an episode ID, number or E-number (E3); task accepts a todo task number. Filters are mutually exclusive. Messages after the stored view frontier are not searched unless filtered; not_searched says where they begin. limit defaults to 20, maximum 50.",
                json!({"query":{"type":"string"},"chapter":chapter,"episode":episode,"task":count,"limit":count}),
                vec!["query"],
            ),
            _ => (
                "Read original session messages, tool calls and result links, with truncated and next. message_id takes a message's ID or its number (179): alone it reads that one message, with count it reads count messages from there. tool_call_id reads its original calling message with exact arguments. Range reads take from or chapter/episode/task filters; from outside a filter reads to the end of the session. Range reads preview <=4,000 characters of a text; to read on, use a message lookup with offset set to next_offset; with from, offset applies to that one message. Oversized tool calls fail clearly. count defaults to 20, maximum 50. chapter accepts a chapter ID or legacy numeric ordinal; episode accepts an episode ID, number or E-number (E3); task accepts a todo task number. An episode read without from, count or offset starts with its summary when it fits. All outputs capped at 60 KiB / 9,000 tokens.",
                json!({"from":{"type":"integer","minimum":0},"chapter":chapter,"episode":episode,"task":count,"message_id":message_id,"tool_call_id":identifier,"offset":{"type":"integer","minimum":0},"count":count}),
                vec![],
            ),
        };
        ToolDefinition {
            approval: Default::default(),
            name: self.name.into(),
            description: description.into(),
            read_only: true,
            input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
        }
    }
    async fn invoke(&self, context: ToolContext, input: Value) -> Result<ToolResult> {
        ensure!(!context.cancellation.is_cancelled(), "cancelled");
        let tool = Self {
            store: self.store.clone(),
            name: self.name,
        };
        let value = tokio::task::spawn_blocking(move || tool.execute(&context, input)).await??;
        ensure!(fits(&value)?, "history result exceeds the output limit");
        Ok(ToolResult::text(serde_json::to_string(&value)?))
    }
}
