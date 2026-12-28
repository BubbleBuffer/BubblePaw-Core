# Context compaction facts

Status: implemented 2026-12-16.

Single-stage LCM summarizes older complete exchanges on demand into append-only span records (`context_episodes`) and renders them into one `<harness kind="lcm_memory">` user message before the retained raw suffix. Original messages stay available. The [LCM contract](lcm-contract.md) defines the layout and cut policy; this page describes the recorded facts.

## Events and reasons

The chat database stores `ContextEvent` JSON in `context_events`, with stable insertion-order reads from `Store::context_events(session_id)`. Events contain IDs, creation time, covered first/last canonical message IDs, covered episode IDs, an optional summary ID, a trigger and a short explanation.

| Event kind | Trigger | When recorded |
|---|---|---|
| `episode_written` | `pressure` | Automatic compaction summarizes an older span under token or byte pressure. |
| `episode_written` | `manual` | Explicit `/compact` summarizes older complete history. |
| `applied` | `pressure` | Automatic preparation publishes a rebuilt or newly compacted view under input pressure (`Request` or `Pressure`). |
| `applied` | `manual` | `Compact` publishes a changed view. |

`trigger_text` is at most 160 Unicode characters and contains numeric metadata, such as source tokens and a target. Manual events state that the user asked to compact; focus text, message contents and summary contents are not copied into explanations. Byte-budget pressure names the byte limit rather than claiming that the token cap was exceeded.

Every event's `tokens_before` measures covered original source tokens when that count is available. It is null for coverage containing inherited imported summaries or legacy checkpoints without stored source counts. Counting never loads cold originals solely to fill this field; the event and its full range are retained. `tokens_after` measures the replacement summary text. These differ from the whole-request `input_before` and `input_after`, which are present only for apply events. The input fields use the same prepared-request estimate as the admission check, including system instructions and tools. A `Pressure` retry reserves missing harness overhead by lowering the admission cap; that reservation is not added a second time to the recorded estimates. `input_estimated` is true. When calibration from earlier provider usage pushes admission above the cap, the explanation labels the calibrated count; the input fields still retain the canonical/provider-wire estimate used to evaluate the candidate view.

An ordinary request that reuses the saved view records no apply event. Failed summaries and rejected candidates publish no successful compaction fact.

## Single-pass compaction and failure continuation

An automatic compaction runs when the estimated request exceeds the threshold, `min(window, cap) - output_reserve_tokens`, or `max_request_bytes`. `plan_cut` retains an effective raw tail of `min(raw_tail_tokens, threshold / 4)` at a complete call/result boundary (expanding through `history.len()` if the kept tail would still exceed `threshold`), summarizes that span once with `summary_target_tokens = 0` (`clamp(span_tokens / 40, 1500, 5000)`, ceiling `target + target / 3`), saves one immutable `ContextEpisode`, and publishes the updated `<harness kind="lcm_memory">` serving view. Stored summaries never change; the message shows older ones shorter (see [LCM contract](lcm-contract.md)).

A failed summarization does not cost the turn while the request can still be sent: if the request still fits the model's real window (with the output reserve) and the byte limit, the turn continues with one warning notice; if not, the turn fails with the summary error as the cause. After a failure the summary is not retried before each model request: it waits for the next user turn or until the request no longer fits (the state is in memory only). User cancellation still cancels the turn. Manual compaction compacts up to the latest user turn (never rewriting stored raw history) and reports its error when it fails.

## Applied view blocks

`ContextView.blocks` records the token partition when the view is applied, in model order. `blocks_estimated` is true. The kinds are `opening`, `episode_summary` and `raw_suffix` (`memory_index`, `anchors` and `chapter_summary` remain readable from historical views). Summary blocks carry the episode ID and covered canonical message IDs.

Blocks count the rendered view, including summary headings and `<harness kind="lcm_memory">` framing. The opening includes system instructions, tools and fixed request overhead. Any positive difference between the provider's wire estimate and the canonical estimate is accounted for as opening request framing. The sum matches the view's input estimate within the fixed request overhead.

These are apply-time facts. Later requests append raw messages without rewriting stored summaries or the frozen `<harness kind="lcm_memory">` block.

## Message token reads

`bubblepaw_sdk::store::message_tokens(&store, session_id, first_seq..=last_seq)` returns chronological `MessageTokens` rows with `message_id`, `tokens` and `source`:

- `reported`: assistant output tokens from the successful provider request that produced the message. When a response joins successful continuation requests, their linked output counts are summed. Failed attempts are not attributed to the assistant message.
- `estimated`: an O200k canonical-message estimate computed on read. This covers user/tool messages, old assistant rows and providers without usage. Estimated counts are not persisted. An explicitly reported zero remains reported.

Core's `Store::reported_message_tokens(session_id, first_seq..=last_seq)` returns only reported counts, with missing counts represented as null. Core contains no token estimator. The SDK fills missing counts using the runner's existing canonical message estimator, including Responses replay framing. Opaque encrypted reasoning cannot be estimated from its ciphertext. These estimates are not provider billing measurements.

## Storage and transaction budget

Episode writes and `episode_written` events share the `save_episode_with_events` chat transaction. Applied views and `applied` events share the `save_context_view_with_surface` chat transaction; central layouts then save the disposable view in `serving.db`. There is no background worker transaction, no write for a view reuse, and no separate transaction for message token links. The nullable `request_usage.message_seq` link is set with the assistant's existing append/dispatch/completion transaction.

Each fact also produces a `context_compaction` session event containing its ID, kind and trigger. Single-file stores journal it in the same transaction; central stores buffer it with the existing serving/catalog flush, without a separate commit. Clients can detect the stdio `context` feature, read the Context data, and follow notifications through the ordinary event stream. The exact methods and payloads are in [session API](session-api.md#context-reads-and-compaction-notifications-2026-10-27).

Compaction events and reported-message links survive a serving-store wipe; on reopening or wipe recovery, `LcmContext` rebuilds `serving.db` from stored `context_episodes` (ignoring legacy `context_subject_chapters`). See [storage model](storage-model.md) for database placement and the [SDK](sdk.md#context-facts) for supported Rust reads.

## Verification

Scripted core, context, runner and SDK tests cover schema migration, atomic event writes, trigger mappings, Request-path pressure, manual compaction, view reuse, serving-wipe/legacy-chat recovery and block totals. Message-attribution tests distinguish omitted counts from explicit zero and retain discarded fallback billing without linking it to the assistant message. These tests do not establish live-model quality.
