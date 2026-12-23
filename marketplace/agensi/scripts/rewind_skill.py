#!/usr/bin/env python3
"""Cross-platform command wrapper for the Rewind AI Agensi skill package."""

from __future__ import annotations

import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
from pathlib import Path
from typing import List, Optional, Sequence


FORBIDDEN_REPLAY_CHARACTERS = set(";|&`$()<>")
DEFAULT_DATABASE = Path.cwd() / "rewind-ai.db"


class SkillError(Exception):
    """Expected, user-actionable skill error."""


def find_rewind() -> str:
    executable = shutil.which("rewind")
    if executable:
        return executable
    executable = shutil.which("rewind.exe")
    if executable:
        return executable
    raise SkillError(
        "The 'rewind' CLI was not found on PATH. Install the runtime in this "
        "Python environment with: python -m pip install "
        "'rewind-ai-runtime>=0.2.1', then ensure its scripts directory is on PATH."
    )


def build_environment(database: Path) -> dict:
    env = os.environ.copy()
    env["REWIND_AI_DB"] = str(database.expanduser().resolve())
    return env


def run_cli(
    arguments: Sequence[str],
    database: Path,
    *,
    live_mode: bool = False,
) -> int:
    executable = find_rewind()
    env = build_environment(database)
    if live_mode:
        env["REWIND_MODE"] = "LIVE"
        env.pop("REWIND_RUN_ID", None)
        env.pop("REWIND_FORK_STEP", None)
        env.pop("REWIND_OVERRIDE", None)
    completed = subprocess.run(
        [executable, *arguments],
        env=env,
        check=False,
    )
    return completed.returncode


def validate_replay_command(command: Sequence[str]) -> List[str]:
    if not command:
        raise SkillError("Provide the agent command after --cmd.")
    validated = list(command)
    for argument in validated:
        if any(character in FORBIDDEN_REPLAY_CHARACTERS for character in argument):
            raise SkillError(
                "Replay command arguments cannot contain shell operators or "
                "substitution characters (; | & ` $ ( ) < >)."
            )
        if any(ord(character) < 32 for character in argument):
            raise SkillError("Replay command arguments cannot contain control characters.")
    return validated


def quote_replay_command(command: Sequence[str]) -> str:
    """Quote arguments for Rewind CLI's own non-shell command parser."""
    validated = validate_replay_command(command)
    pieces = []
    for argument in validated:
        escaped = argument.replace("\\", "\\\\").replace('"', '\\"')
        if not argument or any(character.isspace() for character in argument) or '"' in argument:
            pieces.append('"' + escaped + '"')
        else:
            pieces.append(argument)
    return " ".join(pieces)


def command_doctor(_: argparse.Namespace) -> int:
    problems = []
    try:
        executable = find_rewind()
    except SkillError as error:
        executable = None
        problems.append(str(error))

    try:
        import rewind_ai  # noqa: F401
    except Exception as error:  # Native extension import errors are useful diagnostics.
        problems.append("Python could not import rewind_ai: " + str(error))

    if executable:
        print("Rewind CLI: " + executable)
        version = subprocess.run(
            [executable, "--version"],
            check=False,
            text=True,
            capture_output=True,
        )
        if version.returncode == 0:
            print("Version: " + version.stdout.strip())
        else:
            print("Version check failed: " + version.stderr.strip())

    if problems:
        for problem in problems:
            print("ERROR: " + problem, file=sys.stderr)
        return 1

    print("Python SDK import: OK")
    print("Environment: ready for Rewind AI commands")
    return 0


def command_list(args: argparse.Namespace) -> int:
    return run_cli(["list"], args.db)


def command_inspect(args: argparse.Namespace) -> int:
    if not args.run_id.strip():
        raise SkillError("RUN_ID cannot be empty.")
    return run_cli(["inspect", args.run_id], args.db)


def command_run(args: argparse.Namespace) -> int:
    command = list(args.command)
    if command and command[0] == "--":
        command = command[1:]
    if not command:
        raise SkillError("Provide the agent command after --.")
    return run_cli(["run", "--", *command], args.db, live_mode=True)


def command_replay(args: argparse.Namespace) -> int:
    if not args.run_id.strip():
        raise SkillError("RUN_ID cannot be empty.")
    if args.fork_step < 0:
        raise SkillError("--fork-step must be zero or greater.")
    try:
        json.loads(args.override)
    except json.JSONDecodeError as error:
        raise SkillError("--override must contain valid JSON: " + str(error)) from error
    try:
        command = shlex.split(args.cmd, posix=True)
    except ValueError as error:
        raise SkillError("--cmd has invalid quoting: " + str(error)) from error
    command = validate_replay_command(command)
    cli_command = [
        "replay",
        args.run_id,
        "--fork-step",
        str(args.fork_step),
        "--override",
        args.override,
        "--cmd",
        quote_replay_command(command),
    ]
    return run_cli(cli_command, args.db)


def command_ci(args: argparse.Namespace) -> int:
    if not args.baseline.strip():
        raise SkillError("--baseline cannot be empty.")
    try:
        command = shlex.split(args.cmd, posix=True)
    except ValueError as error:
        raise SkillError("--cmd has invalid quoting: " + str(error)) from error
    command = validate_replay_command(command)
    cli_command = ["ci", "--baseline", args.baseline, "--cmd", quote_replay_command(command)]
    if args.max_latency_ms is not None:
        cli_command.extend(["--max-latency-ms", str(args.max_latency_ms)])
    if args.strict_tools:
        cli_command.append("--strict-tools")
    return run_cli(cli_command, args.db)


def add_database_argument(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--db",
        type=Path,
        default=Path(os.environ.get("REWIND_AI_DB", str(DEFAULT_DATABASE))),
        help="SQLite WAL database path (default: ./rewind-ai.db or REWIND_AI_DB).",
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Cross-platform helper for the Rewind AI Agensi skill."
    )
    subparsers = parser.add_subparsers(dest="action", required=True)

    doctor = subparsers.add_parser("doctor", help="Check CLI and Python runtime installation.")
    doctor.set_defaults(handler=command_doctor)

    listing = subparsers.add_parser("list", help="List recorded runs.")
    add_database_argument(listing)
    listing.set_defaults(handler=command_list)

    inspect = subparsers.add_parser("inspect", help="Inspect a recorded run.")
    inspect.add_argument("run_id")
    add_database_argument(inspect)
    inspect.set_defaults(handler=command_inspect)

    run = subparsers.add_parser("run", help="Run and record a Python agent command.")
    add_database_argument(run)
    run.add_argument("command", nargs=argparse.REMAINDER)
    run.set_defaults(handler=command_run)

    replay = subparsers.add_parser("replay", help="Replay or fork a recorded run.")
    replay.add_argument("run_id")
    replay.add_argument("--fork-step", type=int, required=True)
    replay.add_argument("--override", required=True, help="JSON payload for the fork step.")
    replay.add_argument("--cmd", required=True, help="Agent command as one quoted string, e.g. \"python agent.py --flag value\".")
    add_database_argument(replay)
    replay.set_defaults(handler=command_replay)

    ci = subparsers.add_parser("ci", help="Run a local baseline regression check.")
    ci.add_argument("--baseline", required=True)
    ci.add_argument("--cmd", required=True, help="Agent command as one quoted string, e.g. \"python agent.py --flag value\".")
    ci.add_argument("--max-latency-ms", type=float)
    ci.add_argument("--strict-tools", action="store_true")
    add_database_argument(ci)
    ci.set_defaults(handler=command_ci)

    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return args.handler(args)
    except SkillError as error:
        print("rewind skill: " + str(error), file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        print("rewind skill: interrupted", file=sys.stderr)
        return 130


if __name__ == "__main__":
    raise SystemExit(main())
