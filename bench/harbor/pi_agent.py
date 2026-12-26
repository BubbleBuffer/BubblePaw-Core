"""Harbor's Pi agent with a fixed context window for the built-in model."""

import json
import shlex
from typing import override

from harbor.agents.installed.pi import Pi
from harbor.environments.base import BaseEnvironment

WINDOW_TOKENS = 200_000


class PiWindow(Pi):
    """Pi's built-in provider settings, with the window the other agents use."""

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        await super().install(environment)
        if not self.model_name:
            raise ValueError("Pass --model opencode-go/<model>")
        provider, model = self.model_name.split("/", 1)
        overrides = {model: {"contextWindow": WINDOW_TOKENS}}
        config = json.dumps({"providers": {provider: {"modelOverrides": overrides}}})
        await self.exec_as_agent(
            environment,
            command="mkdir -p ~/.pi/agent && "
            f"printf '%s' {shlex.quote(config)} > ~/.pi/agent/models.json",
        )
