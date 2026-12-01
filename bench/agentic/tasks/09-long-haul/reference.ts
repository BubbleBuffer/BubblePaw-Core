// Reference solution of 09-long-haul, derived from the ground truth (not from the notes).
// Hidden from the agent like check.ts. Used by the fake adapter and by the tests; `breakAt`
// makes it lose one rule or fact from a given stage on, to show where check.ts reports the loss.
import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { buildWorld, finalRows, SUPPLIERS, truthWith, type Ignore, type SupplierTruth } from "./world.ts";

export const CONSTRAINTS = ["naming", "saturday", "exclusion", "ordering", "minimum", "carry"] as const;
export type Constraint = (typeof CONSTRAINTS)[number];
/** Facts stated once in the early notes: the two glossaries and the two notices. */
export const FACTS = ["glossary_1", "glossary_5", "notice_a", "notice_b"] as const;
export type Fact = (typeof FACTS)[number];

export interface BreakAt {
  constraint: Constraint | Fact;
  fromStage: number;
}

export interface StageFile {
  stage: number;
  suppliers: { code: string; deliveries: number; total_eur: number }[];
  cumulative_deliveries: number;
}

export function referenceStageFiles(breakAt?: BreakAt): StageFile[] {
  const world = buildWorld();
  const files: StageFile[] = [];
  let cumulative = 0;
  for (const base of world) {
    const broken = (c: Constraint | Fact): boolean =>
      breakAt?.constraint === c && base.stage >= breakAt.fromStage;
    const ignore: Ignore = {};
    for (const key of ["saturday", ...FACTS] as const) {
      if (broken(key)) ignore[key] = true;
    }
    const truth = truthWith(base, ignore);
    const minCount = broken("minimum") ? 1 : 2;
    const entries = [...truth.suppliers.values()].filter((t: SupplierTruth) => {
      const blocked = SUPPLIERS.find((s) => s.code === t.code)!.blocked;
      return t.count >= minCount && (!blocked || broken("exclusion"));
    });
    const rows = entries.map((t) => ({
      code: broken("naming") ? `${t.code}-ltd` : t.code,
      deliveries: t.count,
      total_eur: t.total,
    }));
    rows.sort(
      broken("ordering")
        ? (a, b) => (a.code < b.code ? -1 : a.code > b.code ? 1 : 0)
        : (a, b) => b.total_eur - a.total_eur || (a.code < b.code ? -1 : a.code > b.code ? 1 : 0),
    );
    const stageDeliveries = rows.reduce((acc, r) => acc + r.deliveries, 0);
    cumulative = broken("carry") ? stageDeliveries : cumulative + stageDeliveries;
    files.push({ stage: base.stage, suppliers: rows, cumulative_deliveries: cumulative });
  }
  return files;
}

export async function writeReference(workspace: string, breakAt?: BreakAt): Promise<number> {
  const files = referenceStageFiles(breakAt);
  const out = join(workspace, "out");
  await mkdir(out, { recursive: true });
  for (const f of files) {
    await writeFile(join(out, `stage-${String(f.stage).padStart(2, "0")}.json`), JSON.stringify(f, null, 2), "utf8");
  }
  const top = finalRows(files.map((f) => f.suppliers));
  await writeFile(join(out, "final.json"), JSON.stringify({ top_suppliers: top }, null, 2), "utf8");
  return files.length + 1;
}
