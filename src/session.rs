use std::collections::HashMap;
use std::fs;
use std::io::{BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::Value;

use crate::agent::{read_jsonl_line, AgentWriter, FrameError, RunLog};
use crate::config::{ensure_private_dir, set_private_file_permissions, Ctx};
use crate::error::LumenError;

const CLIENT_QUEUE_CAPACITY: usize = 64;
const ACCEPT_POLL: Duration = Duration::from_millis(5);

struct ClientEntry {
    sender: mpsc::SyncSender<String>,
    stream: UnixStream,
}

struct Inner {
    writer: Mutex<AgentWriter>,
    clients: Mutex<HashMap<u64, ClientEntry>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    log: RunLog,
    running: AtomicBool,
    next_client_id: AtomicU64,
}

pub struct SessionRelay {
    path: PathBuf,
    inner: Arc<Inner>,
    listener: Mutex<Option<JoinHandle<()>>>,
    closed: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn bind_socket(path: &Path) -> Result<UnixListener, LumenError> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(LumenError::Runtime(format!(
                "could not remove stale socket '{}': {err}",
                path.display()
            )))
        }
    }
    let listener = UnixListener::bind(path).map_err(|err| {
        LumenError::Runtime(format!("could not bind socket '{}': {err}", path.display()))
    })?;
    let setup = set_private_file_permissions(path).and_then(|_| {
        listener.set_nonblocking(true).map_err(|err| {
            LumenError::Runtime(format!("could not make socket listener nonblocking: {err}"))
        })
    });
    if let Err(err) = setup {
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(listener)
}

impl SessionRelay {
    pub fn bind(
        ctx: &Ctx,
        run_id: i64,
        writer: AgentWriter,
        log: RunLog,
    ) -> Result<Self, LumenError> {
        ctx.ensure_run_dir(run_id)?;
        let path = ctx.socket_path(run_id);
        let listener = bind_socket(&path)?;
        let inner = Arc::new(Inner {
            writer: Mutex::new(writer),
            clients: Mutex::new(HashMap::new()),
            threads: Mutex::new(Vec::new()),
            log,
            running: AtomicBool::new(true),
            next_client_id: AtomicU64::new(1),
        });
        let relay = Self {
            path,
            inner,
            listener: Mutex::new(None),
            closed: AtomicBool::new(false),
        };
        relay.start_listener(listener);
        Ok(relay)
    }

    #[cfg(test)]
    pub fn rebind(&self, writer: AgentWriter) -> Result<(), LumenError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(LumenError::Runtime("session relay is closed".to_string()));
        }
        self.stop_io();
        let listener = bind_socket(&self.path)?;
        *lock(&self.inner.writer) = writer;
        self.start_listener(listener);
        Ok(())
    }

    pub fn broadcast(&self, line: &str) {
        let mut dropped = Vec::new();
        {
            let clients = lock(&self.inner.clients);
            for (id, entry) in clients.iter() {
                match entry.sender.try_send(line.to_string()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                        dropped.push(*id);
                    }
                }
            }
        }
        for id in dropped {
            self.inner.remove_client(id);
            self.inner.log.log(&format!("dropped client {id}"));
        }
    }

    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop_io();
        match fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => self.inner.log.log(&format!(
                "could not remove socket '{}': {err}",
                self.path.display()
            )),
        }
    }

    fn start_listener(&self, listener: UnixListener) {
        self.inner.running.store(true, Ordering::SeqCst);
        let inner = Arc::clone(&self.inner);
        let handle = thread::spawn(move || listen_loop(listener, inner));
        *lock(&self.listener) = Some(handle);
    }

    fn stop_io(&self) {
        self.inner.running.store(false, Ordering::SeqCst);
        if let Some(handle) = lock(&self.listener).take() {
            let _ = handle.join();
        }
        let entries: Vec<ClientEntry> = {
            let mut clients = lock(&self.inner.clients);
            clients.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            let _ = entry.stream.shutdown(Shutdown::Both);
            drop(entry.sender);
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut threads = lock(&self.inner.threads);
            std::mem::take(&mut *threads)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    fn client_count(&self) -> usize {
        lock(&self.inner.clients).len()
    }
}

impl Drop for SessionRelay {
    fn drop(&mut self) {
        self.close();
    }
}

impl Inner {
    fn remove_client(&self, id: u64) {
        let entry = lock(&self.clients).remove(&id);
        if let Some(entry) = entry {
            let _ = entry.stream.shutdown(Shutdown::Both);
            drop(entry.sender);
        }
    }

    fn add_client(self: &Arc<Self>, stream: UnixStream) {
        if let Err(err) = stream.set_nonblocking(false) {
            self.log
                .log(&format!("could not configure client socket: {err}"));
            return;
        }
        let writer_stream = match stream.try_clone() {
            Ok(clone) => clone,
            Err(err) => {
                self.log
                    .log(&format!("could not clone client socket: {err}"));
                return;
            }
        };
        let reader_stream = match stream.try_clone() {
            Ok(clone) => clone,
            Err(err) => {
                self.log
                    .log(&format!("could not clone client socket: {err}"));
                return;
            }
        };
        let shutdown_stream = match stream.try_clone() {
            Ok(clone) => clone,
            Err(err) => {
                self.log
                    .log(&format!("could not clone client socket: {err}"));
                return;
            }
        };
        let id = self.next_client_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = mpsc::sync_channel::<String>(CLIENT_QUEUE_CAPACITY);
        lock(&self.clients).insert(
            id,
            ClientEntry {
                sender,
                stream: shutdown_stream,
            },
        );
        let writer_inner = Arc::clone(self);
        let reader_inner = Arc::clone(self);
        let writer_handle =
            thread::spawn(move || writer_loop(writer_stream, receiver, writer_inner, id));
        let reader_handle = thread::spawn(move || reader_loop(reader_stream, reader_inner, id));
        let mut threads = lock(&self.threads);
        threads.push(writer_handle);
        threads.push(reader_handle);
    }
}

fn listen_loop(listener: UnixListener, inner: Arc<Inner>) {
    while inner.running.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                if !inner.running.load(Ordering::SeqCst) {
                    break;
                }
                inner.add_client(stream);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL);
            }
            Err(err) => {
                if !inner.running.load(Ordering::SeqCst) {
                    break;
                }
                inner.log.log(&format!("socket accept error: {err}"));
                thread::sleep(ACCEPT_POLL);
            }
        }
    }
}

fn writer_loop(mut stream: UnixStream, receiver: Receiver<String>, inner: Arc<Inner>, id: u64) {
    while let Ok(line) = receiver.recv() {
        let sent = stream
            .write_all(line.as_bytes())
            .and_then(|_| stream.write_all(b"\n"))
            .and_then(|_| stream.flush());
        if sent.is_err() {
            break;
        }
    }
    inner.remove_client(id);
}

fn reader_loop(stream: UnixStream, inner: Arc<Inner>, id: u64) {
    let mut reader = BufReader::new(stream);
    loop {
        match read_jsonl_line(&mut reader) {
            Ok(Some(line)) => handle_client_line(&inner, &line),
            Ok(None) => break,
            Err(FrameError::InvalidUtf8) => {
                inner.log.log("invalid client record (not valid UTF-8)");
            }
            Err(FrameError::Io(_)) => break,
        }
    }
    inner.remove_client(id);
}

fn handle_client_line(inner: &Inner, line: &str) {
    if line.trim().is_empty() {
        return;
    }
    let record: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(err) => {
            inner
                .log
                .log(&format!("invalid client record (not JSON: {err}): {line}"));
            return;
        }
    };
    let Some(object) = record.as_object() else {
        inner
            .log
            .log(&format!("invalid client record (not an object): {line}"));
        return;
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        inner.log.log(&format!(
            "invalid client record (missing string type): {line}"
        ));
        return;
    };
    if kind == "steer" {
        let message = object.get("message").and_then(Value::as_str).unwrap_or("");
        inner.log.nudge(&local_user_name(), message);
    }
    let writer = lock(&inner.writer).clone();
    if let Err(err) = writer.write_line(line) {
        inner.log.log(&format!(
            "could not forward client record: {}",
            err.message()
        ));
    }
}

fn local_user_name() -> String {
    Command::new("id")
        .arg("-un")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentSession, AgentSessionConfig, EventCallback};
    use std::io::{self, BufRead, Read};
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::sync::Mutex as StdMutex;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    const FAKE_PI: &str = r#"#!/bin/sh
count=0
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{"type":"response","id":"%s","success":true,"data":{"sessionId":"sess-1"}}\n' "$id"
      ;;
    *'"type":"emit"'*)
      count=$((count + 1))
      printf '%s\n' "$line" >> '__LOG__'
      printf '{"type":"event","value":%s}\n' "$count"
      ;;
    *)
      printf '%s\n' "$line" >> '__LOG__'
      ;;
  esac
done
"#;

    fn fake_pi_script(dir: &Path, name: &str, stdin_log: &Path) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let body = FAKE_PI.replace("__LOG__", &stdin_log.display().to_string());
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn session_config(script: &Path, workdir: &Path, run_id: i64) -> AgentSessionConfig {
        AgentSessionConfig {
            run_id,
            repo: "owner/repo".to_string(),
            issue: 7,
            agent_command: script.display().to_string(),
            workdir: workdir.to_path_buf(),
            resume_session_id: None,
        }
    }

    fn setup(tmp: &tempfile::TempDir) -> (Ctx, PathBuf) {
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        (ctx, workdir)
    }

    fn wait_for_file(path: &Path, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(contents) = fs::read_to_string(path) {
                if contents.contains(needle) {
                    return contents;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} in {}",
                path.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_client_count(relay: &SessionRelay, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let count = relay.client_count();
            if count == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {expected} clients, have {count}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn relay_callback(slot: &Arc<StdMutex<Option<Arc<SessionRelay>>>>) -> EventCallback {
        let slot = Arc::clone(slot);
        Arc::new(move |line: &str| {
            if let Some(relay) = slot.lock().unwrap().as_ref() {
                relay.broadcast(line);
            }
        })
    }

    fn pid_alive(pid: u32) -> bool {
        Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    struct TestClient {
        reader: BufReader<UnixStream>,
    }

    impl TestClient {
        fn connect(path: &Path) -> Self {
            let stream = UnixStream::connect(path).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            Self {
                reader: BufReader::new(stream),
            }
        }

        fn send(&mut self, line: &str) {
            let stream = self.reader.get_mut();
            stream.write_all(line.as_bytes()).unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
        }

        fn read_line(&mut self) -> String {
            let mut line = String::new();
            let read = self
                .reader
                .read_line(&mut line)
                .unwrap_or_else(|err| panic!("client read failed: {err}"));
            assert!(read > 0, "client closed before a line arrived");
            line.trim_end_matches('\n').to_string()
        }
    }

    fn assert_client_closed(client: &mut TestClient) {
        let mut buf = [0u8; 1];
        match client.reader.get_mut().read(&mut buf) {
            Ok(0) => {}
            Ok(count) => panic!("expected closed client, read {count} bytes"),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) => {}
            Err(err) => panic!("expected closed client, got {err:?}"),
        }
    }

    fn expected_user() -> String {
        let output = Command::new("id").arg("-un").output().unwrap();
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn bind_sets_private_permissions_and_removes_stale_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, workdir) = setup(&tmp);
        let script = fake_pi_script(&tmp.path().join("bin"), "pi", &tmp.path().join("stdin.log"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let session =
            AgentSession::spawn(&ctx, &session_config(&script, &workdir, 1), log, None).unwrap();
        let socket_path = ctx.socket_path(1);
        fs::write(&socket_path, "stale socket").unwrap();
        let relay_log = RunLog::open(ctx.log_path(1)).unwrap();
        let relay = SessionRelay::bind(&ctx, 1, session.writer(), relay_log).unwrap();

        let run_mode = fs::metadata(ctx.run_dir(1)).unwrap().permissions().mode() & 0o777;
        assert_eq!(run_mode, 0o700);
        let socket_meta = fs::metadata(&socket_path).unwrap();
        assert!(socket_meta.file_type().is_socket());
        assert_eq!(socket_meta.permissions().mode() & 0o777, 0o600);

        relay.close();
        assert!(!socket_path.exists());
        session.shutdown().unwrap();
    }

    #[test]
    fn steer_is_forwarded_and_logged_with_user_timestamp_and_text() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, workdir) = setup(&tmp);
        let stdin_log = tmp.path().join("stdin.log");
        let script = fake_pi_script(&tmp.path().join("bin"), "pi", &stdin_log);
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let session = AgentSession::spawn(
            &ctx,
            &session_config(&script, &workdir, 1),
            log.clone(),
            None,
        )
        .unwrap();
        let relay = SessionRelay::bind(&ctx, 1, session.writer(), log).unwrap();
        let mut client = TestClient::connect(&ctx.socket_path(1));
        wait_for_client_count(&relay, 1);
        let line = r#"{"type":"steer","message":"use the \"existing\" helper"}"#;
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        client.send(line);
        wait_for_file(&stdin_log, line);
        let run_log_path = ctx.log_path(1);
        let run_log = wait_for_file(&run_log_path, "nudge author=");
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let nudge_line = run_log
            .lines()
            .find(|log_line| log_line.contains("nudge author="))
            .unwrap();
        let (timestamp, rest) = nudge_line.split_once('\t').unwrap();
        let timestamp: u64 = timestamp.parse().unwrap();
        assert!(
            (before..=after).contains(&timestamp),
            "timestamp {timestamp} not in [{before}, {after}]"
        );
        let user = expected_user();
        assert!(
            rest.contains(&format!("nudge author={user} ")),
            "unexpected nudge line: {rest}"
        );
        assert!(
            rest.contains(r#"text="use the \"existing\" helper""#),
            "unexpected nudge line: {rest}"
        );
        relay.close();
        session.shutdown().unwrap();
    }

    #[test]
    fn invalid_lines_are_logged_and_dropped_without_breaking_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, workdir) = setup(&tmp);
        let stdin_log = tmp.path().join("stdin.log");
        let script = fake_pi_script(&tmp.path().join("bin"), "pi", &stdin_log);
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let session = AgentSession::spawn(
            &ctx,
            &session_config(&script, &workdir, 1),
            log.clone(),
            None,
        )
        .unwrap();
        let relay = SessionRelay::bind(&ctx, 1, session.writer(), log).unwrap();
        let mut client = TestClient::connect(&ctx.socket_path(1));
        wait_for_client_count(&relay, 1);
        client.send("   ");
        client.send("not json");
        client.send(r#"["array"]"#);
        client.send(r#"{"type":5}"#);
        client.send(r#"{"no_type":true}"#);
        let first = r#"{"type":"steer","message":"first"}"#;
        client.send(first);
        wait_for_file(&stdin_log, first);
        let second = r#"{"type":"steer","message":"second"}"#;
        client.send(second);
        wait_for_file(&stdin_log, second);

        let run_log_path = ctx.log_path(1);
        let run_log = wait_for_file(&run_log_path, "invalid client record");
        assert_eq!(
            run_log.matches("invalid client record").count(),
            4,
            "run log: {run_log}"
        );
        let forwarded: Vec<String> = fs::read_to_string(&stdin_log)
            .unwrap()
            .lines()
            .map(ToString::to_string)
            .collect();
        assert_eq!(forwarded, vec![first.to_string(), second.to_string()]);
        relay.close();
        session.shutdown().unwrap();
    }

    #[test]
    fn broadcast_reaches_two_clients_and_disconnect_does_not_stop_child() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, workdir) = setup(&tmp);
        let stdin_log = tmp.path().join("stdin.log");
        let script = fake_pi_script(&tmp.path().join("bin"), "pi", &stdin_log);
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let relay_slot: Arc<StdMutex<Option<Arc<SessionRelay>>>> = Arc::new(StdMutex::new(None));
        let callback = relay_callback(&relay_slot);
        let session = AgentSession::spawn(
            &ctx,
            &session_config(&script, &workdir, 1),
            log.clone(),
            Some(callback),
        )
        .unwrap();
        let relay = Arc::new(SessionRelay::bind(&ctx, 1, session.writer(), log).unwrap());
        *relay_slot.lock().unwrap() = Some(Arc::clone(&relay));

        relay.broadcast(r#"{"type":"zero"}"#);
        let mut client1 = TestClient::connect(&ctx.socket_path(1));
        let mut client2 = TestClient::connect(&ctx.socket_path(1));
        wait_for_client_count(&relay, 2);
        client1.send(r#"{"type":"emit"}"#);
        let expected_first = r#"{"type":"event","value":1}"#;
        assert_eq!(client1.read_line(), expected_first);
        assert_eq!(client2.read_line(), expected_first);

        drop(client1);
        wait_for_client_count(&relay, 1);
        client2.send(r#"{"type":"emit"}"#);
        assert_eq!(client2.read_line(), r#"{"type":"event","value":2}"#);
        let pid = session.pid().expect("agent pid");
        assert!(
            pid_alive(pid),
            "agent child stopped after client disconnect"
        );
        relay.close();
        session.shutdown().unwrap();
    }

    #[test]
    fn rebind_closes_old_clients_swaps_writer_and_rebinds_same_path() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, workdir) = setup(&tmp);
        let stdin1 = tmp.path().join("stdin1.log");
        let stdin2 = tmp.path().join("stdin2.log");
        let script1 = fake_pi_script(&tmp.path().join("bin"), "pi1", &stdin1);
        let script2 = fake_pi_script(&tmp.path().join("bin"), "pi2", &stdin2);
        let log1 = RunLog::open(ctx.log_path(1)).unwrap();
        let session1 = AgentSession::spawn(
            &ctx,
            &session_config(&script1, &workdir, 1),
            log1.clone(),
            None,
        )
        .unwrap();
        let relay = SessionRelay::bind(&ctx, 1, session1.writer(), log1).unwrap();
        let mut old_client = TestClient::connect(&ctx.socket_path(1));
        wait_for_client_count(&relay, 1);
        let steer1 = r#"{"type":"steer","message":"to first"}"#;
        old_client.send(steer1);
        wait_for_file(&stdin1, steer1);

        let log2 = RunLog::open(ctx.log_path(1)).unwrap();
        let session2 =
            AgentSession::spawn(&ctx, &session_config(&script2, &workdir, 1), log2, None).unwrap();
        relay.rebind(session2.writer()).unwrap();
        let socket_mode = fs::metadata(ctx.socket_path(1))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(socket_mode, 0o600);
        assert_client_closed(&mut old_client);

        let mut new_client = TestClient::connect(&ctx.socket_path(1));
        wait_for_client_count(&relay, 1);
        let steer2 = r#"{"type":"steer","message":"to second"}"#;
        new_client.send(steer2);
        wait_for_file(&stdin2, steer2);
        assert!(!fs::read_to_string(&stdin1).unwrap().contains("to second"));
        let pid1 = session1.pid().expect("first agent pid");
        assert!(pid_alive(pid1), "rebind stopped the old agent child");

        relay.close();
        session1.shutdown().unwrap();
        session2.shutdown().unwrap();
    }

    #[test]
    fn close_removes_socket_and_joins_threads() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, workdir) = setup(&tmp);
        let script = fake_pi_script(&tmp.path().join("bin"), "pi", &tmp.path().join("stdin.log"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let session = AgentSession::spawn(
            &ctx,
            &session_config(&script, &workdir, 1),
            log.clone(),
            None,
        )
        .unwrap();
        let relay = SessionRelay::bind(&ctx, 1, session.writer(), log).unwrap();
        let mut client = TestClient::connect(&ctx.socket_path(1));
        wait_for_client_count(&relay, 1);

        relay.close();
        assert!(!ctx.socket_path(1).exists());
        assert!(UnixStream::connect(ctx.socket_path(1)).is_err());
        assert_client_closed(&mut client);
        assert!(relay.listener.lock().unwrap().is_none());
        assert!(relay.inner.threads.lock().unwrap().is_empty());
        assert!(relay.inner.clients.lock().unwrap().is_empty());
        relay.close();
        session.shutdown().unwrap();
    }

    #[test]
    fn broadcast_is_bounded_and_drops_slow_client() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, workdir) = setup(&tmp);
        let stdin_log = tmp.path().join("stdin.log");
        let script = fake_pi_script(&tmp.path().join("bin"), "pi", &stdin_log);
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let session = AgentSession::spawn(
            &ctx,
            &session_config(&script, &workdir, 1),
            log.clone(),
            None,
        )
        .unwrap();
        let relay = SessionRelay::bind(&ctx, 1, session.writer(), log).unwrap();
        let _slow_client = TestClient::connect(&ctx.socket_path(1));
        wait_for_client_count(&relay, 1);

        let big_line = "x".repeat(64 * 1024);
        let started = Instant::now();
        for _ in 0..200 {
            relay.broadcast(&big_line);
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "broadcast blocked for {:?}",
            started.elapsed()
        );
        wait_for_client_count(&relay, 0);

        let mut client = TestClient::connect(&ctx.socket_path(1));
        wait_for_client_count(&relay, 1);
        let line = r#"{"type":"steer","message":"still alive"}"#;
        client.send(line);
        wait_for_file(&stdin_log, line);
        relay.close();
        session.shutdown().unwrap();
    }
}
