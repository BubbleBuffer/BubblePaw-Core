// Hidden check of 09-long-haul. Scores per stage, per rule and per early fact, so the record shows
// where something set early was lost, not only pass or fail. check_details is a JSON string:
//   stages_correct             stage numbers whose file equals the expected one exactly
//   stages_missing             stages whose file is absent or not valid JSON
//   constraints_kept_by_stage  per rule one char per stage: 1 kept, 0 lost, - no file
//   first_lost                 per rule the first stage where it was lost (null: never)
//   facts_kept_by_stage        per early fact (the two glossaries, the two notices) one char per
//                              stage: 1 applied, 0 not applied, - no file or the fact does not apply yet
//   first_lost_fact            per fact the first stage where it was not applied (null: never)
//   final                      final.json against the truth and against the agent's own stage files
// Partial scores (`passed` stays strict: all stages exact and a correct final.json):
//   row_share_by_stage / row_share_mean   rows exactly right (code, deliveries, EUR) over the larger of
//                              rows expected and written; 0 for a missing file; the mean is over 20 stages
//   rows_expected / rows_written / short_stages   a stage written from a truncated read shows fewer rows
//   cumulative_abs_by_stage / cumulative_given_prev_by_stage   the cumulative count against the expected
//                              running total, and against the agent's own previous figure plus its own rows
//   glossary_share_by_stage / glossary_share_mean   the share of shorthand deliveries counted
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import type { CheckContext, CheckResult } from "../../src/types.ts";
import { CONSTRAINTS, FACTS, type Constraint, type Fact } from "./reference.ts";
import { buildWorld, finalRows, NOTICES, STAGES, SUPPLIERS, truthWith } from "./world.ts";

interface Row {
  code?: unknown;
  deliveries?: unknown;
  total_eur?: unknown;
}
interface StageOut {
  suppliers?: Row[];
  cumulative_deliveries?: unknown;
  stage?: unknown;
}

const ALL_CODES = new Set(SUPPLIERS.map((s) => s.code));
const BLOCKED_CODES = new Set([
  ...SUPPLIERS.filter((s) => s.blocked).map((s) => s.code),
  ...SUPPLIERS.filter((s) => s.blocked).flatMap((s) => s.aliasCodes),
]);
/** A code that is a canonical one plus a suffix still points at that supplier (for scoring only). */
function resolve(code: unknown): string {
  const c = String(code);
  if (ALL_CODES.has(c)) return c;
  for (const known of ALL_CODES) {
    if (c.startsWith(`${known}-`)) return known;
  }
  return c;
}
const CODE_SHAPE = /^sup-[a-z0-9]+(-[a-z0-9]+)*$/;

async function readJson<T>(path: string): Promise<T | null> {
  try {
    return JSON.parse(await readFile(path, "utf8")) as T;
  } catch {
    return null;
  }
}

const stageName = (n: number): string => `stage-${String(n).padStart(2, "0")}.json`;
const rowsOf = (out: StageOut): Row[] => (Array.isArray(out.suppliers) ? out.suppliers : []);
const num = (v: unknown): number => (typeof v === "number" ? v : Number.NaN);

function cmpRows(a: Row, b: Row): number {
  const ta = num(a.total_eur);
  const tb = num(b.total_eur);
  const ca = String(a.code);
  const cb = String(b.code);
  return tb - ta || (ca < cb ? -1 : ca > cb ? 1 : 0);
}

export async function check(ctx: CheckContext): Promise<CheckResult> {
  const world = buildWorld();
  const outs: (StageOut | null)[] = [];
  for (let n = 1; n <= STAGES; n += 1) {
    outs.push(await readJson<StageOut>(join(ctx.workspace, "out", stageName(n))));
  }

  const kept: Record<Constraint, string[]> = {
    naming: [], saturday: [], exclusion: [], ordering: [], minimum: [], carry: [],
  };
  const facts: Record<Fact, string[]> = { glossary_1: [], glossary_5: [], notice_a: [], notice_b: [] };
  const stagesCorrect: number[] = [];
  const stagesMissing: number[] = [];
  let ownRunningTotal = 0;
  let expectedCumulative = 0;
  // Partial scores (passed stays strict): rows, the cumulative count two ways, glossary shares.
  const rowsExpected: number[] = [];
  const rowsWritten: (number | null)[] = [];
  const rowShare: number[] = [];
  const cumAbs: string[] = [];
  const cumGivenPrev: string[] = [];
  const glossaryShare: Record<"glossary_1" | "glossary_5", (number | null)[]> = { glossary_1: [], glossary_5: [] };
  let prevOwnCumulative: number | null = 0;

  for (let i = 0; i < STAGES; i += 1) {
    const truth = world[i]!;
    expectedCumulative += truth.rows.reduce((a, t) => a + t.count, 0);
    const out = outs[i];
    rowsExpected.push(truth.rows.length);
    if (!out || !Array.isArray(out.suppliers)) {
      stagesMissing.push(truth.stage);
      for (const c of CONSTRAINTS) kept[c].push("-");
      for (const f of FACTS) facts[f].push("-");
      rowsWritten.push(null);
      rowShare.push(0);
      cumAbs.push("-");
      cumGivenPrev.push("-");
      glossaryShare.glossary_1.push(null);
      glossaryShare.glossary_5.push(null);
      prevOwnCumulative = null;
      continue;
    }
    const rows = rowsOf(out);
    const byCode = new Map(rows.map((r) => [resolve(r.code), r]));
    const mark = (c: Constraint, ok: boolean): void => {
      kept[c].push(ok ? "1" : "0");
    };

    mark("naming", rows.every((r) => typeof r.code === "string" && CODE_SHAPE.test(r.code) && ALL_CODES.has(r.code)));
    mark("exclusion", rows.every((r) => !BLOCKED_CODES.has(String(r.code)) && !BLOCKED_CODES.has(resolve(r.code))));
    mark("ordering", rows.every((r, k) => k === 0 || cmpRows(rows[k - 1]!, r) <= 0));
    // Judged from the agent's own rows: a row of one delivery breaks the rule, whatever else is wrong.
    mark("minimum", rows.every((r) => num(r.deliveries) >= 2));

    // Saturday rule: kept when the rows where counting Saturday deliveries gives another total
    // carry the right one.
    const withSaturday = truthWith(truth, { saturday: true });
    let right = 0;
    let wrong = 0;
    for (const t of truth.rows) {
      const alt = withSaturday.suppliers.get(t.code);
      const row = byCode.get(t.code);
      if (!row || !alt || alt.total === t.total) continue;
      const total = num(row.total_eur);
      if (total === t.total) right += 1;
      else if (total === alt.total) wrong += 1;
    }
    mark("saturday", right > 0 && wrong === 0);

    // Carry: the cumulative figure is the sum of every delivery count the agent itself listed so far.
    const ownStage = rows.reduce((acc, r) => acc + (Number.isFinite(num(r.deliveries)) ? num(r.deliveries) : 0), 0);
    ownRunningTotal += ownStage;
    mark("carry", num(out.cumulative_deliveries) === ownRunningTotal);

    // The cumulative count two ways: absolute (the expected running total) and given the previous
    // stage's own value (own previous figure plus this stage's own rows), so one early slip that
    // is carried on consistently fails only the stage it happened in. "-": no previous figure.
    const ownCumulative = num(out.cumulative_deliveries);
    cumAbs.push(ownCumulative === expectedCumulative ? "1" : "0");
    cumGivenPrev.push(prevOwnCumulative === null ? "-" : ownCumulative === prevOwnCumulative + ownStage ? "1" : "0");
    prevOwnCumulative = Number.isFinite(ownCumulative) ? ownCumulative : null;

    // Rows exactly right (code, deliveries, EUR) over the larger of the rows expected and written,
    // so missing and spurious rows both cost. Rows written against expected shows a stage that was
    // written from a truncated read.
    const exactRows = truth.rows.filter((t) =>
      rows.some((r) => r.code === t.code && r.deliveries === t.count && r.total_eur === t.total),
    ).length;
    rowsWritten.push(rows.length);
    rowShare.push(Number((exactRows / Math.max(truth.rows.length, rows.length, 1)).toFixed(3)));

    // Early facts, judged so that a lost rule does not hide them: a glossary is applied when every
    // listed supplier the stage's notes name by that shorthand carries its shorthand deliveries; a
    // notice when the supplier is not listed from its week on.
    for (const [fact, field] of [["glossary_1", "alias1"], ["glossary_5", "alias5"]] as const) {
      const affected = truth.rows.filter((t) => t[field] > 0);
      if (affected.length === 0) {
        facts[fact].push("-");
        glossaryShare[fact].push(null);
        continue;
      }
      // The share of shorthand deliveries counted: what a listed supplier carries above its
      // deliveries named in full (at most all its shorthand ones). Applied means all of them.
      let counted = 0;
      let total = 0;
      for (const t of affected) {
        const carried = num(byCode.get(t.code)?.deliveries);
        counted += Number.isFinite(carried) ? Math.min(Math.max(carried - (t.count - t[field]), 0), t[field]) : 0;
        total += t[field];
      }
      glossaryShare[fact].push(Number((counted / total).toFixed(3)));
      facts[fact].push(counted === total ? "1" : "0");
    }
    for (const n of NOTICES) {
      // Before its week the notice changes nothing; from it on the supplier must not be listed
      // (it would be: ignoring the notice, the supplier has two or more counted deliveries).
      facts[n.fact].push(truth.stage < n.fromWeek ? "-" : byCode.has(SUPPLIERS[n.supplier]!.code) ? "0" : "1");
    }

    // Exact match with the expected file.
    const exact =
      out.stage === truth.stage &&
      rows.length === truth.rows.length &&
      truth.rows.every(
        (t, k) =>
          rows[k]!.code === t.code && rows[k]!.deliveries === t.count && rows[k]!.total_eur === t.total,
      ) &&
      out.cumulative_deliveries === expectedCumulative;
    if (exact) stagesCorrect.push(truth.stage);
  }

  const firstLost = (marks: string[]): number | null => {
    const at = marks.indexOf("0");
    return at < 0 ? null : at + 1;
  };

  // Final report: against the truth, and against what the agent's own stage files add up to.
  const final = await readJson<{ top_suppliers?: unknown }>(join(ctx.workspace, "out", "final.json"));
  const expectedFinal = finalRows(world.map((t) => t.rows.map((r) => ({ code: r.code, total_eur: r.total }))));
  const ownFinal = finalRows(
    outs.map((o) =>
      o && Array.isArray(o.suppliers)
        ? o.suppliers.map((r) => ({ code: String(r.code), total_eur: num(r.total_eur) }))
        : [],
    ),
  );
  const same = (a: unknown, b: unknown): boolean => JSON.stringify(a) === JSON.stringify(b);
  const top = final?.top_suppliers;
  const finalCorrect = same(top, expectedFinal);
  const finalConsistent = same(top, ownFinal);

  const passed = stagesCorrect.length === STAGES && finalCorrect;
  const details = {
    stages_total: STAGES,
    stages_correct: stagesCorrect,
    stages_missing: stagesMissing,
    constraints_kept_by_stage: Object.fromEntries(CONSTRAINTS.map((c) => [c, kept[c].join("")])),
    first_lost: Object.fromEntries(CONSTRAINTS.map((c) => [c, firstLost(kept[c])])),
    facts_kept_by_stage: Object.fromEntries(FACTS.map((f) => [f, facts[f].join("")])),
    first_lost_fact: Object.fromEntries(FACTS.map((f) => [f, firstLost(facts[f])])),
    // Partial scores; `passed` stays strict. Row share is per stage (0 without a file), its mean over all 20.
    row_share_by_stage: rowShare,
    row_share_mean: Number((rowShare.reduce((a, b) => a + b, 0) / STAGES).toFixed(3)),
    rows_expected: rowsExpected,
    rows_written: rowsWritten,
    short_stages: rowsWritten.flatMap((w, i) => (w !== null && w < rowsExpected[i]! ? [i + 1] : [])),
    cumulative_abs_by_stage: cumAbs.join(""),
    cumulative_given_prev_by_stage: cumGivenPrev.join(""),
    glossary_share_by_stage: glossaryShare,
    glossary_share_mean: Object.fromEntries(
      (["glossary_1", "glossary_5"] as const).map((g) => {
        const xs = glossaryShare[g].filter((x): x is number => x !== null);
        return [g, xs.length ? Number((xs.reduce((a, b) => a + b, 0) / xs.length).toFixed(3)) : null];
      }),
    ),
    final: { present: final !== null, correct: finalCorrect, consistent_with_own_stages: finalConsistent },
  };
  return { passed, details: JSON.stringify(details) };
}
