use clap::{Parser, Subcommand};
use colored::Colorize;
use comfy_table::{presets::UTF8_FULL, Attribute, Cell, Color, ContentArrangement, Table};
use rewind_core::models::{RewindError, StepKind, TraceEvent};
use rewind_core::wal::WalStore;
use std::collections::HashSet;
use std::env;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus};
use std::time::{SystemTime, UNIX_EPOCH};

mod export_pytest;
mod mcp;

const DEFAULT_MAX_LATENCY_MS: f64 = 0.5;

#[derive(Debug, Parser)]
#[command(
    name = "rewind",
    version,
    about = "Time-travel debugger for AI agent runs"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// List recorded runs.
    List,
    /// Show the ordered events for a run.
    Inspect {
        /// Run identifier to inspect.
        run_id: String,
    },
    /// Replay a run from a fork and launch an agent command.
    Replay {
        /// Run identifier to replay.
        run_id: String,
        /// Step index at which to apply the override.
        #[arg(long)]
        fork_step: u64,
        /// JSON payload returned at the fork step.
        #[arg(long = "override")]
        override_json: String,
        /// Python agent command to execute.
        #[arg(long)]
        cmd: String,
    },
    /// Run a command with automatic Python LLM interception.
    Run {
        /// Program and arguments to execute, after `--`.
        #[arg(required = true, num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Replay a baseline run and check for agent regressions.
    Ci {
        /// Baseline run identifier in the local WAL.
        #[arg(long)]
        baseline: String,
        /// Program and arguments to execute without shell interpretation.
        #[arg(long)]
        cmd: String,
        /// Maximum aggregate replay-call overhead in milliseconds.
        #[arg(long)]
        max_latency_ms: Option<f64>,
        /// Require the recorded tool-call sequence and arguments to match.
        #[arg(long)]
        strict_tools: bool,
    },
    /// Proxy MCP stdio traffic with recording, guardrails, and replay.
    Mcp {
        /// Replay a recorded MCP session without starting the server.
        #[arg(long)]
        replay: Option<String>,
        /// Override a recorded step using a step index and JSON result value.
        #[arg(long, num_args = 2, value_names = ["STEP", "JSON"])]
        override_step: Option<Vec<String>>,
        /// MCP server command and arguments, after `--`.
        #[arg(required = true, num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Export a recorded run as a deterministic pytest cassette.
    ExportPytest {
        /// Run identifier to export.
        run_id: String,
        /// Destination Python test file.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(Some(code)) => code,
        Ok(None) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{} {error}", "error:".red().bold());
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<Option<ExitCode>, Box<dyn Error>> {
    match cli.command {
        Commands::List => {
            let store = open_store()?;
            let runs = store.list_runs()?;
            let mut table = Table::new();
            table
                .load_preset(UTF8_FULL)
                .set_content_arrangement(ContentArrangement::Dynamic)
                .set_header(vec!["Run ID", "Steps", "Latency", "Cost USD", "Status"]);
            for run in runs {
                let status_color = match run.status.as_str() {
                    "active" | "completed" => Color::Green,
                    "blocked" | "failed" => Color::Red,
                    _ => Color::Yellow,
                };
                table.add_row(vec![
                    Cell::new(run.run_id.0).add_attribute(Attribute::Dim),
                    Cell::new(run.step_count),
                    Cell::new(format_latency(run.total_latency_us)),
                    Cell::new(format!("${:.6}", run.total_cost_usd)),
                    Cell::new(run.status).fg(status_color),
                ]);
            }
            println!("{table}");
        }
        Commands::Inspect { run_id } => {
            let store = open_store()?;
            print_events(&store.get_run_events(&run_id)?, &run_id);
        }
        Commands::Replay {
            run_id,
            fork_step,
            override_json,
            cmd,
        } => {
            parse_override_json(&override_json)?;
            let database_path = database_path()?;
            if !database_path.exists() {
                return Err(
                    format!("WAL database does not exist: {}", database_path.display()).into(),
                );
            }

            let (program, arguments) = parse_command(&cmd)?;
            record_replay_audit(&database_path, &run_id, fork_step, &program, &arguments)?;
            let mut command = Command::new(&program);
            command
                .args(arguments)
                .env("REWIND_MODE", "REPLAY")
                .env("REWIND_RUN_ID", run_id)
                .env("REWIND_FORK_STEP", fork_step.to_string())
                .env("REWIND_OVERRIDE", override_json)
                .env("REWIND_AI_DB", database_path);
            let _shim = add_python_shim(&mut command, OsStr::new(&program))?;
            let status = command.status()?;
            let exit_code = status_exit_code(status);
            return Ok(Some(exit_code));
        }
        Commands::Run { command } => {
            let mut command = command.into_iter();
            let Some(program) = command.next() else {
                return Err("rewind run requires a command after `--`".into());
            };
            let database_path = database_path()?;
            let mut child = Command::new(&program);
            child
                .args(command)
                .env("REWIND_MODE", "LIVE")
                .env("REWIND_AI_DB", database_path)
                .env_remove("REWIND_RUN_ID")
                .env_remove("REWIND_FORK_STEP")
                .env_remove("REWIND_OVERRIDE");
            let _shim = add_python_shim(&mut child, &program)?;
            return Ok(Some(status_exit_code(child.status()?)));
        }
        Commands::Ci {
            baseline,
            cmd,
            max_latency_ms,
            strict_tools,
        } => {
            let maximum_latency_ms = max_latency_ms.unwrap_or(DEFAULT_MAX_LATENCY_MS);
            if !maximum_latency_ms.is_finite() || maximum_latency_ms < 0.0 {
                return Err("--max-latency-ms must be a finite, non-negative number".into());
            }
            let database_path = database_path()?;
            if !database_path.exists() {
                return Err(
                    format!("WAL database does not exist: {}", database_path.display()).into(),
                );
            }
            let store = WalStore::open(&database_path)?;
            if !store
                .list_runs()?
                .iter()
                .any(|run| run.run_id.as_str() == baseline)
            {
                return Err(
                    format!("baseline run was not found in the local WAL: {baseline}").into(),
                );
            }
            let baseline_events = store.get_run_events(&baseline)?;
            let existing_runs: HashSet<String> = store
                .list_runs()?
                .into_iter()
                .map(|run| run.run_id.0)
                .collect();
            let (program, arguments) = parse_command(&cmd)?;
            let mut child = Command::new(&program);
            child
                .args(arguments)
                .env("REWIND_MODE", "REPLAY")
                .env("REWIND_RUN_ID", &baseline)
                .env("REWIND_AI_DB", &database_path)
                .env_remove("REWIND_FORK_STEP")
                .env_remove("REWIND_OVERRIDE");
            let _shim = add_python_shim(&mut child, OsStr::new(&program))?;
            let child_status = child.status()?;
            let new_run_ids: Vec<String> = store
                .list_runs()?
                .into_iter()
                .map(|run| run.run_id.0)
                .filter(|run_id| !existing_runs.contains(run_id))
                .collect();
            let mut replay_events = Vec::new();
            for run_id in &new_run_ids {
                replay_events.extend(store.get_run_events(run_id)?);
            }
            let guardrail_violations = replay_events
                .iter()
                .filter(|event| event.kind == StepKind::GuardrailBlock)
                .count();
            let replay_latency_us = replay_events
                .iter()
                .map(|event| event.latency_us)
                .fold(0_u64, u64::saturating_add);

            let mut checks = vec![
                CiCheck::new(
                    "Command",
                    child_status.success(),
                    status_description(child_status),
                ),
                CiCheck::new(
                    "Replay trace",
                    !new_run_ids.is_empty(),
                    format!("{} recorded run(s)", new_run_ids.len()),
                ),
                CiCheck::new(
                    "Guardrail violations",
                    guardrail_violations == 0,
                    format!("{guardrail_violations} detected"),
                ),
            ];
            if strict_tools {
                let expected_tools = tool_trajectory(&baseline_events);
                let actual_tools = tool_trajectory(&replay_events);
                checks.push(CiCheck::new(
                    "Strict tools",
                    expected_tools == actual_tools,
                    format!(
                        "{} baseline / {} replayed tool call(s)",
                        expected_tools.len(),
                        actual_tools.len()
                    ),
                ));
            }
            let replay_latency_ms = replay_latency_us as f64 / 1_000.0;
            checks.push(CiCheck::new(
                "Replay overhead",
                replay_latency_ms <= maximum_latency_ms,
                format!("{replay_latency_ms:.3} ms / {maximum_latency_ms:.3} ms maximum"),
            ));

            let passed = checks.iter().all(|check| check.passed);
            print_ci_summary(&checks, passed);
            return Ok(Some(if passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }));
        }
        Commands::Mcp {
            replay,
            override_step,
            command,
        } => {
            let parsed_override = override_step
                .map(|values| {
                    let step = values[0].parse::<u64>()?;
                    let payload = parse_override_json(&values[1])?;
                    Ok::<_, Box<dyn Error>>((step, payload))
                })
                .transpose()?;
            let status = mcp::run(
                database_path()?,
                replay.as_deref(),
                parsed_override,
                command,
            )?;
            return Ok(Some(status));
        }
        Commands::ExportPytest { run_id, out } => {
            let store = open_store()?;
            let events = store.get_run_events(&run_id)?;
            if events.is_empty() {
                return Err(format!("run has no recorded events: {run_id}").into());
            }
            let output_path = out.unwrap_or_else(|| {
                std::path::PathBuf::from(format!("tests/test_rewind_{run_id}.py"))
            });
            export_pytest::write(&output_path, &run_id, &events)?;
            eprintln!(
                "Exported {} recorded step(s) to {}",
                events.len(),
                output_path.display()
            );
        }
    }
    Ok(None)
}

#[derive(Debug)]
struct CiCheck {
    name: &'static str,
    passed: bool,
    details: String,
}

impl CiCheck {
    fn new(name: &'static str, passed: bool, details: String) -> Self {
        Self {
            name,
            passed,
            details,
        }
    }
}

fn print_ci_summary(checks: &[CiCheck], passed: bool) {
    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL)
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(vec!["Check", "Result", "Details"]);
    for check in checks {
        table.add_row(vec![
            Cell::new(check.name),
            Cell::new(if check.passed { "PASS" } else { "FAIL" }).fg(if check.passed {
                Color::Green
            } else {
                Color::Red
            }),
            Cell::new(&check.details),
        ]);
    }
    println!("{table}");
    println!(
        "{}",
        if passed {
            "CI PASS".green().bold()
        } else {
            "CI REGRESSION".red().bold()
        }
    );
}

fn tool_trajectory(events: &[TraceEvent]) -> Vec<(String, String)> {
    events
        .iter()
        .filter(|event| event.kind == StepKind::ToolCall)
        .map(|event| (event.step_hash.0.clone(), event.payload_json.clone()))
        .collect()
}

fn status_description(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("child exited with code {code}"),
        None => "child terminated without an exit code".to_owned(),
    }
}

fn status_exit_code(status: ExitStatus) -> ExitCode {
    status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map(ExitCode::from)
        .unwrap_or(ExitCode::FAILURE)
}

fn is_python_executable(program: &OsStr) -> bool {
    let raw = program.to_string_lossy();
    let executable = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw.as_ref())
        .to_ascii_lowercase();
    let executable = executable.strip_suffix(".exe").unwrap_or(&executable);
    if executable == "py" {
        return true;
    }
    let Some(suffix) = executable.strip_prefix("python") else {
        return false;
    };
    suffix.is_empty()
        || suffix
            .chars()
            .all(|character| character.is_ascii_digit() || character == '.')
}

fn add_python_shim(command: &mut Command, program: &OsStr) -> io::Result<Option<PythonShim>> {
    if !is_python_executable(program) {
        return Ok(None);
    }
    let shim = PythonShim::new()?;
    let mut paths = vec![shim.directory.clone()];
    if let Some(existing) = env::var_os("PYTHONPATH") {
        paths.extend(env::split_paths(&existing));
    }
    let python_path = env::join_paths(paths).map_err(io::Error::other)?;
    command.env("PYTHONPATH", python_path);
    Ok(Some(shim))
}

struct PythonShim {
    directory: std::path::PathBuf,
    file: std::path::PathBuf,
}

impl PythonShim {
    fn new() -> io::Result<Self> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let directory = env::temp_dir().join(format!(
            "rewind-sitecustomize-{}-{timestamp}",
            std::process::id()
        ));
        std::fs::create_dir(&directory)?;
        let file = directory.join("sitecustomize.py");
        if let Err(error) = std::fs::write(&file, include_str!("../sitecustomize.py")) {
            let _ = std::fs::remove_dir(&directory);
            return Err(error);
        }
        Ok(Self { directory, file })
    }
}

impl Drop for PythonShim {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_dir(&self.directory);
    }
}

fn parse_override_json(value: &str) -> Result<serde_json::Value, RewindError> {
    serde_json::from_str(value).map_err(|error| RewindError::InvalidOverride(error.to_string()))
}

fn record_replay_audit(
    database_path: &Path,
    run_id: &str,
    fork_step: u64,
    program: &str,
    arguments: &[String],
) -> io::Result<()> {
    let audit_path = database_path.with_extension("audit.jsonl");
    let mut audit_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(audit_path)?;
    let timestamp_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let entry = serde_json::json!({
        "timestamp_ns": timestamp_ns.to_string(),
        "action": "replay_command_started",
        "run_id": run_id,
        "fork_step": fork_step,
        "program": program,
        "arguments": arguments,
    });
    serde_json::to_writer(&mut audit_file, &entry).map_err(io::Error::other)?;
    audit_file.write_all(b"\n")?;
    audit_file.flush()
}

fn open_store() -> Result<WalStore, Box<dyn Error>> {
    Ok(WalStore::open(database_path()?)?)
}

fn database_path() -> Result<std::path::PathBuf, std::io::Error> {
    match env::var_os("REWIND_AI_DB") {
        Some(path) => Ok(std::path::PathBuf::from(path)),
        None => Ok(env::current_dir()?.join("rewind-ai.db")),
    }
}

fn parse_command(command: &str) -> Result<(String, Vec<String>), String> {
    if command
        .chars()
        .any(|character| ";|&`$()<>".contains(character) || character.is_control())
    {
        return Err(
            "--cmd must not contain shell operators, substitutions, or control characters"
                .to_owned(),
        );
    }

    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut quote = None;
    let mut token_started = false;
    let mut characters = command.chars().peekable();
    while let Some(character) = characters.next() {
        match (quote, character) {
            (Some(current_quote), value) if value == current_quote => quote = None,
            (Some(_), '\\') if quote == Some('"') => {
                if characters
                    .peek()
                    .is_some_and(|next| matches!(*next, '"' | '\\'))
                {
                    token.push(characters.next().unwrap());
                } else {
                    token.push('\\');
                }
            }
            (Some(_), value) => token.push(value),
            (None, '\'' | '"') => {
                quote = Some(character);
                token_started = true;
            }
            (None, '\\') => {
                if characters
                    .peek()
                    .is_some_and(|next| next.is_whitespace() || matches!(*next, '\'' | '"' | '\\'))
                {
                    token.push(characters.next().unwrap());
                } else {
                    token.push('\\');
                }
                token_started = true;
            }
            (None, value) if value.is_whitespace() => {
                if token_started {
                    tokens.push(std::mem::take(&mut token));
                    token_started = false;
                }
            }
            (None, value) => {
                token.push(value);
                token_started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("--cmd contains an unterminated quoted argument".to_owned());
    }
    if token_started {
        tokens.push(token);
    }
    if tokens.is_empty() || tokens[0].is_empty() {
        return Err("--cmd must contain an executable".to_owned());
    }
    let mut tokens = tokens.into_iter();
    let Some(program) = tokens.next() else {
        return Err("--cmd must contain an executable".to_owned());
    };
    Ok((program, tokens.collect()))
}

fn print_events(events: &[TraceEvent], run_id: &str) {
    println!("{} {}", "Run".bold().cyan(), run_id);
    if events.is_empty() {
        println!("{}", "(no recorded steps)".dimmed());
        return;
    }

    for (position, event) in events.iter().enumerate() {
        let branch = if position + 1 == events.len() {
            "`--"
        } else {
            "|--"
        };
        let payload = truncate(&event.payload_json, 120);
        let kind = format!("{:?}", event.kind).cyan();
        println!(
            "{branch} step {:>4}  {}  {} us  hash {}",
            event.step_index.0,
            kind,
            event.latency_us,
            event.step_hash.0.dimmed()
        );
        println!(
            "{}{}",
            if position + 1 == events.len() {
                "    "
            } else {
                "|   "
            },
            payload.dimmed()
        );
    }
}

fn truncate(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let shortened: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{shortened}...")
    } else {
        shortened
    }
}

fn format_latency(microseconds: u64) -> String {
    if microseconds >= 1_000 {
        format!("{:.2} ms", microseconds as f64 / 1_000.0)
    } else {
        format!("{microseconds} us")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        format_latency, is_python_executable, parse_command, parse_override_json,
        record_replay_audit, truncate,
    };
    use std::ffi::OsStr;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn truncation_respects_unicode_character_boundaries() {
        assert_eq!(truncate("abcde", 3), "abc...");
        assert_eq!(truncate("aé日z", 3), "aé日...");
        assert_eq!(truncate("short", 10), "short");
    }

    #[test]
    fn latency_uses_readable_units() {
        assert_eq!(format_latency(999), "999 us");
        assert_eq!(format_latency(1_250), "1.25 ms");
    }

    #[test]
    fn python_detection_handles_common_executable_names_and_paths() {
        assert!(is_python_executable(OsStr::new("python")));
        assert!(is_python_executable(OsStr::new("python3.12")));
        assert!(is_python_executable(OsStr::new(r"C:\Python\python.exe")));
        assert!(is_python_executable(OsStr::new("py.exe")));
        assert!(!is_python_executable(OsStr::new("python-agent")));
        assert!(!is_python_executable(OsStr::new("node")));
    }

    #[test]
    fn command_parser_preserves_quoted_arguments_without_shell_interpretation() {
        assert_eq!(
            parse_command(r#"python "examples/my agent.py" --name 'Ada Lovelace'"#).unwrap(),
            (
                "python".to_owned(),
                vec![
                    "examples/my agent.py".to_owned(),
                    "--name".to_owned(),
                    "Ada Lovelace".to_owned()
                ]
            )
        );
        assert!(parse_command("python agent.py; whoami").is_err());
        assert!(parse_command("python $(whoami)").is_err());
        assert!(parse_command("python agent.py && echo done").is_err());
        assert!(parse_command(r#"python "unterminated"#).is_err());
    }

    #[test]
    fn malformed_override_returns_a_friendly_error() {
        let error = parse_override_json(r#"{"invalid":"#).unwrap_err();
        assert!(error.to_string().starts_with("invalid --override JSON:"));
    }

    #[test]
    fn replay_command_is_written_to_local_jsonl_audit_log() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let database_path = std::env::temp_dir().join(format!("rewind-audit-{unique}.sqlite3"));
        let audit_path = database_path.with_extension("audit.jsonl");
        record_replay_audit(
            &database_path,
            "run-123",
            7,
            "python",
            &["agent.py".to_owned(), "argument".to_owned()],
        )
        .unwrap();

        let contents = fs::read_to_string(&audit_path).unwrap();
        let entry: serde_json::Value = serde_json::from_str(contents.trim()).unwrap();
        assert_eq!(entry["action"], "replay_command_started");
        assert_eq!(entry["run_id"], "run-123");
        assert_eq!(entry["fork_step"], 7);
        assert_eq!(entry["program"], "python");
        assert_eq!(entry["arguments"][0], "agent.py");
        fs::remove_file(audit_path).unwrap();
    }
}
