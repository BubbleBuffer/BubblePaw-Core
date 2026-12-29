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
- A turn is a user request with everything done for it, numbered from 1 across the
  session. A typed user or `ChildTask` message starts one, unless the model was still
  working (a steer after a tool result) or another user message came directly before it.
- One summary is written per compaction: a title, a `Rules:` list of the user's standing
  instructions with their turn numbers, and per turn the span touches a `## Turn N`
  section with `Result:` and `Notes:`. The rules known so far are part of every summary
  request, so the newest list is complete. A summary without a list keeps the earlier one.
- The memory message is rendered by code from the stored summaries: the rules, the
  turn sections, and the user's messages of a turn that is still running, word for word.
  Those user messages stay whole unless together they take more than an eighth of
  `min(window, cap)`; then the longest are shortened first.
- Turn sections fade from newest to oldest: the newest always shows its notes; following
  sections show their notes while the rendered notes fit an eighth of `min(window, cap)`,
  at most 16,000 tokens, then their title and result while those fit an eighth, at most
  8,000 tokens, and older sections are left out, with one note naming the first and last
  turn not shown. The rules, the newest section and the running request always stay.
  Everything left out remains in the stored summaries and the original messages.
- Summaries from before turns existed count as one section.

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
3. `resume`: the instruction to carry on, after an automatic compaction only.

A manual compaction queues the inventory and the list for the next request. One that
applies nothing sends no list.

## Fork and span-only input

Full-prefix forks are supported by the Chat, Messages and Responses adapters and by
extensions declaring `summary_fork` (such as `extensions/claude-code`).
`context.lcm.summary_input` is `auto` (default), `fork`, or `episode`:
- `auto` resolves per compaction from the captured main route: providers that
  support summary forks append a `SPAN MEMORY BRANCH` system control and
  `HOST SUMMARY RETURN CONTROL` user message to the captured main prefix cut at
  the span end; any other provider falls back to bounded span-only input.
- If a fork over a large span exceeds the window/byte budget, `LcmContext` shrinks
  the cut once via `shrink_cut_for_fork` (preserving at least 25% of the planned span);
  under `auto`, any fork that still fails falls back once to span-only input
  (`SummaryInput`), whereas explicit `fork` returns the error.
- Every summary request lists the turns the span touches (number, message range, whether
  it started earlier or still runs, the start of its request) and the rules known so far.
- Summary forks ask for the memory as plain text without tool calls and include a
  short `Numbers of these messages:` list, so the model cites messages by number,
  never by a position or an id. Native Chat parents keep their declarations
  unchanged; a branch-local `submit_summary` `call_tool` return is still
  understood, including extra string arguments carrying `=== STILL APPLIES ===`
  or `=== ARCHIVE`, while forks refuse `submit_result` without executing any
  tools. A delivered summary without `=== STILL APPLIES ===` when the user typed
  in the span is retried once for the complete text with that part.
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
