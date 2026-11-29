# Contributing

1. Install Rust stable, Python 3.12+, and create/activate a virtual environment from the repository root.
2. Install the build and test tools, then run the Rust suite:

   ```console
   python -m pip install maturin pytest
   cargo test --workspace
   ```

3. Build/install the Python extension and run the SDK tests:

   ```console
   maturin develop
   pytest
   ```

Keep changes focused, add or update tests for behavior changes, and run `cargo fmt --all` and `cargo clippy --workspace --all-targets -- -D warnings` before opening a pull request.
