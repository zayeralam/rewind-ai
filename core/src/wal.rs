use crate::models::{RewindError, RunId, RunSummary, StepIndex, StepKind, TraceEvent};
use crossbeam_channel::{bounded, unbounded, Receiver, Sender, TryRecvError};
use rusqlite::{params, Connection, Transaction};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const BATCH_SIZE: usize = 512;
const BATCH_DELAY: Duration = Duration::from_millis(2);

enum ControlMessage {
    Flush(Sender<Result<(), String>>),
    Shutdown,
}

pub struct WalStore {
    database_path: PathBuf,
    event_sender: Sender<TraceEvent>,
    control_sender: Sender<ControlMessage>,
    submission_lock: Mutex<()>,
    worker_failure: Arc<Mutex<Option<String>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl WalStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, RewindError> {
        let database_path = path.as_ref().to_path_buf();
        let connection = Connection::open(&database_path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS runs (
                run_id TEXT PRIMARY KEY NOT NULL,
                status TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS trace_events (
                run_id TEXT NOT NULL REFERENCES runs(run_id),
                step_index INTEGER NOT NULL,
                timestamp_ns INTEGER NOT NULL,
                step_hash TEXT NOT NULL,
                kind TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                latency_us INTEGER NOT NULL,
                cost_usd REAL NOT NULL,
                PRIMARY KEY (run_id, step_index)
            );
            CREATE INDEX IF NOT EXISTS trace_events_run_order
                ON trace_events (run_id, step_index);",
        )?;

        let (event_sender, event_receiver) = unbounded();
        let (control_sender, control_receiver) = unbounded();
        let worker_failure = Arc::new(Mutex::new(None));
        let thread_failure = Arc::clone(&worker_failure);
        let worker = thread::Builder::new()
            .name("rewind-wal-writer".to_owned())
            .spawn(move || {
                run_writer(connection, event_receiver, control_receiver, thread_failure);
            })
            .map_err(|error| RewindError::Worker(error.to_string()))?;

        Ok(Self {
            database_path,
            event_sender,
            control_sender,
            submission_lock: Mutex::new(()),
            worker_failure,
            worker: Mutex::new(Some(worker)),
        })
    }

    pub async fn append_async(&self, event: TraceEvent) -> Result<(), RewindError> {
        tokio::task::yield_now().await;
        self.append(event)
    }

    pub fn append(&self, event: TraceEvent) -> Result<(), RewindError> {
        let _submission = self
            .submission_lock
            .lock()
            .map_err(|_| RewindError::Synchronization)?;
        self.check_worker()?;
        self.event_sender
            .send(event)
            .map_err(|_| self.worker_error_or_closed())
    }

    pub fn flush(&self) -> Result<(), RewindError> {
        let _submission = self
            .submission_lock
            .lock()
            .map_err(|_| RewindError::Synchronization)?;
        self.check_worker()?;

        let (ack_sender, ack_receiver) = bounded(1);
        self.control_sender
            .send(ControlMessage::Flush(ack_sender))
            .map_err(|_| self.worker_error_or_closed())?;
        match ack_receiver.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(RewindError::Worker(message)),
            Err(_) => Err(self.worker_error_or_closed()),
        }
    }

    pub fn get_run_events(&self, run_id: &str) -> Result<Vec<TraceEvent>, RewindError> {
        self.flush()?;
        let connection = self.open_reader()?;
        let mut statement = connection.prepare(
            "SELECT run_id, step_index, timestamp_ns, step_hash, kind,
                    payload_json, latency_us, cost_usd
             FROM trace_events
             WHERE run_id = ?1
             ORDER BY step_index",
        )?;
        let rows = statement.query_map([run_id], decode_event)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_runs(&self) -> Result<Vec<RunSummary>, RewindError> {
        self.flush()?;
        let connection = self.open_reader()?;
        let mut statement = connection.prepare(
            "SELECT r.run_id,
                    COUNT(e.step_index),
                    COALESCE(SUM(e.latency_us), 0),
                    COALESCE(SUM(e.cost_usd), 0.0),
                    r.status
             FROM runs r
             LEFT JOIN trace_events e ON e.run_id = r.run_id
             GROUP BY r.run_id, r.status
             ORDER BY r.run_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(RunSummary {
                run_id: RunId(row.get(0)?),
                step_count: row.get(1)?,
                total_latency_us: row.get(2)?,
                total_cost_usd: row.get(3)?,
                status: row.get(4)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn open_reader(&self) -> Result<Connection, RewindError> {
        let connection = Connection::open(&self.database_path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        Ok(connection)
    }

    fn check_worker(&self) -> Result<(), RewindError> {
        let failure = self
            .worker_failure
            .lock()
            .map_err(|_| RewindError::Synchronization)?;
        match failure.as_ref() {
            Some(message) => Err(RewindError::Worker(message.clone())),
            None => Ok(()),
        }
    }

    fn worker_error_or_closed(&self) -> RewindError {
        match self.worker_failure.lock() {
            Ok(failure) => match failure.as_ref() {
                Some(message) => RewindError::Worker(message.clone()),
                None => RewindError::ChannelClosed,
            },
            Err(_) => RewindError::Synchronization,
        }
    }
}

impl Drop for WalStore {
    fn drop(&mut self) {
        let _ = self.control_sender.send(ControlMessage::Shutdown);
        if let Ok(worker) = self.worker.get_mut() {
            if let Some(handle) = worker.take() {
                let _ = handle.join();
            }
        }
    }
}

fn run_writer(
    mut connection: Connection,
    events: Receiver<TraceEvent>,
    controls: Receiver<ControlMessage>,
    failure: Arc<Mutex<Option<String>>>,
) {
    loop {
        crossbeam_channel::select! {
            recv(events) -> message => match message {
                Ok(first) => {
                    let mut batch = vec![first];
                    collect_batch(&events, &mut batch, BATCH_DELAY);
                    if let Err(error) = write_batch(&mut connection, &batch) {
                        record_failure(&failure, error.to_string());
                        return;
                    }
                }
                Err(_) => return,
            },
            recv(controls) -> message => match message {
                Ok(ControlMessage::Flush(acknowledgement)) => {
                    let result = flush_pending(&mut connection, &events);
                    if let Err(error) = &result {
                        record_failure(&failure, error.clone());
                    }
                    let _ = acknowledgement.send(result);
                    if failure_is_set(&failure) {
                        return;
                    }
                }
                Ok(ControlMessage::Shutdown) => {
                    if let Err(error) = flush_pending(&mut connection, &events) {
                        record_failure(&failure, error);
                    }
                    return;
                }
                Err(_) => {
                    if let Err(error) = flush_pending(&mut connection, &events) {
                        record_failure(&failure, error);
                    }
                    return;
                }
            }
        }
    }
}

fn collect_batch(receiver: &Receiver<TraceEvent>, batch: &mut Vec<TraceEvent>, delay: Duration) {
    if batch.len() < BATCH_SIZE {
        if let Ok(event) = receiver.recv_timeout(delay) {
            batch.push(event);
        }
    }
    while batch.len() < BATCH_SIZE {
        match receiver.try_recv() {
            Ok(event) => batch.push(event),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
        }
    }
}

fn flush_pending(
    connection: &mut Connection,
    receiver: &Receiver<TraceEvent>,
) -> Result<(), String> {
    loop {
        let mut batch = Vec::with_capacity(BATCH_SIZE);
        while batch.len() < BATCH_SIZE {
            match receiver.try_recv() {
                Ok(event) => batch.push(event),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        if batch.is_empty() {
            return Ok(());
        }
        write_batch(connection, &batch).map_err(|error| error.to_string())?;
    }
}

fn write_batch(connection: &mut Connection, events: &[TraceEvent]) -> Result<(), RewindError> {
    if events.is_empty() {
        return Ok(());
    }
    let transaction = connection.transaction()?;
    for event in events {
        insert_event(&transaction, event)?;
    }
    transaction.commit()?;
    Ok(())
}

fn insert_event(transaction: &Transaction<'_>, event: &TraceEvent) -> Result<(), RewindError> {
    if !event.cost_usd.is_finite() || event.cost_usd < 0.0 {
        return Err(RewindError::InvalidCost);
    }
    let _: serde_json::Value = serde_json::from_str(&event.payload_json)?;
    let step_index = sqlite_integer(event.step_index.0)?;
    let timestamp_ns = sqlite_integer(event.timestamp_ns)?;
    let latency_us = sqlite_integer(event.latency_us)?;
    let kind = serde_json::to_string(&event.kind)?;

    transaction.execute(
        "INSERT INTO runs (run_id, status)
         VALUES (?1, 'active')
         ON CONFLICT(run_id) DO NOTHING",
        [event.run_id.as_str()],
    )?;
    transaction.execute(
        "INSERT INTO trace_events (
            run_id, step_index, timestamp_ns, step_hash, kind,
            payload_json, latency_us, cost_usd
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            event.run_id.as_str(),
            step_index,
            timestamp_ns,
            event.step_hash.0,
            kind,
            event.payload_json,
            latency_us,
            event.cost_usd
        ],
    )?;
    if event.kind == StepKind::GuardrailBlock {
        transaction.execute(
            "UPDATE runs SET status = 'blocked' WHERE run_id = ?1",
            [event.run_id.as_str()],
        )?;
    }
    Ok(())
}

fn decode_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<TraceEvent> {
    let kind_json: String = row.get(4)?;
    let kind = serde_json::from_str(&kind_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(TraceEvent {
        run_id: RunId(row.get(0)?),
        step_index: StepIndex(row.get(1)?),
        timestamp_ns: row.get(2)?,
        step_hash: crate::models::StepHash(row.get(3)?),
        kind,
        payload_json: row.get(5)?,
        latency_us: row.get(6)?,
        cost_usd: row.get(7)?,
    })
}

fn sqlite_integer(value: u64) -> Result<i64, RewindError> {
    i64::try_from(value).map_err(|_| RewindError::IntegerOutOfRange { value })
}

fn record_failure(failure: &Mutex<Option<String>>, message: String) {
    match failure.lock() {
        Ok(mut state) => *state = Some(message),
        Err(poisoned) => *poisoned.into_inner() = Some(message),
    }
}

fn failure_is_set(failure: &Mutex<Option<String>>) -> bool {
    match failure.lock() {
        Ok(state) => state.is_some(),
        Err(poisoned) => poisoned.into_inner().is_some(),
    }
}
