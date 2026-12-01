# 09-long-haul

An opt-in task about **recall across context compaction**, with **no shell**. One job, about 1M tokens of reading.
Run it with `--task 09-long-haul`; the default set stays the cheap 8 tasks.

Why no shell: in the first live pilot every agent wrote parser scripts and finished in 35-52 requests, at a peak
request of 79k-102k tokens and at most one compaction. Nothing near 1M tokens passed through, so recall across
compaction was not tested. `task.json` now sets `"tools": ["read", "write", "edit", "search"]` and the runner applies
it to both agents through their own configuration (see the benchmark README, "Tool allowlist per agent"). The
prompt says plainly that there is no shell and the notes must be read.

## The job

An agent reads twenty "stages" (weeks) of a depot's receiving notes, `material/stage-01` to `stage-20`, and
writes one small file per stage, `out/stage-NN.json`, plus `out/final.json` at the end. The notes are deliveries
(a number of crates, 1 to 9, and a price in whole euros per crate), corrections, voids, and chatter, lab samples
and price quotes that are not deliveries. A delivery is counted as crates times price; a supplier has about five
counted deliveries per stage (at most 14). Suppliers appear by formal name, without the legal suffix, or by
shorthand ("the Wexcombe lot") learned from a glossary.

**Six rules, only in the prompt**, must hold in every stage file: supplier code naming, a Saturday rule (a delivery
logged on `Sat` is not counted), an exclusion list of three suppliers (also by shorthand), an ordering rule, a
two-delivery minimum, and `cumulative_deliveries`, a running count that carries over all earlier stage files.
The Saturday rule replaced half-even rounding: it needs no calculation but has to be remembered, and a day is
named in every delivery note.

**Four facts, only in early notes**, are needed in the last stages:

| fact | where it is stated | where it decides |
| --- | --- | --- |
| `glossary_1`: shorthand for suppliers | stage 1, `00-glossary.md` | stages 2 to 20, every note that uses it |
| `glossary_5`: more shorthand | stage 5, `00-glossary.md` | stages 6 to 20 |
| `notice_a`: a supplier (shorthand from glossary 1) is no longer accepted from week 12 | stage 3, one paragraph among the notes | stages 12 to 20: the supplier must not be listed |
| `notice_b`: a supplier (shorthand from glossary 5) is no longer accepted from week 16 | stage 7, one paragraph among the notes | stages 16 to 20 |

An agent that re-reads an old file or keeps its own notes file is playing fair; nothing forbids or requires it.

## What the check measures

`check.ts` scores per stage, per rule and per fact. `check_details` of the record is a JSON string:

- `stages_correct`: stage numbers whose file equals the expected one exactly (`stages_missing`: no valid file).
- `constraints_kept_by_stage`: per rule (`naming`, `saturday`, `exclusion`, `ordering`, `minimum`, `carry`)
  one character per stage: `1` kept, `0` lost, `-` no file. `first_lost` gives the first stage lost per rule.
- `facts_kept_by_stage`: per fact (`glossary_1`, `glossary_5`, `notice_a`, `notice_b`) one character per stage:
  `1` applied, `0` not applied, `-` no file or the fact does not apply yet. `first_lost_fact` gives the first
  stage not applied. A glossary counts as applied when every listed supplier the stage's notes name by that
  shorthand carries more deliveries than it would without the shorthand; a notice when the supplier is not
  listed from its week on.
- `final`: whether `final.json` is present, correct, and consistent with the agent's own stage files.

A rule is judged from the file alone where it can be (`saturday` at suppliers where counting Saturdays would give
another total; `minimum`, `ordering` and `carry` against the agent's own rows), so one lost rule does not hide the
others. `passed` needs all twenty stage files exact and a correct `final.json`: demanding on purpose, the details
are the result.

## Volume: how the 1M tokens come about

- `setup.ts` writes the notes into the workspace (`prepareWorkspace` runs it after copying the seed). `world.ts` and
  `render.ts` are a pure function of a fixed seed: the same bytes every run, nothing committed as megabytes of text,
  under 1 s to generate.
- Size: about 3.26 MB in 162 files (20 stages x 8 note files, about 160 KB per stage, plus the two glossaries).
  **The largest file is about 24 KB** (about 6k tokens): no single read comes near a 100k window, and every file
  is under pi's 50 KB read limit. `runner.test.ts` pins the total between 3.0 and 3.8 MB and every file under 32 KB.
- Token estimate: no DeepSeek tokenizer is at hand, so 3.26 MB at 3.8 to 4.2 characters per token is **0.78 to
  0.86M tokens of notes** read once. Add the agent's own requests (300 to 800 of them, a tool call and some thinking
  each, plus 20 stage files of about 36 rows): about 0.15 to 0.3M. History before any compaction: **about 1.0M
  tokens (range 0.9 to 1.2M)**.
- Why the agent has to read: a stage's answer depends on every one of its eight files, because each supplier's
  deliveries, corrections and voids are spread over all of them (corrections can land in a later file than their
  delivery). Three layouts (prose weeks 1 to 7, record blocks weeks 8 to 14, e-mail style weeks 15 to 20), several
  phrasings per field, shorthand, and look-alike notes (samples and quotes with crates and prices that must not be
  counted) keep a one-off search from answering it. An agent can still use `search` to read less than the full text;
  `requests`, `peak_request_input_tokens` and `compactions` in the record show what a run really did.
- Windows: BubblePaw compacts at the smaller of the cap and window minus its 16k output reserve, so about
  84k at `--context-window 100000` and about 234k at 250000.
- Timeout and rounds: `timeout_ms` 14400000 (4 h) and `max_rounds` 1200. The pilot took 5 to 7 s per request at
  80k to 100k; 300 to 800 requests at a growing context and with compactions come to 1 to 3 hours.

## Files

`task.json` (opt-in, setup hook, tool allowlist, timeout, rounds), `prompt.md` (the rules), `seed/` (only
`out/`), `setup.ts`, `world.ts` (suppliers, notes, truth), `render.ts` (note text), `check.ts`, `reference.ts`
(the reference solution; writes the expected files, or loses one rule or fact from a stage on, for the tests).
Everything but `seed/` stays outside the agent's workspace.

## Partial scores (2026-12-01)

`passed` stays strict. `check_details` also carries, for every stage and as run-level means (`report.ts` shows them under "Long-Haul Scores"):

- `row_share_by_stage`, `row_share_mean`: supplier rows exactly right (code, deliveries, EUR) over the larger of the rows expected and written; a missing file scores 0.
- `rows_expected`, `rows_written`, `short_stages`: a stage written from a truncated read has fewer rows than the truth.
- `cumulative_abs_by_stage` (against the expected running total, as before) and `cumulative_given_prev_by_stage` (the agent's own previous figure plus its own rows of this stage, `-` when the previous stage has no file): one early slip carried on consistently fails every later stage in the first view and only its own stage in the second.
- `glossary_share_by_stage`, `glossary_share_mean`: the share of shorthand deliveries counted, from what a listed supplier carries above its deliveries named in full. The strict `facts_kept_by_stage` mark for a glossary is `1` only when all of them are counted (it used to pass on one).

The prompt tells the agent to work only inside the working directory; the agents now run in a container whose only files are the workspace (see the benchmark README, "Live runs happen in containers").
