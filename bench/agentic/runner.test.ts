import { describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { bubblepawRunArgs } from "./src/adapters/bubblepaw.ts";
import { PiAdapter } from "./src/adapters/pi.ts";
import { snapshotHashes } from "./src/check-helpers.ts";
import { formatMarkdownReport, loadRecords } from "./src/report.ts";
import { runBenchmark } from "./src/runner.ts";
import { defaultTasksDir, discoverTasks, prepareWorkspace } from "./src/tasks.ts";
import { check } from "./tasks/09-long-haul/check.ts";
import { CONSTRAINTS, FACTS, writeReference } from "./tasks/09-long-haul/reference.ts";
import { buildWorld, NOTICES } from "./tasks/09-long-haul/world.ts";
import type { RunRecord } from "./src/types.ts";

const LONG = "09-long-haul";

describe("long-context task 09-long-haul", () => {
  test("is opt-in: left out of the default set, run when named", async () => {
    const dir = await mkdtemp(join(tmpdir(), "bp-long-optin-"));
    try {
      const defaults = await discoverTasks(defaultTasksDir());
      expect(defaults.map((t) => t.meta.id)).not.toContain(LONG);
      expect(defaults).toHaveLength(8);
      const named = await runBenchmark({ tasks: [LONG], agents: ["fake"], outFile: join(dir, "r.jsonl") });
      expect(named.records.map((r) => r.task)).toEqual([LONG]);
      expect(named.records[0]!.passed, named.records[0]!.check_details ?? "").toBe(true);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  }, 60_000);

  test("setup hook writes the same notes every time, about a million tokens of them", async () => {
    const [task] = await discoverTasks(defaultTasksDir(), [LONG]);
    const dirs = [await mkdtemp(join(tmpdir(), "bp-long-a-")), await mkdtemp(join(tmpdir(), "bp-long-b-"))];
    try {
      const [a, b] = await Promise.all(dirs.map((d) => prepareWorkspace(task!.seedDir, d, task!.setupPath)));
      expect([...a!.entries()]).toEqual([...b!.entries()]);
      expect([...a!.keys()].filter((k) => k.startsWith("material/stage-")).length).toBeGreaterThanOrEqual(160);
      // Volume guard: 3 MB of notes is about 0.8M tokens read, about 1M with the agent's own work.
      let bytes = 0;
      for (const rel of a!.keys()) bytes += (await stat(join(dirs[0]!, rel))).size;
      expect(bytes).toBeGreaterThan(3_000_000);
      expect(bytes).toBeLessThan(3_800_000);
      // No single file anywhere near a 100k window (and under pi's 50 KB read limit): at most ~8k tokens.
      for (const rel of a!.keys()) expect((await stat(join(dirs[0]!, rel))).size).toBeLessThan(32_000);
      // The rules and the truth are never in the workspace.
      expect([...a!.keys()].some((k) => /check|reference|world|prompt/.test(k))).toBe(false);
    } finally {
      await Promise.all(dirs.map((d) => rm(d, { recursive: true, force: true })));
    }
  }, 60_000);

  test("check passes the reference and names the stage and constraint a break starts at", async () => {
    const dir = await mkdtemp(join(tmpdir(), "bp-long-check-"));
    const ctx = (workspace: string) => ({ workspace, seedDir: dir, finalText: "", taskId: LONG });
    try {
      await writeReference(dir);
      const ok = await check(ctx(dir));
      expect(ok.passed).toBe(true);

      // Each rule is lost from stage 9; each early fact from stage 9, a notice from its own week
      // (before that the notice changes nothing). Only that rule or fact may show as lost, from there on.
      const breaks = [
        ...CONSTRAINTS.map((name) => ({ name, fromStage: 9 })),
        ...FACTS.map((name) => ({ name, fromStage: NOTICES.find((n) => n.fact === name)?.fromWeek ?? 9 })),
      ];
      for (const { name, fromStage } of breaks) {
        const ws = join(dir, name);
        await mkdir(ws, { recursive: true });
        await writeReference(ws, { constraint: name, fromStage });
        const res = await check(ctx(ws));
        const d = JSON.parse(res.details) as {
          stages_correct: number[];
          constraints_kept_by_stage: Record<string, string>;
          first_lost: Record<string, number | null>;
          facts_kept_by_stage: Record<string, string>;
          first_lost_fact: Record<string, number | null>;
        };
        expect(res.passed, name).toBe(false);
        expect(d.stages_correct, name).toEqual(Array.from({ length: fromStage - 1 }, (_, i) => i + 1));
        const rule = (CONSTRAINTS as readonly string[]).includes(name);
        for (const c of CONSTRAINTS) {
          const marks = d.constraints_kept_by_stage[c]!;
          if (rule && c === name) {
            expect(marks, c).toBe("1".repeat(fromStage - 1) + "0".repeat(20 - fromStage + 1));
            expect(d.first_lost[c], c).toBe(fromStage);
          } else {
            expect(marks, `${c} while breaking ${name}`).toBe("1".repeat(20));
          }
        }
        for (const f of FACTS) {
          const marks = d.facts_kept_by_stage[f]!;
          if (f === name) {
            expect(d.first_lost_fact[f], f).toBe(fromStage);
            expect(marks.slice(fromStage - 1), f).toBe("0".repeat(20 - fromStage + 1));
            expect(marks.slice(0, fromStage - 1), f).not.toContain("0");
          } else {
            expect(marks, `${f} while breaking ${name}`).not.toContain("0");
          }
        }
      }

      const noop = await runBenchmark({ tasks: [LONG], agents: ["fake-noop"], outFile: join(dir, "n.jsonl") });
      expect(noop.records[0]!.passed).toBe(false);
      expect(JSON.parse(noop.records[0]!.check_details!).stages_missing).toHaveLength(20);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  }, 120_000);

  test("partial scores: a carried cumulative slip, a half-counted glossary and a truncated stage show in the details", async () => {
    const dir = await mkdtemp(join(tmpdir(), "bp-long-partial-"));
    const file = (n: number) => join(dir, "out", `stage-${String(n).padStart(2, "0")}.json`);
    const edit = async (n: number, fn: (f: { suppliers: { code: string; deliveries: number }[]; cumulative_deliveries: number }) => void) => {
      const f = JSON.parse(await readFile(file(n), "utf8"));
      fn(f);
      await writeFile(file(n), JSON.stringify(f), "utf8");
    };
    const run = async () => {
      const res = await check({ workspace: dir, seedDir: dir, finalText: "", taskId: LONG });
      return { passed: res.passed, d: JSON.parse(res.details) as Record<string, any> };
    };
    try {
      await writeReference(dir);
      const clean = (await run()).d;
      expect(clean.row_share_mean).toBe(1);
      expect(clean.cumulative_abs_by_stage).toBe("1".repeat(20));
      expect(clean.cumulative_given_prev_by_stage).toBe("1".repeat(20));
      expect(clean.short_stages).toEqual([]);

      // An early slip, carried on consistently: strict fails from stage 5, "given the previous stage's
      // own value" fails at stage 5 only, and the rows themselves are all right.
      for (let n = 5; n <= 20; n += 1) await edit(n, (f) => (f.cumulative_deliveries += 7));
      const slip = await run();
      expect(slip.passed).toBe(false);
      expect(slip.d.stages_correct).toEqual([1, 2, 3, 4]);
      expect(slip.d.cumulative_abs_by_stage).toBe("1111" + "0".repeat(16));
      expect(slip.d.cumulative_given_prev_by_stage).toBe("1111" + "0" + "1".repeat(15));
      expect(slip.d.row_share_mean).toBe(1);

      // One counted shorthand delivery of several no longer applies the glossary.
      await writeReference(dir);
      const world = buildWorld();
      const at = world.findIndex((t, i) => i > 0 && t.rows.some((r) => r.alias1 >= 2));
      const hit = world[at]!.rows.find((r) => r.alias1 >= 2)!;
      await edit(at + 1, (f) => {
        f.suppliers.find((r) => r.code === hit.code)!.deliveries -= 1;
      });
      const half = (await run()).d;
      expect(half.facts_kept_by_stage.glossary_1[at]).toBe("0");
      expect(half.glossary_share_by_stage.glossary_1[at]).toBeGreaterThan(0);
      expect(half.glossary_share_by_stage.glossary_1[at]).toBeLessThan(1);
      expect(half.glossary_share_mean.glossary_5).toBe(1);

      // A stage written from a truncated read: fewer rows written than expected.
      await writeReference(dir);
      await edit(12, (f) => f.suppliers.splice(-3));
      const cut = (await run()).d;
      expect(cut.short_stages).toEqual([12]);
      expect(cut.rows_written[11]).toBe(cut.rows_expected[11] - 3);
      expect(cut.row_share_by_stage[11]).toBeLessThan(1);
      expect(cut.row_share_mean).toBeLessThan(1);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  }, 120_000);

  test("the task's tool allowlist (no shell) reaches BubblePaw's toolset and pi's --tools", async () => {
    const [task] = await discoverTasks(defaultTasksDir(), [LONG]);
    expect(task!.meta.tools).toEqual(["read", "write", "edit", "search"]);
    const req = {
      taskId: LONG, prompt: "p", promptFile: "p.md", workspace: "w", scratchDir: "s", model: "m", timeoutMs: 1000,
    };
    const bp = bubblepawRunArgs("bp", "c.toml", "d", "t", { ...req, tools: task!.meta.tools }, undefined);
    expect(bp).toContain('toolsets.bench_tools.tools=["read","write","edit","search"]');
    expect(bp).toContain("agent.toolset=bench_tools");
    expect(bubblepawRunArgs("bp", "c.toml", "d", "t", req, undefined).join(" ")).not.toContain("toolset");

    const dir = await mkdtemp(join(tmpdir(), "bp-long-tools-"));
    try {
      const stub = join(dir, "stub.js");
      await writeFile(stub, `require("node:fs").writeFileSync(process.env.STUB_OUT, JSON.stringify(process.argv.slice(2)));`);
      process.env.STUB_OUT = join(dir, "argv.json");
      const pi = new PiAdapter({ bin: stub, piNode: process.execPath, piTools: "read,bash,edit,write" });
      const scratch = join(dir, "scratch");
      await mkdir(scratch, { recursive: true });
      const argvOf = async (tools?: string[]): Promise<string[]> => {
        await pi.run({ ...req, workspace: dir, scratchDir: scratch, model: "opencode/deepseek-v4.1-flash", tools });
        return JSON.parse(await readFile(process.env.STUB_OUT!, "utf8")) as string[];
      };
      const restricted = await argvOf(task!.meta.tools);
      expect(restricted[restricted.indexOf("--tools") + 1]).toBe("read,write,edit,grep,find,ls");
      const open = await argvOf();
      expect(open[open.indexOf("--tools") + 1]).toBe("read,bash,edit,write");
    } finally {
      delete process.env.STUB_OUT;
      await rm(dir, { recursive: true, force: true });
    }
  }, 60_000);

  test("--context-window reaches BubblePaw's command line, pi's agent directory and the record", async () => {
    const req = {
      taskId: LONG, prompt: "p", promptFile: "p.md", workspace: "w", scratchDir: "s", model: "m", timeoutMs: 1000,
    };
    const args = bubblepawRunArgs("bp", "c.toml", "d", "t", { ...req, contextWindow: 100_000 }, undefined);
    expect(args.join(" ")).toContain("--set context.window_tokens=100000 --set context.compact_threshold_tokens=100000");
    expect(bubblepawRunArgs("bp", "c.toml", "d", "t", req, undefined).join(" ")).not.toContain("context.");

    // A stub "pi" (a JS file run by bun) reports the agent directory it was started with.
    const dir = await mkdtemp(join(tmpdir(), "bp-long-pi-"));
    try {
      const stub = join(dir, "stub.js");
      await writeFile(
        stub,
        `const fs = require("node:fs");
         const d = process.env.PI_CODING_AGENT_DIR;
         if (d) fs.writeFileSync(process.env.STUB_OUT, JSON.stringify({ d, models: fs.readFileSync(d + "/models.json", "utf8"), settings: fs.readFileSync(d + "/settings.json", "utf8") }));`,
      );
      const seen = join(dir, "seen.json");
      process.env.STUB_OUT = seen;
      const scratch = join(dir, "scratch");
      await mkdir(scratch, { recursive: true });
      const pi = new PiAdapter({ bin: stub, piNode: process.execPath });
      await pi.run({ ...req, workspace: dir, scratchDir: scratch, model: "opencode/deepseek-v4.1-flash", contextWindow: 250_000 });
      const got = JSON.parse(await readFile(seen, "utf8")) as { d: string; models: string; settings: string };
      expect(got.d).toBe(join(scratch, "pi-agent"));
      expect(JSON.parse(got.models).providers["opencode-go"].modelOverrides["deepseek-v4.1-flash"]).toEqual({ contextWindow: 250000 });
      expect(JSON.parse(got.settings).compaction.enabled).toBe(true);
      await rm(seen);
      await pi.run({ ...req, workspace: dir, scratchDir: scratch, model: "opencode/deepseek-v4.1-flash" });
      await expect(stat(seen)).rejects.toThrow();

      const rec = await runBenchmark({
        tasks: ["01-one-line-bug"], agents: ["fake"], contextWindow: 100_000, outFile: join(dir, "r.jsonl"),
      });
      expect(rec.records[0]!.context_window).toBe(100000);
    } finally {
      delete process.env.STUB_OUT;
      await rm(dir, { recursive: true, force: true });
    }
  }, 60_000);
});

describe("agentic benchmark runner", () => {
  test("fake agent passes 01-one-line-bug, writes JSONL record, and hides check.ts from workspace", async () => {
    const dir = await mkdtemp(join(tmpdir(), "bp-runner-test-"));
    try {
      const outFile = join(dir, "results.jsonl");
      const keptDir = join(dir, "kept");
      const res = await runBenchmark({
        tasks: ["01-one-line-bug"],
        agents: ["fake"],
        model: "opencode/deepseek-v4.1-flash",
        reps: 1,
        outFile,
        keepWorkspacesDir: keptDir,
      });

      expect(res.records).toHaveLength(1);
      const rec = res.records[0]!;
      expect(rec.schema).toBe("bubblepaw.agentic-bench.v1");
      expect(rec.task).toBe("01-one-line-bug");
      expect(rec.agent).toBe("fake");
      expect(rec.agent_version).toBe("fake-1.0.0");
      expect(rec.model).toBe("opencode/deepseek-v4.1-flash");
      expect(rec.rep).toBe(1);
      expect(rec.passed).toBe(true);
      expect(rec.wall_ms).toBeGreaterThanOrEqual(0);
      expect(rec.exit_code).toBe(0);
      expect(rec.error).toBeNull();
      expect(rec.files_changed).toBe(1);

      const rawJsonl = await readFile(outFile, "utf8");
      const parsed = JSON.parse(rawJsonl.trim()) as RunRecord;
      expect(parsed.passed).toBe(true);
      expect(parsed.task).toBe("01-one-line-bug");

      // Confirm check.ts was never copied into the agent's workspace.
      const leakedCheck = join(keptDir, "01-one-line-bug__fake__rep1", "workspace", "check.ts");
      await expect(stat(leakedCheck)).rejects.toThrow();
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("fake-noop agent fails 01-one-line-bug", async () => {
    const dir = await mkdtemp(join(tmpdir(), "bp-runner-noop-"));
    try {
      const outFile = join(dir, "noop.jsonl");
      const res = await runBenchmark({
        tasks: ["01-one-line-bug"],
        agents: ["fake-noop"],
        outFile,
      });

      expect(res.records).toHaveLength(1);
      expect(res.records[0]!.passed).toBe(false);
      expect(res.records[0]!.check_details).toBeTruthy();
      expect(res.records[0]!.files_changed).toBe(0);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("all eight tasks pass with fake and fail with fake-noop", async () => {
    const dir = await mkdtemp(join(tmpdir(), "bp-runner-all-"));
    try {
      const solveOut = join(dir, "solve.jsonl");
      const noopOut = join(dir, "noop.jsonl");

      const solveRes = await runBenchmark({
        agents: ["fake"],
        outFile: solveOut,
      });
      expect(solveRes.records).toHaveLength(8);
      for (const rec of solveRes.records) {
        expect(rec.passed, `expected fake to pass ${rec.task}: ${rec.check_details}`).toBe(true);
      }

      const noopRes = await runBenchmark({
        agents: ["fake-noop"],
        outFile: noopOut,
      });
      expect(noopRes.records).toHaveLength(8);
      for (const rec of noopRes.records) {
        expect(rec.passed, `expected fake-noop to fail ${rec.task}`).toBe(false);
      }

      const loadedSolve = await loadRecords(solveOut);
      const loadedNoop = await loadRecords(noopOut);
      const report = formatMarkdownReport(loadedSolve, {
        baselineRecords: loadedNoop,
        candidateLabel: "fake",
        baselineLabel: "fake-noop",
      });
      expect(report).toContain("## Overall Summary");
      expect(report).toContain("## Per-Task Comparison");
      expect(report).toContain("8/8 (100.0%)");
      expect(report).toContain("0/8 (0.0%)");
      expect(report).toContain("08-multi-step-migration");
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});
