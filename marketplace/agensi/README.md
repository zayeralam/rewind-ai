# Rewind AI — Agensi Skill Package

A platform-independent Agensi skill package for using the Rewind AI local debugging runtime with Python AI agents.

## Package contents

- `SKILL.md`: skill metadata, setup, supported workflows, operating rules, and troubleshooting.
- `scripts/rewind_skill.py`: cross-platform command wrapper for diagnostics, recording, run inspection, replay/fork, and CI regression checks.
- `requirements.txt`: runtime dependency declaration.

## Install

Use Python 3.8+ and install the runtime in the same environment used by the agent:

```bash
python -m pip install -r requirements.txt
python scripts/rewind_skill.py doctor
```

The skill ZIP does not include platform-specific native binaries. The Python package installer supplies the runtime's native extension for supported OS/architecture/Python combinations. This avoids shipping a single-OS executable and keeps the skill archive small.

## Quick start

Record an agent run:

```bash
python scripts/rewind_skill.py run -- python path/to/agent.py
```

List and inspect runs:

```bash
python scripts/rewind_skill.py list
python scripts/rewind_skill.py inspect RUN_ID
```

Fork a run with a corrected JSON payload:

```bash
python scripts/rewind_skill.py replay RUN_ID --fork-step 1 --override '{"action":"search_docs","query":"corrected query"}' --cmd "python path/to/agent.py"
```

Run a regression check:

```bash
python scripts/rewind_skill.py ci --baseline RUN_ID --cmd "python path/to/agent.py" --strict-tools
```

## Important limitations

- The skill requires the Rewind AI runtime to be installed on the buyer's machine.
- Automatic interception is limited to the provider integrations supported by the installed runtime. Custom tools require explicit instrumentation.
- Replaying a run can execute code and external side effects after the fork point. Review the command and obtain approval before execution.
- Trace databases can contain prompts, model outputs, and tool arguments. Keep them private and redact secrets before sharing.
- Agensi's stated 50 MB upload limit applies to the final ZIP. Confirm the archive size after packaging.

See `SKILL.md` for complete usage and safety instructions.
