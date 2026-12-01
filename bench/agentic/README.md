# BubblePaw Agentic Benchmark

Self-contained benchmark suite comparing **BubblePaw** against **pi** (or any adapter behind the same interface) on the same tasks and model (`opencode/deepseek-v4.1-flash`).

## Quickstart

List tasks:

```sh
bun run bench/agentic/run.ts --list
```

Verify the runner and all 8 default task checks offline (plus the opt-in `09-long-haul`) (uses `fake` and `fake-noop` adapters, zero model calls):

```sh
bun test bench/agentic/runner.test.ts bench/agentic/container.test.ts
```

Typecheck the runner, adapters, checks, and tests:

```sh
bun run --cwd bench/agentic typecheck
```

## Live runs happen in containers on docker01

`bubblepaw` and `pi` run inside a throwaway Linux container on the home server's `docker01` Docker context, never on this PC. Reason (2026-12-01): in a live run of `09-long-haul` pi left its temp workspace on the PC and read the task's hidden `check.ts`, other runs' output and Claude session transcripts in the home folder, all of which went to the model provider; neither agent has a workspace-confined file tool, and a shell has no confinement either. Windows behaviour is covered by Core's own CI tests and is not this benchmark's job. `fake` adapters stay local.

- **What is in a container:** the agent, its per-run config and that run's workspace, nothing else: no home folder, no bench source, no other runs' output, no `check.ts` or reference. The agent runs as the unprivileged user `bench` in `/work`; capabilities are dropped, memory is capped at 3 GB.
- **Per run** (`src/container.ts`): `docker create` (label `bp-bench=1`, no bind mount: mounts would resolve on docker01), `docker cp` the workspace, the binary, the config and the prompt in, `docker start -a` (stdout and stderr stream as before), `docker cp` the workspace and the agent's trace and usage rows out, `docker rm -f` that container by its ID. On a timeout the agent is killed inside, so results are still copied out; an interrupted run (Ctrl+C) removes its own container. Only containers and the one image this runner created are touched; it never prunes and never touches volumes. The check still runs on this PC against the workspace copied back.
- **The API key** `OPENCODE_API_KEY` goes in by name (`-e OPENCODE_API_KEY`); docker reads the value from the runner's environment, so it is never on a command line, in a file, an image layer, a log or a record. The container is removed after the run, so the value does not stay in `docker inspect`.
- **The image** is built on docker01 from [`container/`](container/Dockerfile) the first time (the client uploads the small build context) and tagged `bp-bench-agent:<12 hex of the Dockerfile and entry script>`: Debian trixie (glibc 2.41), Node 22, `pi` 1.6.1 (pinned), bun 1.3.14 (for the tasks' own `bun test`), bash, git, ripgrep, fd, python3. Change the Dockerfile and the next run builds a new tag. The `bubblepaw` binary is not in the image: it is copied in per run from `--bubblepaw-bin`, so builds can be compared.
- **The binary** must be a Linux x86_64 glibc build. Push the branch to `bench-build/<name>`: the `bench-build` workflow builds `bubblepaw-linux` (ubuntu-24.04, glibc 2.39) next to `bubblepaw-windows`; download it with `gh run download <run-id> -n bubblepaw-linux -D <dir>`.
- **No fallback:** if the `docker01` context is unreachable the run stops with a clear message before any run. `--local` opts out, prints a one-line warning and runs the agent on this PC, unconfined (with `--pi-bin`, `--pi-node` and a Windows `--bubblepaw-bin`); such records say `container: false`.
- **Smoke test** (by hand, needs docker01): `bun run bench/agentic/container-smoke.ts` starts one run container with a stand-in workspace and a dummy key and prints what an agent can see: `ls -la / /work /home /bench`, the names of the environment variables, tool versions.

Run a two-task live pilot on BubblePaw (requires `OPENCODE_API_KEY` in the environment and a Linux `bubblepaw` binary):

```sh
bun run bench/agentic/run.ts \
  --agent bubblepaw \
  --bubblepaw-bin <dir>/bubblepaw \
  --task 01-one-line-bug --task 04-read-and-answer \
  --out .run/pilot-bubblepaw.jsonl
```

Run BubblePaw and `pi` interleaved across all 8 tasks (3 reps each) and save to `.run/`:

```sh
bun run bench/agentic/run.ts \
  --agent bubblepaw --agent pi \
  --bubblepaw-bin <dir>/bubblepaw \
  --model opencode/deepseek-v4.1-flash \
  --reps 3 \
  --out .run/compare-all.jsonl
```

Compare any results JSONL against a committed baseline:

```sh
bun run bench/agentic/report.ts .run/bubblepaw-run.jsonl \
  --baseline bench/agentic/baselines/pi-deepseek-v4.1-flash-YYYY-MM-DD.jsonl
```

## Task Suite (8 Tasks, plus one opt-in)

| ID | Category | Expected steps | What it tests |
| --- | --- | --- | --- |
| `01-one-line-bug` | `find-fix` | 2-4 | Touching & nested interval merges without mutating inputs |
| `02-implement-lru` | `write-against-tests` | 4-7 | TTL-aware `LruCache<K, V>` against `SPEC.md` + hidden edge cases |
| `03-rename-across-modules` | `multi-file-refactor` | 6-10 | Rename `AccountId` / `amountCents` across 7 files while keeping `"amount_cents"` wire key |
| `04-read-and-answer` | `read-answer` | 5-8 | Read ADRs/configs/code to report effective prod policy in `ANSWER.json` without edits |
| `05-shell-log-forensics` | `shell-use` | 6-10 | Deduplicate multi-file JSONL logs, skip malformed lines, compute exact nearest-rank p95 |
| `06-constraint-fix` | `constraint-respect` | 5-8 | Fix banker's rounding & caps while leaving frozen config/tests untouched and no extra files |
| `07-edit-precision-trap` | `harness-trap` | 8-14 | Fix AST compiler bugs amid repeated `switch` blocks and noisy test stdout |
| `08-multi-step-migration` | `long-horizon` | 14-22 | Multi-file queue upgrade: priority lanes, DAG deps/`CycleError`, retries, dead/blocked cascade, CLI |
| `09-long-haul` | `long-context` | 300-800 | **Opt-in, no shell.** Twenty generated stages of receiving notes (about 1M tokens of reading, file tools only); six rules given only in the prompt and four facts stated once in early notes must hold in the later stage files. Scores recall across compaction per stage, per rule and per fact |

### Long-context task `09-long-haul` (opt-in)

It runs only when named with `--task 09-long-haul` (a run without `--task` keeps the 8 tasks; `--list` marks it).
`task.json` sets `"opt_in": true`, a `"setup"` hook (the runner runs `bun <setup> <workspace>` after copying the seed,
and the generated material does not count in `files_changed`), `timeout_ms` 14400000 (4 h) and `max_rounds` 1200
(`--timeout-ms` and `--max-rounds` override them), and `"tools": ["read", "write", "edit", "search"]`: both agents run without a shell
(see "Tool allowlist" below). The notes are generated from a fixed seed; the rules are only in the prompt. Details, the token estimate and how the check scores:
[tasks/09-long-haul/README.md](tasks/09-long-haul/README.md).

Planned comparison runs (same model; needs `OPENCODE_API_KEY` in the environment; one at a time, each about an hour; in containers on docker01; the Linux binary comes from a `bench-build/<name>` run):

```sh
bun run bench/agentic/run.ts --agent bubblepaw --bubblepaw-bin F:/build/tmp/e2e-suite/bin-linux/bubblepaw --task 09-long-haul --context-window 100000 --out .run/long-bp-100k.jsonl
bun run bench/agentic/run.ts --agent bubblepaw --bubblepaw-bin F:/build/tmp/e2e-suite/bin-linux/bubblepaw --task 09-long-haul --context-window 250000 --out .run/long-bp-250k.jsonl
bun run bench/agentic/run.ts --agent pi --task 09-long-haul --context-window 250000 --out .run/long-pi-250k.jsonl
```

`pi` needs no binary option: it is the pinned pi in the image.

`check_details` of this task now also carries partial scores, shown by `report.ts` under "Long-Haul Scores" (`passed` stays strict: every stage exact and a correct `final.json`):

- `row_share_by_stage` and `row_share_mean`: the share of supplier rows exactly right (code, deliveries, EUR) over the larger of rows expected and rows written; a missing file scores 0.
- `rows_expected`, `rows_written`, `short_stages`: a stage written from a truncated read has fewer rows than expected.
- `cumulative_abs_by_stage` and `cumulative_given_prev_by_stage`: the cumulative count against the expected running total, and against the agent's own previous figure plus its own rows, so one early slip that is carried on consistently fails only its own stage in the second view.
- `glossary_share_by_stage` and `glossary_share_mean`: the share of shorthand deliveries counted (the strict per-stage mark in `facts_kept_by_stage` is now `1` only when all of them are).

## Runner CLI Options

- `--agent <name>`: `bubblepaw`, `pi`, `fake`, or `fake-noop` (repeatable or comma-separated)
- `--task <id>`: filter to specific task IDs (repeatable or comma-separated)
- `--reps <n>`: repetitions per `(task, agent)` (default `1`)
- `--model <provider/model>`: default `opencode/deepseek-v4.1-flash`
- `--local`: run `bubblepaw` and `pi` on this PC instead of in a container (not confined; prints a warning)
- `--bin`, `--bubblepaw-bin`, `--pi-bin`: override agent executable paths (containers: `--bubblepaw-bin` is a Linux binary copied in; `--pi-bin` and `--pi-node` apply to `--local` only)
- `--bubblepaw-config <path>`: TOML config for BubblePaw (default `bench/agentic/bubblepaw.toml`)
- `--pi-provider <name>`, `--pi-model <id>`, `--pi-tools <list>`, `--pi-extra-args <csv>`: explicit `pi` overrides
- `--timeout-ms <ms>`: per-run timeout; when given it overrides the task's own `timeout_ms` (otherwise the task's, else `180000`)
- `--max-rounds <n>`: override `agent.max_rounds` for BubblePaw (a task's own `max_rounds` applies when this is not given)
- `--context-window <tokens>`: limit every agent to this context window, through its own configuration (below); the run's compaction follows from it. Minimum 20000
- `--out <path>`: JSONL output path (streams one record per completed run)
- `--baseline <path>`: optional baseline JSONL for comparison report
- `--no-interleave`: disable alternating agent execution per task/rep
- `--seed <n>`: deterministic shuffle seed within interleaved reps
- `--keep-workspaces <dir>`: preserve final workspaces and raw stdout/stderr/trace artifacts

## JSONL Output Schema (`bubblepaw.agentic-bench.v1`)

Each line in the output JSONL contains:
- Identity & outcome: `schema`, `timestamp`, `task`, `task_category`, `agent`, `agent_version`, `model`, `rep`, `passed`, `check_details`
- Timing & usage: `wall_ms`, `first_text_ms`, `requests`, `input_tokens`, `output_tokens`, `cached_tokens`, `cache_creation_tokens`, `reasoning_tokens`, `cost_usd`, `cost_source`
- Context (additive, still v1; null when not applicable or not observable): `context_window` (the `--context-window` of the run), `compactions` (count, from each agent's own events; 0 when none happened), `peak_request_input_tokens` (largest single request prompt, cache included), `tools` (the task's tool allowlist, or null). `report.ts` prints a "Context Window And Compactions" table when any record has them
- Where the run happened (additive, still v1): `container` (true for a container run), `image` (tag and short image ID; null when not containerised) and `platform` (`linux/amd64` in a container, e.g. `win32-x64` for a local run). Older records have none of the three: they were made on Windows, and the committed pi baseline (`baselines/pi-deepseek-v4.1-flash-2026-11-27.jsonl`) is one of them
- Execution & harness diagnostics: `tool_calls`, `tool_errors`, `exit_code`, `error`, `timed_out`, `files_changed`, `cache_hit_ratio`, `unexplained_cache_misses`, `repeated_tool_calls`, `answer_chars`

## Comparing the two agents

- **Token convention.** `input_tokens` is the whole prompt including cache reads and writes, for both agents. BubblePaw reports it that way (`usage.input_tokens` = uncached + cache reads + writes). pi's own `usage.input` excludes cache (pi-ai: `input = prompt_tokens - cacheRead - cacheWrite`), so the pi adapter adds `cacheRead + cacheWrite` back. `cached_tokens` is the cache-read part of `input_tokens` in both.
- **Cost.** BubblePaw: `bubblepaw usage export` (its price table). pi: its own catalog price (`cost.totalFromProvider: false`), recorded as `cost_source: "catalog"`. Neither is the provider's invoice.
- **Equal settings.** Model `deepseek-v4.1-flash` on OpenCode Go for both (`opencode/...` in BubblePaw, provider `opencode-go` in pi); reasoning low for both (`reasoning_effort = "low"` in `bubblepaw.toml`, `pi --thinking low`). Tools differ by design: BubblePaw's native set vs pi's `read,bash,edit,write,grep,find,ls`. pi runs with no context files, extensions, skills or prompt templates, and `--offline`.
- **pi's Node.** In a container pi is the one in the image (Node 22.19+). Only with `--local` on an older Node: `--pi-node <node.exe> --pi-bin <.../pi-coding-agent/dist/bundle/cli.js>` (or `PI_NODE`/`PI_BIN`).
- **Not reported.** pi has no `unexplained_cache_misses` (null). `first_text_ms` is the first assistant text delta of the run, which can be a narration before tool calls. `requests` is model requests (BubblePaw: usage rows, which also count side calls such as summaries; pi: assistant messages).
- **`unexplained_cache_misses`** (BubblePaw) counts `cache_miss_unexplained` trace events; the fallback uses BubblePaw's own rule (at least 1024 expected cached tokens and a shortfall over max(128, 10%)), not provider block rounding.

## Context window per agent

`--context-window W` is applied only through each agent's configuration; neither agent is patched.

- **BubblePaw:** `--set context.window_tokens=W --set context.compact_threshold_tokens=W` on the command line (on top of `bench/agentic/bubblepaw.toml`). BubblePaw compacts at the smaller of the cap and `W` minus `context.lcm.output_reserve_tokens` (16000), so the threshold is about `W` - 16k. `compactions` counts `context_compaction` events of kind `applied` in the `--json` event stream (0 when there are none: an `episode_written` event alone, a summary written without being applied, is not a compaction). `peak_request_input_tokens` is the largest `input_tokens` of a `usage export` row (summary requests included).
- **pi:** a per-run agent directory `<scratch>/pi-agent`, passed as `PI_CODING_AGENT_DIR` (the user's own `~/.pi/agent` is untouched; the API key comes from `OPENCODE_API_KEY`). Its `models.json` overrides the built-in model: `providers.opencode-go.modelOverrides["deepseek-v4.1-flash"].contextWindow = W`; its `settings.json` keeps `compaction.enabled` on. pi compacts when context exceeds `W` - `compaction.reserveTokens` (16384 by default). `compactions` counts `compaction_end` events with a result; the summary request's usage (when pi reports it) is added to the totals and to `requests`. `peak_request_input_tokens` is the largest assistant message prompt (input + cache read + cache write).
- Without the option nothing changes: BubblePaw keeps `bubblepaw.toml`'s window and pi its own agent directory.

## Tool allowlist per agent

A task may set `"tools": [...]` in `task.json` (BubblePaw's tool names: `read`, `write`, `edit`, `search`, `exec`); absent means every tool. The record carries it as `tools`. `09-long-haul` lists the four file tools, so neither agent has a shell. Applied only through each agent's own configuration:

- **BubblePaw:** `--set 'toolsets.bench_tools.tools=["read","write","edit","search"]' --set agent.toolset=bench_tools` (a `[toolsets.<name>]` entry and `agent.toolset`, see [config](../../docs/config.md)). The main chat then sees only those tools, and a call to another one, `exec` and the process tools included, fails with "not in the bench_tools toolset".
- **pi:** `--tools read,write,edit,grep,find,ls` (`search` maps to pi's `grep`, `find` and `ls`; `exec` would map to `bash`). The task's list wins over `--pi-tools`.

## Adding a Task

Create `bench/agentic/tasks/<id>/`:
1. `task.json`: `{ "id", "title", "category", "expected_steps", "timeout_ms", "description" }`, optionally `max_rounds`, `opt_in` (only runs when named with `--task`) and `setup` (a script run as `bun <setup> <workspace>` after the seed is copied, for generated material)
2. `prompt.md`: exact prompt sent to the agent
3. `seed/`: initial workspace copied into a clean temp directory before each run (must fail `check.ts` initially)
4. `check.ts`: exports `async function check(ctx: CheckContext): Promise<CheckResult>` (never copied into the agent's workspace)
5. Register a matching deterministic solver in `src/adapters/fake-solutions.ts` so `bun test bench/agentic/runner.test.ts` continues to validate both `fake` (pass) and `fake-noop` (fail).

## Recording a Baseline

See [baselines/README.md](baselines/README.md). Commit only real model runs with the exact `agent_version`, `model`, and date recorded in the JSONL records.

## Making the Benchmark Tell the Truth

1. **Interleave reps instead of running agents back-to-back**: OpenCode Go latency, provider routing, and prompt-cache warmth vary by time of day. Running `bubblepaw` and `pi` alternately per task and rep (enabled by default) keeps API conditions symmetric across both arms.
2. **Track `cost_per_solved` and `cache_hit_ratio`, not just pass rate**: A harness that solves 7/8 tasks by burning 4x uncached input tokens because of unstable prefix construction (`unexplained_cache_misses > 0`) looks fine on pass rate alone and terrible in production.
3. **Measure `repeated_tool_calls` and `first_text_ms`**: Repeated identical tool fingerprints reveal tool-loop spinning or flaky edit matching; `first_text_ms` catches harnesses that stall before streaming.
4. **Prevent check-leakage and fake-greens**: Only `seed/` is copied into the temp workspace; `check.ts` runs afterwards in an isolated Bun subprocess, verifies immutable files by SHA-256 (`04`, `05`, `06`, `07`), checks for stray temp files (`06`), and asserts hidden edge cases not present in `seed/tests/`.
5. **Isolate BubblePaw state per run**: `--data-dir` and `--trace-file` live in a scratch directory outside `workspace/`, so SQLite files (`catalog.db`, `serving.db`, `chats/`) never pollute `files_changed` or workspace searches.

## Next Ideas

- **Pass^k and flakiness reporting**: Run `--reps 3` or `--reps 5` and report both `pass@1` (mean pass rate) and `pass^k` (solved on every repetition) to distinguish reliable harnesses from lucky ones.
- **Subprocess cancellation / timeout recovery task (Task 10)**: A task where an initial test command hangs unless bounded with a timeout, testing whether the harness's exec timeout/diagnostics let the agent recover cleanly instead of burning its whole budget.
- **Diff-only / minimal-footprint scoring**: Record total changed lines alongside `files_changed` to catch agents that rewrite whole files or reformat unrelated modules.
- **Frozen replay / cost-cap guard**: Add `--max-total-cost-usd` in `runner.ts` that stops scheduling further runs once cumulative recorded spend crosses a budget.
