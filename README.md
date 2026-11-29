# rewind-ai

Deterministic replay and low-latency guardrails for Python AI agents, backed by a Rust engine and SQLite WAL.

## Architecture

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

Events are appended asynchronously to a dedicated SQLite writer. Replay loads the selected run's response events into memory, checks deterministic step hashes before making a provider call, and switches to live execution at the requested fork.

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

`list` summarizes run IDs, step counts, total latency, cost, and status. `inspect` prints ordered steps, hashes, latencies, and shortened payloads. Replay launches the command through the platform shell and returns its exit code.

Use the `rewind` executable from `target/release` after `cargo build --release`, or run it through Cargo as shown above.

## Latency targets

These are regression-test ceilings, not hardware-independent service guarantees. Measure on the target machine with the same workload before making production latency claims.

| Path | Regression ceiling | Measurement |
|---|---:|---|
| Rust guardrail evaluation | < 100 µs average | 500 repeated allow-listed checks |
| Python replay interception | < 0.5 ms | Mocked synchronous call, including hash and WAL-loaded lookup |
| WAL append | asynchronous enqueue | Background batched SQLite writer |

## Development

```console
cargo test
cargo clippy --workspace --all-targets -- -D warnings
pytest sdk-python/tests
```
