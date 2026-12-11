use rewind_core::engine::RewindEngine;
use rewind_core::models::{RunId, StepHash, StepIndex, StepKind, TraceEvent};
use rewind_core::wal::WalStore;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

struct TestArea(PathBuf);

impl TestArea {
    fn new() -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after UNIX epoch")
            .as_nanos();
        let path = env::temp_dir().join(format!(
            "rewind-cli-test-{}-{timestamp}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("temporary test directory should be created");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestArea {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sdk_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("CLI manifest should be in the workspace")
        .join("sdk-python")
}

fn setup_mock_openai(directory: &Path) {
    let package = directory.join("openai");
    let completions = package.join("resources").join("chat");
    fs::create_dir_all(&completions).expect("mock package directory should be created");
    fs::write(package.join("__init__.py"), "from . import resources\n").unwrap();
    fs::write(
        package.join("resources").join("__init__.py"),
        "from . import chat\n",
    )
    .unwrap();
    fs::write(
        package.join("resources").join("chat").join("__init__.py"),
        "from . import completions\n",
    )
    .unwrap();
    fs::write(
        completions.join("__init__.py"),
        "from .completions import Completions\n",
    )
    .unwrap();
    fs::write(
        completions.join("completions.py"),
        r#"
class Completions:
    def create(self, **kwargs):
        return {"answer": "live", "model": kwargs["model"]}
"#,
    )
    .unwrap();
}

fn setup_mock_anthropic(directory: &Path) {
    let package = directory.join("anthropic");
    let resources = package.join("resources");
    fs::create_dir_all(&resources).expect("mock package directory should be created");
    fs::write(package.join("__init__.py"), "from . import resources\n").unwrap();
    fs::write(resources.join("__init__.py"), "from . import messages\n").unwrap();
    fs::write(
        resources.join("messages.py"),
        r#"
class Messages:
    def create(self, **kwargs):
        return {"answer": "anthropic", "model": kwargs["model"]}
"#,
    )
    .unwrap();
}

fn configure_python(command: &mut Command, mock_package: &Path) {
    let python_paths = env::join_paths([mock_package, sdk_path().as_path()])
        .expect("test Python paths should be valid");
    command.env("PYTHONPATH", python_paths);
}

fn create_baseline(database_path: &Path, with_tool: bool) -> String {
    let store = WalStore::open(database_path).expect("WAL should open");
    let run_id = RunId::from("baseline-run");
    let prompt = r#"[{"content":"hello","role":"user"}]"#;
    let hash = RewindEngine::compute_step_hash("mock-model", prompt, "{}");
    store
        .append(TraceEvent {
            run_id: run_id.clone(),
            step_index: StepIndex(0),
            timestamp_ns: 1_700_000_000_000_000_000,
            step_hash: StepHash(hash),
            kind: StepKind::LlmResponse,
            payload_json: serde_json::json!({
                "response": serde_json::json!({"answer": "cached", "model": "mock-model"})
                    .to_string()
            })
            .to_string(),
            latency_us: 25,
            cost_usd: 0.0,
        })
        .expect("baseline response should be recorded");
    if with_tool {
        store
            .append(TraceEvent {
                run_id: run_id.clone(),
                step_index: StepIndex(1),
                timestamp_ns: 1_700_000_000_000_000_001,
                step_hash: StepHash("baseline-tool-hash".to_owned()),
                kind: StepKind::ToolCall,
                payload_json: r#"{"tool":"baseline_tool","args":[],"kwargs":{}}"#.to_owned(),
                latency_us: 1,
                cost_usd: 0.0,
            })
            .expect("baseline tool call should be recorded");
    }
    store.flush().expect("baseline should flush");
    run_id.0
}

fn mock_agent_source() -> &'static str {
    r#"
from openai.resources.chat.completions import Completions
response = Completions().create(
    model="mock-model",
    messages=[{"role": "user", "content": "hello"}],
)
assert response["model"] == "mock-model"
"#
}

fn mock_both_providers_source() -> &'static str {
    r#"
import os
from openai.resources.chat.completions import Completions
from anthropic.resources.messages import Messages

assert os.environ["REWIND_PREVIOUS_SITE_CUSTOMIZE"] == "loaded"
openai_response = Completions().create(
    model="mock-model",
    messages=[{"role": "user", "content": "hello"}],
)
anthropic_response = Messages().create(
    model="claude-mock",
    messages=[{"role": "user", "content": "hello"}],
)
assert openai_response["model"] == "mock-model"
assert anthropic_response["model"] == "claude-mock"
"#
}

fn assert_python_llm_event(database_path: &Path) -> usize {
    let store = WalStore::open(database_path).expect("WAL should open");
    let runs = store.list_runs().expect("runs should be queryable");
    let llm_responses = runs
        .iter()
        .filter(|run| run.run_id.as_str() != "baseline-run")
        .flat_map(|run| store.get_run_events(run.run_id.as_str()).unwrap())
        .filter(|event| event.kind == StepKind::LlmResponse)
        .count();
    assert!(
        llm_responses > 0,
        "automatic interception should record an LLM response"
    );
    llm_responses
}

#[test]
fn run_injects_sitecustomize_and_records_a_mock_openai_call() {
    let area = TestArea::new();
    let mock_root = area.path().join("mock");
    fs::create_dir_all(&mock_root).unwrap();
    setup_mock_openai(&mock_root);
    setup_mock_anthropic(&mock_root);
    fs::write(
        mock_root.join("sitecustomize.py"),
        "import os\nos.environ['REWIND_PREVIOUS_SITE_CUSTOMIZE'] = 'loaded'\n",
    )
    .unwrap();
    let script = area.path().join("agent.py");
    fs::write(&script, mock_both_providers_source()).unwrap();
    let database_path = area.path().join("trace.sqlite3");

    let mut command = Command::new(env!("CARGO_BIN_EXE_rewind"));
    command
        .args(["run", "--", "python"])
        .arg(&script)
        .env("REWIND_AI_DB", &database_path);
    configure_python(&mut command, &mock_root);
    let output = command.output().expect("rewind run should start");

    assert!(
        output.status.success(),
        "rewind run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(assert_python_llm_event(&database_path), 2);
}

fn run_ci(area: &TestArea, with_tool: bool, failing_script: bool) -> Output {
    let mock_root = area.path().join("mock");
    fs::create_dir_all(&mock_root).unwrap();
    setup_mock_openai(&mock_root);
    let database_path = area.path().join("ci.sqlite3");
    let baseline = create_baseline(&database_path, with_tool);
    let script = area.path().join(if failing_script {
        "failure.py"
    } else {
        "agent.py"
    });
    fs::write(
        &script,
        if failing_script {
            "raise SystemExit(1)\n"
        } else {
            mock_agent_source()
        },
    )
    .unwrap();
    let command_string = format!("python \"{}\"", script.display());
    let mut command = Command::new(env!("CARGO_BIN_EXE_rewind"));
    command
        .args(["ci", "--baseline", &baseline, "--cmd", &command_string])
        .env("REWIND_AI_DB", &database_path);
    if with_tool {
        command.arg("--strict-tools");
    }
    configure_python(&mut command, &mock_root);
    command.output().expect("rewind ci should start")
}

#[test]
fn ci_passes_when_cached_baseline_replays_without_regressions() {
    let area = TestArea::new();
    let output = run_ci(&area, false, false);
    assert!(
        output.status.success(),
        "rewind ci failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("CI PASS"));
}

#[test]
fn ci_returns_exit_code_one_when_the_agent_command_fails() {
    let area = TestArea::new();
    let output = run_ci(&area, false, true);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Command"));
    assert!(stdout.contains("CI REGRESSION"));
}

#[test]
fn ci_strict_tools_rejects_a_different_tool_trajectory() {
    let area = TestArea::new();
    let output = run_ci(&area, true, false);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Strict tools"));
    assert!(stdout.contains("CI REGRESSION"));
}
