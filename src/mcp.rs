use std::io::{self, BufRead, Write};

use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::config::Ctx;
use crate::error::LumenError;
use crate::service::{self, Client, StatusFilter, Target};

const JSONRPC_VERSION: &str = "2.0";
const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];

const CODE_PARSE_ERROR: i64 = -32700;
const CODE_INVALID_REQUEST: i64 = -32600;
const CODE_METHOD_NOT_FOUND: i64 = -32601;
const CODE_INVALID_PARAMS: i64 = -32602;
const CODE_RUNTIME_ERROR: i64 = -32000;
const CODE_BLOCKED: i64 = -32003;
const CODE_NOT_FOUND: i64 = -32004;

struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(CODE_INVALID_PARAMS, message)
    }
}

impl From<LumenError> for RpcError {
    fn from(error: LumenError) -> Self {
        let code = match error {
            LumenError::Usage(_) => CODE_INVALID_PARAMS,
            LumenError::NotFound(_) => CODE_NOT_FOUND,
            LumenError::Blocked(_) => CODE_BLOCKED,
            LumenError::Runtime(_) | LumenError::CommandFailed { .. } => CODE_RUNTIME_ERROR,
        };
        let message: String = error
            .message()
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        Self::new(code, message)
    }
}

pub fn serve_stdio(ctx: &Ctx) -> Result<(), LumenError> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_io(ctx, stdin.lock(), stdout.lock())
}

pub fn serve_io<R: BufRead, W: Write>(
    ctx: &Ctx,
    mut reader: R,
    mut writer: W,
) -> Result<(), LumenError> {
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let read = reader
            .read_until(b'\n', &mut buffer)
            .map_err(|err| LumenError::Runtime(format!("could not read MCP input: {err}")))?;
        if read == 0 {
            break;
        }
        let response = match std::str::from_utf8(&buffer) {
            Ok(line) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                handle_line(ctx, line)
            }
            Err(_) => {
                eprintln!("lumen mcp: parse error");
                Some(error_response(
                    Value::Null,
                    CODE_PARSE_ERROR,
                    "parse error: input is not valid UTF-8",
                ))
            }
        };
        if let Some(response) = response {
            let encoded = serde_json::to_string(&response).map_err(|err| {
                LumenError::Runtime(format!("could not encode MCP response: {err}"))
            })?;
            writeln!(writer, "{encoded}").map_err(|err| {
                LumenError::Runtime(format!("could not write MCP response: {err}"))
            })?;
            writer.flush().map_err(|err| {
                LumenError::Runtime(format!("could not flush MCP response: {err}"))
            })?;
        }
    }
    Ok(())
}

fn handle_line(ctx: &Ctx, line: &str) -> Option<Value> {
    let parsed: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(_) => {
            eprintln!("lumen mcp: parse error");
            return Some(error_response(
                Value::Null,
                CODE_PARSE_ERROR,
                "parse error: invalid JSON",
            ));
        }
    };
    let object = match parsed.as_object() {
        Some(object) => object,
        None => {
            eprintln!("lumen mcp: invalid request");
            return Some(error_response(
                Value::Null,
                CODE_INVALID_REQUEST,
                "invalid request: expected a JSON object",
            ));
        }
    };
    let id = object.get("id").cloned();
    let method = match object.get("method").and_then(Value::as_str) {
        Some(method) => method,
        None => {
            let id = id.unwrap_or(Value::Null);
            eprintln!("lumen mcp: invalid request");
            return Some(error_response(
                id,
                CODE_INVALID_REQUEST,
                "invalid request: method must be a string",
            ));
        }
    };
    // Notifications omit the id and never get a response.
    let Some(id) = id else {
        return None;
    };
    let params = object.get("params");
    let result = match method {
        "initialize" => handle_initialize(params),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tools_call(ctx, params),
        _ => Err(RpcError::new(
            CODE_METHOD_NOT_FOUND,
            format!("unknown method '{method}'"),
        )),
    };
    match result {
        Ok(value) => Some(success_response(id, value)),
        Err(error) => {
            eprintln!(
                "lumen mcp: request failed: code {}: {}",
                error.code, error.message
            );
            Some(error_response(id, error.code, error.message))
        }
    }
}

fn handle_initialize(params: Option<&Value>) -> Result<Value, RpcError> {
    let requested = match params {
        None | Some(Value::Null) => None,
        Some(Value::Object(object)) => match object.get("protocolVersion") {
            None | Some(Value::Null) => None,
            Some(Value::String(version)) => Some(version.as_str()),
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "params.protocolVersion must be a string",
                ))
            }
        },
        Some(_) => return Err(RpcError::invalid_params("params must be an object")),
    };
    let protocol_version = match requested {
        Some(version) if SUPPORTED_PROTOCOL_VERSIONS.contains(&version) => version,
        _ => DEFAULT_PROTOCOL_VERSION,
    };
    Ok(json!({
        "protocolVersion": protocol_version,
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": "lumen",
            "version": env!("CARGO_PKG_VERSION")
        }
    }))
}

fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "lumen_status",
            "description": "Show repository limits, queued issues, active runs, and pause state.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "issue": { "type": "integer" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "lumen_read_log",
            "description": "Read the last lines of a run log.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue": { "type": "integer" },
                    "repo": { "type": "string" },
                    "lines": { "type": "integer", "minimum": 1, "default": 50 }
                },
                "required": ["issue"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "lumen_nudge",
            "description": "Send one steering message to a live run.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue": { "type": "integer" },
                    "text": { "type": "string", "minLength": 1 },
                    "repo": { "type": "string" }
                },
                "required": ["issue", "text"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "lumen_retry",
            "description": "Expire the lease so the next scheduler tick resumes the run.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue": { "type": "integer" },
                    "repo": { "type": "string" }
                },
                "required": ["issue"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "lumen_cancel",
            "description": "Stop an active run, clean up its worktree and branch, and remove labels.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue": { "type": "integer" },
                    "repo": { "type": "string" }
                },
                "required": ["issue"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "lumen_doctor",
            "description": "Report health of gh, git, agents, state directory, and locks.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
    ]
}

fn handle_tools_call(ctx: &Ctx, params: Option<&Value>) -> Result<Value, RpcError> {
    let params = match params {
        Some(Value::Object(object)) => object,
        _ => return Err(RpcError::invalid_params("params must be an object")),
    };
    let name = match params.get("name").and_then(Value::as_str) {
        Some(name) => name,
        None => return Err(RpcError::invalid_params("params.name must be a string")),
    };
    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "params.arguments must be an object",
            ))
        }
    };
    let text = run_tool(ctx, name, &arguments).map_err(RpcError::from)?;
    Ok(json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    }))
}

fn run_tool(ctx: &Ctx, name: &str, args: &Map<String, Value>) -> Result<String, LumenError> {
    match name {
        "lumen_status" => {
            reject_unknown_arguments(name, args, &["repo", "issue"])?;
            let report = service::status(
                ctx,
                StatusFilter {
                    repo: optional_string(args, "repo")?,
                    issue: optional_integer(args, "issue")?,
                },
            )?;
            encode_result(&report)
        }
        "lumen_read_log" => {
            reject_unknown_arguments(name, args, &["issue", "repo", "lines"])?;
            let target = Target {
                issue: required_integer(args, "issue")?,
                repo: optional_string(args, "repo")?,
            };
            let lines =
                optional_positive_integer(args, "lines")?.unwrap_or(service::DEFAULT_LOG_LINES);
            let result = service::read_log(ctx, &target, lines)?;
            encode_result(&result)
        }
        "lumen_nudge" => {
            reject_unknown_arguments(name, args, &["issue", "text", "repo"])?;
            let target = Target {
                issue: required_integer(args, "issue")?,
                repo: optional_string(args, "repo")?,
            };
            let text = required_text(args)?;
            let result = service::nudge(ctx, &target, &text, Client::Mcp)?;
            encode_result(&result)
        }
        "lumen_retry" => {
            reject_unknown_arguments(name, args, &["issue", "repo"])?;
            let target = Target {
                issue: required_integer(args, "issue")?,
                repo: optional_string(args, "repo")?,
            };
            let result = service::retry(ctx, &target, Client::Mcp)?;
            encode_result(&result)
        }
        "lumen_cancel" => {
            reject_unknown_arguments(name, args, &["issue", "repo"])?;
            let target = Target {
                issue: required_integer(args, "issue")?,
                repo: optional_string(args, "repo")?,
            };
            let result = service::cancel(ctx, &target, Client::Mcp)?;
            encode_result(&result)
        }
        "lumen_doctor" => {
            reject_unknown_arguments(name, args, &[])?;
            let report = service::doctor(ctx)?;
            encode_result(&report)
        }
        _ => Err(LumenError::Usage(format!("unknown tool '{name}'"))),
    }
}

fn encode_result<T: Serialize>(value: &T) -> Result<String, LumenError> {
    serde_json::to_string(value)
        .map_err(|err| LumenError::Runtime(format!("could not encode tool result: {err}")))
}

fn reject_unknown_arguments(
    tool: &str,
    args: &Map<String, Value>,
    allowed: &[&str],
) -> Result<(), LumenError> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(LumenError::Usage(format!(
                "unknown argument '{key}' for tool '{tool}'"
            )));
        }
    }
    Ok(())
}

fn required_integer(args: &Map<String, Value>, key: &str) -> Result<i64, LumenError> {
    let value = args
        .get(key)
        .ok_or_else(|| LumenError::Usage(format!("missing required argument '{key}'")))?;
    value
        .as_i64()
        .ok_or_else(|| LumenError::Usage(format!("argument '{key}' must be an integer")))
}

fn optional_integer(args: &Map<String, Value>, key: &str) -> Result<Option<i64>, LumenError> {
    match args.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| LumenError::Usage(format!("argument '{key}' must be an integer"))),
    }
}

fn optional_positive_integer(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<usize>, LumenError> {
    match args.get(key) {
        None => Ok(None),
        Some(value) => {
            let number = value.as_i64().filter(|number| *number > 0).ok_or_else(|| {
                LumenError::Usage(format!("argument '{key}' must be a positive integer"))
            })?;
            let converted = usize::try_from(number)
                .map_err(|_| LumenError::Usage(format!("argument '{key}' is too large")))?;
            Ok(Some(converted))
        }
    }
}

fn optional_string(args: &Map<String, Value>, key: &str) -> Result<Option<String>, LumenError> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(LumenError::Usage(format!(
            "argument '{key}' must be a string"
        ))),
    }
}

fn required_text(args: &Map<String, Value>) -> Result<String, LumenError> {
    match args.get("text") {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        Some(Value::String(_)) => Err(LumenError::Usage(
            "nudge text must not be empty".to_string(),
        )),
        Some(_) => Err(LumenError::Usage(
            "argument 'text' must be a string".to_string(),
        )),
        None => Err(LumenError::Usage(
            "missing required argument 'text'".to_string(),
        )),
    }
}

fn success_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "result": result
    })
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ensure_private_dir, PHASE_DONE, PHASE_IMPLEMENT, PHASE_REVIEW};
    use crate::store::{NewRepo, Store};
    use crate::test_support::PATH_LOCK;
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use std::fs;
    use std::io::{BufReader, Cursor};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tempfile::TempDir;

    const GH_SCRIPT: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> '__ROOT__/gh.log'
root='__ROOT__'
repo=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--repo" ]; then repo="$a"; fi
  prev="$a"
done
key=$(printf '%s' "$repo" | tr '/' '_')
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  if [ -f "$root/gh_auth_fail" ]; then
    printf 'auth failed\n' >&2
    exit 1
  fi
  exit 0
fi
if [ "$1" = "api" ]; then
  if [ "$2" = "user" ]; then
    printf '{"login":"maintainer"}\n'
    exit 0
  fi
  case "$2" in
    */events*)
      owner=$(printf '%s' "$2" | cut -d/ -f2)
      printf '[[{"event":"labeled","label":{"name":"ready"},"actor":{"login":"%s"}},{"event":"labeled","label":{"name":"go"},"actor":{"login":"%s"}}]]\n' "$owner" "$owner"
      exit 0
      ;;
  esac
fi
if [ "$1" = "issue" ] && [ "$2" = "list" ]; then
  if [ -f "$root/gh_issue_list_fail" ]; then
    printf 'issue list failed\n' >&2
    exit 1
  fi
  f="$root/issues-$key.json"
  if [ -f "$f" ]; then cat "$f"; else printf '[]\n'; fi
  exit 0
fi
if [ "$1" = "issue" ] && [ "$2" = "edit" ]; then
  exit 0
fi
if [ "$1" = "label" ] && [ "$2" = "list" ]; then
  f="$root/labels-$key.json"
  if [ -f "$f" ]; then cat "$f"; else printf '[]\n'; fi
  exit 0
fi
if [ "$1" = "label" ] && [ "$2" = "create" ]; then
  exit 0
fi
exit 0
"#;

    const GIT_SCRIPT: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> '__ROOT__/git.log'
root='__ROOT__'
if [ "$1" = "--version" ]; then
  printf 'git version 2.0.0\n'
  exit 0
fi
if [ "$1" = "ls-remote" ]; then
  exit 0
fi
if [ "$1" = "worktree" ] && [ "$2" = "remove" ]; then
  rm -rf "$4"
  exit 0
fi
if [ "$1" = "worktree" ] && [ "$2" = "prune" ]; then
  exit 0
fi
if [ "$1" = "show-ref" ] && [ "$2" = "--verify" ]; then
  branch="${4#refs/heads/}"
  if [ -f "$root/local_branches" ] && grep -qxF "$branch" "$root/local_branches"; then
    exit 0
  fi
  exit 1
fi
if [ "$1" = "branch" ] && [ "$2" = "-D" ]; then
  exit 0
fi
if [ "$1" = "for-each-ref" ]; then
  exit 0
fi
if [ "$1" = "push" ] && [ "$2" = "origin" ] && [ "$3" = "--delete" ]; then
  exit 0
fi
exit 0
"#;

    fn write_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn now_unix() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0)
    }

    struct FakeEnv {
        _guard: crate::test_support::PathGuard,
        _dir: TempDir,
        root: PathBuf,
        old_path: Option<OsString>,
    }

    impl FakeEnv {
        fn new() -> Self {
            let guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let old_path = std::env::var_os("PATH");
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let root_text = root.display().to_string();
            write_script(&bin.join("gh"), &GH_SCRIPT.replace("__ROOT__", &root_text));
            write_script(
                &bin.join("git"),
                &GIT_SCRIPT.replace("__ROOT__", &root_text),
            );
            write_script(&bin.join("pi"), "#!/bin/sh\nexit 0\n");
            let mut paths = vec![bin.as_os_str().to_os_string()];
            if let Some(old) = &old_path {
                paths.extend(std::env::split_paths(old).map(|p| p.into_os_string()));
            }
            std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
            Self {
                _guard: guard,
                _dir: dir,
                root,
                old_path,
            }
        }

        fn ctx(&self) -> Ctx {
            Ctx::with_state_dir_and_bin(self.root.join("state"), self.root.join("bin/lumen"))
        }

        fn set_file(&self, name: &str, content: &str) {
            fs::write(self.root.join(name), content).unwrap();
        }

        fn write_labels(&self, repo: &str, labels: &[&str]) {
            let entries: Vec<String> = labels
                .iter()
                .map(|label| format!(r#"{{"name":"{label}"}}"#))
                .collect();
            self.set_file(
                &format!("labels-{}.json", repo.replace('/', "_")),
                &format!("[{}]", entries.join(",")),
            );
        }

        fn write_issues(&self, repo: &str, issues: &[(i64, &str, &str)]) {
            let entries: Vec<String> = issues
                .iter()
                .map(|(number, title, created_at)| {
                    format!(
                        r#"{{"number":{number},"title":"{title}","labels":[{{"name":"ready"}}],"createdAt":"{created_at}"}}"#
                    )
                })
                .collect();
            self.set_file(
                &format!("issues-{}.json", repo.replace('/', "_")),
                &format!("[{}]", entries.join(",")),
            );
        }

        fn gh_log(&self) -> String {
            fs::read_to_string(self.root.join("gh.log")).unwrap_or_default()
        }

        fn git_log(&self) -> String {
            fs::read_to_string(self.root.join("git.log")).unwrap_or_default()
        }
    }

    impl Drop for FakeEnv {
        fn drop(&mut self) {
            match &self.old_path {
                Some(old) => std::env::set_var("PATH", old),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    fn insert_repo(store: &Store, name: &str) -> crate::store::Repo {
        store
            .insert_repo(&NewRepo::new(name, "main", "./validate"))
            .unwrap()
    }

    fn insert_run(
        store: &Store,
        repo: &str,
        issue: i64,
        branch: &str,
        lease_until: i64,
        started_at: i64,
    ) -> i64 {
        store
            .insert_run(repo, issue, branch, lease_until, started_at)
            .unwrap()
    }

    fn write_log(ctx: &Ctx, run_id: i64, lines: &[String]) {
        ctx.ensure_run_dir(run_id).unwrap();
        let mut text = lines.join("\n");
        if !lines.is_empty() {
            text.push('\n');
        }
        fs::write(ctx.log_path(run_id), text).unwrap();
    }

    fn numbered_lines(count: usize) -> Vec<String> {
        (1..=count).map(|index| format!("line-{index}")).collect()
    }

    fn cli_json<T: Serialize>(result: &T) -> Value {
        serde_json::to_value(result).unwrap()
    }

    fn request(id: i64, method: &str, params: Value) -> String {
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .unwrap()
    }

    fn tool_call_request(id: i64, name: &str, arguments: Value) -> String {
        request(
            id,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
    }

    fn run_mcp_str(ctx: &Ctx, input: &str) -> (Vec<Value>, String) {
        let mut output = Vec::new();
        serve_io(ctx, Cursor::new(input.as_bytes()), &mut output).unwrap();
        let raw = String::from_utf8(output).unwrap();
        let responses = raw
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line)
                    .unwrap_or_else(|err| panic!("stdout line is not JSON: {line:?}: {err}"))
            })
            .collect();
        (responses, raw)
    }

    fn run_mcp_lines(ctx: &Ctx, lines: &[String]) -> Vec<Value> {
        let mut input = lines.join("\n");
        if !lines.is_empty() {
            input.push('\n');
        }
        let (responses, _) = run_mcp_str(ctx, &input);
        responses
    }

    fn call_tool(ctx: &Ctx, id: i64, name: &str, arguments: Value) -> Value {
        let line = tool_call_request(id, name, arguments);
        let responses = run_mcp_lines(ctx, &[line]);
        assert_eq!(responses.len(), 1, "responses: {responses:?}");
        responses.into_iter().next().unwrap()
    }

    fn tool_result(response: &Value) -> Value {
        assert_eq!(response["jsonrpc"], "2.0");
        assert!(response.get("error").is_none(), "response: {response}");
        assert_eq!(response["result"]["content"][0]["type"], "text");
        assert_eq!(response["result"]["isError"], false);
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text result");
        serde_json::from_str(text).expect("tool result text must be JSON")
    }

    fn assert_plain_error(response: &Value, expected_code: i64) -> String {
        assert_eq!(response["jsonrpc"], "2.0");
        assert!(response.get("result").is_none(), "response: {response}");
        let error = response["error"].as_object().expect("error object");
        let keys: BTreeSet<&str> = error.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            BTreeSet::from(["code", "message"]),
            "error must contain only code and message"
        );
        assert_eq!(error["code"].as_i64(), Some(expected_code));
        let message = error["message"].as_str().expect("error message string");
        assert!(!message.is_empty());
        assert!(!message.contains('\n'));
        message.to_string()
    }

    fn audit_records(ctx: &Ctx) -> Vec<Vec<String>> {
        fs::read_to_string(ctx.state_log_path())
            .unwrap_or_default()
            .lines()
            .map(|line| line.split('\t').map(ToString::to_string).collect())
            .collect()
    }

    fn fields_contain(record: &[String], expected: &[&str]) {
        assert!(
            record
                .first()
                .is_some_and(|value| value.parse::<i64>().is_ok()),
            "first audit field must be a timestamp: {record:?}"
        );
        for field in expected {
            assert!(
                record.iter().any(|value| value == field),
                "missing field {field:?} in audit record: {record:?}"
            );
        }
    }

    fn comparable_audit(record: &[String]) -> Vec<String> {
        record
            .iter()
            .skip(1)
            .filter(|field| !field.starts_with("client="))
            .cloned()
            .collect()
    }

    fn response_tools(response: &Value) -> Vec<Value> {
        response["result"]["tools"]
            .as_array()
            .expect("tools array")
            .clone()
    }

    fn required_fields(tool: &Value) -> Vec<String> {
        tool["inputSchema"]
            .get("required")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn property_names(tool: &Value) -> Vec<String> {
        tool["inputSchema"]["properties"]
            .as_object()
            .expect("properties object")
            .keys()
            .cloned()
            .collect()
    }

    fn spawn_steer_listener(ctx: &Ctx, run_id: i64) -> thread::JoinHandle<String> {
        ctx.ensure_run_dir(run_id).unwrap();
        let listener = UnixListener::bind(ctx.socket_path(run_id)).unwrap();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            line
        })
    }

    #[test]
    fn initialize_negotiates_protocol_version_and_reports_tools_capability() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        for requested in SUPPORTED_PROTOCOL_VERSIONS {
            let line = request(
                1,
                "initialize",
                json!({
                    "protocolVersion": requested,
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "1" }
                }),
            );
            let (responses, _) = run_mcp_str(&ctx, &format!("{line}\n"));
            assert_eq!(responses.len(), 1);
            let response = &responses[0];
            assert_eq!(response["jsonrpc"], "2.0");
            assert_eq!(response["id"], 1);
            assert_eq!(response["result"]["protocolVersion"], requested);
            assert_eq!(response["result"]["capabilities"], json!({ "tools": {} }));
            assert_eq!(response["result"]["serverInfo"]["name"], "lumen");
            assert_eq!(
                response["result"]["serverInfo"]["version"],
                env!("CARGO_PKG_VERSION")
            );
        }

        for params in [
            json!({ "protocolVersion": "1999-01-01" }),
            json!({}),
            json!(null),
        ] {
            let line = request(2, "initialize", params);
            let (responses, _) = run_mcp_str(&ctx, &format!("{line}\n"));
            assert_eq!(
                responses[0]["result"]["protocolVersion"],
                DEFAULT_PROTOCOL_VERSION
            );
        }

        let missing_params = r#"{"jsonrpc":"2.0","id":3,"method":"initialize"}"#;
        let (responses, _) = run_mcp_str(&ctx, &format!("{missing_params}\n"));
        assert_eq!(
            responses[0]["result"]["protocolVersion"],
            DEFAULT_PROTOCOL_VERSION
        );

        let bad_params = request(4, "initialize", json!("bad"));
        let (responses, _) = run_mcp_str(&ctx, &format!("{bad_params}\n"));
        assert_plain_error(&responses[0], CODE_INVALID_PARAMS);
    }

    #[test]
    fn notifications_without_id_produce_no_response_and_ping_returns_empty_result() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let input = [
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_string(),
            r#"{"jsonrpc":"2.0","method":"ping"}"#.to_string(),
            r#"{"jsonrpc":"2.0","method":"unknown/notification"}"#.to_string(),
            String::new(),
            "   ".to_string(),
            request(7, "ping", json!({})),
        ]
        .join("\n")
            + "\n";
        let (responses, raw) = run_mcp_str(&ctx, &input);
        assert_eq!(raw.lines().count(), 1);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["jsonrpc"], "2.0");
        assert_eq!(responses[0]["id"], 7);
        assert_eq!(responses[0]["result"], json!({}));
    }

    #[test]
    fn tools_list_returns_exact_six_tools_with_closed_schemas() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let line = request(1, "tools/list", json!({}));
        let (responses, _) = run_mcp_str(&ctx, &format!("{line}\n"));
        assert_eq!(responses.len(), 1);
        let tools = response_tools(&responses[0]);
        assert_eq!(tools.len(), 6);
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "lumen_status",
                "lumen_read_log",
                "lumen_nudge",
                "lumen_retry",
                "lumen_cancel",
                "lumen_doctor"
            ]
        );
        for tool in &tools {
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        }
        let by_name = |name: &str| -> Value {
            tools
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap_or_else(|| panic!("missing tool {name}"))
                .clone()
        };

        let status = by_name("lumen_status");
        assert_eq!(
            property_names(&status),
            vec!["issue".to_string(), "repo".to_string()]
        );
        assert!(required_fields(&status).is_empty());
        assert_eq!(
            status["inputSchema"]["properties"]["repo"]["type"],
            "string"
        );
        assert_eq!(
            status["inputSchema"]["properties"]["issue"]["type"],
            "integer"
        );

        let read_log = by_name("lumen_read_log");
        assert_eq!(
            property_names(&read_log),
            vec!["issue".to_string(), "lines".to_string(), "repo".to_string()]
        );
        assert_eq!(required_fields(&read_log), vec!["issue".to_string()]);
        assert_eq!(
            read_log["inputSchema"]["properties"]["issue"]["type"],
            "integer"
        );
        assert_eq!(
            read_log["inputSchema"]["properties"]["repo"]["type"],
            "string"
        );
        assert_eq!(
            read_log["inputSchema"]["properties"]["lines"]["type"],
            "integer"
        );
        assert_eq!(read_log["inputSchema"]["properties"]["lines"]["minimum"], 1);
        assert_eq!(
            read_log["inputSchema"]["properties"]["lines"]["default"],
            50
        );

        let nudge = by_name("lumen_nudge");
        assert_eq!(
            property_names(&nudge),
            vec!["issue".to_string(), "repo".to_string(), "text".to_string()]
        );
        assert_eq!(
            required_fields(&nudge),
            vec!["issue".to_string(), "text".to_string()]
        );
        assert_eq!(nudge["inputSchema"]["properties"]["text"]["type"], "string");
        assert_eq!(nudge["inputSchema"]["properties"]["text"]["minLength"], 1);

        for name in ["lumen_retry", "lumen_cancel"] {
            let tool = by_name(name);
            assert_eq!(
                property_names(&tool),
                vec!["issue".to_string(), "repo".to_string()]
            );
            assert_eq!(required_fields(&tool), vec!["issue".to_string()]);
            assert_eq!(
                tool["inputSchema"]["properties"]["issue"]["type"],
                "integer"
            );
            assert_eq!(tool["inputSchema"]["properties"]["repo"]["type"], "string");
        }

        let doctor = by_name("lumen_doctor");
        assert!(property_names(&doctor).is_empty());
        assert!(required_fields(&doctor).is_empty());
    }

    #[test]
    fn no_shell_or_arbitrary_command_tool_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let line = request(1, "tools/list", json!({}));
        let (responses, _) = run_mcp_str(&ctx, &format!("{line}\n"));
        let tools = response_tools(&responses[0]);
        let forbidden = [
            "command",
            "shell",
            "argv",
            "args",
            "env",
            "environment",
            "path",
            "cwd",
            "file",
            "script",
            "executable",
        ];
        for tool in &tools {
            for property in property_names(tool) {
                assert!(
                    !forbidden.contains(&property.as_str()),
                    "tool {:?} exposes forbidden property {property:?}",
                    tool["name"]
                );
            }
        }
        let serialized = serde_json::to_string(&tools).unwrap().to_ascii_lowercase();
        for needle in ["command", "shell", "argv", "environment", "/bin/"] {
            assert!(
                !serialized.contains(needle),
                "tool definitions must not mention {needle:?}: {serialized}"
            );
        }
        assert_eq!(tools.len(), 6);
    }

    #[test]
    fn invalid_json_unknown_method_and_invalid_request_map_to_protocol_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let input = [
            "{not json".to_string(),
            String::new(),
            r#"{"jsonrpc":"2.0","id":9,"method":"does/not/exist"}"#.to_string(),
            "[]".to_string(),
            r#"{"jsonrpc":"2.0","id":10}"#.to_string(),
            request(11, "ping", json!({})),
        ]
        .join("\n")
            + "\n";
        let (responses, raw) = run_mcp_str(&ctx, &input);
        assert_eq!(raw.lines().count(), 5);
        assert_eq!(responses.len(), 5);

        let parse_message = assert_plain_error(&responses[0], CODE_PARSE_ERROR);
        assert!(parse_message.to_ascii_lowercase().contains("parse"));
        assert_eq!(responses[0]["id"], Value::Null);

        assert_eq!(responses[1]["id"], 9);
        let unknown_message = assert_plain_error(&responses[1], CODE_METHOD_NOT_FOUND);
        assert!(unknown_message.contains("does/not/exist"));

        assert_plain_error(&responses[2], CODE_INVALID_REQUEST);
        assert_eq!(responses[2]["id"], Value::Null);
        assert_eq!(responses[3]["id"], 10);
        assert_plain_error(&responses[3], CODE_INVALID_REQUEST);

        assert_eq!(responses[4]["id"], 11);
        assert_eq!(responses[4]["result"], json!({}));
    }

    #[test]
    fn invalid_params_map_to_minus_32602() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let cases: Vec<(&str, String)> = vec![
            (
                "params not object",
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":[]}"#.to_string(),
            ),
            ("missing name", request(1, "tools/call", json!({}))),
            (
                "non-string name",
                request(1, "tools/call", json!({ "name": 3, "arguments": {} })),
            ),
            (
                "arguments not object",
                request(
                    1,
                    "tools/call",
                    json!({ "name": "lumen_status", "arguments": [] }),
                ),
            ),
            (
                "unknown tool",
                tool_call_request(1, "lumen_shell", json!({})),
            ),
            (
                "status extra argument",
                tool_call_request(1, "lumen_status", json!({ "command": "echo hi" })),
            ),
            (
                "status wrong issue type",
                tool_call_request(1, "lumen_status", json!({ "issue": "5" })),
            ),
            (
                "status float issue",
                tool_call_request(1, "lumen_status", json!({ "issue": 1.5 })),
            ),
            (
                "status wrong repo type",
                tool_call_request(1, "lumen_status", json!({ "repo": 12 })),
            ),
            (
                "read_log missing issue",
                tool_call_request(1, "lumen_read_log", json!({})),
            ),
            (
                "read_log zero lines",
                tool_call_request(1, "lumen_read_log", json!({ "issue": 1, "lines": 0 })),
            ),
            (
                "read_log negative lines",
                tool_call_request(1, "lumen_read_log", json!({ "issue": 1, "lines": -1 })),
            ),
            (
                "read_log float lines",
                tool_call_request(1, "lumen_read_log", json!({ "issue": 1, "lines": 1.5 })),
            ),
            (
                "read_log string lines",
                tool_call_request(1, "lumen_read_log", json!({ "issue": 1, "lines": "5" })),
            ),
            (
                "nudge missing issue",
                tool_call_request(1, "lumen_nudge", json!({ "text": "go" })),
            ),
            (
                "nudge missing text",
                tool_call_request(1, "lumen_nudge", json!({ "issue": 1 })),
            ),
            (
                "nudge non-string text",
                tool_call_request(1, "lumen_nudge", json!({ "issue": 1, "text": 7 })),
            ),
            (
                "nudge empty text",
                tool_call_request(1, "lumen_nudge", json!({ "issue": 1, "text": "" })),
            ),
            (
                "nudge whitespace text",
                tool_call_request(1, "lumen_nudge", json!({ "issue": 1, "text": "   " })),
            ),
            (
                "nudge extra shell argument",
                tool_call_request(
                    1,
                    "lumen_nudge",
                    json!({ "issue": 1, "text": "go", "shell": "sh" }),
                ),
            ),
            (
                "retry missing issue",
                tool_call_request(1, "lumen_retry", json!({})),
            ),
            (
                "retry extra argument",
                tool_call_request(1, "lumen_retry", json!({ "issue": 1, "argv": ["sh"] })),
            ),
            (
                "cancel missing issue",
                tool_call_request(1, "lumen_cancel", json!({})),
            ),
            (
                "doctor extra command argument",
                tool_call_request(1, "lumen_doctor", json!({ "command": "echo hi" })),
            ),
        ];
        for (label, line) in cases {
            let (responses, _) = run_mcp_str(&ctx, &format!("{line}\n"));
            assert_eq!(responses.len(), 1, "{label}");
            assert_plain_error(&responses[0], CODE_INVALID_PARAMS);
        }
        assert!(!ctx.state_log_path().exists());
    }

    #[test]
    fn service_error_classes_map_to_protocol_codes_with_plain_messages() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let usage = call_tool(&ctx, 1, "lumen_status", json!({ "repo": "bad" }));
        let usage_message = assert_plain_error(&usage, CODE_INVALID_PARAMS);
        assert!(usage_message.contains("owner/name"), "{usage_message}");

        let not_found = call_tool(&ctx, 2, "lumen_status", json!({ "repo": "owner/missing" }));
        let not_found_message = assert_plain_error(&not_found, CODE_NOT_FOUND);
        assert!(not_found_message.contains("not configured"));

        let env = FakeEnv::new();
        let env_ctx = env.ctx();
        let store = Store::open(&env_ctx).unwrap();
        insert_repo(&store, "owner/name");
        env.set_file("gh_issue_list_fail", "1");
        let runtime = call_tool(&env_ctx, 3, "lumen_status", json!({}));
        let runtime_message = assert_plain_error(&runtime, CODE_RUNTIME_ERROR);
        assert!(runtime_message.contains("gh"), "{runtime_message}");

        let cases = [
            (LumenError::Usage("bad usage".into()), CODE_INVALID_PARAMS),
            (LumenError::NotFound("missing".into()), CODE_NOT_FOUND),
            (LumenError::Blocked("needs review".into()), CODE_BLOCKED),
            (
                LumenError::Runtime("runtime failed".into()),
                CODE_RUNTIME_ERROR,
            ),
            (
                LumenError::CommandFailed {
                    program: "gh".into(),
                    args: vec!["issue".into(), "list".into()],
                    stdout: String::new(),
                    stderr: "line one\nline two".into(),
                    code: 1,
                },
                CODE_RUNTIME_ERROR,
            ),
        ];
        for (error, expected_code) in cases {
            let rpc = RpcError::from(error);
            assert_eq!(rpc.code, expected_code);
            assert!(!rpc.message.is_empty());
            assert!(!rpc.message.contains('\n'));
        }
        let blocked = RpcError::from(LumenError::Blocked("needs review".into()));
        assert_eq!(blocked.code, CODE_BLOCKED);
        assert_eq!(blocked.message, "needs review");
        let response = error_response(Value::from(1), blocked.code, blocked.message);
        assert_plain_error(&response, CODE_BLOCKED);
    }

    #[test]
    fn status_mcp_matches_cli_json_and_is_read_only() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        let repo = insert_repo(&store, "owner/name");
        let now = now_unix();
        let run_id = insert_run(
            &store,
            "owner/name",
            4,
            "lumen/issue-4-work",
            now + 1_000_000,
            now + 10_000,
        );
        store.set_run_phase(run_id, PHASE_REVIEW).unwrap();
        env.write_issues("owner/name", &[(4, "issue four", "2026-01-01T00:00:00Z")]);

        let repos_before = store.list_repos().unwrap();
        let run_before = store.get_run(run_id).unwrap().unwrap();
        let setting_before = store
            .get_setting(crate::config::SETTING_GLOBAL_MAX_CONCURRENT)
            .unwrap();

        let expected = cli_json(&service::status(&ctx, StatusFilter::default()).unwrap());
        let actual = tool_result(&call_tool(&ctx, 1, "lumen_status", json!({})));
        assert_eq!(actual, expected);

        let filtered_expected = cli_json(
            &service::status(
                &ctx,
                StatusFilter {
                    repo: Some("owner/name".to_string()),
                    issue: Some(4),
                },
            )
            .unwrap(),
        );
        let filtered_actual = tool_result(&call_tool(
            &ctx,
            2,
            "lumen_status",
            json!({ "repo": "owner/name", "issue": 4 }),
        ));
        assert_eq!(filtered_actual, filtered_expected);

        let inferred_expected = cli_json(
            &service::status(
                &ctx,
                StatusFilter {
                    repo: None,
                    issue: Some(4),
                },
            )
            .unwrap(),
        );
        let inferred_actual =
            tool_result(&call_tool(&ctx, 3, "lumen_status", json!({ "issue": 4 })));
        assert_eq!(inferred_actual, inferred_expected);

        assert!(!ctx.state_log_path().exists());
        assert_eq!(store.list_repos().unwrap(), repos_before);
        assert_eq!(store.get_repo(&repo.name).unwrap().unwrap(), repo);
        assert_eq!(store.get_run(run_id).unwrap().unwrap(), run_before);
        assert_eq!(
            store
                .get_setting(crate::config::SETTING_GLOBAL_MAX_CONCURRENT)
                .unwrap(),
            setting_before
        );
        let gh_log = env.gh_log();
        assert!(!gh_log.contains("issue edit"));
        assert!(!gh_log.contains("label create"));
    }

    #[test]
    fn read_log_mcp_matches_cli_json_and_is_read_only() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name");
        let run_id = insert_run(&store, "owner/name", 4, "lumen/issue-4-work", 900, 100);
        store.set_run_phase(run_id, PHASE_IMPLEMENT).unwrap();
        write_log(&ctx, run_id, &numbered_lines(60));

        let log_path = ctx.log_path(run_id);
        let log_before = fs::read(&log_path).unwrap();
        let modified_before = fs::metadata(&log_path).unwrap().modified().unwrap();
        let repos_before = store.list_repos().unwrap();
        let run_before = store.get_run(run_id).unwrap().unwrap();

        let expected = cli_json(
            &service::read_log(
                &ctx,
                &Target {
                    issue: 4,
                    repo: None,
                },
                2,
            )
            .unwrap(),
        );
        let actual = tool_result(&call_tool(
            &ctx,
            1,
            "lumen_read_log",
            json!({ "issue": 4, "lines": 2 }),
        ));
        assert_eq!(actual, expected);
        assert_eq!(actual["total_lines"], 60);
        assert_eq!(actual["lines"], json!(["line-59", "line-60"]));

        let default_expected = cli_json(
            &service::read_log(
                &ctx,
                &Target {
                    issue: 4,
                    repo: Some("owner/name".to_string()),
                },
                service::DEFAULT_LOG_LINES,
            )
            .unwrap(),
        );
        let default_actual = tool_result(&call_tool(
            &ctx,
            2,
            "lumen_read_log",
            json!({ "issue": 4, "repo": "owner/name" }),
        ));
        assert_eq!(default_actual, default_expected);
        assert_eq!(default_actual["lines"].as_array().unwrap().len(), 50);
        assert_eq!(default_actual["lines"][0], "line-11");

        assert_eq!(fs::read(&log_path).unwrap(), log_before);
        assert_eq!(
            fs::metadata(&log_path).unwrap().modified().unwrap(),
            modified_before
        );
        assert!(!ctx.state_log_path().exists());
        assert_eq!(store.list_repos().unwrap(), repos_before);
        assert_eq!(store.get_run(run_id).unwrap().unwrap(), run_before);
    }

    #[test]
    fn doctor_mcp_matches_cli_json_and_is_read_only() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name");
        let clone = ctx.repo_dir("owner/name").unwrap();
        fs::create_dir_all(&clone).unwrap();
        fs::write(clone.join("marker.txt"), "untouched\n").unwrap();
        env.write_labels(
            "owner/name",
            &[
                "ready",
                "working",
                "review",
                "fixing",
                "ci-pending",
                "blocked",
                "human-review",
            ],
        );
        ctx.ensure_state_dir().unwrap();
        ensure_private_dir(&ctx.locks_dir()).unwrap();
        fs::write(ctx.scheduler_lock_path(), "lock\n").unwrap();
        fs::write(ctx.merge_lock_path("owner/name").unwrap(), "merge-lock\n").unwrap();

        let repos_before = store.list_repos().unwrap();
        let expected = cli_json(&service::doctor(&ctx).unwrap());
        let actual = tool_result(&call_tool(&ctx, 1, "lumen_doctor", json!({})));
        assert_eq!(actual, expected);
        assert_eq!(actual["ok"], true);

        assert!(!ctx.state_log_path().exists());
        assert_eq!(store.list_repos().unwrap(), repos_before);
        assert_eq!(
            fs::read_to_string(clone.join("marker.txt")).unwrap(),
            "untouched\n"
        );
        assert_eq!(
            fs::read_to_string(ctx.scheduler_lock_path()).unwrap(),
            "lock\n"
        );
        assert_eq!(
            fs::read_to_string(ctx.merge_lock_path("owner/name").unwrap()).unwrap(),
            "merge-lock\n"
        );
        let gh_log = env.gh_log();
        assert!(gh_log.contains("auth status"));
        assert!(!gh_log.contains("label create"));
        assert!(!gh_log.contains("issue edit"));
        let git_log = env.git_log();
        assert!(git_log.contains("--version"));
        assert!(git_log.contains("ls-remote"));
        assert!(!git_log.contains("clone"));
        assert!(!git_log.contains("fetch"));
        assert!(!git_log.contains("worktree"));
    }

    #[test]
    fn retry_mcp_matches_cli_json_and_audits_mcp() {
        let cli_dir = tempfile::tempdir().unwrap();
        let cli_ctx = Ctx::with_state_dir(cli_dir.path().join("state"));
        let cli_store = Store::open(&cli_ctx).unwrap();
        insert_repo(&cli_store, "owner/name");
        let now = now_unix();
        let cli_run = insert_run(
            &cli_store,
            "owner/name",
            5,
            "lumen/issue-5-work",
            now + 1000,
            now - 10,
        );
        cli_store.set_run_phase(cli_run, PHASE_IMPLEMENT).unwrap();
        let cli_result = cli_json(
            &service::retry(
                &cli_ctx,
                &Target {
                    issue: 5,
                    repo: None,
                },
                Client::Cli,
            )
            .unwrap(),
        );
        let cli_audit = audit_records(&cli_ctx);

        let mcp_dir = tempfile::tempdir().unwrap();
        let mcp_ctx = Ctx::with_state_dir(mcp_dir.path().join("state"));
        let mcp_store = Store::open(&mcp_ctx).unwrap();
        insert_repo(&mcp_store, "owner/name");
        let mcp_run = insert_run(
            &mcp_store,
            "owner/name",
            5,
            "lumen/issue-5-work",
            now + 1000,
            now - 10,
        );
        mcp_store.set_run_phase(mcp_run, PHASE_IMPLEMENT).unwrap();
        let line = tool_call_request(1, "lumen_retry", json!({ "issue": 5 }));
        let (responses, raw) = run_mcp_str(&mcp_ctx, &format!("{line}\n"));
        assert_eq!(responses.len(), 1);
        assert!(!raw.contains("client="));
        assert!(!raw.contains("action="));
        let mcp_result = tool_result(&responses[0]);
        let mcp_audit = audit_records(&mcp_ctx);

        assert_eq!(mcp_result, cli_result);
        assert_eq!(mcp_result["repo"], "owner/name");
        assert_eq!(mcp_result["issue"], 5);
        assert_eq!(mcp_result["run_id"], cli_run);
        assert_eq!(mcp_result["phase"], PHASE_IMPLEMENT);
        assert_eq!(mcp_result["lease_expired"], true);
        let after = now_unix();
        assert!(mcp_store.get_run(mcp_run).unwrap().unwrap().lease_until <= after);
        assert!(cli_store.get_run(cli_run).unwrap().unwrap().lease_until <= after);

        assert_eq!(cli_audit.len(), 1);
        assert_eq!(mcp_audit.len(), 1);
        fields_contain(
            &cli_audit[0],
            &[
                "client=cli",
                "action=retry",
                "repo=owner/name",
                "issue=5",
                &format!("run_id={cli_run}"),
            ],
        );
        fields_contain(
            &mcp_audit[0],
            &[
                "client=mcp",
                "action=retry",
                "repo=owner/name",
                "issue=5",
                &format!("run_id={mcp_run}"),
            ],
        );
        assert_eq!(
            comparable_audit(&mcp_audit[0]),
            comparable_audit(&cli_audit[0])
        );
    }

    #[test]
    fn nudge_mcp_matches_cli_json_and_audits_mcp() {
        let cli_dir = tempfile::tempdir().unwrap();
        let cli_ctx = Ctx::with_state_dir(cli_dir.path().join("state"));
        let cli_store = Store::open(&cli_ctx).unwrap();
        insert_repo(&cli_store, "owner/name");
        let cli_run = insert_run(&cli_store, "owner/name", 8, "lumen/issue-8-work", 500, 100);
        cli_store.set_run_phase(cli_run, PHASE_IMPLEMENT).unwrap();
        let cli_listener = spawn_steer_listener(&cli_ctx, cli_run);
        let cli_result = cli_json(
            &service::nudge(
                &cli_ctx,
                &Target {
                    issue: 8,
                    repo: None,
                },
                "use the existing helper",
                Client::Cli,
            )
            .unwrap(),
        );
        let cli_steer = cli_listener.join().unwrap();
        let cli_audit = audit_records(&cli_ctx);

        let mcp_dir = tempfile::tempdir().unwrap();
        let mcp_ctx = Ctx::with_state_dir(mcp_dir.path().join("state"));
        let mcp_store = Store::open(&mcp_ctx).unwrap();
        insert_repo(&mcp_store, "owner/name");
        let mcp_run = insert_run(&mcp_store, "owner/name", 8, "lumen/issue-8-work", 500, 100);
        mcp_store.set_run_phase(mcp_run, PHASE_IMPLEMENT).unwrap();
        let mcp_listener = spawn_steer_listener(&mcp_ctx, mcp_run);
        let line = tool_call_request(
            1,
            "lumen_nudge",
            json!({ "issue": 8, "text": "use the existing helper" }),
        );
        let (responses, raw) = run_mcp_str(&mcp_ctx, &format!("{line}\n"));
        assert_eq!(responses.len(), 1);
        assert!(!raw.contains("client="));
        assert!(!raw.contains("action="));
        let mcp_result = tool_result(&responses[0]);
        let mcp_steer = mcp_listener.join().unwrap();
        let mcp_audit = audit_records(&mcp_ctx);

        assert_eq!(mcp_result, cli_result);
        assert_eq!(mcp_result["repo"], "owner/name");
        assert_eq!(mcp_result["issue"], 8);
        assert_eq!(mcp_result["run_id"], cli_run);
        assert_eq!(mcp_result["phase"], PHASE_IMPLEMENT);
        assert_eq!(mcp_result["delivered"], true);
        assert_eq!(
            cli_steer.trim(),
            r#"{"type":"steer","message":"use the existing helper"}"#
        );
        assert_eq!(mcp_steer.trim(), cli_steer.trim());

        assert_eq!(cli_audit.len(), 1);
        assert_eq!(mcp_audit.len(), 1);
        fields_contain(
            &cli_audit[0],
            &[
                "client=cli",
                "action=nudge",
                "repo=owner/name",
                "issue=8",
                &format!("run_id={cli_run}"),
            ],
        );
        fields_contain(
            &mcp_audit[0],
            &[
                "client=mcp",
                "action=nudge",
                "repo=owner/name",
                "issue=8",
                &format!("run_id={mcp_run}"),
            ],
        );
        assert_eq!(
            comparable_audit(&mcp_audit[0]),
            comparable_audit(&cli_audit[0])
        );
    }

    #[test]
    fn cancel_mcp_matches_cli_json_and_audits_mcp() {
        let now = now_unix();
        let cli_result = {
            let env = FakeEnv::new();
            let ctx = env.ctx();
            let store = Store::open(&ctx).unwrap();
            insert_repo(&store, "owner/name");
            let run_id = insert_run(
                &store,
                "owner/name",
                9,
                "lumen/issue-9-work",
                now + 1000,
                now - 10,
            );
            store.set_run_phase(run_id, PHASE_IMPLEMENT).unwrap();
            fs::create_dir_all(ctx.repo_dir("owner/name").unwrap()).unwrap();
            let result = service::cancel(
                &ctx,
                &Target {
                    issue: 9,
                    repo: None,
                },
                Client::Cli,
            )
            .unwrap();
            let value = cli_json(&result);
            let audit = audit_records(&ctx);
            assert_eq!(value["run_id"], run_id);
            assert_eq!(audit.len(), 1);
            fields_contain(
                &audit[0],
                &[
                    "client=cli",
                    "action=cancel",
                    "repo=owner/name",
                    "issue=9",
                    &format!("run_id={run_id}"),
                ],
            );
            (
                value,
                comparable_audit(&audit[0]),
                env.gh_log(),
                env.git_log(),
            )
        };

        let (mcp_result, mcp_comparable_audit, mcp_run_id) = {
            let env = FakeEnv::new();
            let ctx = env.ctx();
            let store = Store::open(&ctx).unwrap();
            insert_repo(&store, "owner/name");
            let run_id = insert_run(
                &store,
                "owner/name",
                9,
                "lumen/issue-9-work",
                now + 1000,
                now - 10,
            );
            store.set_run_phase(run_id, PHASE_IMPLEMENT).unwrap();
            fs::create_dir_all(ctx.repo_dir("owner/name").unwrap()).unwrap();
            let line = tool_call_request(1, "lumen_cancel", json!({ "issue": 9 }));
            let (responses, raw) = run_mcp_str(&ctx, &format!("{line}\n"));
            assert_eq!(responses.len(), 1);
            assert!(!raw.contains("client="));
            assert!(!raw.contains("action="));
            let value = tool_result(&responses[0]);
            let audit = audit_records(&ctx);
            assert_eq!(value["run_id"], run_id);
            assert_eq!(value["repo"], "owner/name");
            assert_eq!(value["issue"], 9);
            assert_eq!(value["cancelled"], true);
            assert_eq!(value["cleaned_worktree"], false);
            assert_eq!(value["deleted_branch"], false);
            assert_eq!(
                value["labels_removed"],
                json!([
                    "ready",
                    "working",
                    "review",
                    "fixing",
                    "ci-pending",
                    "blocked"
                ])
            );
            let run = store.get_run(run_id).unwrap().unwrap();
            assert_eq!(run.phase, PHASE_DONE);
            assert_eq!(run.blocked_reason.as_deref(), Some("cancelled"));
            assert!(ctx.run_dir(run_id).join("cancel").exists());
            assert_eq!(audit.len(), 1);
            fields_contain(
                &audit[0],
                &[
                    "client=mcp",
                    "action=cancel",
                    "repo=owner/name",
                    "issue=9",
                    &format!("run_id={run_id}"),
                ],
            );
            let gh_log = env.gh_log();
            assert!(
                gh_log.contains(
                    "issue edit 9 --remove-label ready,working,review,fixing,ci-pending,blocked --repo owner/name"
                ),
                "gh log: {gh_log}"
            );
            let git_log = env.git_log();
            assert!(git_log.contains("worktree prune"));
            (value, comparable_audit(&audit[0]), run_id)
        };

        assert_eq!(mcp_result, cli_result.0);
        assert_eq!(mcp_comparable_audit, cli_result.1);
        assert_eq!(mcp_run_id, cli_result.0["run_id"].as_i64().unwrap());
        assert!(cli_result.2.contains("issue edit 9"));
        assert!(cli_result.3.contains("worktree prune"));
    }

    #[test]
    fn read_tools_leave_state_and_audit_untouched() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name");
        let run_id = insert_run(&store, "owner/name", 4, "lumen/issue-4-work", 900, 100);
        store.set_run_phase(run_id, PHASE_IMPLEMENT).unwrap();
        write_log(&ctx, run_id, &numbered_lines(5));
        env.write_issues("owner/name", &[(4, "issue four", "2026-01-01T00:00:00Z")]);
        env.write_labels(
            "owner/name",
            &[
                "ready",
                "working",
                "review",
                "fixing",
                "ci-pending",
                "blocked",
                "human-review",
            ],
        );
        let clone = ctx.repo_dir("owner/name").unwrap();
        fs::create_dir_all(&clone).unwrap();
        fs::write(clone.join("marker.txt"), "untouched\n").unwrap();
        ctx.ensure_state_dir().unwrap();
        ensure_private_dir(&ctx.locks_dir()).unwrap();

        let log_path = ctx.log_path(run_id);
        let log_before = fs::read(&log_path).unwrap();
        let log_modified_before = fs::metadata(&log_path).unwrap().modified().unwrap();
        let repos_before = store.list_repos().unwrap();
        let run_before = store.get_run(run_id).unwrap().unwrap();
        let setting_before = store
            .get_setting(crate::config::SETTING_GLOBAL_MAX_CONCURRENT)
            .unwrap();

        let responses = run_mcp_lines(
            &ctx,
            &[
                tool_call_request(1, "lumen_status", json!({})),
                tool_call_request(2, "lumen_read_log", json!({ "issue": 4, "lines": 2 })),
                tool_call_request(3, "lumen_doctor", json!({})),
            ],
        );
        assert_eq!(responses.len(), 3);
        for response in &responses {
            tool_result(response);
        }

        assert!(!ctx.state_log_path().exists());
        assert_eq!(fs::read(&log_path).unwrap(), log_before);
        assert_eq!(
            fs::metadata(&log_path).unwrap().modified().unwrap(),
            log_modified_before
        );
        assert_eq!(store.list_repos().unwrap(), repos_before);
        assert_eq!(store.get_run(run_id).unwrap().unwrap(), run_before);
        assert_eq!(
            store
                .get_setting(crate::config::SETTING_GLOBAL_MAX_CONCURRENT)
                .unwrap(),
            setting_before
        );
        assert_eq!(
            fs::read_to_string(clone.join("marker.txt")).unwrap(),
            "untouched\n"
        );
        let gh_log = env.gh_log();
        assert!(!gh_log.contains("issue edit"));
        assert!(!gh_log.contains("label create"));
        let git_log = env.git_log();
        assert!(!git_log.contains("clone"));
        assert!(!git_log.contains("fetch"));
        assert!(!git_log.contains("worktree"));
    }

    #[test]
    fn stdout_contains_only_protocol_responses() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name");
        let now = now_unix();
        let run_id = insert_run(
            &store,
            "owner/name",
            5,
            "lumen/issue-5-work",
            now + 1000,
            now - 10,
        );
        store.set_run_phase(run_id, PHASE_IMPLEMENT).unwrap();

        let input = [
            request(1, "initialize", json!({ "protocolVersion": "2024-11-05" })),
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_string(),
            "{bad json".to_string(),
            r#"{"jsonrpc":"2.0","id":2,"method":"missing/method"}"#.to_string(),
            request(3, "ping", json!({})),
            tool_call_request(4, "lumen_retry", json!({ "issue": 5 })),
        ]
        .join("\n")
            + "\n";
        let (responses, raw) = run_mcp_str(&ctx, &input);
        assert_eq!(responses.len(), 5);
        for (line, response) in raw.lines().zip(&responses) {
            let object = response.as_object().unwrap();
            assert_eq!(object.get("jsonrpc").and_then(Value::as_str), Some("2.0"));
            assert!(object.contains_key("id"));
            assert!(object.contains_key("result") ^ object.contains_key("error"));
            assert!(!line.contains("lumen mcp:"));
            assert!(!line.contains("client="));
            assert!(!line.contains("action="));
        }
        assert!(!raw.contains("client="));
        let audit = audit_records(&ctx);
        assert_eq!(audit.len(), 1);
        fields_contain(&audit[0], &["client=mcp", "action=retry"]);
    }

    #[test]
    fn serve_io_stops_at_eof_and_accepts_a_final_line_without_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let mut output = Vec::new();
        serve_io(&ctx, Cursor::new(b""), &mut output).unwrap();
        assert!(output.is_empty());

        let line = request(1, "ping", json!({}));
        let mut output = Vec::new();
        serve_io(&ctx, Cursor::new(line.as_bytes()), &mut output).unwrap();
        let raw = String::from_utf8(output).unwrap();
        assert_eq!(raw.lines().count(), 1);
        let response: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"], json!({}));
    }
}
