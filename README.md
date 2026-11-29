# rewind-ai

![CI](https://github.com/zayeralam/rewind-ai/actions/workflows/ci.yml/badge.svg)

![rewind-ai demo](assets/demo.svg)

Deterministic replay and low-latency guardrails for Python AI agents, backed by a Rust engine and SQLite WAL.

## Demo Walkthrough

The no-key demo records a deliberately malformed JSON response at step 2:

```console
$ python examples/failing_agent_demo.py
run_id=01a225ef-e86c-74d9-a443-e7620804f8e8
mode=LIVE
research notes: {"notes": "Research complete"}
agent failed on step 2: invalid JSON (Expecting value)
Replay with --fork-step 2 and a valid --override JSON payload.
```

List recorded runs:

```console
$ rewind list
┌──────────────────────────────────────┬───────┬─────────┬───────────┬────────┐
│ Run ID                               ┆ Steps ┆ Latency ┆ Cost USD  ┆ Status │
╞══════════════════════════════════════╪═══════╪═════════╪═══════════╪════════╡
│ 01a225ef-e86c-74d9-a443-e7620804f8e8 ┆ 3     ┆ 73 us   ┆ $0.000000 ┆ active │
└──────────────────────────────────────┴───────┴─────────┴───────────┴────────┘
```

Inspect its recorded requests and response hashes:

```console
$ rewind inspect 01a225ef-e86c-74d9-a443-e7620804f8e8
Run 01a225ef-e86c-74d9-a443-e7620804f8e8
|-- step    0  LlmResponse  29 us  hash d63ab567d1a1866e3734d393de65673df73dce7907e85b7338a514ef3dfbec8b
|   {"response":"\"{\\\"sources\\\": [\\\"source-a\\\", \\\"source-b\\\"]}\""}
|-- step    1  LlmResponse  12 us  hash dee82d0a2850e7a427846b82b1bd570b02dd626b03a6f4579ac647a50e36084d
|   {"response":"\"{\\\"notes\\\": \\\"Research complete\\\"}\""}
`-- step    2  LlmResponse  32 us  hash 4b888debabaf545981f43f21b564afd05ad357d5b828a7eca5fde07b8fa9a9fc
    {"response":"\"{\\\"summary\\\": \\\"The sources agree.\\\", \\\"citations\\\": [\""}
```

Fork at step 2 with corrected JSON. The two recorded prefix calls replay from WAL; the mock provider is only reached after the fork:

```console
$ rewind replay 01a225ef-e86c-74d9-a443-e7620804f8e8 --fork-step 2 --override '{"summary":"Recovered summary","citations":["source-a","source-b"]}' --cmd "python examples/failing_agent_demo.py"
run_id=01a225ef-fe59-7262-a3ed-c7056e2bb3af
mode=REPLAY
research notes: {"notes": "Research complete"}
final result: {"citations": ["source-a", "source-b"], "summary": "Recovered summary"}
replay completed; cached prefix and fork override avoided the mock LLM.
```

Run IDs and measured latencies vary between executions; the output above is a captured example.

## Architecture

![rewind-ai architecture data flow](assets/architecture.svg)

```text
 Python agent
     |  @trace / @tool / wrap_llm
     v
 PyO3 SDK  ---- replay lookup + guardrail checks ----> Rust engine
                                                        |
                                                        v
                                                SQLite WAL writer
                                                        |
                      +---------------------------------+-----------------+
                      |                                                   |
                 rewind list                                      rewind inspect
                      |
                 rewind replay --fork-step N
                      |
                agent process (REPLAY env)
```

Events are appended asynchronously to a dedicated SQLite writer. Replay loads the selected run's LLM responses and tool results into memory, checks deterministic step hashes before provider or tool execution, and switches to live execution at the requested fork.

LLM spend is charged atomically after each live response and checked before the next provider call. Provider-reported USD cost is preferred; otherwise reported token usage is priced using the built-in model rates, with a deterministic UTF-8 token estimate and a $1-per-million-token fallback for unlisted models. The fallback is an accounting estimate, not a provider invoice.

## Quickstart

Install Maturin in the active Python environment (`python -m pip install maturin`), then from the repository root:

1. Build and install the mixed Rust/Python package:

   ```console
   maturin develop
   ```

2. Record the demo run. It intentionally fails on step 2 after saving the bad model response; copy its printed `run_id`:

   ```console
   python examples/failing_agent_demo.py
   ```

3. Replay the saved run with a corrected step-2 response:

   ```console
   cargo run --release -p rewind-cli -- replay <RUN_ID> --fork-step 2 --override '{"summary":"Recovered summary","citations":["source-a","source-b"]}' --cmd "python examples/failing_agent_demo.py"
   ```

The database defaults to `./rewind-ai.db`. Set `REWIND_AI_DB` to use another local WAL file. The replay command passes that path and `REWIND_MODE`, `REWIND_RUN_ID`, `REWIND_FORK_STEP`, and `REWIND_OVERRIDE` to the child process. In PowerShell, escape JSON quotes with backticks, for example `--override "{\`"summary\`":\`"Recovered summary\`"}"`.

## CLI

```console
rewind list
rewind inspect <RUN_ID>
rewind replay <RUN_ID> --fork-step 2 --override "{\"fixed\":true}" --cmd "python agent.py"
```

`list` summarizes run IDs, step counts, total latency, cost, and status. `inspect` prints ordered steps, hashes, latencies, and shortened payloads. Replay validates `--override` as JSON before launching, parses `--cmd` into an executable and arguments, rejects shell operators and substitutions, launches it directly without a shell, and returns its exit code. Each replay launch is recorded in a local JSON Lines audit log next to the WAL database (for example, `rewind-ai.audit.jsonl`).

Use the `rewind` executable from `target/release` after `cargo build --release`, or run it through Cargo as shown above.

## Latency targets

![rewind-ai replay overhead benchmark](assets/benchmarks.svg)

These are regression-test ceilings, not hardware-independent service guarantees. Measure on the target machine with the same workload before making production latency claims.

| Path | Regression ceiling | Measurement |
|---|---:|---|
| Rust guardrail evaluation | < 1 ms average | 500 repeated filesystem-canonicalized allow-list checks |
| Python replay interception | < 0.5 ms | Mocked synchronous call, including hash and WAL-loaded lookup |
| WAL append | asynchronous enqueue | Background batched SQLite writer |

## Development

```console
cargo test
cargo clippy --workspace --all-targets -- -D warnings
pytest sdk-python/tests
```
