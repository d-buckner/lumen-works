use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde_json::Value;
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
if [ "$1" = "repo" ] && [ "$2" = "view" ]; then
  if [ -f "$root/default_branch" ]; then
    branch=$(cat "$root/default_branch")
  else
    branch="main"
  fi
  printf '{"defaultBranchRef":{"name":"%s"}}\n' "$branch"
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
  f="$root/issues-$key.json"
  if [ -f "$f" ]; then cat "$f"; else printf '[]\n'; fi
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  f="$root/prs-$key.json"
  if [ -f "$f" ]; then cat "$f"; else printf '[]\n'; fi
  exit 0
fi
if [ "$1" = "issue" ] && [ "$2" = "edit" ]; then
  issue="$3"
  if [ -f "$root/block_edit_$issue" ] && [ ! -f "$root/edit_blocked_$issue" ]; then
    : > "$root/edit_blocked_$issue"
    : > "$root/edit_started_$issue"
    while [ -f "$root/block_edit_$issue" ]; do sleep 0.05; done
  fi
  if [ -f "$root/fail_edit" ]; then
    printf 'label edit failed\n' >&2
    exit 1
  fi
  printf '%s\n' "$*" >> "$root/gh_success.log"
  exit 0
fi
if [ "$1" = "issue" ] && [ "$2" = "view" ]; then
  if [ -f "$root/hold_issue_view" ]; then
    while [ -f "$root/hold_issue_view" ]; do sleep 0.05; done
  fi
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
if [ "$1" = "clone" ]; then
  dest="$3"
  mkdir -p "$dest"
  if [ -f "$root/template_body" ]; then
    mkdir -p "$dest/.github/ISSUE_TEMPLATE"
    cp "$root/template_body" "$dest/.github/ISSUE_TEMPLATE/lumen-task.md"
  fi
  exit 0
fi
if [ "$1" = "fetch" ]; then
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
  exit 1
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

struct CliEnv {
    _dir: TempDir,
    root: PathBuf,
    state: PathBuf,
    bin: PathBuf,
}

impl CliEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = root.join("state");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let root_text = root.display().to_string();
        write_script(&bin.join("gh"), &GH_SCRIPT.replace("__ROOT__", &root_text));
        write_script(
            &bin.join("git"),
            &GIT_SCRIPT.replace("__ROOT__", &root_text),
        );
        write_script(&bin.join("pi"), "#!/bin/sh\nexit 0\n");
        fs::write(
            root.join("template_body"),
            include_str!("../docs/issue-template.md"),
        )
        .unwrap();
        Self {
            _dir: dir,
            root,
            state,
            bin,
        }
    }

    fn path_env(&self) -> OsString {
        let mut paths = vec![self.bin.as_os_str().to_os_string()];
        if let Some(old) = env::var_os("PATH") {
            paths.extend(env::split_paths(&old).map(|path| path.into_os_string()));
        }
        env::join_paths(paths).unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lumen"));
        command
            .args(args)
            .env("LUMEN_STATE_DIR", &self.state)
            .env("PATH", self.path_env())
            .env_remove("NO_COLOR");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn db(&self) -> Connection {
        let path = self.state.join("lumen.db");
        if !path.exists() {
            let out = self.run(&["status", "--json"]);
            assert!(
                out.status.success(),
                "could not initialize state: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let conn = Connection::open(path).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn
    }

    fn write_labels(&self, repo: &str, labels: &[&str]) {
        let entries: Vec<String> = labels
            .iter()
            .map(|label| format!(r#"{{"name":"{label}"}}"#))
            .collect();
        fs::write(
            self.root
                .join(format!("labels-{}.json", repo.replace('/', "_"))),
            format!("[{}]", entries.join(",")),
        )
        .unwrap();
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
        fs::write(
            self.root
                .join(format!("issues-{}.json", repo.replace('/', "_"))),
            format!("[{}]", entries.join(",")),
        )
        .unwrap();
    }

    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap_or_default()
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn insert_repo(conn: &Connection, name: &str, max_concurrent: i64) {
    conn.execute(
        "INSERT INTO repos (name, base_branch, ready_label, max_concurrent, max_auto_diff_lines, validate_command, pr_body_check, base_push_checks, high_risk_paths, agent_command)
         VALUES (?1, 'main', 'ready', ?2, 400, './validate', NULL, NULL, NULL, 'pi')",
        params![name, max_concurrent],
    )
    .unwrap();
}

fn insert_run(
    conn: &Connection,
    repo: &str,
    issue: i64,
    phase: &str,
    branch: &str,
    lease_until: i64,
    started_at: i64,
    pr: Option<i64>,
    blocked_reason: Option<&str>,
) -> i64 {
    conn.execute(
        "INSERT INTO runs (repo, issue, phase, branch, session_id, base_sha, head_sha, pr_number, lease_until, started_at, updated_at, blocked_reason)
         VALUES (?1, ?2, ?3, ?4, NULL, NULL, NULL, ?5, ?6, ?7, ?7, ?8)",
        params![
            repo,
            issue,
            phase,
            branch,
            pr,
            lease_until,
            started_at,
            blocked_reason
        ],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn write_log(env: &CliEnv, run_id: i64, lines: &[String]) {
    let dir = env.state.join("runs").join(run_id.to_string());
    fs::create_dir_all(&dir).unwrap();
    let mut text = lines.join("\n");
    if !lines.is_empty() {
        text.push('\n');
    }
    fs::write(dir.join("run.log"), text).unwrap();
}

fn write_numbered_log(env: &CliEnv, run_id: i64, count: usize) {
    let lines: Vec<String> = (1..=count).map(|index| format!("line-{index}")).collect();
    write_log(env, run_id, &lines);
}

fn json_line(out: &Output) -> Value {
    let stdout = String::from_utf8(out.stdout.clone()).unwrap();
    let trimmed = stdout.trim_end();
    assert_eq!(
        trimmed.lines().count(),
        1,
        "expected one JSON line on stdout, got {stdout:?}"
    );
    serde_json::from_str(trimmed).unwrap_or_else(|err| panic!("invalid JSON {trimmed:?}: {err}"))
}

fn assert_usage_error(env: &CliEnv, args: &[&str]) {
    let out = env.run(args);
    assert_eq!(
        out.status.code(),
        Some(2),
        "args {args:?} stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "usage error wrote stdout for {args:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let trimmed = stderr.trim();
    assert!(!trimmed.is_empty(), "usage error was silent for {args:?}");
    assert_eq!(
        trimmed.lines().count(),
        1,
        "usage error must be one sentence for {args:?}: {stderr:?}"
    );
    assert!(!trimmed.contains("panicked"), "panic leaked for {args:?}");
}

#[test]
fn cli_help_lists_commands_examples_and_exit_codes_for_every_command() {
    let env = CliEnv::new();
    let top = env.run(&["--help"]);
    assert!(top.status.success());
    let top_text = String::from_utf8_lossy(&top.stdout).to_string();
    assert!(top_text.contains("Exit codes:"));
    for needle in [
        "repo add",
        "repo set",
        "config set",
        "run",
        "run-issue",
        "status",
        "attach",
        "nudge",
        "logs",
        "retry",
        "cancel",
        "doctor",
        "migrate",
        "mcp",
        "lumen repo add owner/name --validate './scripts/validate --tier pr'",
        "lumen repo set owner/name max_concurrent 2",
        "lumen config set global_max_concurrent 2",
    ] {
        assert!(
            top_text.contains(needle),
            "top help missing {needle:?}:\n{top_text}"
        );
    }

    let commands: &[&[&str]] = &[
        &["repo", "--help"],
        &["repo", "add", "--help"],
        &["repo", "set", "--help"],
        &["config", "--help"],
        &["config", "set", "--help"],
        &["run", "--help"],
        &["run-issue", "--help"],
        &["status", "--help"],
        &["attach", "--help"],
        &["nudge", "--help"],
        &["logs", "--help"],
        &["retry", "--help"],
        &["cancel", "--help"],
        &["doctor", "--help"],
        &["migrate", "--help"],
        &["mcp", "--help"],
    ];
    for args in commands {
        let out = env.run(args);
        assert!(out.status.success(), "help failed for {args:?}");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("Example:"),
            "missing example in {args:?}: {text}"
        );
        assert!(
            text.contains("Exit codes: 0 success"),
            "missing exit codes in {args:?}: {text}"
        );
        for code in ["1 runtime", "2 usage", "3 blocked", "4 target"] {
            assert!(text.contains(code), "missing exit code {code} in {args:?}");
        }
    }
}

#[test]
fn cli_usage_errors_exit_2_with_one_plain_sentence() {
    let env = CliEnv::new();
    let cases: &[&[&str]] = &[
        &[],
        &["bogus"],
        &["status", "--bogus"],
        &["repo"],
        &["config"],
        &["repo", "bogus"],
        &["config", "bogus"],
        &["repo", "add"],
        &["repo", "add", "owner/name"],
        &["repo", "add", "owner/name", "--validate"],
        &[
            "repo",
            "add",
            "owner/name",
            "--validate",
            "./v",
            "--max-concurrent",
            "0",
        ],
        &[
            "repo",
            "add",
            "owner/name",
            "--validate",
            "./v",
            "--max-concurrent",
            "abc",
        ],
        &[
            "repo",
            "add",
            "owner/name",
            "--validate",
            "./v",
            "--max-auto-diff-lines",
            "-1",
        ],
        &["repo", "add", "owner/name", "--validate", "./v", "--bogus"],
        &["repo", "set", "owner/name", "max_concurrent", "0"],
        &["repo", "set", "owner/name", "max_concurrent", "abc"],
        &["repo", "set", "owner/name", "unknown", "2"],
        &["repo", "set", "owner/name", "max_concurrent"],
        &["config", "set", "unknown", "2"],
        &["config", "set", "global_max_concurrent", "abc"],
        &["config", "set", "global_max_concurrent", "0"],
        &["config", "set", "global_max_concurrent", "-1"],
        &["run", "extra"],
        &["run-issue", "abc"],
        &["run-issue", "0"],
        &["run-issue"],
        &["status", "--issue", "abc"],
        &["status", "--issue", "0"],
        &["status", "extra"],
        &["attach"],
        &["attach", "0"],
        &["attach", "4", "--json"],
        &["attach", "4", "--bogus"],
        &["nudge", "4"],
        &["nudge", "4", ""],
        &["nudge", "4", "   "],
        &["nudge", "abc", "text"],
        &["logs"],
        &["logs", "4", "--lines", "0"],
        &["logs", "4", "--lines", "abc"],
        &["logs", "4", "--lines", "-1"],
        &["logs", "4", "--follow", "--json"],
        &["logs", "4", "extra"],
        &["retry"],
        &["retry", "abc"],
        &["cancel"],
        &["cancel", "0"],
        &["doctor", "extra"],
        &["mcp", "--json"],
        &["mcp", "extra"],
    ];
    for args in cases {
        assert_usage_error(&env, args);
    }
}

#[test]
fn cli_repo_add_set_and_config_set_print_human_and_json() {
    let env = CliEnv::new();
    let out = env.run(&[
        "repo",
        "add",
        "owner/name",
        "--validate",
        "./validate",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "repo add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value = json_line(&out);
    assert_eq!(value["name"], "owner/name");
    assert_eq!(value["base_branch"], "main");
    assert_eq!(value["ready_label"], "ready");
    assert_eq!(value["max_concurrent"], 1);
    assert_eq!(value["max_auto_diff_lines"], 400);
    assert_eq!(value["validate_command"], "./validate");
    assert_eq!(value["agent_command"], "pi");
    assert!(value["clone_path"]
        .as_str()
        .unwrap()
        .ends_with("repos/owner/name"));
    assert!(value["issue_template_note"]
        .as_str()
        .unwrap()
        .contains("matches the task contract"));
    assert_eq!(
        value["labels_created"],
        serde_json::json!([
            "ready",
            "working",
            "review",
            "fixing",
            "ci-pending",
            "blocked",
            "human-review"
        ])
    );
    assert_eq!(value["labels_present"], serde_json::json!([]));

    let human = env.run(&[
        "repo",
        "add",
        "owner/other",
        "--validate",
        "./check --tier pr",
        "--base",
        "develop",
        "--ready-label",
        "go",
        "--max-concurrent",
        "2",
        "--pr-body-check",
        "sh check-body",
        "--base-push-check",
        "cargo test",
        "--base-push-check",
        "cargo clippy",
        "--high-risk-path",
        "internal/auth/",
        "--agent-command",
        "pi",
    ]);
    assert!(
        human.status.success(),
        "human repo add failed: {}",
        String::from_utf8_lossy(&human.stderr)
    );
    let human_text = String::from_utf8_lossy(&human.stdout).to_string();
    for needle in [
        "repository owner/other",
        "base branch: develop",
        "labels created:",
        "labels present:",
        "clone path:",
        "issue template:",
    ] {
        assert!(
            human_text.contains(needle),
            "repo add output missing {needle:?}:\n{human_text}"
        );
    }

    let set_json = env.run(&["repo", "set", "owner/name", "max_concurrent", "3", "--json"]);
    assert!(set_json.status.success());
    let set_value = json_line(&set_json);
    assert_eq!(set_value["name"], "owner/name");
    assert_eq!(set_value["max_concurrent"], 3);
    assert_eq!(set_value["base_branch"], "main");
    let set_human = env.run(&["repo", "set", "owner/name", "max_concurrent", "4"]);
    assert!(set_human.status.success());
    let set_human_text = String::from_utf8_lossy(&set_human.stdout).to_string();
    assert!(set_human_text.contains("owner/name") && set_human_text.contains('4'));

    let config_json = env.run(&["config", "set", "global_max_concurrent", "2", "--json"]);
    assert!(config_json.status.success());
    let config_value = json_line(&config_json);
    assert_eq!(config_value["key"], "global_max_concurrent");
    assert_eq!(config_value["value"], "2");
    let config_human = env.run(&["config", "set", "global_max_concurrent", "5"]);
    assert!(config_human.status.success());
    let config_human_text = String::from_utf8_lossy(&config_human.stdout).to_string();
    assert!(config_human_text.contains("global_max_concurrent"));
    assert!(config_human_text.contains('5'));
}

#[test]
fn cli_doctor_reports_human_and_json_and_exits_3_on_failure() {
    let env = CliEnv::new();
    let add = env.run(&["repo", "add", "owner/name", "--validate", "./validate"]);
    assert!(
        add.status.success(),
        "repo add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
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

    let healthy_json = env.run(&["doctor", "--json"]);
    assert!(healthy_json.status.success());
    let value = json_line(&healthy_json);
    assert_eq!(value["ok"], true);
    let checks = value["checks"].as_array().unwrap();
    for name in [
        "gh auth",
        "git",
        "state dir",
        "state db",
        "agent pi",
        "locks",
        "repo owner/name clone",
        "repo owner/name labels",
        "repo owner/name access",
    ] {
        assert!(
            checks
                .iter()
                .any(|check| check["name"] == name && check["ok"] == true),
            "doctor missing healthy check {name}: {checks:?}"
        );
    }
    let healthy_human = env.run(&["doctor"]);
    assert!(healthy_human.status.success());
    let healthy_text = String::from_utf8_lossy(&healthy_human.stdout).to_string();
    assert!(healthy_text.contains("OK") && healthy_text.contains("gh auth"));

    fs::write(env.root.join("gh_auth_fail"), "1").unwrap();
    let failing_json = env.run(&["doctor", "--json"]);
    assert_eq!(failing_json.status.code(), Some(3));
    let fail_value = json_line(&failing_json);
    assert_eq!(fail_value["ok"], false);
    assert!(fail_value["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|check| check["name"] == "gh auth" && check["ok"] == false));
    let failing_human = env.run(&["doctor"]);
    assert_eq!(failing_human.status.code(), Some(3));
    let fail_text = String::from_utf8_lossy(&failing_human.stdout).to_string();
    assert!(fail_text.contains("FAIL"), "doctor output: {fail_text}");
    assert!(fail_text.contains("gh auth"), "doctor output: {fail_text}");

    let empty = CliEnv::new();
    let missing = empty.run(&["doctor", "--json"]);
    assert_eq!(missing.status.code(), Some(3));
    let missing_value = json_line(&missing);
    assert_eq!(missing_value["ok"], false);
}

#[test]
fn cli_status_shows_limits_queue_runs_lease_pause_and_exits_3_on_blocked() {
    let env = CliEnv::new();
    let conn = env.db();
    insert_repo(&conn, "owner/name", 2);
    conn.execute(
        "INSERT INTO settings (key, value) VALUES ('global_max_concurrent', '3')",
        [],
    )
    .unwrap();
    let now = now_unix();
    let live_id = insert_run(
        &conn,
        "owner/name",
        4,
        "review",
        "lumen/issue-4-work",
        now + 1000,
        now - 120,
        Some(5),
        None,
    );
    let blocked_id = insert_run(
        &conn,
        "owner/name",
        2,
        "blocked",
        "lumen/issue-2-work",
        0,
        now - 100,
        None,
        Some("needs input"),
    );
    insert_run(
        &conn,
        "owner/name",
        6,
        "implement",
        "lumen/issue-6-work",
        now - 50,
        now - 7200,
        None,
        None,
    );
    env.write_issues(
        "owner/name",
        &[(12, "Fix the thing", "2026-01-01T00:00:00Z")],
    );
    fs::write(env.state.join("queue.paused"), "main branch CI failed\n").unwrap();

    let human = env.run(&["status"]);
    assert_eq!(human.status.code(), Some(3));
    let text = String::from_utf8_lossy(&human.stdout).to_string();
    for needle in [
        "paused: main branch CI failed",
        "Limits",
        "2/3 active, 1 free",
        "Repositories",
        "owner/name",
        "2/2",
        "Queue",
        "Fix the thing",
        "Runs",
        "review",
        "#5",
        "2m",
        "live",
        "expired",
        "needs input",
        "lumen/issue-4-work",
    ] {
        assert!(
            text.contains(needle),
            "status output missing {needle:?}:\n{text}"
        );
    }

    let json_out = env.run(&["status", "--json"]);
    assert_eq!(json_out.status.code(), Some(3));
    let value = json_line(&json_out);
    assert_eq!(value["paused"], "main branch CI failed");
    assert_eq!(value["limits"]["global_max_concurrent"], 3);
    assert_eq!(value["limits"]["global_active"], 2);
    assert_eq!(value["limits"]["remaining_slots"], 1);
    assert_eq!(value["repos"][0]["name"], "owner/name");
    assert_eq!(value["repos"][0]["max_concurrent"], 2);
    assert_eq!(value["repos"][0]["active_run_count"], 2);
    assert_eq!(value["queue"][0]["issue"], 12);
    assert_eq!(value["queue"][0]["title"], "Fix the thing");
    let runs = value["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 3);
    assert!(runs.iter().any(|run| run["id"] == live_id
        && run["phase"] == "review"
        && run["pr_number"] == 5
        && run["lease_expired"] == false));
    assert!(runs.iter().any(|run| run["id"] == blocked_id
        && run["phase"] == "blocked"
        && run["blocked_reason"] == "needs input"));

    let no_blocked = env.run(&["status", "--issue", "4", "--json"]);
    assert_eq!(no_blocked.status.code(), Some(0));
    let filtered = json_line(&no_blocked);
    assert_eq!(filtered["runs"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["runs"][0]["issue"], 4);

    let repo_filter = env.run(&["status", "--repo", "owner/name"]);
    assert_eq!(repo_filter.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&repo_filter.stdout).contains("owner/name"));

    let missing = env.run(&["status", "--repo", "missing/repo"]);
    assert_eq!(missing.status.code(), Some(4));
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr)
            .trim()
            .lines()
            .count(),
        1
    );
}

#[test]
fn cli_logs_tail_json_blocked_follow_and_missing_run_exit_codes() {
    let env = CliEnv::new();
    let conn = env.db();
    insert_repo(&conn, "owner/name", 1);
    let run_id = insert_run(
        &conn,
        "owner/name",
        4,
        "implement",
        "lumen/issue-4-work",
        now_unix() + 1000,
        now_unix() - 10,
        None,
        None,
    );
    write_numbered_log(&env, run_id, 60);

    let tail = env.run(&["logs", "4", "--lines", "3"]);
    assert!(tail.status.success());
    assert_eq!(
        String::from_utf8_lossy(&tail.stdout)
            .trim()
            .lines()
            .collect::<Vec<_>>(),
        vec!["line-58", "line-59", "line-60"]
    );

    let json_out = env.run(&["logs", "4", "--lines", "3", "--json"]);
    assert!(json_out.status.success());
    let value = json_line(&json_out);
    assert_eq!(value["repo"], "owner/name");
    assert_eq!(value["issue"], 4);
    assert_eq!(value["run_id"], run_id);
    assert_eq!(value["phase"], "implement");
    assert_eq!(value["total_lines"], 60);
    assert_eq!(
        value["lines"],
        serde_json::json!(["line-58", "line-59", "line-60"])
    );
    assert!(value["log_path"].as_str().unwrap().ends_with("run.log"));

    let missing = env.run(&["logs", "99"]);
    assert_eq!(missing.status.code(), Some(4));
    assert!(missing.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr)
            .trim()
            .lines()
            .count(),
        1
    );

    conn.execute(
        "UPDATE runs SET phase = 'blocked', blocked_reason = 'needs input' WHERE id = ?1",
        params![run_id],
    )
    .unwrap();
    let blocked = env.run(&["logs", "4", "--lines", "2"]);
    assert_eq!(blocked.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&blocked.stdout)
            .trim()
            .lines()
            .collect::<Vec<_>>(),
        vec!["line-59", "line-60"]
    );

    conn.execute(
        "UPDATE runs SET phase = 'implement', blocked_reason = NULL WHERE id = ?1",
        params![run_id],
    )
    .unwrap();
    let mut child = env
        .command(&["logs", "4", "--lines", "2", "--follow"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    let mut second = String::new();
    reader.read_line(&mut first).unwrap();
    reader.read_line(&mut second).unwrap();
    assert_eq!(first.trim(), "line-59");
    assert_eq!(second.trim(), "line-60");

    let log_path = env
        .state
        .join("runs")
        .join(run_id.to_string())
        .join("run.log");
    {
        let mut file = fs::OpenOptions::new().append(true).open(&log_path).unwrap();
        writeln!(file, "line-61").unwrap();
    }
    conn.execute(
        "UPDATE runs SET phase = 'blocked', blocked_reason = 'finished' WHERE id = ?1",
        params![run_id],
    )
    .unwrap();
    let mut rest = String::new();
    reader.read_to_string(&mut rest).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "follow failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let added: Vec<&str> = rest.trim().lines().collect();
    assert_eq!(added, vec!["line-61"], "follow output: {rest:?}");
}

#[test]
fn cli_nudge_retry_cancel_results_and_missing_targets_exit_4() {
    let env = CliEnv::new();
    let conn = env.db();
    insert_repo(&conn, "owner/name", 1);
    let run_id = insert_run(
        &conn,
        "owner/name",
        8,
        "implement",
        "lumen/issue-8-work",
        now_unix() + 1000,
        now_unix() - 10,
        None,
        None,
    );
    let run_dir = env.state.join("runs").join(run_id.to_string());
    fs::create_dir_all(&run_dir).unwrap();
    let socket = run_dir.join("agent.sock");

    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line.trim_end().to_string()
    });
    let nudge_json = env.run(&["nudge", "8", "use", "the", "existing", "helper", "--json"]);
    assert!(
        nudge_json.status.success(),
        "nudge failed: {}",
        String::from_utf8_lossy(&nudge_json.stderr)
    );
    assert_eq!(
        server.join().unwrap(),
        r#"{"type":"steer","message":"use the existing helper"}"#
    );
    let value = json_line(&nudge_json);
    assert_eq!(value["repo"], "owner/name");
    assert_eq!(value["issue"], 8);
    assert_eq!(value["run_id"], run_id);
    assert_eq!(value["phase"], "implement");
    assert_eq!(value["delivered"], true);
    let state_log = fs::read_to_string(env.state.join("state.log")).unwrap_or_default();
    assert!(state_log.contains("client=cli") && state_log.contains("action=nudge"));

    fs::remove_file(&socket).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line.trim_end().to_string()
    });
    let nudge_human = env.run(&["nudge", "8", "--repo", "owner/name", "second", "nudge"]);
    assert!(nudge_human.status.success());
    assert_eq!(
        server.join().unwrap(),
        r#"{"type":"steer","message":"second nudge"}"#
    );
    let human_text = String::from_utf8_lossy(&nudge_human.stdout).to_string();
    assert!(human_text.contains("8") && human_text.contains("owner/name"));
    assert!(human_text.contains("delivered: true"));
    fs::remove_file(&socket).unwrap();

    let missing_live = env.run(&["nudge", "8", "go", "--json"]);
    assert_eq!(missing_live.status.code(), Some(4));
    assert!(missing_live.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&missing_live.stderr).to_string();
    assert_eq!(stderr.trim().lines().count(), 1);
    assert!(stderr.contains("live session"));

    let retry_json = env.run(&["retry", "8", "--json"]);
    assert!(retry_json.status.success());
    let retry_value = json_line(&retry_json);
    assert_eq!(retry_value["repo"], "owner/name");
    assert_eq!(retry_value["issue"], 8);
    assert_eq!(retry_value["run_id"], run_id);
    assert_eq!(retry_value["lease_expired"], true);
    let lease_until: i64 = conn
        .query_row(
            "SELECT lease_until FROM runs WHERE id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(lease_until <= now_unix());

    conn.execute(
        "UPDATE runs SET lease_until = ?1 WHERE id = ?2",
        params![now_unix() + 1000, run_id],
    )
    .unwrap();
    let retry_human = env.run(&["retry", "8"]);
    assert!(retry_human.status.success());
    let retry_text = String::from_utf8_lossy(&retry_human.stdout).to_string();
    assert!(retry_text.contains("8") && retry_text.contains("owner/name"));
    assert!(retry_text.contains("lease_expired: true"));

    let cancel_json = env.run(&["cancel", "8", "--json"]);
    assert!(
        cancel_json.status.success(),
        "cancel failed: {}",
        String::from_utf8_lossy(&cancel_json.stderr)
    );
    let cancel_value = json_line(&cancel_json);
    assert_eq!(cancel_value["repo"], "owner/name");
    assert_eq!(cancel_value["issue"], 8);
    assert_eq!(cancel_value["run_id"], run_id);
    assert_eq!(cancel_value["cancelled"], true);
    assert_eq!(
        cancel_value["labels_removed"],
        serde_json::json!([
            "ready",
            "working",
            "review",
            "fixing",
            "ci-pending",
            "blocked"
        ])
    );
    let (phase, reason): (String, Option<String>) = conn
        .query_row(
            "SELECT phase, blocked_reason FROM runs WHERE id = ?1",
            params![run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(phase, "done");
    assert_eq!(reason.as_deref(), Some("cancelled"));
    assert!(env.log("gh.log").contains(
        "issue edit 8 --remove-label ready,working,review,fixing,ci-pending,blocked --repo owner/name"
    ));

    let cancel_again = env.run(&["cancel", "8"]);
    assert_eq!(cancel_again.status.code(), Some(4));
    assert_eq!(
        String::from_utf8_lossy(&cancel_again.stderr)
            .trim()
            .lines()
            .count(),
        1
    );

    let run_nine = insert_run(
        &conn,
        "owner/name",
        9,
        "implement",
        "lumen/issue-9-work",
        now_unix() + 1000,
        now_unix() - 10,
        None,
        None,
    );
    fs::create_dir_all(env.state.join("runs").join(run_nine.to_string())).unwrap();
    let cancel_human = env.run(&["cancel", "9"]);
    assert!(cancel_human.status.success());
    let cancel_text = String::from_utf8_lossy(&cancel_human.stdout).to_string();
    assert!(cancel_text.contains("cancelled issue 9 in owner/name"));

    for args in [
        &["nudge", "99", "go"][..],
        &["retry", "99"][..],
        &["cancel", "99"][..],
        &["logs", "99"][..],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(4), "args {args:?}");
        assert!(out.stdout.is_empty(), "args {args:?} wrote stdout");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr).trim().lines().count(),
            1,
            "args {args:?}"
        );
    }
}

#[test]
fn cli_attach_not_live_prints_tail_and_exits_4() {
    let env = CliEnv::new();
    let conn = env.db();
    insert_repo(&conn, "owner/name", 1);
    let run_id = insert_run(
        &conn,
        "owner/name",
        4,
        "done",
        "lumen/issue-4-work",
        0,
        now_unix() - 10,
        None,
        None,
    );
    write_numbered_log(&env, run_id, 60);

    let out = env.run(&["attach", "4"]);
    assert_eq!(out.status.code(), Some(4));
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stdout_lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(stdout_lines.len(), 50);
    assert_eq!(stdout_lines.first(), Some(&"line-11"));
    assert_eq!(stdout_lines.last(), Some(&"line-60"));
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("run is not live; use 'lumen logs 4'"),
        "stderr: {stderr}"
    );

    let read_only = env.run(&["attach", "--read-only", "4", "--repo", "owner/name"]);
    assert_eq!(read_only.status.code(), Some(4));
    assert!(
        String::from_utf8_lossy(&read_only.stderr).contains("run is not live; use 'lumen logs 4'")
    );

    let no_run = env.run(&["attach", "99"]);
    assert_eq!(no_run.status.code(), Some(4));
    assert!(no_run.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&no_run.stderr).contains("run is not live; use 'lumen logs 99'")
    );
}

#[test]
fn cli_attach_read_only_prints_events_and_ignores_stdin() {
    let env = CliEnv::new();
    let conn = env.db();
    insert_repo(&conn, "owner/name", 1);
    let run_id = insert_run(
        &conn,
        "owner/name",
        4,
        "implement",
        "lumen/issue-4-work",
        now_unix() + 1000,
        now_unix() - 10,
        None,
        None,
    );
    let run_dir = env.state.join("runs").join(run_id.to_string());
    fs::create_dir_all(&run_dir).unwrap();
    let listener = UnixListener::bind(run_dir.join("agent.sock")).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .write_all(
                br#"{"type":"message_update","delta":"SECRET"}
{"type":"tool_execution_start","toolName":"bash","args":{"command":"echo hi"}}
{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"All done"}]}}
"#,
            )
            .unwrap();
        stream.flush().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let mut received = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(count) => received.extend_from_slice(&buf[..count]),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(_) => break,
            }
        }
        received
    });

    let mut child = env
        .command(&["attach", "--read-only", "4"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"steer from stdin\n").unwrap();
    stdin.flush().unwrap();
    let output = child.wait_with_output().unwrap();
    drop(stdin);
    let received = server.join().unwrap();
    assert!(
        output.status.success(),
        "read-only attach failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        received.is_empty(),
        "read-only attach sent stdin: {:?}",
        String::from_utf8_lossy(&received)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(stdout.contains("tool bash: echo hi"), "stdout: {stdout}");
    assert!(stdout.contains("All done"), "stdout: {stdout}");
    assert!(
        !stdout.contains("SECRET"),
        "streaming raw delta leaked: {stdout}"
    );
    assert!(!stdout.contains(r#""type""#), "raw JSON leaked: {stdout}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("read-only attach: input is disabled"));
}

#[test]
fn cli_attach_piped_stdin_sends_steer_lines_and_eof_detaches() {
    let env = CliEnv::new();
    let conn = env.db();
    insert_repo(&conn, "owner/name", 1);
    let run_id = insert_run(
        &conn,
        "owner/name",
        4,
        "implement",
        "lumen/issue-4-work",
        now_unix() + 1000,
        now_unix() - 10,
        None,
        None,
    );
    let run_dir = env.state.join("runs").join(run_id.to_string());
    fs::create_dir_all(&run_dir).unwrap();
    let listener = UnixListener::bind(run_dir.join("agent.sock")).unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut lines = Vec::new();
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            lines.push(line.trim_end().to_string());
            line.clear();
        }
        lines
    });

    let mut child = env
        .command(&["attach", "4"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"first steer\nsecond steer\n").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let lines = server.join().unwrap();
    assert!(
        output.status.success(),
        "attach failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        lines,
        vec![
            r#"{"type":"steer","message":"first steer"}"#.to_string(),
            r#"{"type":"steer","message":"second steer"}"#.to_string(),
        ]
    );
}

#[test]
fn cli_run_run_issue_and_mcp_entry_points() {
    let env = CliEnv::new();
    let run_json = env.run(&["run", "--json"]);
    assert!(
        run_json.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&run_json.stderr)
    );
    let run_value = json_line(&run_json);
    assert_eq!(run_value["claimed"], serde_json::json!([]));
    assert_eq!(run_value["resumed"], serde_json::json!([]));
    let run_human = env.run(&["run"]);
    assert!(run_human.status.success());
    assert!(String::from_utf8_lossy(&run_human.stdout).contains("no runs claimed or resumed"));

    let conn = env.db();
    insert_repo(&conn, "owner/name", 1);
    let blocked_id = insert_run(
        &conn,
        "owner/name",
        3,
        "blocked",
        "lumen/issue-3-work",
        0,
        now_unix() - 10,
        None,
        Some("needs input"),
    );
    let run_issue = env.run(&["run-issue", &blocked_id.to_string()]);
    assert!(
        run_issue.status.success(),
        "run-issue failed: {}",
        String::from_utf8_lossy(&run_issue.stderr)
    );
    assert!(
        run_issue.stdout.is_empty(),
        "run-issue prints nothing on success"
    );
    let missing = env.run(&["run-issue", "999"]);
    assert_eq!(missing.status.code(), Some(4));
    assert!(missing.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr)
            .trim()
            .lines()
            .count(),
        1
    );

    let mcp = env.run(&["mcp"]);
    assert!(
        mcp.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&mcp.stderr)
    );
    assert!(mcp.stdout.is_empty());
}

fn script_available() -> bool {
    Command::new("script")
        .args(["-q", "-e", "-c", "true", "/dev/null"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

#[test]
fn cli_no_color_flag_and_env_remove_ansi_in_terminal() {
    if !script_available() {
        return;
    }
    let env = CliEnv::new();
    let bin = env!("CARGO_BIN_EXE_lumen");
    let state = env.state.display();
    let run_under_script = |command: &str, extra_env: &[(&str, &str)]| -> Output {
        let mut cmd = Command::new("script");
        cmd.arg("-q")
            .arg("-e")
            .arg("-c")
            .arg(command)
            .arg("/dev/null")
            .env("PATH", env.path_env())
            .env_remove("NO_COLOR");
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        cmd.output().unwrap()
    };

    let colored_command = format!("LUMEN_STATE_DIR='{state}' '{bin}' status");
    let colored = run_under_script(&colored_command, &[]);
    assert!(colored.status.success());
    let colored_text = String::from_utf8_lossy(&colored.stdout).to_string();
    assert!(
        colored_text.contains("\x1b["),
        "expected ANSI color on a terminal: {colored_text:?}"
    );

    let flag_command = format!("LUMEN_STATE_DIR='{state}' '{bin}' status --no-color");
    let flag = run_under_script(&flag_command, &[]);
    assert!(flag.status.success());
    assert!(
        !String::from_utf8_lossy(&flag.stdout).contains('\x1b'),
        "--no-color left ANSI: {:?}",
        String::from_utf8_lossy(&flag.stdout)
    );

    let top_flag_command = format!("LUMEN_STATE_DIR='{state}' '{bin}' --no-color status");
    let top_flag = run_under_script(&top_flag_command, &[]);
    assert!(top_flag.status.success());
    assert!(!String::from_utf8_lossy(&top_flag.stdout).contains('\x1b'));

    let env_color = run_under_script(&colored_command, &[("NO_COLOR", "1")]);
    assert!(env_color.status.success());
    assert!(
        !String::from_utf8_lossy(&env_color.stdout).contains('\x1b'),
        "NO_COLOR left ANSI: {:?}",
        String::from_utf8_lossy(&env_color.stdout)
    );
}

const UPDATE_SYSTEMCTL_SCRIPT: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> '__ROOT__/systemctl.log'
case "$*" in
  *"stop"*"lumen.service"*|*"restart"*"lumen.service"*)
    if [ -f '__ROOT__/service.pid' ]; then kill "$(cat '__ROOT__/service.pid')" 2>/dev/null || true; fi
    ;;
  *"start"*"lumen.service"*)
    case "$*" in *" --no-block "*) ;; *) sleep 10 ;; esac
    ;;
esac
exit 0
"#;

fn wait_until(mut check: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    check()
}

fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn wait_for_live_pid(path: &Path, timeout: Duration) -> Option<u32> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(pid) = fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
        {
            if process_alive(pid) {
                return Some(pid);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

struct ProcessGuard(Vec<u32>);

impl ProcessGuard {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn track(&mut self, pid: u32) {
        self.0.push(pid);
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = Command::new("kill")
                .args(["-s", "KILL", "--", &format!("-{pid}")])
                .output();
            let _ = Command::new("kill")
                .args(["-s", "KILL", "--", &pid.to_string()])
                .output();
        }
    }
}

fn signal_group(pid: u32) {
    let status = Command::new("kill")
        .args(["-s", "TERM", "--", &format!("-{pid}")])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn interrupted_tick_during_claim_rolls_back_so_next_tick_starts_issue() {
    let env = CliEnv::new();
    {
        let conn = env.db();
        insert_repo(&conn, "owner/name", 1);
    }
    env.write_issues("owner/name", &[(1, "Task", "2024-01-01T00:00:00Z")]);
    fs::write(env.root.join("block_edit_1"), "1").unwrap();
    let tick = env
        .command(&["run"])
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let tick_pid = tick.id();
    assert!(wait_until(
        || env.root.join("edit_started_1").exists(),
        Duration::from_secs(5)
    ));
    fs::write(env.root.join("fail_edit"), "1").unwrap();
    signal_group(tick_pid);
    let output = tick.wait_with_output().unwrap();
    assert!(output.status.success(), "interrupted tick failed");

    let conn = env.db();
    let run_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(run_count, 0, "interrupted claim left an orphan run row");
    assert!(!env.log("gh_success.log").contains("issue edit 1"));

    fs::remove_file(env.root.join("fail_edit")).unwrap();
    fs::write(env.root.join("hold_issue_view"), "1").unwrap();
    let next_tick = env
        .command(&["run"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(next_tick.success(), "next tick failed: {next_tick:?}");
    let run_id: i64 = conn
        .query_row(
            "SELECT id FROM runs WHERE repo = 'owner/name' AND issue = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let pid_path = env
        .state
        .join("runs")
        .join(run_id.to_string())
        .join("run.pid");
    let pid = wait_for_live_pid(&pid_path, Duration::from_secs(5))
        .expect("next tick did not start a live run-issue child");
    let mut guard = ProcessGuard::new();
    guard.track(pid);
    let phase: String = conn
        .query_row("SELECT phase FROM runs WHERE id = ?1", [run_id], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(phase != "done" && phase != "blocked", "{phase}");
    assert!(env.log("gh_success.log").contains(
        "issue edit 1 --add-label working --remove-label ready,blocked,review,fixing,ci-pending --repo owner/name"
    ));
}

#[test]
fn service_restart_keeps_active_run_issue_children_and_claim_state_consistent() {
    let env = CliEnv::new();
    {
        let conn = env.db();
        insert_repo(&conn, "owner/name", 2);
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('global_max_concurrent', '2')",
            [],
        )
        .unwrap();
    }
    env.write_issues(
        "owner/name",
        &[
            (1, "First", "2024-01-01T00:00:00Z"),
            (2, "Second", "2024-01-02T00:00:00Z"),
        ],
    );
    fs::write(env.root.join("hold_issue_view"), "1").unwrap();
    fs::write(env.root.join("block_edit_2"), "1").unwrap();
    let tick = env
        .command(&["run"])
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let tick_pid = tick.id();
    assert!(wait_until(
        || env.root.join("edit_started_2").exists(),
        Duration::from_secs(5)
    ));
    let first_pid = wait_for_live_pid(&env.state.join("runs/1/run.pid"), Duration::from_secs(5))
        .expect("first run-issue child did not start");
    let mut guard = ProcessGuard::new();
    guard.track(first_pid);
    signal_group(tick_pid);
    let output = tick.wait_with_output().unwrap();
    assert!(output.status.success(), "restarted tick failed");
    let second_pid = wait_for_live_pid(&env.state.join("runs/2/run.pid"), Duration::from_secs(5))
        .expect("second run-issue child did not start");
    guard.track(second_pid);
    assert!(process_alive(first_pid), "active child died on restart");
    assert!(
        process_alive(second_pid),
        "new child did not survive tick exit"
    );

    let conn = env.db();
    let rows: Vec<(i64, String)> = conn
        .prepare("SELECT issue, phase FROM runs ORDER BY issue")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (issue, phase) in &rows {
        assert!(
            phase != "done" && phase != "blocked",
            "issue {issue}: {phase}"
        );
    }
    let success = env.log("gh_success.log");
    assert_eq!(
        success.lines().count(),
        2,
        "unexpected label edits: {success}"
    );
    for issue in [1, 2] {
        let expected = format!(
            "issue edit {issue} --add-label working --remove-label ready,blocked,review,fixing,ci-pending --repo owner/name"
        );
        assert!(success.lines().any(|line| line == expected), "{success}");
    }
}

#[test]
fn update_script_completes_during_active_tick_without_stopping_active_runs() {
    let update_dir = tempfile::tempdir().unwrap();
    let root = update_dir.path();
    let script = root.join("update.sh");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("update.sh"),
        &script,
    )
    .unwrap();
    let home = root.join("home");
    let bin = root.join("bin");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();
    write_script(&bin.join("git"), "#!/bin/sh\nexit 0\n");
    write_script(
        &bin.join("cargo"),
        &format!(
            r#"#!/bin/sh
mkdir -p target/release
cat > target/release/lumen <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >> '{}'
exit 0
EOF
chmod +x target/release/lumen
exit 0
"#,
            root.join("migrate.log").display()
        ),
    );
    write_script(&bin.join("install"), "#!/bin/sh\nexit 0\n");
    write_script(
        &bin.join("systemctl"),
        &UPDATE_SYSTEMCTL_SCRIPT.replace("__ROOT__", &root.display().to_string()),
    );

    let mut active = Command::new("sleep").arg("30").spawn().unwrap();
    let active_pid = active.id();
    let mut guard = ProcessGuard::new();
    guard.track(active_pid);
    fs::write(root.join("service.pid"), active_pid.to_string()).unwrap();
    let mut paths = vec![bin.as_os_str().to_os_string()];
    if let Some(old) = env::var_os("PATH") {
        paths.extend(env::split_paths(&old).map(|path| path.into_os_string()));
    }
    let output = Command::new("timeout")
        .arg("2")
        .arg("bash")
        .arg(&script)
        .env("PATH", env::join_paths(paths).unwrap())
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "update.sh did not complete during an active tick: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        process_alive(active_pid),
        "update.sh stopped the active run"
    );
    active.kill().unwrap();
    active.wait().unwrap();
    let systemctl_log = fs::read_to_string(root.join("systemctl.log")).unwrap_or_default();
    assert!(
        systemctl_log.contains("--user restart lumen.timer"),
        "{systemctl_log}"
    );
    assert!(
        systemctl_log.contains("--user start --no-block lumen.service"),
        "{systemctl_log}"
    );
    let migrate_log = fs::read_to_string(root.join("migrate.log")).unwrap_or_default();
    assert!(migrate_log.contains("migrate"), "{migrate_log}");
    assert!(
        !systemctl_log.contains("restart lumen.service") && !systemctl_log.contains("stop"),
        "{systemctl_log}"
    );
}
