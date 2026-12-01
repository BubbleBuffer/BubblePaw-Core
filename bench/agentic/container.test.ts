import { describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { BubblePawAdapter } from "./src/adapters/bubblepaw.ts";
import { PiAdapter } from "./src/adapters/pi.ts";
import { BOX, ContainerBox, localWarning, type DockerSpawn } from "./src/container.ts";
import { runBenchmark } from "./src/runner.ts";

/** A stand-in for the docker client: records every call and answers like a healthy docker01. */
function fakeDocker(opts: { reachable?: boolean } = {}) {
  const calls: { args: string[]; env?: Record<string, string | undefined> }[] = [];
  const spawn: DockerSpawn = (args, env) => {
    calls.push({ args, env });
    const out = (text: string, code = 0, err = "") => ({
      stdout: new Response(text).body,
      stderr: new Response(err).body,
      exited: Promise.resolve(code),
      kill() {},
    });
    switch (args[0]) {
      case "version":
        return opts.reachable === false ? out("", 1, "error during connect: no route to host\n") : out("29.9.0\n");
      case "image":
        return out("sha256:0123456789abcdef0123456789abcdef linux/amd64\n");
      case "create":
        return out("cid42\n");
      case "start":
        return out('{"type":"result"}\n');
      default:
        return out("");
    }
  };
  return { calls, spawn };
}

const SECRET = "sk-test-not-a-real-key";

describe("live agents run in containers", () => {
  test("a run is create, cp in, start, cp out, rm by ID: labelled, no bind mount, key by name only", async () => {
    const dir = await mkdtemp(join(tmpdir(), "bp-box-"));
    const saved = process.env.OPENCODE_API_KEY;
    process.env.OPENCODE_API_KEY = SECRET;
    try {
      const workspace = join(dir, "workspace");
      const scratch = join(dir, "scratch");
      await mkdir(workspace, { recursive: true });
      await mkdir(scratch, { recursive: true });
      const bin = join(dir, "bubblepaw-linux");
      await writeFile(bin, "ELF", "utf8");
      await writeFile(join(scratch, "prompt.md"), "do it", "utf8");
      const { calls, spawn } = fakeDocker();
      const box = new ContainerBox({ spawn });
      const req = {
        taskId: "t", prompt: "do it", promptFile: join(scratch, "prompt.md"), workspace, scratchDir: scratch,
        model: "opencode/deepseek-v4.1-flash", timeoutMs: 5000, contextWindow: 100_000,
      };

      await new BubblePawAdapter({ bin, box }).run(req);
      const seq = calls.map((c) => c.args[0] === "image" ? "inspect" : c.args[0] === "cp" ? (c.args[1]!.startsWith("cid42:") ? "cp-out" : "cp-in") : c.args[0]);
      expect(seq).toEqual([
        "version", "inspect", "create",
        "cp-in", "cp-in", "cp-in", "cp-in", "cp-in", // workspace, binary, config, prompt, after.sh
        "start", "cp-out", "cp-out", "cp-out", "rm",
      ]);
      const create = calls.find((c) => c.args[0] === "create")!.args;
      expect(create).toContain("--label");
      expect(create[create.indexOf("--label") + 1]).toBe("bp-bench=1");
      expect(create).toContain("OPENCODE_API_KEY"); // a name, never NAME=value
      expect(create.some((a) => a.startsWith("OPENCODE_API_KEY="))).toBe(false);
      // The agent's command line uses container paths only.
      expect(create.slice(create.indexOf("/bench/bubblepaw"), create.indexOf("/bench/bubblepaw") + 3)).toEqual(["/bench/bubblepaw", "--workspace", "/work"]);
      expect(create.some((a) => a.includes(dir))).toBe(false);
      const all = calls.flatMap((c) => c.args);
      for (const banned of ["-v", "--volume", "--mount", "--privileged"]) expect(all).not.toContain(banned);
      expect(all.join(" ")).not.toContain(SECRET);
      // Everything after create is addressed by the container's ID, and the last call removes it.
      expect(calls.at(-1)!.args).toEqual(["rm", "-f", "cid42"]);
      expect(calls.filter((c) => c.args[0] === "start")[0]!.args).toEqual(["start", "-a", "cid42"]);

      // pi: the image's pi, its per-run agent directory copied in, the window override by path.
      calls.length = 0;
      await new PiAdapter({ box }).run({ ...req, tools: ["read", "write"] });
      const piCreate = calls.find((c) => c.args[0] === "create")!.args;
      expect(piCreate).toContain("PI_CODING_AGENT_DIR=/bench/pi-agent");
      expect(piCreate).toContain("OPENCODE_API_KEY");
      expect(piCreate[piCreate.indexOf("--tools") + 1]).toBe("read,write");
      expect(calls.flatMap((c) => c.args).join(" ")).not.toContain(SECRET);
      expect(calls.some((c) => c.args[0] === "cp" && c.args[2]!.endsWith(`:${BOX.piAgent}`))).toBe(true);
    } finally {
      if (saved === undefined) delete process.env.OPENCODE_API_KEY;
      else process.env.OPENCODE_API_KEY = saved;
      await rm(dir, { recursive: true, force: true });
    }
  }, 30_000);

  test("an unreachable docker context fails the run before any agent starts, with no local fallback", async () => {
    const dir = await mkdtemp(join(tmpdir(), "bp-box-down-"));
    try {
      const { calls, spawn } = fakeDocker({ reachable: false });
      await expect(
        runBenchmark({
          agents: ["bubblepaw"],
          tasks: ["01-one-line-bug"],
          outFile: join(dir, "r.jsonl"),
          box: new ContainerBox({ spawn }),
          adapterConfigs: { bubblepaw: { bin: join(dir, "does-not-exist") } },
        }),
      ).rejects.toThrow(/docker context "docker01" is not reachable.*--local/s);
      expect(calls.map((c) => c.args[0])).toEqual(["version"]);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  }, 30_000);

  test("--local runs unconfined on this PC and says so once; fake agents need no container", async () => {
    expect(localWarning(["bubblepaw", "pi"])).toMatch(/--local.*not confined/);
    expect(localWarning(["fake", "fake-noop"])).toBeNull();
    const dir = await mkdtemp(join(tmpdir(), "bp-box-local-"));
    try {
      const proc = Bun.spawn(
        [process.execPath, "run", join(import.meta.dir, "run.ts"), "--local", "--agent", "pi", "--pi-bin", join(dir, "none"),
          "--task", "01-one-line-bug", "--out", join(dir, "r.jsonl")],
        { stdout: "pipe", stderr: "pipe" },
      );
      const [err] = await Promise.all([new Response(proc.stderr).text(), new Response(proc.stdout).text()]);
      await proc.exited;
      expect(err.split("\n").filter((l) => l.startsWith("WARNING: --local"))).toHaveLength(1);
      const record = JSON.parse((await Bun.file(join(dir, "r.jsonl")).text()).trim()) as { container: boolean; image: unknown };
      expect(record.container).toBe(false);
      expect(record.image).toBeNull();
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  }, 60_000);

  test("the record says where the run happened (container, image, platform)", async () => {
    const dir = await mkdtemp(join(tmpdir(), "bp-box-rec-"));
    try {
      const { spawn } = fakeDocker();
      const bin = join(dir, "bp");
      await writeFile(bin, "ELF", "utf8");
      // Not the fake adapter: the live adapters take the box. Their runs fail (the fake docker starts no
      // agent) but the record still carries the place.
      const res = await runBenchmark({
        agents: ["bubblepaw"],
        tasks: ["01-one-line-bug"],
        outFile: join(dir, "r.jsonl"),
        box: new ContainerBox({ spawn }),
        adapterConfigs: { bubblepaw: { bin } },
      });
      const r = res.records[0]!;
      expect(r.container).toBe(true);
      expect(r.platform).toBe("linux/amd64");
      expect(r.image).toMatch(/^bp-bench-agent:[0-9a-f]{12} sha256:/);
      const fake = await runBenchmark({ agents: ["fake"], tasks: ["01-one-line-bug"], outFile: join(dir, "f.jsonl") });
      expect(fake.records[0]!.container).toBe(false);
      expect(fake.records[0]!.platform).toBe(`${process.platform}-${process.arch}`);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  }, 60_000);
});
