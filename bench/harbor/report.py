"""Summarize Harbor job folders for the BubblePaw Harbor benchmark."""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import defaultdict
from collections.abc import Sequence
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

# USD per million uncached input, cached input and output tokens.
DEFAULT_PRICES = (0.15, 0.003, 0.6)

# Harbor's environment/infrastructure error group (should_grade=False).
INFRA_EXCEPTION_TYPES = frozenset(
    {
        "EnvironmentStartTimeoutError",
        "SandboxBuildFailedError",
        "AgentSetupTimeoutError",
        "HealthcheckError",
        "SandboxLikelyOutOfMemoryError",
        "MemoryLimitExceededError",
        "SSHAccessError",
        "GKEExecStreamClosedError",
        "GKEPodNotFoundError",
        "RuntimeRequestError",
        "AddTestsDirError",
        "DownloadVerifierDirError",
        # The provider stopped serving, for example when an account limit was reached.
        "ApiRateLimitError",
        "UnknownApiError",
    }
)


def _is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _median(values: list[float]) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    middle = len(ordered) // 2
    if len(ordered) % 2:
        return ordered[middle]
    return (ordered[middle - 1] + ordered[middle]) / 2


def _parse_timestamp(value: Any) -> datetime | None:
    if not isinstance(value, str) or not value:
        return None
    try:
        parsed = datetime.fromisoformat(value)
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=UTC)
    return parsed


def _load_json(path: Path) -> Any | None:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        print(f"warning: cannot read {path}: {exc}", file=sys.stderr)
        return None


def _collect_trials(job_dir: Path) -> list[dict[str, Any]]:
    trials: list[dict[str, Any]] = []
    seen: set[Any] = set()

    def add(value: Any) -> None:
        if isinstance(value, dict) and isinstance(value.get("trial_results"), list):
            for item in value["trial_results"]:
                add(item)
            return
        if not isinstance(value, dict):
            return
        if "agent_info" not in value and "task_name" not in value:
            return
        key: Any = value.get("id") or value.get("trial_name")
        if key is None:
            key = (value.get("task_name"), value.get("agent_info"))
        if key in seen:
            return
        seen.add(key)
        trials.append(value)

    if (job_dir / "result.json").is_file():
        add(_load_json(job_dir / "result.json"))
    # A trial sits in the job folder, or one level deeper below a `--jobs-dir`.
    for path in sorted(
        [*job_dir.glob("*/result.json"), *job_dir.glob("*/*/result.json")]
    ):
        trial = _load_json(path)
        if isinstance(trial, dict):
            trial["pi_provider_error"] = _pi_provider_error(path.parent)
        add(trial)
    return trials


def _exceptions(trial: dict[str, Any]) -> list[dict[str, Any]]:
    found: list[dict[str, Any]] = []
    exception = trial.get("exception_info")
    if isinstance(exception, dict):
        found.append(exception)
    for step in trial.get("step_results") or []:
        if isinstance(step, dict) and isinstance(step.get("exception_info"), dict):
            found.append(step["exception_info"])
    return found


def _is_infra_failure(trial: dict[str, Any]) -> bool:
    for exception in _exceptions(trial):
        if exception.get("exception_type") in INFRA_EXCEPTION_TYPES:
            return True
        policy = exception.get("policy")
        if (
            isinstance(policy, dict)
            and policy.get("should_retry") is True
            and policy.get("should_grade") is False
            and policy.get("has_valid_reward") is False
        ):
            return True
    # The model never answered: a refused key or an unreachable provider.
    return _token_totals(trial)[2] == 0 or trial.get("pi_provider_error") is True


def _pi_provider_error(trial_dir: Path) -> bool:
    """Whether Pi's last reply is a provider error; Pi still exits normally then."""
    log = trial_dir / "agent" / "pi.txt"
    if not log.is_file():
        return False
    reasons = re.findall(
        r'"stopReason":"(\w+)"', log.read_text(encoding="utf-8", errors="replace")
    )
    return bool(reasons) and reasons[-1] == "error"


def _reward(trial: dict[str, Any]) -> float | None:
    if trial.get("reward_valid") is False:
        return None
    verifier = trial.get("verifier_result")
    if not isinstance(verifier, dict):
        return None
    rewards = verifier.get("rewards")
    if not isinstance(rewards, dict) or not rewards:
        return None
    value: Any
    if "reward" in rewards:
        value = rewards["reward"]
    elif len(rewards) == 1:
        value = next(iter(rewards.values()))
    else:
        return None
    return float(value) if _is_number(value) else None


def _agent_minutes(trial: dict[str, Any]) -> float | None:
    timing = trial.get("agent_execution")
    if not isinstance(timing, dict):
        timing = trial
    started = _parse_timestamp(timing.get("started_at"))
    finished = _parse_timestamp(timing.get("finished_at"))
    if started is None or finished is None:
        return None
    delta = (finished - started).total_seconds()
    return delta / 60.0 if delta >= 0 else None


def _token_totals(
    trial: dict[str, Any],
) -> tuple[float | None, float | None, float | None]:
    contexts: list[dict[str, Any]] = []
    agent_result = trial.get("agent_result")
    if isinstance(agent_result, dict):
        contexts = [agent_result]
    else:
        for step in trial.get("step_results") or []:
            if isinstance(step, dict) and isinstance(step.get("agent_result"), dict):
                contexts.append(step["agent_result"])

    def total(field: str) -> float | None:
        values = [
            float(context[field])
            for context in contexts
            if _is_number(context.get(field))
        ]
        return sum(values) if values else None

    return (
        total("n_input_tokens"),
        total("n_cache_tokens"),
        total("n_output_tokens"),
    )


def _cost_usd(trial: dict[str, Any], prices: Sequence[float]) -> float | None:
    input_tokens, cache_tokens, output_tokens = _token_totals(trial)
    if input_tokens is None or output_tokens is None:
        return None
    cached = cache_tokens or 0.0
    uncached = input_tokens - cached
    if cached < 0 or uncached < 0:
        return None
    return (
        uncached * prices[0] + cached * prices[1] + output_tokens * prices[2]
    ) / 1_000_000


def _fmt(value: float | None, decimals: int = 0) -> str:
    if value is None:
        return "n/a"
    if decimals == 0:
        return f"{value:.0f}" if float(value).is_integer() else f"{value:.1f}"
    return f"{value:.{decimals}f}"


def _summarize(trials: list[dict[str, Any]], prices: Sequence[float]) -> dict[str, Any]:
    rewards = [_reward(trial) for trial in trials]
    mean_reward = (
        sum(reward if reward is not None else 0.0 for reward in rewards) / len(trials)
        if trials
        else None
    )
    minutes = [_agent_minutes(trial) for trial in trials]
    tokens = [_token_totals(trial) for trial in trials]
    costs = [_cost_usd(trial, prices) for trial in trials]
    return {
        "passes": sum(1 for reward in rewards if reward is not None and reward >= 1.0),
        "trials": len(trials),
        "mean_reward": mean_reward,
        "minutes": _median([m for m in minutes if m is not None]),
        "input": _median([t[0] for t in tokens if t[0] is not None]),
        "cached": _median([t[1] for t in tokens if t[1] is not None]),
        "output": _median([t[2] for t in tokens if t[2] is not None]),
        "cost": sum(c for c in costs if c is not None)
        if any(c is not None for c in costs)
        else None,
    }


def _row(label: str, agent: str, infra: int, stats: dict[str, Any]) -> str:
    cells = [
        label,
        agent,
        str(stats["passes"]),
        str(stats["trials"]),
        str(infra),
        _fmt(stats["mean_reward"], 3),
        _fmt(stats["minutes"], 2),
        _fmt(stats["input"]),
        _fmt(stats["cached"]),
        _fmt(stats["output"]),
        "n/a" if stats["cost"] is None else f"{stats['cost']:.6f}",
    ]
    return "| " + " | ".join(cells) + " |"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Report Harbor job results grouped by task and agent."
    )
    parser.add_argument("jobs", nargs="+", type=Path, help="Harbor job folders")
    parser.add_argument(
        "--prices",
        nargs=3,
        type=float,
        default=DEFAULT_PRICES,
        metavar=("INPUT", "CACHED", "OUTPUT"),
        help="USD per million tokens (default: DeepSeek V4.1 Flash off-peak)",
    )
    args = parser.parse_args(argv)

    grouped: dict[tuple[str, str], list[dict[str, Any]]] = defaultdict(list)
    infra_counts: dict[tuple[str, str], int] = defaultdict(int)
    for job_dir in args.jobs:
        if not job_dir.is_dir():
            print(f"error: not a directory: {job_dir}", file=sys.stderr)
            return 1
        for trial in _collect_trials(job_dir):
            agent_info = trial.get("agent_info")
            agent = (
                str(agent_info.get("name"))
                if isinstance(agent_info, dict) and agent_info.get("name")
                else "unknown"
            )
            task = str(trial.get("task_name") or "unknown")
            key = (task, agent)
            if _is_infra_failure(trial):
                infra_counts[key] += 1
            else:
                grouped[key].append(trial)

    all_keys = sorted(set(grouped) | set(infra_counts))
    if not all_keys:
        print("error: no trial results found", file=sys.stderr)
        return 1

    header = (
        "| Task | Agent | Passes | Trials | Infra | Mean reward | Median minutes "
        "| Median input | Median cached | Median output | Cost (USD) |"
    )
    separator = (
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    )
    print(header)
    print(separator)

    totals: dict[str, list[dict[str, Any]]] = defaultdict(list)
    total_infra: dict[str, int] = defaultdict(int)
    for task, agent in all_keys:
        key = (task, agent)
        stats = _summarize(grouped[key], args.prices)
        infra = infra_counts[key]
        print(_row(task, agent, infra, stats))
        totals[agent].extend(grouped[key])
        total_infra[agent] += infra

    for agent in sorted(totals):
        stats = _summarize(totals[agent], args.prices)
        print(_row("Total", agent, total_infra[agent], stats))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
