use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::config::{ensure_private_dir, Ctx};
use crate::error::LumenError;

pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const ABORT_GRACE: Duration = Duration::from_millis(150);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(200);
const TERMINATE_WAIT: Duration = Duration::from_secs(1);
const KILL_WAIT: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const ASSISTANT_SUMMARY_CHARS: usize = 300;

pub type EventCallback = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug)]
pub enum FrameError {
    InvalidUtf8,
    Io(io::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::InvalidUtf8 => f.write_str("record is not valid UTF-8"),
            FrameError::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for FrameError {}

pub fn read_jsonl_line<R: BufRead>(reader: &mut R) -> Result<Option<String>, FrameError> {
    let mut bytes = Vec::new();
    let count = reader
        .read_until(b'\n', &mut bytes)
        .map_err(FrameError::Io)?;
    if count == 0 {
        return Ok(None);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    match String::from_utf8(bytes) {
        Ok(line) => Ok(Some(line)),
        Err(_) => Err(FrameError::InvalidUtf8),
    }
}

pub fn write_jsonl_line<W: Write>(writer: &mut W, line: &str) -> Result<(), LumenError> {
    let line = strip_line_ending(line);
    if line.contains('\n') || line.contains('\r') {
        return Err(LumenError::Runtime(
            "JSONL record must be on one line".to_string(),
        ));
    }
    writer
        .write_all(line.as_bytes())
        .and_then(|_| writer.write_all(b"\n"))
        .and_then(|_| writer.flush())
        .map_err(|e| LumenError::Runtime(format!("could not write JSONL record: {e}")))
}

#[cfg(test)]
pub fn write_jsonl<W: Write>(writer: &mut W, value: &Value) -> Result<(), LumenError> {
    let line = serde_json::to_string(value)
        .map_err(|e| LumenError::Runtime(format!("could not encode JSON record: {e}")))?;
    write_jsonl_line(writer, &line)
}

fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Clone)]
pub struct RunLog {
    file: Arc<Mutex<File>>,
}

impl RunLog {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LumenError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    LumenError::Runtime(format!(
                        "could not create run log directory '{}': {e}",
                        parent.display()
                    ))
                })?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| {
                LumenError::Runtime(format!("could not open run log '{}': {e}", path.display()))
            })?;
        Ok(Self {
            file: Arc::new(Mutex::new(file)),
        })
    }

    pub fn log(&self, message: &str) {
        if message.is_empty() {
            self.append_line("");
            return;
        }
        for line in message.lines() {
            self.append_line(line);
        }
    }

    pub fn phase(&self, phase: &str) {
        self.log(&format!("phase={phase}"));
    }

    pub fn command(&self, command: &str, exit_code: i32) {
        self.log(&format!("command={command} exit_code={exit_code}"));
    }

    pub fn decision(&self, message: &str) {
        self.log(&format!("decision={message}"));
    }

    pub fn nudge(&self, author: &str, text: &str) {
        let escaped = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
        self.log(&format!("nudge author={author} text={escaped}"));
    }

    pub fn tool_start(&self, tool: &str, args: &Value) {
        let rendered = serde_json::to_string(args).unwrap_or_else(|_| "null".to_string());
        self.log(&format!("tool={tool} args={rendered}"));
    }

    pub fn assistant_summary(&self, text: &str) {
        self.log(&format!("assistant={}", summarize(text)));
    }

    fn append_line(&self, line: &str) {
        let rendered = format!("{}\t{line}\n", unix_now());
        if let Ok(mut file) = self.file.lock() {
            let _ = file.write_all(rendered.as_bytes());
            let _ = file.flush();
        }
        let mut stderr = io::stderr().lock();
        let _ = stderr.write_all(rendered.as_bytes());
        let _ = stderr.flush();
    }
}

fn summarize(text: &str) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= ASSISTANT_SUMMARY_CHARS {
        return compact;
    }
    let mut out: String = compact.chars().take(ASSISTANT_SUMMARY_CHARS).collect();
    out.push_str("...");
    out
}

#[derive(Clone)]
pub struct AgentWriter {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
}

impl AgentWriter {
    fn new(stdin: ChildStdin) -> Self {
        Self {
            stdin: Arc::new(Mutex::new(Some(stdin))),
        }
    }

    pub fn write_value(&self, value: &Value) -> Result<(), LumenError> {
        let line = serde_json::to_string(value)
            .map_err(|e| LumenError::Runtime(format!("could not encode Pi command: {e}")))?;
        self.write_line(&line)
    }

    pub fn write_line(&self, line: &str) -> Result<(), LumenError> {
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| LumenError::Runtime("Pi command writer lock is poisoned".to_string()))?;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| LumenError::Runtime("Pi stdin is closed".to_string()))?;
        write_jsonl_line(stdin, line)
    }

    pub fn close(&self) {
        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    pub session_file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub summary: String,
    pub options: Vec<String>,
    pub recommended: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentResult {
    Done {
        summary: String,
        screenshots: Vec<String>,
    },
    Blocked {
        reason: String,
        question: Question,
    },
    NeedsSplit {
        reason: String,
        proposed_split: String,
    },
}

#[derive(Debug, Clone)]
pub struct AgentSessionConfig {
    pub run_id: i64,
    pub repo: String,
    pub issue: i64,
    pub agent_command: String,
    pub workdir: PathBuf,
    pub resume_session_id: Option<String>,
}

struct Shared {
    pending: Mutex<HashMap<String, mpsc::Sender<Value>>>,
    settled: Mutex<u64>,
    settled_cv: Condvar,
    exited: AtomicBool,
    next_id: AtomicU64,
}

impl Shared {
    fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            settled: Mutex::new(0),
            settled_cv: Condvar::new(),
            exited: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
        }
    }

    fn next_command_id(&self) -> String {
        format!("lumen-{}", self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    fn mark_exited(&self) {
        self.pending.lock().unwrap().clear();
        let _guard = self.settled.lock().unwrap();
        self.exited.store(true, Ordering::SeqCst);
        self.settled_cv.notify_all();
    }
}

pub struct AgentSession {
    shared: Arc<Shared>,
    writer: AgentWriter,
    child: Mutex<Option<Child>>,
    stdout_thread: Mutex<Option<JoinHandle<()>>>,
    stderr_thread: Mutex<Option<JoinHandle<()>>>,
    log: RunLog,
    info: SessionInfo,
}

enum WaitError {
    Timeout,
    Disconnected,
}

enum SettleOutcome {
    Settled,
    Timeout,
    Exited,
}

impl AgentSession {
    pub fn spawn(
        ctx: &Ctx,
        config: &AgentSessionConfig,
        log: RunLog,
        on_event: Option<EventCallback>,
    ) -> Result<Self, LumenError> {
        ctx.ensure_run_dir(config.run_id)?;
        let session_dir = ctx.session_dir(config.run_id);
        ensure_private_dir(&session_dir)?;

        let session_file = match config.resume_session_id.as_deref() {
            Some(id) if !id.is_empty() => find_session_file(&session_dir, id)?,
            _ => None,
        };

        let mut command = Command::new(&config.agent_command);
        command
            .arg("--mode")
            .arg("rpc")
            .arg("--session-dir")
            .arg(&session_dir)
            .arg("--name")
            .arg(format!("{}-{}", config.repo, config.issue));
        if let Some(path) = &session_file {
            command.arg("--session").arg(path);
        }
        command
            .current_dir(&config.workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command.spawn().map_err(|e| {
            LumenError::Runtime(format!(
                "could not start agent '{}': {e}",
                config.agent_command
            ))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| LumenError::Runtime("agent stdin was not captured".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| LumenError::Runtime("agent stdout was not captured".to_string()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| LumenError::Runtime("agent stderr was not captured".to_string()))?;

        let writer = AgentWriter::new(stdin);
        let shared = Arc::new(Shared::new());

        let stdout_shared = Arc::clone(&shared);
        let stdout_log = log.clone();
        let stdout_thread = thread::spawn(move || {
            read_stdout_loop(stdout, stdout_shared, stdout_log, on_event);
        });

        let stderr_log = log.clone();
        let stderr_thread = thread::spawn(move || {
            read_stderr_loop(stderr, stderr_log);
        });

        let mut session = Self {
            shared,
            writer,
            child: Mutex::new(Some(child)),
            stdout_thread: Mutex::new(Some(stdout_thread)),
            stderr_thread: Mutex::new(Some(stderr_thread)),
            log,
            info: SessionInfo {
                session_id: String::new(),
                session_file: None,
            },
        };

        match session.get_state(DEFAULT_RPC_TIMEOUT) {
            Ok(info) => {
                session.info = info;
                Ok(session)
            }
            Err(err) => {
                let _ = session.shutdown();
                Err(err)
            }
        }
    }

    pub fn session_id(&self) -> &str {
        &self.info.session_id
    }

    #[cfg(test)]
    pub fn session_file(&self) -> Option<&str> {
        self.info.session_file.as_deref()
    }

    pub fn writer(&self) -> AgentWriter {
        self.writer.clone()
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.lock().unwrap().as_ref().map(Child::id)
    }

    pub fn get_state(&self, timeout: Duration) -> Result<SessionInfo, LumenError> {
        let deadline = Instant::now() + timeout;
        self.get_state_at(deadline)
    }

    fn get_state_at(&self, deadline: Instant) -> Result<SessionInfo, LumenError> {
        let response = self.call("get_state", json!({}), deadline)?;
        let response = require_success("get_state", response)?;
        let data = response
            .get("data")
            .and_then(Value::as_object)
            .ok_or_else(|| LumenError::Runtime("Pi get_state response has no data".to_string()))?;
        let session_id = data
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                LumenError::Runtime("Pi get_state response has no sessionId".to_string())
            })?
            .to_string();
        let session_file = data
            .get("sessionFile")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        Ok(SessionInfo {
            session_id,
            session_file,
        })
    }

    pub fn run_turn(&self, prompt: &str, timeout: Duration) -> Result<String, LumenError> {
        let deadline = Instant::now() + timeout;
        self.run_turn_at(prompt, deadline)
    }

    fn run_turn_at(&self, prompt: &str, deadline: Instant) -> Result<String, LumenError> {
        let settled_before = *self.shared.settled.lock().unwrap();
        let response = self.call("prompt", json!({ "message": prompt }), deadline)?;
        let response = require_success("prompt", response)?;
        let handled = response
            .get("data")
            .and_then(|d| d.get("disposition"))
            .and_then(Value::as_str)
            == Some("handled");
        if !handled {
            match self.wait_settled(settled_before, deadline) {
                SettleOutcome::Settled => {}
                SettleOutcome::Timeout => {
                    self.abort_and_terminate();
                    return Err(LumenError::Runtime(
                        "timed out waiting for Pi to settle".to_string(),
                    ));
                }
                SettleOutcome::Exited => {
                    return Err(LumenError::Runtime(
                        "Pi exited before agent_settled".to_string(),
                    ));
                }
            }
        }
        let text = self.get_last_assistant_text_at(deadline)?;
        self.log.assistant_summary(&text);
        Ok(text)
    }

    fn get_last_assistant_text_at(&self, deadline: Instant) -> Result<String, LumenError> {
        let response = self.call("get_last_assistant_text", json!({}), deadline)?;
        let response = require_success("get_last_assistant_text", response)?;
        match response.get("data").and_then(|d| d.get("text")) {
            Some(Value::String(text)) => Ok(text.clone()),
            Some(Value::Null) | None => Err(LumenError::Runtime(
                "Pi get_last_assistant_text response has no text".to_string(),
            )),
            Some(_) => Err(LumenError::Runtime(
                "Pi get_last_assistant_text text is not a string".to_string(),
            )),
        }
    }

    pub fn run_structured_turn(
        &self,
        prompt: &str,
        timeout: Duration,
    ) -> Result<AgentResult, LumenError> {
        let first_text = self.run_turn(prompt, timeout)?;
        let first_error = match parse_agent_result(&first_text) {
            Ok(result) => return Ok(result),
            Err(err) => err.message(),
        };
        self.log.decision(&format!(
            "invalid agent result: {first_error}; sending correction prompt"
        ));
        let correction = build_result_correction_prompt();
        let second_text = self.run_turn(&correction, timeout)?;
        match parse_agent_result(&second_text) {
            Ok(result) => Ok(result),
            Err(err) => {
                self.log
                    .decision(&format!("agent result still invalid: {}", err.message()));
                Ok(AgentResult::Blocked {
                    reason: "agent did not return a valid JSON result line".to_string(),
                    question: Question {
                        summary: "The agent did not return a valid JSON result. Should I retry the session?"
                            .to_string(),
                        options: vec!["Retry the session".to_string(), "Cancel".to_string()],
                        recommended: 0,
                    },
                })
            }
        }
    }

    fn abort_and_terminate(&self) {
        let record = json!({
            "type": "abort",
            "id": self.shared.next_command_id(),
        });
        let _ = self.writer.write_value(&record);
        if !self.wait_child_exit(ABORT_GRACE) {
            self.terminate_child();
        }
        self.writer.close();
        self.shared.mark_exited();
        let _ = self.join_threads();
    }

    pub fn shutdown(&self) -> Result<(), LumenError> {
        self.writer.close();
        if !self.wait_child_exit(SHUTDOWN_GRACE) {
            self.terminate_child();
        }
        self.shared.mark_exited();
        self.join_threads()
    }

    fn terminate_child(&self) {
        let pid = {
            let guard = self.child.lock().unwrap();
            guard.as_ref().map(Child::id)
        };
        let Some(pid) = pid else {
            return;
        };
        send_signal("-TERM", pid);
        if !self.wait_child_exit(TERMINATE_WAIT) {
            send_signal("-KILL", pid);
            let _ = self.wait_child_exit(KILL_WAIT);
        }
    }

    fn wait_child_exit(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.poll_child_exit() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            thread::sleep(POLL_INTERVAL.min(deadline - now));
        }
    }

    fn poll_child_exit(&self) -> bool {
        let mut guard = self.child.lock().unwrap();
        let Some(child) = guard.as_mut() else {
            return true;
        };
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => {
                *guard = None;
                true
            }
            Ok(None) => false,
        }
    }

    fn join_threads(&self) -> Result<(), LumenError> {
        let stdout_handle = self.stdout_thread.lock().unwrap().take();
        if let Some(handle) = stdout_handle {
            handle
                .join()
                .map_err(|_| LumenError::Runtime("Pi stdout reader thread panicked".to_string()))?;
        }
        let stderr_handle = self.stderr_thread.lock().unwrap().take();
        if let Some(handle) = stderr_handle {
            handle
                .join()
                .map_err(|_| LumenError::Runtime("Pi stderr reader thread panicked".to_string()))?;
        }
        Ok(())
    }

    fn call(&self, command: &str, fields: Value, deadline: Instant) -> Result<Value, LumenError> {
        if Instant::now() >= deadline {
            self.abort_and_terminate();
            return Err(LumenError::Runtime(format!(
                "timed out waiting for Pi {command} response"
            )));
        }
        let id = self.shared.next_command_id();
        let (sender, receiver) = mpsc::channel();
        self.shared
            .pending
            .lock()
            .unwrap()
            .insert(id.clone(), sender);

        let mut record = match fields {
            Value::Object(map) => Value::Object(map),
            _ => json!({}),
        };
        record["type"] = json!(command);
        record["id"] = json!(id);

        if let Err(err) = self.writer.write_value(&record) {
            self.shared.pending.lock().unwrap().remove(&id);
            return Err(LumenError::Runtime(format!(
                "could not write Pi {command} command: {}",
                err.message()
            )));
        }

        let result = self.wait_response(&receiver, deadline);
        self.shared.pending.lock().unwrap().remove(&id);
        match result {
            Ok(response) => Ok(response),
            Err(WaitError::Timeout) => {
                self.abort_and_terminate();
                Err(LumenError::Runtime(format!(
                    "timed out waiting for Pi {command} response"
                )))
            }
            Err(WaitError::Disconnected) => Err(LumenError::Runtime(format!(
                "Pi exited before responding to {command}"
            ))),
        }
    }

    fn wait_response(
        &self,
        receiver: &mpsc::Receiver<Value>,
        deadline: Instant,
    ) -> Result<Value, WaitError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining) {
            Ok(value) => Ok(value),
            Err(RecvTimeoutError::Timeout) => Err(WaitError::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(WaitError::Disconnected),
        }
    }

    fn wait_settled(&self, after: u64, deadline: Instant) -> SettleOutcome {
        let mut count = self.shared.settled.lock().unwrap();
        loop {
            if *count > after {
                return SettleOutcome::Settled;
            }
            if self.shared.exited.load(Ordering::SeqCst) {
                return SettleOutcome::Exited;
            }
            let now = Instant::now();
            if now >= deadline {
                return SettleOutcome::Timeout;
            }
            let (guard, _) = self
                .shared
                .settled_cv
                .wait_timeout(count, deadline - now)
                .unwrap();
            count = guard;
        }
    }
}

impl Drop for AgentSession {
    fn drop(&mut self) {
        self.writer.close();
        if self.poll_child_exit() {
            let _ = self.join_threads();
            return;
        }
        let _ = self.shutdown();
    }
}

fn require_success(command: &str, response: Value) -> Result<Value, LumenError> {
    if response.get("success").and_then(Value::as_bool) == Some(true) {
        return Ok(response);
    }
    let detail = response
        .get("error")
        .and_then(Value::as_str)
        .or_else(|| {
            response
                .get("data")
                .and_then(|d| d.get("error"))
                .and_then(Value::as_str)
        })
        .unwrap_or("unknown error");
    Err(LumenError::Runtime(format!(
        "Pi {command} failed: {detail}"
    )))
}

fn send_signal(signal: &str, pid: u32) {
    let _ = Command::new("kill")
        .arg(signal)
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn id_key(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn read_stdout_loop(
    stdout: impl Read,
    shared: Arc<Shared>,
    log: RunLog,
    on_event: Option<EventCallback>,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        match read_jsonl_line(&mut reader) {
            Ok(Some(line)) => {
                if line.is_empty() {
                    continue;
                }
                let record: Value = match serde_json::from_str(&line) {
                    Ok(value) => value,
                    Err(err) => {
                        log.log(&format!("invalid Pi JSON record: {err}"));
                        continue;
                    }
                };
                if let Some(callback) = &on_event {
                    callback(&line);
                }
                log_pi_event(&log, &record);
                if let Some(id) = record.get("id").and_then(id_key) {
                    let sender = shared.pending.lock().unwrap().remove(&id);
                    if let Some(sender) = sender {
                        let _ = sender.send(record);
                        continue;
                    }
                    if record.get("type").and_then(Value::as_str) == Some("response") {
                        continue;
                    }
                }
                if record.get("type").and_then(Value::as_str) == Some("agent_settled") {
                    let mut count = shared.settled.lock().unwrap();
                    *count += 1;
                    shared.settled_cv.notify_all();
                }
            }
            Ok(None) => break,
            Err(FrameError::InvalidUtf8) => {
                log.log("rejected Pi stdout record with invalid UTF-8");
            }
            Err(FrameError::Io(err)) => {
                log.log(&format!("Pi stdout read error: {err}"));
                break;
            }
        }
    }
    shared.mark_exited();
}

fn read_stderr_loop(stderr: impl Read, log: RunLog) {
    let mut reader = BufReader::new(stderr);
    loop {
        match read_jsonl_line(&mut reader) {
            Ok(Some(line)) => {
                if !line.is_empty() {
                    log.log(&format!("pi stderr: {line}"));
                }
            }
            Ok(None) => break,
            Err(FrameError::InvalidUtf8) => {
                log.log("pi stderr: invalid UTF-8 line");
            }
            Err(FrameError::Io(_)) => break,
        }
    }
}

fn log_pi_event(log: &RunLog, record: &Value) {
    let kind = record.get("type").and_then(Value::as_str).unwrap_or("");
    if !matches!(kind, "tool_execution_start" | "tool_start") {
        return;
    }
    let payload = record
        .get("data")
        .filter(|d| d.is_object())
        .unwrap_or(record);
    let tool = record
        .get("toolName")
        .or_else(|| record.get("tool"))
        .or_else(|| payload.get("toolName"))
        .or_else(|| payload.get("tool"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let args = record
        .get("args")
        .or_else(|| record.get("arguments"))
        .or_else(|| payload.get("args"))
        .or_else(|| payload.get("arguments"))
        .cloned()
        .unwrap_or(Value::Null);
    log.tool_start(tool, &args);
}

pub fn find_session_file(
    session_dir: &Path,
    session_id: &str,
) -> Result<Option<PathBuf>, LumenError> {
    if !session_dir.exists() {
        return Ok(None);
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(session_dir).map_err(|e| {
        LumenError::Runtime(format!(
            "could not read session directory '{}': {e}",
            session_dir.display()
        ))
    })? {
        entries.push(entry.map_err(|e| {
            LumenError::Runtime(format!(
                "could not read session directory '{}': {e}",
                session_dir.display()
            ))
        })?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| {
            LumenError::Runtime(format!(
                "could not inspect session path '{}': {e}",
                path.display()
            ))
        })?;
        if file_type.is_dir() {
            if let Some(found) = find_session_file(&path, session_id)? {
                return Ok(Some(found));
            }
        } else if file_type.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
            && session_header_matches(&path, session_id)
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn session_header_matches(path: &Path, session_id: &str) -> bool {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut reader = BufReader::new(file);
    let first = match read_jsonl_line(&mut reader) {
        Ok(Some(line)) => line,
        _ => return false,
    };
    let header: Value = match serde_json::from_str(&first) {
        Ok(value) => value,
        Err(_) => return false,
    };
    header.get("id").and_then(Value::as_str) == Some(session_id)
}

pub fn parse_agent_result(text: &str) -> Result<AgentResult, LumenError> {
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| LumenError::Runtime("agent result line is missing".to_string()))?;
    let value: Value = serde_json::from_str(line)
        .map_err(|e| LumenError::Runtime(format!("agent result is not valid JSON: {e}")))?;
    parse_agent_result_value(&value)
}

fn parse_agent_result_value(value: &Value) -> Result<AgentResult, LumenError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_result("result must be a JSON object"))?;
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_result("result has no string status"))?;
    match status {
        "done" => {
            let summary = required_non_empty(object, "summary", "done result has no summary")?;
            let screenshots = match object.get("screenshots") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) => {
                    let mut out = Vec::new();
                    for item in items {
                        let path =
                            item.as_str()
                                .filter(|s| !s.trim().is_empty())
                                .ok_or_else(|| {
                                    invalid_result("screenshots must contain non-empty strings")
                                })?;
                        out.push(path.to_string());
                    }
                    out
                }
                Some(_) => return Err(invalid_result("screenshots must be an array of strings")),
            };
            Ok(AgentResult::Done {
                summary: summary.to_string(),
                screenshots,
            })
        }
        "blocked" => {
            let reason = required_non_empty(object, "reason", "blocked result has no reason")?;
            let question_value = object
                .get("question")
                .ok_or_else(|| invalid_result("blocked result has no question"))?;
            let question = parse_question(question_value)?;
            Ok(AgentResult::Blocked {
                reason: reason.to_string(),
                question,
            })
        }
        "needs_split" => {
            let reason = required_non_empty(object, "reason", "needs_split result has no reason")?;
            let proposed_split = required_non_empty(
                object,
                "proposed_split",
                "needs_split result has no proposed_split",
            )?;
            Ok(AgentResult::NeedsSplit {
                reason: reason.to_string(),
                proposed_split: proposed_split.to_string(),
            })
        }
        other => Err(invalid_result(&format!("unknown result status '{other}'"))),
    }
}

fn parse_question(value: &Value) -> Result<Question, LumenError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_result("question must be a JSON object"))?;
    let summary = required_non_empty(object, "summary", "question has no summary")?;
    let options_value = object
        .get("options")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_result("question has no options array"))?;
    if options_value.is_empty() || options_value.len() > 4 {
        return Err(invalid_result("question must have 1 to 4 options"));
    }
    let mut options = Vec::new();
    for option in options_value {
        let option = option
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| invalid_result("question options must be non-empty strings"))?;
        options.push(option.to_string());
    }
    let recommended = object
        .get("recommended")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_result("question has no recommended index"))?;
    if recommended >= options.len() as u64 {
        return Err(invalid_result("question recommended index is out of range"));
    }
    Ok(Question {
        summary: summary.to_string(),
        options,
        recommended: recommended as usize,
    })
}

fn required_non_empty<'a>(
    object: &'a serde_json::Map<String, Value>,
    key: &str,
    error: &str,
) -> Result<&'a str, LumenError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid_result(error))
}

fn invalid_result(message: &str) -> LumenError {
    LumenError::Runtime(message.to_string())
}

pub fn build_implement_prompt(
    repo: &str,
    issue: i64,
    plan_path: impl AsRef<Path>,
    worktree: impl AsRef<Path>,
) -> String {
    format!(
        "You are the implementer for {repo} issue #{issue}.\n\
The issue is the full contract. Read the contract at {plan} and work in {worktree}.\n\
Implement only the stated behavior. Reuse existing repository patterns. Do not make architectural decisions, add dependencies, add modules, change public contracts, or change schema without an explicit issue decision.\n\
Read repository instruction files present in the worktree and follow them. Use TDD for new logic. Run every blocking shell command under `timeout`. Run the repository validation commands before committing. You may commit locally.\n\
The worker owns remote git, pull requests, labels, and merge. Do not push, do not open pull requests, and do not change labels.\n\
If the task needs a design decision or is too large for one PR, stop instead of guessing.\n\
Your final line must be one JSON object: {schema}",
        plan = plan_path.as_ref().display(),
        worktree = worktree.as_ref().display(),
        schema = result_protocol(),
    )
}

pub fn build_continuation_prompt(
    repo: &str,
    issue: i64,
    plan_path: impl AsRef<Path>,
    worktree: impl AsRef<Path>,
) -> String {
    format!(
        "Continue the same task for {repo} issue #{issue}. The contract is at {plan} and the worktree is {worktree}. Do not push or make new design decisions. Return the required JSON result line (done, blocked, or needs_split) as your final line.",
        plan = plan_path.as_ref().display(),
        worktree = worktree.as_ref().display(),
    )
}

pub fn build_fix_prompt(
    repo: &str,
    issue: i64,
    plan_path: impl AsRef<Path>,
    worktree: impl AsRef<Path>,
    findings: &str,
    scope_report: &str,
) -> String {
    format!(
        "You are fixing review findings for {repo} issue #{issue}.\n\
The issue is the full contract. Read the contract at {plan} and work in {worktree}.\n\
Findings:\n{findings}\n\
Scope report:\n{scope_report}\n\
Implement every finding. Reuse existing repository patterns. Do not make new design decisions. Use TDD for new logic. Run every blocking shell command under `timeout`. Run the repository validation commands and commit your changes locally. Do not push, open pull requests, or change labels.\n\
If a finding needs a design decision, stop instead of guessing.\n\
Your final line must be one JSON object: {schema}",
        plan = plan_path.as_ref().display(),
        worktree = worktree.as_ref().display(),
        schema = result_protocol(),
    )
}

pub fn build_conflict_prompt(
    repo: &str,
    issue: i64,
    plan_path: impl AsRef<Path>,
    worktree: impl AsRef<Path>,
    conflict_output: &str,
) -> String {
    format!(
        "You are resolving a rebase conflict for {repo} issue #{issue}.\n\
The issue is the full contract. Read the contract at {plan} and work in {worktree}.\n\
The rebase of the task branch onto the base branch stopped with:\n{conflict_output}\n\
Resolve every conflict marker, keeping the task changes coherent with the updated base and preserving the task contract. Run the repository validation commands under `timeout` after resolving. Stage the resolved files with `git add`, and do not run `git rebase --continue`, `git rebase --abort`, or `git commit`; the worker continues the rebase after you finish. Do not push, open pull requests, or change labels.\n\
If a conflict needs a design decision, stop instead of guessing.\n\
Your final line must be one JSON object: {schema}",
        plan = plan_path.as_ref().display(),
        worktree = worktree.as_ref().display(),
        schema = result_protocol(),
    )
}

pub fn build_result_correction_prompt() -> String {
    format!(
        "Return only the required JSON result line on the final line. Use one JSON object in one of these forms: {}. No other text is required.",
        result_protocol()
    )
}

fn result_protocol() -> &'static str {
    r#"{"status":"done","summary":"..."} with optional "screenshots":["relative/path.png"], {"status":"blocked","reason":"...","question":{"summary":"...","options":["..."],"recommended":0}}, or {"status":"needs_split","reason":"...","proposed_split":"..."}"#
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::PATH_LOCK;
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex as StdMutex;

    fn fake_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn base_config(script: &Path, workdir: &Path, issue: i64) -> AgentSessionConfig {
        AgentSessionConfig {
            run_id: 1,
            repo: "owner/repo".to_string(),
            issue,
            agent_command: script.display().to_string(),
            workdir: workdir.to_path_buf(),
            resume_session_id: None,
        }
    }

    fn get_state_response() -> &'static str {
        r#"printf '{"type":"response","id":"%s","success":true,"data":{"sessionId":"sess-1","sessionFile":"/tmp/sess-1.jsonl"}}\n' "$id""#
    }

    fn script_header() -> &'static str {
        "id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n"
    }

    fn wait_for_pid_file(path: &Path) -> u32 {
        for _ in 0..100 {
            if let Ok(text) = fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    return pid;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("pid file was not written");
    }

    fn pid_alive(pid: u32) -> bool {
        Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[test]
    fn jsonl_framing_splits_on_lf_strips_cr_and_rejects_bad_utf8() {
        let mut reader = Cursor::new(b"first\nsecond\r\nwith\rcr\nlast".to_vec());
        assert_eq!(
            read_jsonl_line(&mut reader).unwrap().as_deref(),
            Some("first")
        );
        assert_eq!(
            read_jsonl_line(&mut reader).unwrap().as_deref(),
            Some("second")
        );
        assert_eq!(
            read_jsonl_line(&mut reader).unwrap().as_deref(),
            Some("with\rcr")
        );
        assert_eq!(
            read_jsonl_line(&mut reader).unwrap().as_deref(),
            Some("last")
        );
        assert_eq!(read_jsonl_line(&mut reader).unwrap(), None);

        let mut reader = Cursor::new(b"ok\n\xff\xfe\nnext\n".to_vec());
        assert_eq!(read_jsonl_line(&mut reader).unwrap().as_deref(), Some("ok"));
        assert!(matches!(
            read_jsonl_line(&mut reader),
            Err(FrameError::InvalidUtf8)
        ));
        assert_eq!(
            read_jsonl_line(&mut reader).unwrap().as_deref(),
            Some("next")
        );
    }

    #[test]
    fn jsonl_write_rejects_multiline_and_flushes() {
        let mut out = Vec::new();
        write_jsonl_line(&mut out, "{\"a\":1}\r\n").unwrap();
        assert_eq!(out, b"{\"a\":1}\n");
        let err = write_jsonl_line(&mut out, "one\ntwo").unwrap_err();
        assert!(err.message().contains("one line"));
        let mut out = Vec::new();
        write_jsonl(&mut out, &json!({"type":"prompt","message":"hi"})).unwrap();
        assert_eq!(out, b"{\"message\":\"hi\",\"type\":\"prompt\"}\n");
    }

    #[test]
    fn run_log_writes_prefixed_lines_and_helpers() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("run.log");
        let log = RunLog::open(&path).unwrap();
        log.phase("implement");
        log.command("cargo test", 0);
        log.decision("keep branch");
        log.nudge("alice", "use the helper");
        log.assistant_summary("All done\nwith two lines");

        let contents = fs::read_to_string(&path).unwrap();
        for line in contents.lines() {
            let (timestamp, rest) = line.split_once('\t').expect("timestamp tab");
            assert!(timestamp.parse::<u64>().is_ok(), "timestamp: {timestamp}");
            assert!(!rest.is_empty());
        }
        assert!(contents.contains("phase=implement"));
        assert!(contents.contains("command=cargo test exit_code=0"));
        assert!(contents.contains("decision=keep branch"));
        assert!(contents.contains("nudge author=alice text=\"use the helper\""));
        assert!(contents.contains("assistant=All done with two lines"));
    }

    #[test]
    fn run_log_mirrors_to_stderr() {
        if std::env::var("LUMEN_RUNLOG_CHILD").ok().as_deref() == Some("1") {
            let path = std::env::var("LUMEN_RUNLOG_PATH").unwrap();
            let log = RunLog::open(&path).unwrap();
            log.phase("implement");
            log.command("cargo test", 0);
            log.nudge("alice", "use helper");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("run.log");
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("agent::tests::run_log_mirrors_to_stderr")
            .arg("--nocapture")
            .env("LUMEN_RUNLOG_CHILD", "1")
            .env("LUMEN_RUNLOG_PATH", &path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let contents = fs::read_to_string(&path).unwrap();
        for needle in [
            "phase=implement",
            "command=cargo test exit_code=0",
            "nudge author=alice",
        ] {
            assert!(contents.contains(needle), "log missing {needle}");
            assert!(stderr.contains(needle), "stderr missing {needle}");
        }
    }

    #[test]
    fn session_header_search_finds_recursive_matching_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("session");
        fs::create_dir_all(root.join("nested/deep")).unwrap();
        fs::write(root.join("bad.jsonl"), "not json\n").unwrap();
        fs::write(root.join("nested/other.jsonl"), "{\"id\":\"other\"}\n{}\n").unwrap();
        let matching = root.join("nested/deep/s.jsonl");
        fs::write(
            &matching,
            "{\"type\":\"session\",\"id\":\"sess-7\"}\n{\"x\":1}\n",
        )
        .unwrap();
        assert_eq!(
            find_session_file(&root, "sess-7").unwrap().as_deref(),
            Some(matching.as_path())
        );
        assert_eq!(find_session_file(&root, "missing").unwrap(), None);
        assert_eq!(
            find_session_file(&tmp.path().join("absent"), "x").unwrap(),
            None
        );
    }

    #[test]
    fn spawn_passes_required_argv_for_pi_on_path() {
        let _lock = PATH_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&workdir).unwrap();
        let body = format!(
            "printf '%s\\n' \"$@\" > argv.txt\nwhile IFS= read -r line; do\n{}  case \"$line\" in\n    *'\"type\":\"get_state\"'*) {} ;;\n  esac\ndone\n",
            script_header(),
            get_state_response()
        );
        fake_script(&bin, "pi", &body);
        let old_path = std::env::var_os("PATH");
        let mut new_path = std::ffi::OsString::from(bin.as_os_str());
        if let Some(old) = &old_path {
            new_path.push(":");
            new_path.push(old);
        }
        struct RestorePath(Option<std::ffi::OsString>);
        impl Drop for RestorePath {
            fn drop(&mut self) {
                match &self.0 {
                    Some(old) => std::env::set_var("PATH", old),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
        std::env::set_var("PATH", &new_path);
        let _restore = RestorePath(old_path);

        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let mut config = base_config(Path::new("pi"), &workdir, 7);
        config.run_id = 1;
        let session = AgentSession::spawn(&ctx, &config, log, None).unwrap();
        assert_eq!(session.session_id(), "sess-1");
        assert_eq!(session.session_file(), Some("/tmp/sess-1.jsonl"));

        let argv: Vec<String> = fs::read_to_string(workdir.join("argv.txt"))
            .unwrap()
            .lines()
            .map(ToString::to_string)
            .collect();
        assert!(argv.windows(2).any(|w| w == ["--mode", "rpc"]));
        assert!(argv
            .windows(2)
            .any(|w| w[0] == "--session-dir" && w[1] == ctx.session_dir(1).display().to_string()));
        assert!(argv.windows(2).any(|w| w == ["--name", "owner/repo-7"]));
        assert!(!argv.iter().any(|a| a == "--session"));
        session.shutdown().unwrap();
    }

    #[test]
    fn resume_passes_session_only_when_matching_file_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let body = format!(
            "printf '%s\\n' \"$@\" > argv.txt\nwhile IFS= read -r line; do\n{}  case \"$line\" in\n    *'\"type\":\"get_state\"'*) {} ;;\n  esac\ndone\n",
            script_header(),
            get_state_response()
        );
        let script = fake_script(tmp.path(), "fake-pi", &body);
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();

        let mut config = base_config(&script, &workdir, 7);
        config.resume_session_id = Some("sess-9".to_string());
        let session = AgentSession::spawn(&ctx, &config, log.clone(), None).unwrap();
        let argv = fs::read_to_string(workdir.join("argv.txt")).unwrap();
        assert!(!argv.lines().any(|a| a == "--session"));
        session.shutdown().unwrap();

        let nested = ctx.session_dir(1).join("nested");
        fs::create_dir_all(&nested).unwrap();
        let session_path = nested.join("s.jsonl");
        fs::write(&session_path, "{\"id\":\"sess-9\"}\n").unwrap();
        let session = AgentSession::spawn(&ctx, &config, log.clone(), None).unwrap();
        let argv: Vec<String> = fs::read_to_string(workdir.join("argv.txt"))
            .unwrap()
            .lines()
            .map(ToString::to_string)
            .collect();
        let pos = argv
            .iter()
            .position(|a| a == "--session")
            .expect("--session present");
        assert_eq!(argv[pos + 1], session_path.display().to_string());
        session.shutdown().unwrap();

        config.resume_session_id = Some("other-id".to_string());
        let session = AgentSession::spawn(&ctx, &config, log, None).unwrap();
        let argv = fs::read_to_string(workdir.join("argv.txt")).unwrap();
        assert!(!argv.lines().any(|a| a == "--session"));
        session.shutdown().unwrap();
    }

    #[test]
    fn turn_correlates_responses_streams_events_and_logs_tool_start() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let body = format!(
            "printf '%s\\n' \"$@\" > argv.txt\nwhile IFS= read -r line; do\n{}  case \"$line\" in\n    *'\"type\":\"get_state\"'*) {} ;;\n    *'\"type\":\"prompt\"'*)\n      printf '{{\"type\":\"message_update\",\"delta\":\"SECRET_DELTA\"}}\\n'\n      printf '{{\"type\":\"tool_execution_start\",\"toolName\":\"bash\",\"args\":{{\"command\":\"echo hi\"}}}}\\n'\n      printf '{{\"type\":\"response\",\"id\":\"wrong-id\",\"success\":false,\"error\":\"wrong\"}}\\n'\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"disposition\":\"streamed\"}}}}\\n' \"$id\"\n      printf '{{\"type\":\"agent_settled\"}}\\n'\n      ;;\n    *'\"type\":\"get_last_assistant_text\"'*)\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"text\":\"Work complete.\"}}}}\\n' \"$id\"\n      ;;\n  esac\ndone\n",
            script_header(),
            get_state_response()
        );
        let script = fake_script(tmp.path(), "fake-pi", &body);
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let events: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let callback: EventCallback = Arc::new(move |line: &str| {
            captured.lock().unwrap().push(line.to_string());
        });
        let config = base_config(&script, &workdir, 7);
        let session = AgentSession::spawn(&ctx, &config, log.clone(), Some(callback)).unwrap();
        let text = session
            .run_turn("Do the task.", Duration::from_secs(3))
            .unwrap();
        assert_eq!(text, "Work complete.");
        let events = events.lock().unwrap();
        assert!(events.iter().any(|e| e.contains("tool_execution_start")));
        assert!(events.iter().any(|e| e.contains("agent_settled")));
        assert!(events.iter().any(|e| e.contains("wrong-id")));
        let contents = fs::read_to_string(ctx.log_path(1)).unwrap();
        assert!(contents.contains("tool=bash"));
        assert!(contents.contains("echo hi"));
        assert!(contents.contains("assistant=Work complete."));
        assert!(!contents.contains("SECRET_DELTA"));
        session.shutdown().unwrap();
    }

    #[test]
    fn handled_prompt_does_not_wait_for_agent_settled() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let body = format!(
            "while IFS= read -r line; do\n{}  case \"$line\" in\n    *'\"type\":\"get_state\"'*) {} ;;\n    *'\"type\":\"prompt\"'*)\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"disposition\":\"handled\"}}}}\\n' \"$id\"\n      ;;\n    *'\"type\":\"get_last_assistant_text\"'*)\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"text\":\"Handled.\"}}}}\\n' \"$id\"\n      ;;\n  esac\ndone\n",
            script_header(),
            get_state_response()
        );
        let script = fake_script(tmp.path(), "fake-pi", &body);
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let config = base_config(&script, &workdir, 7);
        let session = AgentSession::spawn(&ctx, &config, log, None).unwrap();
        let text = session
            .run_turn("Do the task.", Duration::from_millis(500))
            .unwrap();
        assert_eq!(text, "Handled.");
        session.shutdown().unwrap();
    }

    #[test]
    fn structured_result_parsing_accepts_all_forms_and_rejects_invalid() {
        assert_eq!(
            parse_agent_result(
                "done\n{\"status\":\"done\",\"summary\":\"ok\",\"screenshots\":[\"a.png\"]}"
            )
            .unwrap(),
            AgentResult::Done {
                summary: "ok".to_string(),
                screenshots: vec!["a.png".to_string()],
            }
        );
        assert_eq!(
            parse_agent_result(
                "{\"status\":\"blocked\",\"reason\":\"missing\",\"question\":{\"summary\":\"Choose\",\"options\":[\"A\",\"B\"],\"recommended\":1}}"
            )
            .unwrap(),
            AgentResult::Blocked {
                reason: "missing".to_string(),
                question: Question {
                    summary: "Choose".to_string(),
                    options: vec!["A".to_string(), "B".to_string()],
                    recommended: 1,
                },
            }
        );
        assert_eq!(
            parse_agent_result(
                "{\"status\":\"needs_split\",\"reason\":\"too big\",\"proposed_split\":\"part one and part two\"}"
            )
            .unwrap(),
            AgentResult::NeedsSplit {
                reason: "too big".to_string(),
                proposed_split: "part one and part two".to_string(),
            }
        );

        for bad in [
            "",
            "not json",
            "{\"status\":\"other\"}",
            "{\"status\":\"done\",\"summary\":\"\"}",
            "{\"status\":\"done\",\"summary\":\"ok\",\"screenshots\":[1]}",
            "{\"status\":\"blocked\",\"reason\":\"r\",\"question\":{\"summary\":\"s\",\"options\":[],\"recommended\":0}}",
            "{\"status\":\"blocked\",\"reason\":\"r\",\"question\":{\"summary\":\"s\",\"options\":[\"1\",\"2\",\"3\",\"4\",\"5\"],\"recommended\":0}}",
            "{\"status\":\"blocked\",\"reason\":\"r\",\"question\":{\"summary\":\"s\",\"options\":[\"1\"],\"recommended\":1}}",
            "{\"status\":\"blocked\",\"reason\":\"r\",\"question\":{\"summary\":\"s\",\"options\":[\"1\"],\"recommended\":-1}}",
            "{\"status\":\"needs_split\",\"reason\":\"\",\"proposed_split\":\"x\"}",
            "{\"status\":\"needs_split\",\"reason\":\"x\",\"proposed_split\":\"  \"}",
        ] {
            assert!(parse_agent_result(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn invalid_result_triggers_one_corrective_prompt_then_accepts_valid() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let counter = tmp.path().join("counter");
        let prompts = tmp.path().join("prompts.log");
        let body = format!(
            "count=0\n[ -f '{counter}' ] && count=$(cat '{counter}')\nwhile IFS= read -r line; do\n{header}  case \"$line\" in\n    *'\"type\":\"get_state\"'*) {state} ;;\n    *'\"type\":\"prompt\"'*)\n      printf '%s\\n' \"$line\" >> '{prompts}'\n      count=$((count + 1))\n      printf '%s' \"$count\" > '{counter}'\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"disposition\":\"streamed\"}}}}\\n' \"$id\"\n      printf '{{\"type\":\"agent_settled\"}}\\n'\n      ;;\n    *'\"type\":\"get_last_assistant_text\"'*)\n      if [ \"$count\" -eq 1 ]; then\n        text='No JSON here.'\n      else\n        text='{{\\\"status\\\":\\\"done\\\",\\\"summary\\\":\\\"finished\\\"}}'\n      fi\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"text\":\"%s\"}}}}\\n' \"$id\" \"$text\"\n      ;;\n  esac\ndone\n",
            counter = counter.display(),
            prompts = prompts.display(),
            header = script_header(),
            state = get_state_response(),
        );
        let script = fake_script(tmp.path(), "fake-pi", &body);
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let config = base_config(&script, &workdir, 7);
        let session = AgentSession::spawn(&ctx, &config, log, None).unwrap();
        let result = session
            .run_structured_turn("Implement the issue.", Duration::from_secs(3))
            .unwrap();
        assert_eq!(
            result,
            AgentResult::Done {
                summary: "finished".to_string(),
                screenshots: Vec::new(),
            }
        );
        let prompt_lines: Vec<Value> = fs::read_to_string(&prompts)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect();
        assert_eq!(prompt_lines.len(), 2);
        let first = prompt_lines[0]["message"].as_str().unwrap();
        let second = prompt_lines[1]["message"].as_str().unwrap();
        assert_eq!(first, "Implement the issue.");
        assert!(second.contains("JSON result line"));
        assert!(second.contains("\"status\":\"done\""));
        session.shutdown().unwrap();
    }

    #[test]
    fn invalid_result_after_correction_returns_blocked_question() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let counter = tmp.path().join("counter");
        let body = format!(
            "count=0\n[ -f '{counter}' ] && count=$(cat '{counter}')\nwhile IFS= read -r line; do\n{header}  case \"$line\" in\n    *'\"type\":\"get_state\"'*) {state} ;;\n    *'\"type\":\"prompt\"'*)\n      count=$((count + 1))\n      printf '%s' \"$count\" > '{counter}'\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"disposition\":\"streamed\"}}}}\\n' \"$id\"\n      printf '{{\"type\":\"agent_settled\"}}\\n'\n      ;;\n    *'\"type\":\"get_last_assistant_text\"'*)\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"text\":\"Still not JSON.\"}}}}\\n' \"$id\"\n      ;;\n  esac\ndone\n",
            counter = counter.display(),
            header = script_header(),
            state = get_state_response(),
        );
        let script = fake_script(tmp.path(), "fake-pi", &body);
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let config = base_config(&script, &workdir, 7);
        let session = AgentSession::spawn(&ctx, &config, log, None).unwrap();
        let result = session
            .run_structured_turn("Implement the issue.", Duration::from_secs(3))
            .unwrap();
        assert_eq!(fs::read_to_string(&counter).unwrap(), "2");
        match result {
            AgentResult::Blocked { reason, question } => {
                assert!(!reason.is_empty());
                assert!(question.summary.to_lowercase().contains("retry"));
                assert!((1..=4).contains(&question.options.len()));
                assert!(question.recommended < question.options.len());
            }
            other => panic!("expected blocked, got {other:?}"),
        }
        session.shutdown().unwrap();
    }

    #[test]
    fn timeout_sends_abort_and_terminates_without_hanging() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let pid_file = tmp.path().join("pid");
        let abort_file = tmp.path().join("abort");
        let body = format!(
            "echo $$ > '{pid}'\nwhile IFS= read -r line; do\n{header}  case \"$line\" in\n    *'\"type\":\"get_state\"'*) {state} ;;\n    *'\"type\":\"prompt\"'*) : ;;\n    *'\"type\":\"abort\"'*) echo abort > '{abort}' ;;\n  esac\ndone\n",
            pid = pid_file.display(),
            abort = abort_file.display(),
            header = script_header(),
            state = get_state_response(),
        );
        let script = fake_script(tmp.path(), "fake-pi", &body);
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let config = base_config(&script, &workdir, 7);
        let session = AgentSession::spawn(&ctx, &config, log, None).unwrap();
        let pid = wait_for_pid_file(&pid_file);
        let started = Instant::now();
        let err = session
            .run_turn("Never answer.", Duration::from_millis(150))
            .unwrap_err();
        assert!(err.message().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(fs::read_to_string(&abort_file).unwrap().trim(), "abort");
        assert!(!pid_alive(pid));
        session.shutdown().unwrap();
    }

    #[test]
    fn shutdown_escalates_to_sigkill_when_term_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let pid_file = tmp.path().join("pid");
        let body = format!(
            "echo $$ > '{pid}'\ntrap '' TERM\nwhile IFS= read -r line; do\n{header}  case \"$line\" in\n    *'\"type\":\"get_state\"'*) {state} ;;\n  esac\ndone\nwhile :; do :; done\n",
            pid = pid_file.display(),
            header = script_header(),
            state = get_state_response(),
        );
        let script = fake_script(tmp.path(), "fake-pi", &body);
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let config = base_config(&script, &workdir, 7);
        let session = AgentSession::spawn(&ctx, &config, log, None).unwrap();
        let pid = wait_for_pid_file(&pid_file);
        let writer = session.writer();
        let started = Instant::now();
        session.shutdown().unwrap();
        assert!(started.elapsed() < Duration::from_secs(4));
        assert!(!pid_alive(pid));
        assert!(writer.write_value(&json!({"type":"noop"})).is_err());
        session.shutdown().unwrap();
    }

    #[test]
    fn prompt_builders_include_required_context() {
        let implement = build_implement_prompt(
            "owner/repo",
            5,
            Path::new("/state/runs/1/plan.md"),
            Path::new("/state/worktrees/w"),
        );
        for needle in [
            "owner/repo",
            "#5",
            "/state/runs/1/plan.md",
            "/state/worktrees/w",
            "full contract",
            "Reuse existing repository patterns",
            "TDD",
            "validation",
            "design decision",
            "worker owns",
            "Do not push",
            "timeout",
        ] {
            assert!(
                implement.contains(needle),
                "implement prompt missing {needle}"
            );
        }
        let continuation = build_continuation_prompt(
            "owner/repo",
            5,
            Path::new("/state/runs/1/plan.md"),
            Path::new("/state/worktrees/w"),
        );
        assert!(continuation.contains("Continue the same task"));
        assert!(continuation.contains("JSON result line"));
        assert!(continuation.len() < implement.len());

        let fix = build_fix_prompt(
            "owner/repo",
            5,
            Path::new("/state/runs/1/plan.md"),
            Path::new("/state/worktrees/w"),
            "[{\"path\":\"src/a.rs\"}]",
            "{\"high_risk\":[]}",
        );
        assert!(fix.contains("Findings:"));
        assert!(fix.contains("src/a.rs"));
        assert!(fix.contains("Scope report:"));
        assert!(fix.contains("high_risk"));
        assert!(fix.contains("\"status\":\"blocked\""));

        let conflict = build_conflict_prompt(
            "owner/repo",
            5,
            Path::new("/state/runs/1/plan.md"),
            Path::new("/state/worktrees/w"),
            "CONFLICT (content): Merge conflict in change.txt",
        );
        for needle in [
            "resolving a rebase conflict",
            "change.txt",
            "git add",
            "do not run `git rebase --continue`",
            "\"status\":\"blocked\"",
        ] {
            assert!(
                conflict.contains(needle),
                "conflict prompt missing {needle}"
            );
        }
    }
}
