use clap::{Parser, Subcommand};
use colored::Colorize;
use comfy_table::{presets::UTF8_FULL, Attribute, Cell, Color, ContentArrangement, Table};
use rewind_core::models::TraceEvent;
use rewind_core::wal::WalStore;
use std::env;
use std::error::Error;
use std::process::{Command, ExitCode};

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
            serde_json::from_str::<serde_json::Value>(&override_json).map_err(|error| {
                format!("--override must be valid JSON ({error}); received {override_json:?}")
            })?;
            let database_path = database_path()?;
            if !database_path.exists() {
                return Err(
                    format!("WAL database does not exist: {}", database_path.display()).into(),
                );
            }

            let (program, arguments) = parse_command(&cmd)?;
            let status = Command::new(program)
                .args(arguments)
                .env("REWIND_MODE", "REPLAY")
                .env("REWIND_RUN_ID", run_id)
                .env("REWIND_FORK_STEP", fork_step.to_string())
                .env("REWIND_OVERRIDE", override_json)
                .env("REWIND_AI_DB", database_path)
                .status()?;
            let exit_code = status
                .code()
                .and_then(|code| u8::try_from(code).ok())
                .map(ExitCode::from)
                .unwrap_or(ExitCode::FAILURE);
            return Ok(Some(exit_code));
        }
    }
    Ok(None)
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
    let program = tokens.next().expect("non-empty token list was checked");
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
    use super::{format_latency, parse_command, truncate};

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
}
