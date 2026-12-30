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
  numbers. The list so far is part of every request; `unchanged` keeps it.
- When the recent episodes no longer fit, the oldest leave together and the same request
  folds them into the `ARCHIVE`, one index of all earlier episodes grouped by subject,
  each line naming its episode and messages. Otherwise the index is not rewritten.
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
3. `open_work`: the notes on the open work that the summary brought back, under the
   line `Open work at message N (a newer user message takes precedence):` and closed
   with the instruction to carry on, which says that there is room left and that
   further summaries happen by themselves.
4. `resume`: without notes, that instruction alone, after an automatic compaction
   while the latest turn is still open. A new question gets no such line.

A manual compaction queues the inventory, the list and the notes for the next request.
One that applies nothing sends no list and no notes.

## Fork and span-only input

Full-prefix forks are supported by the Chat, Messages and Responses adapters and by
extensions declaring `summary_fork` (such as `extensions/claude-code`).
`context.lcm.summary_input` is `auto` (default), `fork`, or `episode`:
- `auto` resolves per compaction from the captured main route: providers that
  support summary forks append one host-generated user message, the summary
  request, to the captured main prefix, carried on to the last complete message of
  the chat; any other provider falls back to bounded span-only input. The request is
  sent as plain text, without a `<harness>` wrapper. The episode, the numbers, what
  the user typed and the list still cover the span only.
- While the latest turn is still open (it has an assistant or tool message and does
  not end with a reply without tool calls), that request also asks where
  the open work stands, `=== OPEN WORK ===`, instead of the line saying that the last
  request still runs. A fork at the end still has the model's reasoning, which the
  applied summary makes unusable. The notes stay in the stored episode summary, but
  not in the archive or `<harness kind="lcm_memory">`. A reply without them is
  accepted as it is.
- The fork at the end, or one that asks for notes, is admitted when the window still
  holds twice the token targets the request states; the main turn's output reserve is
  not asked for again.
- If the fork at the end is impossible (`fork_impossible`) or the provider reports a
  context overflow, the summary is asked from the prefix cut at the span end, without
  notes. The steps below start from there.
- If a fork over a large span exceeds the window/byte budget, `LcmContext` shrinks
  the cut once via `shrink_cut_for_fork` (preserving at least 25% of the planned span);
  under `auto`, any fork that still fails falls back once to span-only input
  (`SummaryInput`), whereas explicit `fork` returns the error.
- Every summary request shows what the user typed in the span, the list so far, whether
  the last request still runs, and, when episodes leave, the index so far.
- Both ways of summarizing use one request text (`summary_prompt.txt`), which asks
  for a progress report; only its first paragraph differs. A summary fork also
  includes a short `Numbers of these messages:` list, so the model cites messages
  by number. Native Chat parents keep their declarations
  unchanged; a branch-local `submit_summary` `call_tool` return is still
  understood, including extra string arguments carrying `=== STILL APPLIES ===`
  or `=== ARCHIVE`, while forks refuse `submit_result` without executing any
  tools.
- A fork's reply counts when a line starts with `# `, followed by
  `=== STILL APPLIES ===` when the user typed in the span; text before that line is
  dropped. Any other text fails as `no_report`, so `auto` falls back to span-only
  input. A span-only reply also loses the text before its `# ` line, and one
  without such a line is kept whole.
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
