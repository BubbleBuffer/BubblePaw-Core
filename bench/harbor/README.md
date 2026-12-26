# Harbor benchmark: BubblePaw vs Pi vs Claude Code

These files run **BubblePaw**, **Pi** and **Claude Code** through Harbor on the
same tasks and the same model (`deepseek-v4.1-flash` via OpenCode Go), then
summarize passes, mean reward, median agent minutes, median input/cached/output
tokens and comparable token-priced cost.

Live runs **cost money** and are **started by hand**; CI never calls a model.
Export `OPENCODE_API_KEY` in the environment that launches Harbor. Never put it
in the TOML, a command line or a committed file.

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
  --effort low \
  --path <harbor-task-or-dataset> --n-samples 5 --jobs-dir jobs/bubblepaw

# Pi (built-in opencode-go provider)
DOCKER_CONTEXT=docker01 harbor run \
  --agent pi \
  --model opencode-go/deepseek-v4.1-flash \
  --skip-model-parsing-and-provider-mapping \
  --api-key-name OPENCODE_API_KEY \
  --effort low \
  --path <harbor-task-or-dataset> --n-samples 5 --jobs-dir jobs/pi

# Claude Code (OpenCode Go Anthropic Messages endpoint)
DOCKER_CONTEXT=docker01 harbor run \
  --agent claude-code \
  --model deepseek/deepseek-v4.1-flash \
  --base-url https://opencode.ai/inference/go/anthropic \
  --api-key-name OPENCODE_API_KEY \
  --effort low \
  --path <harbor-task-or-dataset> --n-samples 5 --jobs-dir jobs/claude-code
```

Report one or more job folders (`result.json` and/or per-trial result folders):

```sh
uv run python bench/harbor/report.py jobs/bubblepaw jobs/pi jobs/claude-code
```

The report computes cost for every agent from its tokens at the same fixed
prices (input $0.15/M, cache read $0.003/M, output $0.6/M), and counts
infrastructure failures separately instead of as task failures.
