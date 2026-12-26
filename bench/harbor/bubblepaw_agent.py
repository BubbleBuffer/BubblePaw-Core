"""Harbor installed-agent adapter for BubblePaw."""

from __future__ import annotations

import json
import shlex
from pathlib import Path
from typing import Any, Literal, override

from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template
from harbor.agents.options import InstalledAgentOptions
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext
from pydantic import Field

_DEFAULT_CONFIG_PATH = Path(__file__).with_name("bubblepaw.toml")


class BubblePawOptions(InstalledAgentOptions):
    binary_path: str = Field(
        description="Host path to the Linux bubblepaw binary to upload and run."
    )
    config_path: str = Field(
        default_factory=lambda: str(_DEFAULT_CONFIG_PATH),
        description="Host path to the BubblePaw TOML configuration.",
    )
    reasoning_effort: Literal["low", "high", "max"] = Field(
        default="low",
        description="Reasoning effort for the OpenCode Go provider.",
    )
    context_window: int | None = Field(
        default=None,
        ge=1,
        description="Context window and compaction threshold in tokens.",
    )
    claude_code_bundle: str | None = Field(
        default=None,
        description="Host path to a .tar.gz with Bun and the Claude Code extension, "
        "for claude-code/* models (see README.md).",
    )


class BubblePaw(BaseInstalledAgent):
    """Run a prebuilt BubblePaw binary inside a Harbor task container."""

    capabilities = AgentCapabilities(reasoning_effort=True)

    options_model = BubblePawOptions
    options: BubblePawOptions

    _REMOTE_BIN = "/installed-agent/bubblepaw"
    _REMOTE_CONFIG = "/installed-agent/bubblepaw.toml"
    _REMOTE_CC = "/installed-agent/claude-code"
    _USAGE_FILENAME = "usage.jsonl"

    @staticmethod
    @override
    def name() -> str:
        return "bubblepaw"

    @override
    def get_version_command(self) -> str:
        return f"{shlex.quote(self._REMOTE_BIN)} --version"

    @override
    def parse_version(self, stdout: str) -> str:
        for line in stdout.splitlines():
            if line.strip():
                return line.strip()
        return ""

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        binary = Path(self.options.binary_path).expanduser()
        if not binary.is_file():
            raise FileNotFoundError(f"BubblePaw binary not found: {binary}")
        await environment.upload_file(binary, self._REMOTE_BIN)
        await self.exec_as_root(
            environment, command=f"chmod 755 {shlex.quote(self._REMOTE_BIN)}"
        )
        await self.exec_as_agent(
            environment, command=f"{shlex.quote(self._REMOTE_BIN)} --version >/dev/null"
        )
        if self.options.claude_code_bundle:
            bundle = Path(self.options.claude_code_bundle).expanduser()
            await environment.upload_file(bundle, f"{self._REMOTE_CC}.tar.gz")
            await self.exec_as_root(
                environment,
                command=f"mkdir -p {self._REMOTE_CC} && "
                f"tar -xzf {self._REMOTE_CC}.tar.gz -C {self._REMOTE_CC} "
                f"--no-same-owner && chmod -R a+rX {self._REMOTE_CC} && "
                f"chmod a+x {self._REMOTE_CC}/bun {self._REMOTE_CC}/extension/"
                f"node_modules/@anthropic-ai/claude-agent-sdk-linux-*/claude && "
                f"rm {self._REMOTE_CC}.tar.gz",
            )

    @override
    async def configure(self, environment: BaseEnvironment) -> None:
        config_path = Path(self.options.config_path).expanduser()
        content = config_path.read_text(encoding="utf-8")
        await self._upload_config_text(
            environment,
            content=content,
            remote_path=self._REMOTE_CONFIG,
            filename="bubblepaw.toml",
        )

    def _provider_name(self) -> str:
        if self.model_name and "/" in self.model_name:
            provider = self.model_name.split("/", 1)[0].strip()
            if provider:
                return provider
        try:
            import tomllib

            data = tomllib.loads(
                Path(self.options.config_path).expanduser().read_text(encoding="utf-8")
            )
            main = data.get("model", {}).get("main", "")
            if isinstance(main, str) and "/" in main:
                provider = main.split("/", 1)[0].strip()
                if provider:
                    return provider
        except (OSError, ValueError):
            pass
        return "opencode"

    async def _export_usage(self, environment: BaseEnvironment) -> None:
        logs_dir = self.environment_logs_dir
        usage_path = logs_dir / self._USAGE_FILENAME
        stderr_path = logs_dir / "usage.stderr"
        command = (
            f'{shlex.quote(self._REMOTE_BIN)} --workspace "$PWD" '
            f"--data-dir {shlex.quote(str(logs_dir / 'bubblepaw-data'))} "
            f"--config {shlex.quote(self._REMOTE_CONFIG)} usage export "
            f"> {shlex.quote(str(usage_path))} 2> {shlex.quote(str(stderr_path))}"
        )
        await self.exec_as_agent(
            environment,
            command=command,
            cwd=environment.task_env_config.workdir,
        )

    @override
    @with_prompt_template
    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        logs = self.environment_logs_dir
        prompt_path = logs / "prompt.md"
        data_dir = logs / "bubblepaw-data"
        trace_path = logs / "bubblepaw-trace.jsonl"
        stdout_path = logs / "bubblepaw.jsonl"
        stderr_path = logs / "bubblepaw.stderr"

        await self._upload_config_text(
            environment,
            content=instruction,
            remote_path=str(prompt_path),
            filename="prompt.md",
        )

        args = [
            shlex.quote(self._REMOTE_BIN),
            "--workspace",
            '"$PWD"',
            "--data-dir",
            shlex.quote(str(data_dir)),
            "--config",
            shlex.quote(self._REMOTE_CONFIG),
        ]
        if self.model_name:
            args.extend(["--model", shlex.quote(self.model_name)])
        args.extend(
            [
                "--trace-file",
                shlex.quote(str(trace_path)),
                "--trace-mode",
                "metadata",
                "--json",
            ]
        )
        # The Claude Code extension takes its effort from the environment instead.
        if self._provider_name() != "claude-code":
            args.extend(
                [
                    "--set",
                    shlex.quote(
                        f"providers.{self._provider_name()}.reasoning."
                        f"reasoning_effort={self.options.reasoning_effort}"
                    ),
                ]
            )
        if self.options.context_window is not None:
            args.extend(
                [
                    "--set",
                    shlex.quote(f"context.window_tokens={self.options.context_window}"),
                    "--set",
                    shlex.quote(
                        "context.compact_threshold_tokens="
                        f"{self.options.context_window}"
                    ),
                ]
            )
        args.extend(["run", "--prompt-file", shlex.quote(str(prompt_path))])

        command = (
            f"mkdir -p {shlex.quote(str(data_dir))} && "
            f"{' '.join(args)} > {shlex.quote(str(stdout_path))} "
            f"2> {shlex.quote(str(stderr_path))}; rc=$?; "
            f"if [ $rc -ne 0 ]; then "
            f"cat {shlex.quote(str(stderr_path))} >&2; "
            f"tail -c 8192 {shlex.quote(str(stdout_path))} >&2; "
            f"fi; exit $rc"
        )
        env = {
            name: value
            for name in ("OPENCODE_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN")
            if (value := self._get_env(name)) is not None
        }
        env["CLAUDE_CODE_EFFORT_LEVEL"] = self.options.reasoning_effort
        # Claude Code refuses to run without permission prompts as root otherwise.
        env["IS_SANDBOX"] = "1"

        try:
            await self.exec_as_agent(
                environment,
                command=command,
                env=env,
                cwd=environment.task_env_config.workdir,
            )
        finally:
            try:
                await self._export_usage(environment)
            except Exception:
                self.logger.debug("BubblePaw usage export failed", exc_info=True)

    @override
    def populate_context_post_run(self, context: AgentContext) -> None:
        usage_path = self.logs_dir / self._USAGE_FILENAME
        try:
            lines = usage_path.read_text(encoding="utf-8").splitlines()
        except OSError:
            return

        rows: list[dict[str, Any]] = []
        for line in lines:
            if not line.strip():
                continue
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(row, dict):
                rows.append(row)
        if not rows:
            return

        def total(field: str) -> int:
            value = 0
            for row in rows:
                raw = row.get(field)
                if isinstance(raw, int) and not isinstance(raw, bool):
                    value += raw
            return value

        costs: list[float] = []
        for row in rows:
            raw_cost = row.get("cost_usd")
            if isinstance(raw_cost, (int, float)) and not isinstance(raw_cost, bool):
                costs.append(float(raw_cost))
            else:
                costs = []
                break

        context.n_input_tokens = total("input_tokens")
        context.n_cache_tokens = total("cache_read_tokens")
        context.n_output_tokens = total("output_tokens")
        context.cost_usd = sum(costs) if costs else None
