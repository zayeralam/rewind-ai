<div align="center">
  <img src="assets/brand/rewind-ai-logo.png" alt="Rewind AI Logo" width="180" />
  <h1>⏪ rewind-ai</h1>
  <p><strong>Time-Travel Debugger & Sub-Millisecond Guardrail Runtime for AI Agents</strong></p>
  <p><em>Rewind and fork failed LLM agent runs locally in &lt;0.5ms without re-billing API tokens.</em></p>

  <p>
    <a href="https://pypi.org"><img src="https://shields.io" alt="PyPI Version"></a>
    <a href="https://github.com"><img src="https://shields.io" alt="CI Status"></a>
    <a href="https://github.com"><img src="https://shields.io" alt="License"></a>
  </p>

  <br/>
  <img src="assets/demo.svg" alt="rewind-ai terminal demo" width="100%" />
</div>

---

### 💡 Why `rewind-ai`?
Multi-step AI agents fail unpredictably—a single hallucinated JSON output or bad tool call at Step 6 forces you to re-run Steps 1–5 from scratch, burning **time, latency, and API credits**. Cloud observability tools only show you *what* broke after the fact and add 50–100ms of network overhead.

**`rewind-ai`** solves this at the runtime layer:
* **⚡ Deterministic Time-Travel Replay (`< 0.5 ms`):** Captures every LLM response and tool call asynchronously into an embedded **SQLite WAL**. Rewind to any step `N`, inject a corrected state, and replay cached prefixes with **zero duplicate API token billing**.
* **🛡️ Sub-Millisecond Guardrails (`< 1.0 ms`):** Rust-native policy engine blocks path traversal, destructive shell commands, and token budget overruns *before* execution.
* **🔌 Zero-Config SDK:** Drop-in Python decorators (`@trace`, `@tool`, `wrap_llm`) backed by a compiled Rust core (`PyO3`).

---

### 🚀 30-Second Quickstart

#### 1. Install from PyPI
```bash
pip install rewind-ai-runtime
```

#### 2. Run an Existing Python Agent
```bash
rewind run -- python examples/zero_code_agent.py
```

`rewind run` injects a small `sitecustomize.py` shim into Python child processes.
It automatically records supported OpenAI and Anthropic SDK calls in the local
SQLite WAL; either SDK can be absent without preventing the script from running.

#### 3. Or Wrap Your Agent (OpenAI / LangGraph / Custom Python)
```python
from openai import OpenAI
from rewind_ai import trace, wrap_llm

client = wrap_llm(OpenAI())

@trace(name="plan_step")
def plan(goal: str) -> str:
    res = client.chat.completions.create(
        model="gpt-4o-mini",
        messages=[{"role": "user", "content": goal}],
    )
    return res.choices[0].message.content
```

#### 4. Rewind, Fork, or Run a CI Regression Check
```bash
# Inspect all recorded runs and failed steps
rewind list
rewind inspect <RUN_ID>

# Fork from step 1 with a corrected payload — Steps 0..1 replay from local WAL in <0.5ms
rewind replay <RUN_ID> --fork-step 1 --override '{"action":"search_docs","query":"rewind-ai"}' --cmd "python examples/openai_agent_rewind.py"

# Re-run a baseline from the local WAL and enforce regression checks
rewind ci --baseline <RUN_ID> --cmd "python examples/zero_code_agent.py" --strict-tools
```
`rewind ci` exits with status 1 if the command fails, a guardrail blocks an
operation, strict tool trajectories differ, or recorded replay-call overhead
exceeds `--max-latency-ms` (0.5 ms by default).

👉 See full runnable examples in [`examples/openai_agent_rewind.py`](examples/openai_agent_rewind.py) and [`examples/failing_agent_demo.py`](examples/failing_agent_demo.py).

---

### 🏗️ Architecture & Performance

<div align="center">
  <img src="assets/architecture.svg" alt="rewind-ai architecture" width="100%" />
</div>

| Operation | Engine Layer | Target Latency | Network I/O |
| :--- | :--- | :--- | :--- |
| **Cached Prefix Replay** | Rust + SQLite WAL (`PyO3`) | **`< 0.5 ms`** | **Zero (100% Local)** |
| **Guardrail Policy Check** | Rust Core (`cargo`) | **`< 1.0 ms`** | **Zero (In-Process)** |
| **Trace Append (Async)** | SQLite WAL | **`< 0.2 ms`** | **Zero (Non-Blocking)** |

---

### 🗺️ Roadmap (Open-Source Core → Enterprise Cloud)
* [x] **v0.1.1 (Live on PyPI):** Rust + PyO3 core engine, local SQLite WAL event sourcing, deterministic step forking CLI, and sub-millisecond guardrails.
* [x] **v0.2.0:** Zero-code OpenAI/Anthropic interception with `rewind run`, local WAL regression checks with `rewind ci`, and deterministic replay coverage.
* [ ] **Cloud Platform (In Development):** Team trace sharing, production incident replay hooks, and SOC2-compliant audit trails for enterprise AI teams.


