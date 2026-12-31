# LCM context contract

Status: implemented 2026-12-16. Single-stage append-only LCM replaces the
earlier two-level episode/chapter machinery and compactor switch.

## Structure

Every compacted request follows one shape:

```text
system prompt -> one <harness kind="lcm_memory"> user message -> recent raw messages
```

- Canonical messages and delivered tool results remain append-only and retrievable.
- Older complete exchanges are summarized on demand under pressure or manual `/compact`
  into immutable `ContextEpisode` spans stored via `Store::save_episode_with_events`.
- One summary is written per compaction, numbered as an episode. It holds a title, the
  episode with message numbers at its key facts, and the list `STILL APPLIES`: the user's
  standing rules, work left for later and stated facts, in the user's words with message
  numbers. `unchanged` keeps the list so far.
- When the recent episodes no longer fit, the oldest leave together and are folded into
  the `ARCHIVE`, one index of all earlier episodes grouped by subject, each line naming
  its episode and messages. Otherwise the index is not rewritten.
- The memory message is rendered by code from the stored summaries: the newest index, the
  recent episodes in full, the newest list, and the user's messages of a request that is
  still running, word for word. Only above an eighth of the usable window, `min(window,
  cap)`, are the longest of them shortened.
- Sizes follow from the usable window: `total = window / 16`, between 4,000 and 24,000
  tokens. Recent episodes take up to 50% of it and shrink to 24% when episodes leave; an
  episode aims at 10%, the index at 35% and the list at 15%. The last three are targets
  given to the model; its text is not cut to them.
- Episodes folded into the index stay in the stored summaries, and their messages in the
  history; both can be searched and read by episode or message number.
- Summaries from before this form count as one episode each; their `Rules:` list is used
  until a newer list exists.

## Chat prefix and tool catalog

The chat's initial tool declarations are persisted and reused across runs and
process restarts. Neither reload nor summary compaction replaces them. The system
prompt is also persisted; compaction may rebind its skill catalog and memory files
from current state, while ordinary turns and reloads keep it fixed. The callable
inventory stays current through `tool_search` and `call_tool`; a new chat declares
the core tools available when it starts.

At compaction, rebuild a cold tool catalog with current deferred-server anchors and
changes since the chat started. Covered tool-change notices leave the serving
history with the rest of the summarized messages; canonical history stays intact.
The declarations remain byte-identical; the system prompt is stable between
compactions.

A chat also retains its initial `submit_result` declaration, or its absence, with
run-schema change notices refreshed across compactions.

## Single-pass compaction & cut policy

Single-stage LCM runs synchronously inside `LcmContext::prepare` when:
- Automatic preparation exceeds the effective threshold (`min(window, cap) - output_reserve_tokens`)
  or `max_request_bytes`, OR
- Manual compaction (`PrepareMode::Compact` / `/compact`) is requested.

`plan_cut` finds the cut boundary:
- Effective raw tail for automatic compaction: `min(raw_tail_tokens, threshold / 4)`
  at a complete call/result boundary (`complete_prefix_end`). If the remaining tail
  still exceeds `threshold`, the cut expands to `complete_prefix_end(history.len())`.
- Manual `/compact` cuts up to the latest typed user turn (`last_user`), never
  rewriting stored canonical history.
- Summary length scales automatically when `summary_target_tokens = 0`:
  `clamp(span_tokens / 40, 1500, 5000)`, ceiling `target + target / 3`.

## After a compaction

An applied compaction puts these blocks at the end of the context as tail reminders,
once each and in this order; nothing before them changes:

1. `runtime_inventory`: running commands, agents and environments.
2. `todo`: the current task list with numbers, states, notes and message ranges, and
   how to open a task's messages when `history_read` and `history_search` are
   available. An empty list sends nothing. The host supplies the text through
   `LcmContext::with_task_list`; the runner host and the SDK's `HostBuilder` do.
3. `open_work`: the note on the open work, under the line
   `Open work at message N (a newer user message takes precedence):` and closed with the
   instruction to carry on: older messages were folded into memory, the context window is
   fresh, further summaries happen automatically, and every remaining part of the request
   is to be finished.
4. `resume`: without a note, that instruction alone, after an automatic compaction while
   the latest turn is still open. A new question gets no such line.

A manual compaction queues the inventory and the list for the next request and asks for
no note. One that applies nothing sends no list and no note.

## Fork and span-only input

Full-prefix forks are supported by the Chat, Messages and Responses adapters and by
extensions declaring `summary_fork` (such as `extensions/claude-code`).
`context.lcm.summary_input` is `auto` (default), `fork`, or `episode`:
- `auto` resolves per compaction from the captured main route: a provider that supports
  summary forks is asked through forks of the chat; any other provider falls back to the
  fresh request over bounded span-only input. `episode` always sends the fresh request.

The fresh request asks for the report, the list and, when episodes leave, the index in
one reply. A compaction that forks sends up to four small requests instead
(`summary_prompt.txt` holds all their texts):

1. **Report.** A fork of the captured main prefix, cut right after the last message of
   the span, plus one host-generated user message asking for a short plain-text report
   that starts with a `# ` title and calls no tool. The message is sent as plain text,
   without a `<harness>` wrapper. The reply counts when it has a line that starts with
   `# `: text before that line is dropped and never stored, and a code fence around the
   report is removed. A reply that calls a tool gets an error result for each call and
   is asked once more; nothing is run. A second tool call, or a reply without such a
   line, is a failed fork. Through the Claude Code extension the first tool call already
   fails it: asked again there, the model wrote the report after 1 of 11 refused calls
   (Haiku 5.5, 2026-12-31), so the fresh request takes over at once.
2. **List and index.** Each is a fresh request of its own, without tools and without the
   chat. The list is asked only if the user typed in the span: its request holds the list
   so far, the typed messages in full and the report. The index is asked only if episodes
   leave the context: its request holds the index so far and the leaving episodes in full,
   each under the source its lines name. Both use the summary role's models and the retry
   rules of the fresh request; when the role has no available model, they go to the
   chat's model through the provider of the report fork. A reply that lacks its part, or
   leaves it empty, counts as a failed request, so the stored list and index are never
   replaced by nothing. If a request still fails, the summary fails like a failed fresh
   summary. A record that is not asked about stays as stored. Report lines
   that would read as the start of a stored section are stored quoted.
3. **Note.** Once the summary is complete, a fork at the end of the chat asks for a short
   plain-text note on the open work: what to edit next, what is verified, what remains
   and the next step. It is sent only while the latest turn is still open (it has an
   assistant or tool message and does not end with a reply without tool calls), the
   compaction is not manual and `summary_input` is not `episode`. A fork at the end still
   has the model's reasoning, which the applied summary makes unusable. It is one
   request: on an error, a tool call or an empty reply the summary applies without a
   note. The note is not stored in the episode; it is the `open_work` reminder.

- The note fork is admitted when the window still holds twice the target its text states;
  the main turn's output reserve is not asked for again.
- A report fork that gets an unusable reply follows the summary role's repeats and the
  fork's routes. If it exceeds the window/byte budget over a large span, `LcmContext`
  shrinks the cut once via `shrink_cut_for_fork` (preserving at least 25% of the planned
  span); under `auto`, any fork that still fails falls back once to the fresh request
  over span-only input (`SummaryInput`), whereas explicit `fork` returns the error.
- Forks keep the parent's tool declarations unchanged and execute no tool.
- A span-only reply loses the text before its `# ` line, and one without such a line is
  kept whole.
- `tool_evidence_tokens = 0` keeps complete canonical tool arguments and results in
  span-only input; positive values budget bounded excerpts.

## Failure handling and legacy chats

- **Summary failure**: If automatic summarization fails while the uncompacted request
  still fits the model's real context window (plus `output_reserve_tokens`) and byte
  limit, the turn proceeds with one warning notice and suppresses duplicate summary
  attempts until the next typed user turn or until the request no longer fits. Manual
  compaction still returns its error.
- **Serving-wipe and legacy two-level recovery**: SQLite schema 17 and protocol 9 are
  unchanged. Existing chats compacted under the two-level engine keep their raw
  history and stored `context_episodes`; `LcmContext::rebuild_stored_view` reuses
  already stored episodes in order into `<harness kind="lcm_memory">` while ignoring
  `context_subject_chapters` and dropping the oldest rendered spans from the serving
  prefix only if the stored episodes alone would exceed the context budget (stored
  rows are never mutated or deleted). `history_chapters`, `history_search`, and
  `history_read` continue reading episodes and legacy chapters read-only;
  `history_search` also matches stored episode titles and summaries and returns
  them newest first alongside newest-first message matches.

## Transaction budget & telemetry

- `Store::save_episode_with_events` writes the immutable `ContextEpisode`, its
  `episode_written` event, and a minimal open placeholder FK row in `context_subject_chapters`
  inside one `write_context_events` transaction.
- `Store::save_context_view_with_surface` writes the `applied` event in the chat store
  and saves the disposable serving view in `serving.db`.
- No background episode workers run; view reuse adds zero database transactions.
