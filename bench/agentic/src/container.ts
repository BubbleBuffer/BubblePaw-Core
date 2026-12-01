// Throwaway Linux containers on docker01 for the live agents (bubblepaw, pi).
//
// Nothing of the host goes in except what a run needs: the agent's binary, its per-run config and
// that run's workspace, all copied in with `docker cp` (no bind mounts: they would resolve on
// docker01 anyway). The container is created, filled, started with its output attached, drained
// with `docker cp`, and removed by its ID. Only containers this runner created are touched, and
// they carry the label bp-bench=1. The API key goes in by name (`-e OPENCODE_API_KEY`); docker
// reads the value from this process's environment, so it is never on a command line.
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

export const BENCH_LABEL = "bp-bench=1";
export const DEFAULT_CONTEXT = "docker01";
export const IMAGE_REPO = "bp-bench-agent";
// The image's ENTRYPOINT is /usr/local/bin/bench-entry: it runs the command below as the agent user.
/** Names of environment variables passed into a run container by name only. */
export const SECRET_ENV = ["OPENCODE_API_KEY"];
/** Agents that call the model; they run in containers unless --local. */
export const LIVE_AGENTS = ["bubblepaw", "pi"];

/** Where things live inside a run container. */
export const BOX = {
  work: "/work",
  dir: "/bench",
  bin: "/bench/bubblepaw",
  config: "/bench/bubblepaw.toml",
  data: "/bench/data",
  trace: "/bench/trace.jsonl",
  prompt: "/bench/prompt.md",
  usage: "/bench/usage.jsonl",
  after: "/bench/after.sh",
  piAgent: "/bench/pi-agent",
} as const;

/** The process an adapter reads: a Bun subprocess, or a container run that looks like one. */
export interface AgentProc {
  stdout: ReadableStream<Uint8Array> | null;
  stderr: ReadableStream<Uint8Array> | null;
  exited: Promise<number>;
  kill(): void;
  /** Container runs: problems copying results back, filled in before `exited` resolves. */
  problems?: string[];
}

export interface ContainerSpec {
  /** The agent's command line, run as the unprivileged user with /work as its directory. */
  cmd: string[];
  /** Host workspace directory, copied to /work before and back after the run. */
  workspace?: string;
  copyIn?: { host: string; dest: string }[];
  /** Files copied back after the run; `optional` ones may be missing. */
  copyOut?: { src: string; host: string; optional?: boolean }[];
  /** Non-secret variables, set with a value. */
  env?: Record<string, string>;
  /** Variables passed by name only; docker reads the value from the client's environment. */
  passEnv?: string[];
  /** Environment of the docker client process (default: this process's). */
  hostEnv?: Record<string, string | undefined>;
}

export interface DockerResult {
  code: number;
  stdout: string;
  stderr: string;
}

export type DockerSpawn = (
  args: string[],
  env?: Record<string, string | undefined>,
) => Pick<AgentProc, "stdout" | "stderr" | "exited" | "kill">;

export interface ImageInfo {
  tag: string;
  /** Tag plus short image ID: what the record names. */
  label: string;
  platform: string;
}

/** Plain-text name of an image for a build context: a hash of what goes into it. */
export function imageTag(files: string[]): string {
  const h = createHash("sha256");
  for (const f of files) h.update(f.replace(/\r\n/g, "\n"));
  return `${IMAGE_REPO}:${h.digest("hex").slice(0, 12)}`;
}

export function containerDir(): string {
  return join(dirname(fileURLToPath(import.meta.url)), "../container");
}

/** Single-quote a word for a POSIX shell. */
export function shq(word: string): string {
  return `'${word.replace(/'/g, `'\\''`)}'`;
}

/** The `docker create` arguments (after `--context`). No bind mounts; secrets by name only. */
export function createArgs(image: string, spec: ContainerSpec): string[] {
  const args = [
    "create",
    "--label", BENCH_LABEL,
    "--memory", "3g",
    "--cpus", "2",
    "--pids-limit", "1024",
    "--cap-drop", "ALL",
    "--cap-add", "CHOWN",
    "--cap-add", "SETUID",
    "--cap-add", "SETGID",
    "--cap-add", "KILL",
    "--security-opt", "no-new-privileges",
    "-w", BOX.work,
  ];
  for (const [name, value] of Object.entries(spec.env ?? {})) args.push("-e", `${name}=${value}`);
  for (const name of spec.passEnv ?? []) args.push("-e", name);
  args.push(image, ...spec.cmd);
  return args;
}

/** Copy-in steps for a spec, as `docker cp` arguments for container `id`. */
export function copyInArgs(id: string, spec: ContainerSpec): string[][] {
  const steps: string[][] = [];
  // Not join(): it would drop the "." that makes docker copy the contents, not the directory.
  if (spec.workspace) steps.push(["cp", `${spec.workspace.replace(/[\\/]+$/, "")}/.`, `${id}:${BOX.work}`]);
  for (const f of spec.copyIn ?? []) steps.push(["cp", f.host, `${id}:${f.dest}`]);
  return steps;
}

export function copyOutArgs(id: string, spec: ContainerSpec): { args: string[]; optional: boolean }[] {
  const steps: { args: string[]; optional: boolean }[] = [];
  if (spec.workspace) {
    steps.push({ args: ["cp", `${id}:${BOX.work}/.`, spec.workspace], optional: false });
  }
  for (const f of spec.copyOut ?? []) {
    steps.push({ args: ["cp", `${id}:${f.src}`, f.host], optional: f.optional ?? false });
  }
  return steps;
}

function defaultSpawn(context: string): DockerSpawn {
  return (args, env) =>
    Bun.spawn(["docker", "--context", context, ...args], {
      stdin: "ignore",
      stdout: "pipe",
      stderr: "pipe",
      env: env ?? process.env,
    });
}

async function collect(proc: ReturnType<DockerSpawn>): Promise<DockerResult> {
  const [stdout, stderr, code] = await Promise.all([
    proc.stdout ? new Response(proc.stdout).text() : Promise.resolve(""),
    proc.stderr ? new Response(proc.stderr).text() : Promise.resolve(""),
    proc.exited,
  ]);
  return { code, stdout, stderr };
}

const firstLine = (s: string): string => s.trim().split(/\r?\n/)[0]?.trim() ?? "";

export class ContainerBox {
  readonly context: string;
  private readonly spawn: DockerSpawn;
  private readonly active = new Set<string>();
  private image: ImageInfo | null = null;
  private readonly contextDir: string;

  constructor(opts: { context?: string; spawn?: DockerSpawn; contextDir?: string } = {}) {
    this.context = opts.context ?? DEFAULT_CONTEXT;
    this.spawn = opts.spawn ?? defaultSpawn(this.context);
    this.contextDir = opts.contextDir ?? containerDir();
  }

  private async docker(args: string[], env?: Record<string, string | undefined>): Promise<DockerResult> {
    return collect(this.spawn(args, env));
  }

  /** The image the runs use: checks the context is reachable, builds the image when missing. */
  async preflight(): Promise<ImageInfo> {
    if (this.image) return this.image;
    const ver = await this.docker(["version", "--format", "{{.Server.Version}}"]).catch((e: unknown) => ({
      code: 1,
      stdout: "",
      stderr: e instanceof Error ? e.message : String(e),
    }));
    if (ver.code !== 0) {
      throw new Error(
        `The docker context "${this.context}" is not reachable (${firstLine(ver.stderr) || `exit ${ver.code}`}). ` +
          "Live agent runs need it; fix the connection, or pass --local to run the agent unconfined on this PC.",
      );
    }
    const tag = imageTag([
      await readFile(join(this.contextDir, "Dockerfile"), "utf8"),
      await readFile(join(this.contextDir, "bench-entry.sh"), "utf8"),
    ]);
    const inspect = ["image", "inspect", tag, "--format", "{{.Id}} {{.Os}}/{{.Architecture}}"];
    let found = await this.docker(inspect);
    if (found.code !== 0) {
      const built = await this.docker(["build", "--label", BENCH_LABEL, "-t", tag, this.contextDir]);
      if (built.code !== 0) {
        throw new Error(`Building the benchmark image ${tag} on ${this.context} failed: ${built.stderr.trim().slice(-600)}`);
      }
      found = await this.docker(inspect);
      if (found.code !== 0) throw new Error(`Image ${tag} is missing after its build: ${firstLine(found.stderr)}`);
    }
    const [id, platform] = found.stdout.trim().split(/\s+/);
    this.image = { tag, label: `${tag} ${id!.slice(0, 19)}`, platform: platform ?? "linux/amd64" };
    return this.image;
  }

  /** Remove containers this runner still has (an interrupted run). Synchronous: used in a signal handler. */
  removeAllSync(): void {
    if (this.active.size === 0) return;
    Bun.spawnSync(["docker", "--context", this.context, "rm", "-f", ...this.active], { stdout: "ignore", stderr: "ignore" });
    this.active.clear();
  }

  private async remove(id: string): Promise<void> {
    await this.docker(["rm", "-f", id]).catch(() => undefined);
    this.active.delete(id);
  }

  /** Create, fill and start a container; the returned process ends after the results are copied back and the container removed. */
  async start(spec: ContainerSpec): Promise<AgentProc> {
    const image = await this.preflight();
    const created = await this.docker(createArgs(image.tag, spec), spec.hostEnv);
    const id = created.stdout.trim();
    if (created.code !== 0 || !id) {
      throw new Error(`docker create failed: ${firstLine(created.stderr) || `exit ${created.code}`}`);
    }
    this.active.add(id);
    try {
      for (const step of copyInArgs(id, spec)) {
        const res = await this.docker(step);
        if (res.code !== 0) throw new Error(`docker ${step.join(" ")} failed: ${firstLine(res.stderr)}`);
      }
    } catch (err) {
      await this.remove(id);
      throw err;
    }

    const run = this.spawn(["start", "-a", id], spec.hostEnv);
    const problems: string[] = [];
    let backstop: ReturnType<typeof setTimeout> | undefined;
    const exited = (async (): Promise<number> => {
      const code = await run.exited;
      if (backstop) clearTimeout(backstop);
      for (const step of copyOutArgs(id, spec)) {
        const res = await this.docker(step.args);
        if (res.code !== 0 && !step.optional) problems.push(`copy back failed: ${firstLine(res.stderr)}`);
      }
      await this.remove(id);
      return code;
    })();
    return {
      stdout: run.stdout,
      stderr: run.stderr,
      exited,
      problems,
      kill: () => {
        // Stop the agent inside, so the entry script still copies out and exports usage; a hard
        // `docker kill` only if the container is still there a minute later.
        void this.docker(["exec", id, "sh", "-c", "kill -KILL $(cat /tmp/agent.pid)"]).catch(() => undefined);
        backstop = setTimeout(() => void this.docker(["kill", id]).catch(() => undefined), 60_000);
      },
    };
  }

  /** Run a short command to its end and return its output (version probes, the smoke test). */
  async oneShot(spec: ContainerSpec): Promise<DockerResult> {
    const proc = await this.start(spec);
    const [stdout, stderr, code] = await Promise.all([
      proc.stdout ? new Response(proc.stdout).text() : Promise.resolve(""),
      proc.stderr ? new Response(proc.stderr).text() : Promise.resolve(""),
      proc.exited,
    ]);
    return { code, stdout, stderr: [stderr, ...(proc.problems ?? [])].join("\n").trim() };
  }
}

/** The one-line warning printed when live agents run on this PC. */
export function localWarning(agents: string[]): string | null {
  const live = agents.filter((a) => LIVE_AGENTS.includes(a));
  if (live.length === 0) return null;
  return `WARNING: --local: ${live.join(", ")} run on this PC and are not confined; they can read and write anything this user can.`;
}
