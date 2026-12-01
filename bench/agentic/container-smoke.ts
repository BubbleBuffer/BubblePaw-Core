// Hand-run smoke test of the run container (not part of `bun test`; needs docker01):
//   bun run bench/agentic/container-smoke.ts
// Starts one throwaway container the way a live run does, with a stand-in workspace and a
// dummy key (never your real OPENCODE_API_KEY), and prints what an agent could see in it:
// the directory listings and the NAMES of the environment variables.
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { ContainerBox, SECRET_ENV } from "./src/container.ts";

const workspace = await mkdtemp(join(tmpdir(), "bp-smoke-"));
try {
  await mkdir(join(workspace, "out"), { recursive: true });
  await writeFile(join(workspace, "hello.txt"), "workspace file\n", "utf8");
  const box = new ContainerBox();
  const image = await box.preflight();
  const script = [
    "echo '== id'; id",
    "echo '== ls -la / /work /home /bench'; ls -la / /work /home /bench",
    "echo '== env names'; env | cut -d= -f1 | sort",
    "echo '== write test'; echo ok > /work/out/written.txt && cat /work/out/written.txt",
    "echo '== tools'; for t in bash git rg fd python3 node bun pi; do printf '%s: ' $t; command -v $t || echo missing; done",
    "echo '== versions'; node --version; bun --version; pi --version",
  ].join("; ");
  const res = await box.oneShot({
    cmd: ["sh", "-c", script],
    workspace,
    passEnv: SECRET_ENV,
    // The docker client's environment: a dummy value, so the real key is never forwarded here.
    hostEnv: { ...process.env, OPENCODE_API_KEY: "smoke-dummy-not-a-key" },
  });
  console.log(`image: ${image.label} (${image.platform})`);
  console.log(res.stdout);
  if (res.stderr) console.error(res.stderr);
  const back = await Bun.file(join(workspace, "out", "written.txt")).text().catch(() => "(not copied back)");
  console.log(`copied back: out/written.txt = ${back.trim()}`);
  process.exitCode = res.code;
} finally {
  await rm(workspace, { recursive: true, force: true });
}
