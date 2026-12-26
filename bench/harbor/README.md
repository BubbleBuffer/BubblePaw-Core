# Harbor benchmark: BubblePaw vs Pi vs Claude Code

These files run **BubblePaw**, **Pi** and **Claude Code** through Harbor on the
same tasks and the same model (by default `deepseek-v4.1-flash` via OpenCode Go), then
summarize passes, mean reward, median agent minutes, median input/cached/output
tokens and comparable token-priced cost.

Live runs **cost money** and are **started by hand**; CI never calls a model.
Export `OPENCODE_API_KEY` in the environment that launches Harbor. Never put it
in the TOML, a command line or a committed file.

## Tasks

`tasks.txt` names eleven tasks from [DeepSWE](https://github.com/datacurve-ai/deep-swe):
real changes to open-source projects, graded by hidden tests. The first eight are
short. The last three are long ones that fill the context window. Fetch them
at the pinned commit with Unix line endings, or their scripts fail in Linux:

```sh
git clone -c core.autocrlf=false https://github.com/datacurve-ai/deep-swe
git -C deep-swe checkout 0b9fabbb63b9104d678fe965e1632f2dd9eaa2ea
mkdir tasks && while read -r t; do cp -r "deep-swe/tasks/$t" tasks/; done < <(tr -d '\r' < bench/harbor/tasks.txt)
```

The tasks run without network access, so every live run needs
`--allow-agent-host opencode.ai`. Pass `-i <task>` to run a single task.
`--agent oracle` applies the reference solution and calls no model; use it to
check a machine before a live run.

## Running

Build the Linux binary via the `bench-build/<name>` branch workflow, download
the `bubblepaw-linux` artifact, and run from the repository root. With Docker on
a remote host, set `DOCKER_CONTEXT` (`DOCKER_CONTEXT=docker01`) in Harbor's
environment; Compose and exec inherit it. Keep Harbor's auto-mounting off for a
remote daemon, since bind-mount sources resolve on the daemon host, not this PC.

```sh
# BubblePaw (build artifact from bench-build/<name>, config next to the adapter)
PYTHONPATH=bench/harbor DOCKER_CONTEXT=docker01 harbor run \
  --agent bubblepaw_agent:BubblePaw \
  --model opencode/deepseek-v4.1-flash \
  --ak binary_path=/path/to/bubblepaw \
  --ak config_path=bench/harbor/bubblepaw.toml \
  --effort low --allow-agent-host opencode.ai \
  --path tasks --n-concurrent 1 --jobs-dir jobs/bubblepaw

# Pi (built-in opencode-go provider, window set to 200,000 tokens like the others)
PYTHONPATH=bench/harbor DOCKER_CONTEXT=docker01 harbor run \
  --agent pi_agent:PiWindow \
  --model opencode-go/deepseek-v4.1-flash \
  --skip-model-parsing-and-provider-mapping \
  --api-key-name OPENCODE_API_KEY \
  --effort low --allow-agent-host opencode.ai \
  --path tasks --n-concurrent 1 --jobs-dir jobs/pi

# Claude Code (OpenCode Go Anthropic Messages endpoint)
DOCKER_CONTEXT=docker01 harbor run \
  --agent claude-code \
  --model deepseek/deepseek-v4.1-flash \
  --base-url https://opencode.ai/inference/go/anthropic \
  --api-key-name OPENCODE_API_KEY \
  --ae CLAUDE_CODE_MAX_CONTEXT_TOKENS=200000 \
  --effort low --allow-agent-host opencode.ai \
  --path tasks --n-concurrent 1 --jobs-dir jobs/claude-code
```

Claude Code assumes a window of 1,000,000 tokens for models it does not know;
the variable above sets it to 200,000 like the others.

## On a Claude subscription

The same three agents can run `claude-haiku-5-5` on a Claude subscription. Create
a token with `claude setup-token` and pass it only through the environment. Clear
inherited `ANTHROPIC_*` and `CLAUDE*` variables first, use
`--allow-agent-host api.anthropic.com`, and change each command as follows:

- **BubblePaw** goes through its Claude Code extension:
  `CLAUDE_CODE_OAUTH_TOKEN=<token>`, `--model claude-code/claude-haiku-5-5`,
  `--ak config_path=bench/harbor/bubblepaw-claude-code.toml` and
  `--ak claude_code_bundle=/path/to/claude-code.tar.gz`. The bundle holds a Linux
  `bun` binary and `extension/`: a copy of `extensions/claude-code` after
  `bun install --production --os linux --cpu x64`.
- **Pi**: `ANTHROPIC_OAUTH_TOKEN=<token>` and `--model anthropic/claude-haiku-5-5`,
  without `--skip-model-parsing-and-provider-mapping` and `--api-key-name`.
- **Claude Code**: `CLAUDE_CODE_OAUTH_TOKEN=<token>`, `CLAUDE_FORCE_OAUTH=1`,
  `--model anthropic/claude-haiku-5-5` and `--ae CLAUDE_CODE_DISABLE_1M_CONTEXT=1`,
  without `--base-url` and `--api-key-name`.

## Report

Pass one or more `--jobs-dir` or job folders:

```sh
uv run python bench/harbor/report.py jobs/bubblepaw jobs/pi jobs/claude-code
```

The report computes cost for every agent from its tokens at the same fixed
prices (input $0.15/M, cache read $0.003/M, output $0.6/M; change them with
`--prices INPUT CACHED OUTPUT`), and counts infrastructure failures separately
instead of as task failures. A run in which the model never answered counts as one.
