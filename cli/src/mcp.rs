use rewind_core::guardrails::GuardrailPolicy;
use rewind_core::models::{RunId, StepHash, StepIndex, StepKind, TraceEvent};
use rewind_core::wal::WalStore;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

enum ProxyMessage {
    Input(io::Result<Option<Vec<u8>>>),
    Output(io::Result<Option<Vec<u8>>>),
}

struct PendingRequest {
    step_index: u64,
    step_hash: StepHash,
    started: Instant,
}

struct ReplayEntry {
    step_index: u64,
    request: Value,
    response: Option<Value>,
}

pub fn run(
    database_path: PathBuf,
    replay_run_id: Option<&str>,
    override_step: Option<(u64, Value)>,
    command: Vec<OsString>,
) -> Result<ExitCode, Box<dyn Error>> {
    if command.is_empty() {
        return Err("rewind mcp requires a server command after `--`".into());
    }
    let store = WalStore::open(&database_path)?;
    if let Some(run_id) = replay_run_id {
        let events = store.get_run_events(run_id)?;
        if events.is_empty() {
            return Err(format!("MCP replay run was not found or has no events: {run_id}").into());
        }
        let entries = replay_entries(events);
        serve_replay(entries, override_step)?;
        return Ok(ExitCode::SUCCESS);
    }

    let run_id = RunId::new();
    eprintln!("[rewind-ai] Recording MCP session: {}", run_id.as_str());
    let mut command_parts = command.into_iter();
    let program = command_parts.next().expect("checked non-empty command");
    let mut child = Command::new(program);
    child
        .args(command_parts)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = child.spawn()?;
    let mut child_stdin = Some(child.stdin.take().expect("piped child stdin"));
    let child_stdout = child.stdout.take().expect("piped child stdout");
    let mut child_stderr = child.stderr.take().expect("piped child stderr");
    let stderr_thread = thread::spawn(move || {
        let _ = io::copy(&mut child_stderr, &mut io::stderr().lock());
    });

    let (sender, receiver) = mpsc::channel();
    let input_sender = sender.clone();
    thread::spawn(move || {
        let mut reader = BufReader::new(io::stdin().lock());
        loop {
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => {
                    let _ = input_sender.send(ProxyMessage::Input(Ok(None)));
                    break;
                }
                Ok(_) => {
                    if input_sender
                        .send(ProxyMessage::Input(Ok(Some(line))))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(error) => {
                    let _ = input_sender.send(ProxyMessage::Input(Err(error)));
                    break;
                }
            }
        }
    });
    let output_sender = sender;
    thread::spawn(move || {
        let mut reader = BufReader::new(child_stdout);
        loop {
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => {
                    let _ = output_sender.send(ProxyMessage::Output(Ok(None)));
                    break;
                }
                Ok(_) => {
                    if output_sender
                        .send(ProxyMessage::Output(Ok(Some(line))))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(error) => {
                    let _ = output_sender.send(ProxyMessage::Output(Err(error)));
                    break;
                }
            }
        }
    });

    let policy = GuardrailPolicy::default();
    let mut next_step_index = 0_u64;
    let mut pending = HashMap::<String, PendingRequest>::new();
    let mut input_done = false;
    let mut output_done = false;
    let stdout = io::stdout();
    let mut stdout = stdout.lock();
    while !output_done && !(input_done && output_done) {
        match receiver.recv()? {
            ProxyMessage::Input(Ok(Some(line))) => {
                let message = parse_line(&line);
                let Some(message) = message else {
                    if let Some(stdin) = child_stdin.as_mut() {
                        stdin.write_all(&line)?;
                        stdin.flush()?;
                    }
                    continue;
                };
                let messages = message.as_array().cloned().unwrap_or_else(|| vec![message]);
                for request in messages {
                    let request_json = serde_json::to_string(&request)?;
                    let request_hash = StepHash::from_payload(request_json.as_bytes());
                    let request_step = next_step_index;
                    next_step_index = next_step_index.saturating_add(1);
                    record_event(
                        &store,
                        &run_id,
                        request_step,
                        request_hash.clone(),
                        StepKind::ToolCall,
                        serde_json::json!({
                            "protocol": "mcp",
                            "request": request,
                        }),
                        0,
                    )?;

                    if let Some((tool_name, arguments)) = mcp_tool_call(&request) {
                        if let Err(error) = policy.evaluate_mcp_tool_call(&tool_name, &arguments) {
                            let response = rpc_error(
                                request.get("id"),
                                -32000,
                                &format!("Guardrail blocked tool call: {error}"),
                            );
                            let response_step = next_step_index;
                            next_step_index = next_step_index.saturating_add(1);
                            record_event(
                                &store,
                                &run_id,
                                response_step,
                                request_hash.clone(),
                                StepKind::GuardrailBlock,
                                serde_json::json!({
                                    "protocol": "mcp",
                                    "request_step": request_step,
                                    "reason": error.to_string(),
                                }),
                                0,
                            )?;
                            if let Some(id) = request.get("id") {
                                write_json_line(&mut stdout, &response)?;
                                let result_step = next_step_index;
                                next_step_index = next_step_index.saturating_add(1);
                                record_event(
                                    &store,
                                    &run_id,
                                    result_step,
                                    request_hash,
                                    StepKind::ToolResult,
                                    serde_json::json!({
                                        "protocol": "mcp",
                                        "request_step": request_step,
                                        "request_id": id,
                                        "response": response,
                                    }),
                                    0,
                                )?;
                            }
                            continue;
                        }
                    }

                    if let Some(id) = request.get("id") {
                        pending.insert(
                            json_key(id),
                            PendingRequest {
                                step_index: request_step,
                                step_hash: request_hash,
                                started: Instant::now(),
                            },
                        );
                    }
                    if let Some(stdin) = child_stdin.as_mut() {
                        stdin.write_all(request_json.as_bytes())?;
                        stdin.write_all(b"\n")?;
                        stdin.flush()?;
                    }
                }
            }
            ProxyMessage::Input(Ok(None)) => {
                input_done = true;
                drop(child_stdin.take());
            }
            ProxyMessage::Input(Err(error)) => return Err(error.into()),
            ProxyMessage::Output(Ok(Some(line))) => {
                if let Some(response) = parse_line(&line) {
                    if let Some(id) = response.get("id") {
                        if let Some(request) = pending.remove(&json_key(id)) {
                            let latency_us = request
                                .started
                                .elapsed()
                                .as_micros()
                                .min(u128::from(u64::MAX))
                                as u64;
                            let response_step = next_step_index;
                            next_step_index = next_step_index.saturating_add(1);
                            record_event(
                                &store,
                                &run_id,
                                response_step,
                                request.step_hash,
                                StepKind::ToolResult,
                                serde_json::json!({
                                    "protocol": "mcp",
                                    "request_step": request.step_index,
                                    "request_id": id,
                                    "response": response,
                                }),
                                latency_us,
                            )?;
                        }
                    }
                }
                stdout.write_all(&line)?;
                if !line.ends_with(b"\n") {
                    stdout.write_all(b"\n")?;
                }
                stdout.flush()?;
            }
            ProxyMessage::Output(Ok(None)) => output_done = true,
            ProxyMessage::Output(Err(error)) => return Err(error.into()),
        }
    }
    drop(child_stdin);
    let status = child.wait()?;
    let _ = stderr_thread.join();
    store.flush()?;
    Ok(status_exit_code(status))
}

fn serve_replay(
    entries: Vec<ReplayEntry>,
    override_step: Option<(u64, Value)>,
) -> Result<(), Box<dyn Error>> {
    let mut by_request = HashMap::<String, VecDeque<usize>>::new();
    for (position, entry) in entries.iter().enumerate() {
        by_request
            .entry(request_fingerprint(&entry.request))
            .or_default()
            .push_back(position);
    }
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        let Some(message) = serde_json::from_str::<Value>(&line).ok() else {
            continue;
        };
        let requests = message.as_array().cloned().unwrap_or_else(|| vec![message]);
        for request in requests {
            let Some(id) = request.get("id") else {
                continue;
            };
            let position = by_request
                .get_mut(&request_fingerprint(&request))
                .and_then(VecDeque::pop_front);
            let Some(position) = position else {
                write_json_line(
                    &mut stdout,
                    &rpc_error(Some(id), -32001, "No matching recorded MCP response"),
                )?;
                continue;
            };
            let entry = &entries[position];
            let Some(mut response) = entry.response.clone() else {
                write_json_line(
                    &mut stdout,
                    &rpc_error(Some(id), -32001, "Recorded MCP request has no response"),
                )?;
                continue;
            };
            if override_step
                .as_ref()
                .is_some_and(|(step, _)| *step == entry.step_index)
            {
                if let Some((_, replacement)) = &override_step {
                    response["result"] = replacement.clone();
                    response
                        .as_object_mut()
                        .map(|object| object.remove("error"));
                }
            }
            if let Some(object) = response.as_object_mut() {
                object.insert("id".to_owned(), id.clone());
            }
            write_json_line(&mut stdout, &response)?;
        }
    }
    Ok(())
}

fn replay_entries(events: Vec<TraceEvent>) -> Vec<ReplayEntry> {
    let responses: HashMap<u64, Value> = events
        .iter()
        .filter(|event| event.kind == StepKind::ToolResult)
        .filter_map(|event| {
            let payload: Value = serde_json::from_str(&event.payload_json).ok()?;
            if payload.get("protocol")?.as_str()? != "mcp" {
                return None;
            }
            Some((
                payload.get("request_step")?.as_u64()?,
                payload.get("response")?.clone(),
            ))
        })
        .collect();
    events
        .into_iter()
        .filter(|event| event.kind == StepKind::ToolCall)
        .filter_map(|event| {
            let payload: Value = serde_json::from_str(&event.payload_json).ok()?;
            if payload.get("protocol")?.as_str()? != "mcp" {
                return None;
            }
            Some(ReplayEntry {
                step_index: event.step_index.0,
                request: payload.get("request")?.clone(),
                response: responses.get(&event.step_index.0).cloned(),
            })
        })
        .collect()
}

fn mcp_tool_call(request: &Value) -> Option<(String, String)> {
    if request.get("method")?.as_str()? != "tools/call" {
        return None;
    }
    let params = request.get("params")?;
    let name = params.get("name")?.as_str()?.to_owned();
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    Some((name, serde_json::to_string(&arguments).ok()?))
}

fn request_fingerprint(request: &Value) -> String {
    serde_json::to_string(&serde_json::json!({
        "method": request.get("method"),
        "params": request.get("params"),
    }))
    .unwrap_or_default()
}

fn rpc_error(id: Option<&Value>, code: i64, message: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id.cloned().unwrap_or(Value::Null),
        "error": { "code": code, "message": message },
    })
}

fn parse_line(line: &[u8]) -> Option<Value> {
    let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    serde_json::from_slice(trimmed).ok()
}

fn json_key(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn write_json_line(writer: &mut impl Write, value: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, value).map_err(io::Error::other)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn record_event(
    store: &WalStore,
    run_id: &RunId,
    step_index: u64,
    step_hash: StepHash,
    kind: StepKind,
    payload: Value,
    latency_us: u64,
) -> Result<(), Box<dyn Error>> {
    let timestamp_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_nanos()
        .try_into()?;
    store.append(TraceEvent {
        run_id: run_id.clone(),
        step_index: StepIndex(step_index),
        timestamp_ns,
        step_hash,
        kind,
        payload_json: serde_json::to_string(&payload)?,
        latency_us,
        cost_usd: 0.0,
    })?;
    Ok(())
}

fn status_exit_code(status: ExitStatus) -> ExitCode {
    status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map(ExitCode::from)
        .unwrap_or(ExitCode::FAILURE)
}
