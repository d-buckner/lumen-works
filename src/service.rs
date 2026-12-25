use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::agent::write_jsonl_line;
use crate::config::{
    ensure_private_dir, is_active_phase, parse_repo_name, Ctx, LABEL_BLOCKED, LABEL_CI_PENDING,
    LABEL_FIXING, LABEL_HUMAN_REVIEW, LABEL_REVIEW, LABEL_WORKING, PHASE_BLOCKED,
    SETTING_GLOBAL_MAX_CONCURRENT,
};
use crate::error::LumenError;
use crate::git;
use crate::github;
use crate::merge;
use crate::queue::{self, TickReport};
use crate::store::{NewRepo, Repo, Run, Store};

pub const DEFAULT_LOG_LINES: usize = 50;
const NOT_LIVE_LOG_LINES: usize = 50;
const CANCEL_WAIT_SECS: u64 = 10;
const CANCEL_POLL: Duration = Duration::from_millis(50);

const REQUIRED_TEMPLATE_SECTIONS: [&str; 6] = [
    "Problem",
    "Expected behavior",
    "Acceptance criteria",
    "Decisions already made",
    "Out of scope",
    "Verification",
];

const REPO_GUIDANCE_FILES: [&str; 11] = [
    "AGENTS.md",
    "CONTRIBUTING",
    "CONTRIBUTING.md",
    ".github/CONTRIBUTING.md",
    "docs/ai-policy.md",
    "AI_POLICY.md",
    ".github/pull_request_template.md",
    ".github/PULL_REQUEST_TEMPLATE.md",
    "docs/pull_request_template.md",
    "PULL_REQUEST_TEMPLATE.md",
    "pull_request_template.md",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Client {
    Cli,
    Mcp,
}

impl Client {
    pub fn as_str(self) -> &'static str {
        match self {
            Client::Cli => "cli",
            Client::Mcp => "mcp",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub issue: i64,
    pub repo: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusFilter {
    pub repo: Option<String>,
    pub issue: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    pub repos: Vec<RepoStatus>,
    pub limits: SlotLimits,
    pub queue: Vec<QueuedIssue>,
    pub runs: Vec<RunStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoStatus {
    pub name: String,
    pub base_branch: String,
    pub ready_label: String,
    pub max_concurrent: i64,
    pub active_run_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotLimits {
    pub global_max_concurrent: i64,
    pub global_active: i64,
    pub remaining_slots: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedIssue {
    pub repo: String,
    pub issue: i64,
    pub title: String,
    pub created_at: String,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStatus {
    pub id: i64,
    pub repo: String,
    pub issue: i64,
    pub phase: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    pub started_at: i64,
    pub updated_at: i64,
    pub lease_until: i64,
    pub lease_expired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    pub age_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogResult {
    pub repo: String,
    pub issue: i64,
    pub run_id: i64,
    pub phase: String,
    pub log_path: PathBuf,
    pub total_lines: usize,
    pub lines: Vec<String>,
}

#[derive(Debug)]
pub struct AttachStream {
    #[cfg(test)]
    pub repo: String,
    #[cfg(test)]
    pub issue: i64,
    #[cfg(test)]
    pub run_id: i64,
    #[cfg(test)]
    pub phase: String,
    #[cfg(test)]
    pub branch: String,
    #[cfg(test)]
    pub log_path: PathBuf,
    #[cfg(test)]
    pub read_only: bool,
    pub stream: UnixStream,
}

impl AttachStream {
    pub fn try_clone_stream(&self) -> io::Result<UnixStream> {
        self.stream.try_clone()
    }

    #[cfg(test)]
    pub fn send_steer(&mut self, text: &str) -> Result<(), LumenError> {
        if self.read_only {
            return Err(LumenError::Usage(
                "attach is read-only; input is disabled".to_string(),
            ));
        }
        if text.trim().is_empty() {
            return Err(LumenError::Usage(
                "steer text must not be empty".to_string(),
            ));
        }
        write_steer(&mut self.stream, text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotLive {
    pub repo: String,
    pub issue: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<PathBuf>,
    pub log_tail: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachError {
    NotLive(NotLive),
    Service(LumenError),
}

impl AttachError {
    #[cfg(test)]
    pub fn exit_code(&self) -> i32 {
        match self {
            AttachError::NotLive(_) => 4,
            AttachError::Service(err) => err.exit_code(),
        }
    }

    pub fn message(&self) -> String {
        match self {
            AttachError::NotLive(info) => format!(
                "issue {} in {} is not live; use 'lumen logs {}'",
                info.issue, info.repo, info.issue
            ),
            AttachError::Service(err) => err.message(),
        }
    }
}

impl From<LumenError> for AttachError {
    fn from(err: LumenError) -> Self {
        AttachError::Service(err)
    }
}

impl fmt::Display for AttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for AttachError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NudgeResult {
    pub repo: String,
    pub issue: i64,
    pub run_id: i64,
    pub phase: String,
    pub delivered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryResult {
    pub repo: String,
    pub issue: i64,
    pub run_id: i64,
    pub phase: String,
    pub lease_expired: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelResult {
    pub repo: String,
    pub issue: i64,
    pub run_id: i64,
    pub cleaned_worktree: bool,
    pub deleted_branch: bool,
    pub labels_removed: Vec<String>,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoAddRequest {
    pub name: String,
    pub validate_command: String,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub ready_label: Option<String>,
    #[serde(default)]
    pub max_concurrent: Option<i64>,
    #[serde(default)]
    pub max_auto_diff_lines: Option<i64>,
    #[serde(default)]
    pub pr_body_check: Option<String>,
    #[serde(default)]
    pub base_push_checks: Vec<String>,
    #[serde(default)]
    pub high_risk_paths: Vec<String>,
    #[serde(default)]
    pub agent_command: Option<String>,
    #[serde(default)]
    pub gh_config_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSummary {
    pub name: String,
    pub base_branch: String,
    pub ready_label: String,
    pub max_concurrent: i64,
    pub max_auto_diff_lines: i64,
    pub validate_command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_body_check: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_push_checks: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high_risk_paths: Option<String>,
    pub agent_command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gh_config_dir: Option<String>,
    pub clone_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_template_note: Option<String>,
    pub labels_created: Vec<String>,
    pub labels_present: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingResult {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn validate_issue(issue: i64) -> Result<(), LumenError> {
    if issue > 0 {
        Ok(())
    } else {
        Err(LumenError::Usage(
            "issue number must be a positive integer".to_string(),
        ))
    }
}

fn not_configured_repo(name: &str) -> LumenError {
    LumenError::NotFound(format!(
        "repository '{name}' is not configured; run 'lumen repo add {name} --validate <command>' first"
    ))
}

fn resolve_repo_with_list(
    store: &Store,
    repos: &[Repo],
    target: &Target,
) -> Result<Repo, LumenError> {
    validate_issue(target.issue)?;
    if let Some(name) = &target.repo {
        parse_repo_name(name)?;
        return repos
            .iter()
            .find(|repo| &repo.name == name)
            .cloned()
            .ok_or_else(|| not_configured_repo(name));
    }
    if repos.is_empty() {
        return Err(LumenError::NotFound(
            "no repositories are configured; run 'lumen repo add owner/name --validate <command>' first"
                .to_string(),
        ));
    }
    if repos.len() == 1 {
        return Ok(repos[0].clone());
    }
    let mut matching = Vec::new();
    for repo in repos {
        if store.latest_run(&repo.name, target.issue)?.is_some() {
            matching.push(repo.clone());
        }
    }
    match matching.len() {
        0 => Err(LumenError::NotFound(format!(
            "no repository has a run for issue {}; run 'lumen status' to list repositories or pass --repo owner/name",
            target.issue
        ))),
        1 => Ok(matching.remove(0)),
        _ => {
            let names: Vec<&str> = matching.iter().map(|repo| repo.name.as_str()).collect();
            Err(LumenError::Usage(format!(
                "issue {} matches multiple repositories: {}; pass --repo owner/name",
                target.issue,
                names.join(", ")
            )))
        }
    }
}

fn resolve_target_repo(store: &Store, target: &Target) -> Result<Repo, LumenError> {
    let repos = store.list_repos()?;
    resolve_repo_with_list(store, &repos, target)
}

fn resolve_active_run(store: &Store, target: &Target) -> Result<(Repo, Run), LumenError> {
    let repo = resolve_target_repo(store, target)?;
    let run = store.active_run(&repo.name, target.issue)?.ok_or_else(|| {
        LumenError::NotFound(format!(
            "no active run for issue {} in {}; use 'lumen logs {}' to read its log",
            target.issue, repo.name, target.issue
        ))
    })?;
    Ok((repo, run))
}

fn run_status(run: &Run, now: i64) -> RunStatus {
    RunStatus {
        id: run.id,
        repo: run.repo.clone(),
        issue: run.issue,
        phase: run.phase.clone(),
        branch: run.branch.clone(),
        session_id: run.session_id.clone(),
        base_sha: run.base_sha.clone(),
        head_sha: run.head_sha.clone(),
        pr_number: run.pr_number,
        started_at: run.started_at,
        updated_at: run.updated_at,
        lease_until: run.lease_until,
        lease_expired: is_active_phase(&run.phase) && run.lease_until <= now,
        blocked_reason: run.blocked_reason.clone(),
        age_seconds: (now - run.started_at).max(0),
    }
}

fn read_pause_reason(ctx: &Ctx) -> Option<String> {
    if !ctx.paused_path().exists() {
        return None;
    }
    let text = fs::read_to_string(ctx.paused_path()).unwrap_or_default();
    let reason = text.lines().next().unwrap_or("").trim().to_string();
    Some(reason)
}

pub fn status(ctx: &Ctx, filter: StatusFilter) -> Result<StatusReport, LumenError> {
    let store = Store::open(ctx)?;
    let now = now_unix();
    if let Some(issue) = filter.issue {
        validate_issue(issue)?;
    }
    let all_repos = store.list_repos()?;
    let scope_repo = if let Some(name) = &filter.repo {
        parse_repo_name(name)?;
        if !all_repos.iter().any(|repo| &repo.name == name) {
            return Err(not_configured_repo(name));
        }
        Some(name.clone())
    } else if let Some(issue) = filter.issue {
        Some(resolve_repo_with_list(&store, &all_repos, &Target { issue, repo: None })?.name)
    } else {
        None
    };

    let mut repos = Vec::new();
    for repo in &all_repos {
        if let Some(scope) = &scope_repo {
            if &repo.name != scope {
                continue;
            }
        }
        repos.push(RepoStatus {
            name: repo.name.clone(),
            base_branch: repo.base_branch.clone(),
            ready_label: repo.ready_label.clone(),
            max_concurrent: repo.max_concurrent,
            active_run_count: store.active_run_count_for_repo(&repo.name)?,
        });
    }

    let global_max = store.get_setting(SETTING_GLOBAL_MAX_CONCURRENT)?;
    let global_active = store.active_run_count()?;
    let limits = SlotLimits {
        global_max_concurrent: global_max,
        global_active,
        remaining_slots: (global_max - global_active).max(0),
    };

    let mut queue = Vec::new();
    for repo in &all_repos {
        if let Some(scope) = &scope_repo {
            if &repo.name != scope {
                continue;
            }
        }
        for issue in github::list_ready_issues(repo, &repo.ready_label)? {
            queue.push(QueuedIssue {
                repo: repo.name.clone(),
                issue: issue.number,
                title: issue.title,
                created_at: issue.created_at,
                labels: issue.labels,
            });
        }
    }
    queue.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.repo.cmp(&b.repo))
            .then_with(|| a.issue.cmp(&b.issue))
    });
    let queued: HashSet<(String, i64)> = queue
        .iter()
        .map(|item| (item.repo.clone(), item.issue))
        .collect();

    let runs = if let Some(issue) = filter.issue {
        let mut runs = Vec::new();
        if let Some(scope) = &scope_repo {
            if let Some(run) = store.latest_run(scope, issue)? {
                let hidden =
                    run.phase == PHASE_BLOCKED && queued.contains(&(run.repo.clone(), run.issue));
                if !hidden {
                    runs.push(run_status(&run, now));
                }
            }
        }
        runs
    } else {
        let mut runs = Vec::new();
        for run in store.list_unfinished_runs()? {
            if let Some(scope) = &scope_repo {
                if &run.repo != scope {
                    continue;
                }
            }
            let hidden =
                run.phase == PHASE_BLOCKED && queued.contains(&(run.repo.clone(), run.issue));
            if hidden {
                continue;
            }
            runs.push(run_status(&run, now));
        }
        runs
    };

    Ok(StatusReport {
        repos,
        limits,
        queue,
        runs,
        paused: read_pause_reason(ctx),
    })
}

fn read_log_tail(path: &Path, limit: usize) -> Result<(usize, Vec<String>), LumenError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((0, Vec::new())),
        Err(err) => {
            return Err(LumenError::Runtime(format!(
                "could not read run log '{}': {err}",
                path.display()
            )))
        }
    };
    let all: Vec<String> = text.lines().map(ToString::to_string).collect();
    let total = all.len();
    let start = total.saturating_sub(limit);
    Ok((total, all[start..].to_vec()))
}

pub fn read_log(ctx: &Ctx, target: &Target, lines: usize) -> Result<LogResult, LumenError> {
    if lines == 0 {
        return Err(LumenError::Usage(
            "log line count must be a positive integer".to_string(),
        ));
    }
    let store = Store::open(ctx)?;
    let repo = resolve_target_repo(&store, target)?;
    let run = store.latest_run(&repo.name, target.issue)?.ok_or_else(|| {
        LumenError::NotFound(format!(
            "no run found for issue {} in {}; run 'lumen status' to see runs",
            target.issue, repo.name
        ))
    })?;
    let log_path = ctx.log_path(run.id);
    let (total_lines, tail) = read_log_tail(&log_path, lines)?;
    Ok(LogResult {
        repo: run.repo,
        issue: run.issue,
        run_id: run.id,
        phase: run.phase,
        log_path,
        total_lines,
        lines: tail,
    })
}

pub fn claim_and_spawn(ctx: &Ctx) -> Result<TickReport, LumenError> {
    queue::tick(ctx)
}

fn not_live_for_run(ctx: &Ctx, run: &Run) -> NotLive {
    let log_path = ctx.log_path(run.id);
    let log_tail = read_log_tail(&log_path, NOT_LIVE_LOG_LINES)
        .map(|(_, lines)| lines)
        .unwrap_or_default();
    NotLive {
        repo: run.repo.clone(),
        issue: run.issue,
        run_id: Some(run.id),
        phase: Some(run.phase.clone()),
        log_path: Some(log_path),
        log_tail,
    }
}

pub fn attach(ctx: &Ctx, target: &Target, _read_only: bool) -> Result<AttachStream, AttachError> {
    let store = Store::open(ctx)?;
    let repo = resolve_target_repo(&store, target)?;
    if let Some(run) = store.active_run(&repo.name, target.issue)? {
        let socket_path = ctx.socket_path(run.id);
        if socket_path.exists() {
            if let Ok(stream) = UnixStream::connect(&socket_path) {
                return Ok(AttachStream {
                    #[cfg(test)]
                    repo: run.repo.clone(),
                    #[cfg(test)]
                    issue: run.issue,
                    #[cfg(test)]
                    run_id: run.id,
                    #[cfg(test)]
                    phase: run.phase.clone(),
                    #[cfg(test)]
                    branch: run.branch.clone(),
                    #[cfg(test)]
                    log_path: ctx.log_path(run.id),
                    #[cfg(test)]
                    read_only: _read_only,
                    stream,
                });
            }
        }
        return Err(AttachError::NotLive(not_live_for_run(ctx, &run)));
    }
    let latest = store.latest_run(&repo.name, target.issue)?;
    let info = match latest {
        Some(run) => not_live_for_run(ctx, &run),
        None => NotLive {
            repo: repo.name,
            issue: target.issue,
            run_id: None,
            phase: None,
            log_path: None,
            log_tail: Vec::new(),
        },
    };
    Err(AttachError::NotLive(info))
}

#[derive(Serialize)]
struct SteerRecord<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    message: &'a str,
}

fn write_steer<W: Write>(writer: &mut W, text: &str) -> Result<(), LumenError> {
    let line = serde_json::to_string(&SteerRecord {
        kind: "steer",
        message: text,
    })
    .map_err(|err| LumenError::Runtime(format!("could not encode steer record: {err}")))?;
    write_jsonl_line(writer, &line)
}

fn live_session_missing(issue: i64, repo: &str) -> LumenError {
    LumenError::NotFound(format!(
        "no live session for issue {issue} in {repo}; use 'lumen logs {issue}' to read the run log"
    ))
}

pub fn nudge(
    ctx: &Ctx,
    target: &Target,
    text: &str,
    client: Client,
) -> Result<NudgeResult, LumenError> {
    if text.trim().is_empty() {
        return Err(LumenError::Usage(
            "nudge text must not be empty".to_string(),
        ));
    }
    let store = Store::open(ctx)?;
    let (_repo, run) = resolve_active_run(&store, target)?;
    let socket_path = ctx.socket_path(run.id);
    let mut stream = UnixStream::connect(&socket_path)
        .map_err(|_| live_session_missing(target.issue, &run.repo))?;
    write_steer(&mut stream, text).map_err(|_| live_session_missing(target.issue, &run.repo))?;
    drop(stream);
    write_audit(
        ctx,
        client,
        "nudge",
        &[
            ("repo", run.repo.clone()),
            ("issue", run.issue.to_string()),
            ("run_id", run.id.to_string()),
        ],
    )?;
    Ok(NudgeResult {
        repo: run.repo,
        issue: run.issue,
        run_id: run.id,
        phase: run.phase,
        delivered: true,
    })
}

pub fn retry(ctx: &Ctx, target: &Target, client: Client) -> Result<RetryResult, LumenError> {
    let store = Store::open(ctx)?;
    let (_repo, run) = resolve_active_run(&store, target)?;
    store.expire_run_lease(run.id)?;
    write_audit(
        ctx,
        client,
        "retry",
        &[
            ("repo", run.repo.clone()),
            ("issue", run.issue.to_string()),
            ("run_id", run.id.to_string()),
        ],
    )?;
    Ok(RetryResult {
        repo: run.repo,
        issue: run.issue,
        run_id: run.id,
        phase: run.phase,
        lease_expired: true,
    })
}

fn read_pid(path: &Path) -> Option<u32> {
    let text = fs::read_to_string(path).ok()?;
    text.trim().parse::<u32>().ok().filter(|pid| *pid > 0)
}

fn run_kill(signal: &str, pid: u32) -> bool {
    Command::new("kill")
        .arg(signal)
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn stop_run_process(ctx: &Ctx, run_id: i64) {
    let Some(pid) = read_pid(&ctx.pid_path(run_id)) else {
        return;
    };
    if !run_kill("-TERM", pid) {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(CANCEL_WAIT_SECS);
    loop {
        if !run_kill("-0", pid) {
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(CANCEL_POLL);
    }
    let _ = run_kill("-KILL", pid);
}

pub fn cancel(ctx: &Ctx, target: &Target, client: Client) -> Result<CancelResult, LumenError> {
    let store = Store::open(ctx)?;
    let (repo, run) = resolve_active_run(&store, target)?;
    ctx.ensure_run_dir(run.id)?;
    let cancel_path = ctx.run_dir(run.id).join("cancel");
    fs::write(&cancel_path, "cancel requested\n").map_err(|err| {
        LumenError::Runtime(format!(
            "could not write cancel sentinel '{}': {err}",
            cancel_path.display()
        ))
    })?;
    stop_run_process(ctx, run.id);

    let clone = ctx.repo_dir(&run.repo)?;
    let mut cleaned_worktree = false;
    let mut deleted_branch = false;
    if clone.exists() {
        let worktree = ctx.worktree_path(&run.repo, run.issue, run.id)?;
        let had_worktree = worktree.exists();
        git::remove_worktree(ctx, &run.repo, &worktree)?;
        cleaned_worktree = had_worktree && !worktree.exists();
        if git::branch_exists(ctx, &run.repo, &run.branch)? {
            git::delete_local_branch(ctx, &run.repo, &run.branch)?;
            deleted_branch = true;
        }
        let remote_branches = git::list_remote_lumen_branches(ctx, &run.repo)?;
        git::delete_remote_branch(ctx, &repo, &run.branch)?;
        if remote_branches.iter().any(|branch| branch == &run.branch) {
            deleted_branch = true;
        }
    }

    let mut labels_removed = Vec::new();
    for label in [
        repo.ready_label.as_str(),
        LABEL_WORKING,
        LABEL_REVIEW,
        LABEL_FIXING,
        LABEL_CI_PENDING,
        LABEL_BLOCKED,
    ] {
        if !labels_removed.iter().any(|existing| existing == label) {
            labels_removed.push(label.to_string());
        }
    }
    let remove_refs: Vec<&str> = labels_removed.iter().map(String::as_str).collect();
    github::edit_issue_labels(&repo, run.issue, &[], &remove_refs)?;

    store.immediate_transaction(|tx| -> Result<(), LumenError> {
        tx.block_run(run.id, "cancelled")?;
        tx.finish_run(run.id)
    })?;
    write_audit(
        ctx,
        client,
        "cancel",
        &[
            ("repo", run.repo.clone()),
            ("issue", run.issue.to_string()),
            ("run_id", run.id.to_string()),
        ],
    )?;
    Ok(CancelResult {
        repo: run.repo,
        issue: run.issue,
        run_id: run.id,
        cleaned_worktree,
        deleted_branch,
        labels_removed,
        cancelled: true,
    })
}

fn repo_summary(ctx: &Ctx, repo: &Repo) -> Result<RepoSummary, LumenError> {
    Ok(RepoSummary {
        name: repo.name.clone(),
        base_branch: repo.base_branch.clone(),
        ready_label: repo.ready_label.clone(),
        max_concurrent: repo.max_concurrent,
        max_auto_diff_lines: repo.max_auto_diff_lines,
        validate_command: repo.validate_command.clone(),
        pr_body_check: repo.pr_body_check.clone(),
        base_push_checks: repo.base_push_checks.clone(),
        high_risk_paths: repo.high_risk_paths.clone(),
        agent_command: repo.agent_command.clone(),
        gh_config_dir: repo.gh_config_dir.clone(),
        clone_path: ctx.repo_dir(&repo.name)?,
        issue_template_note: None,
        labels_created: Vec::new(),
        labels_present: Vec::new(),
    })
}

fn validate_ready_label(label: &str) -> Result<(), LumenError> {
    if label.is_empty()
        || label.trim() != label
        || label.chars().count() > 50
        || label.chars().any(|c| c.is_control())
    {
        return Err(LumenError::Usage(format!(
            "ready label '{label}' must be 1 to 50 characters without leading, trailing, or control characters"
        )));
    }
    Ok(())
}

fn read_repository_guidance(clone: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for rel in REPO_GUIDANCE_FILES {
        let path = clone.join(rel);
        if path.is_file() && fs::read(&path).is_ok() {
            found.push(rel.to_string());
        }
    }
    found
}

fn template_heading(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.starts_with('#') {
        let heading = trimmed.trim_start_matches('#').trim();
        if !heading.is_empty() {
            return Some(heading);
        }
    }
    if let Some(rest) = trimmed.strip_prefix("label:") {
        let heading = rest.trim();
        if !heading.is_empty() {
            return Some(heading);
        }
    }
    None
}

fn template_matches_contract(content: &str) -> bool {
    REQUIRED_TEMPLATE_SECTIONS.iter().all(|required| {
        content.lines().any(|line| {
            template_heading(line).is_some_and(|heading| heading.eq_ignore_ascii_case(required))
        })
    })
}

fn find_matching_issue_template(clone: &Path) -> Option<String> {
    let dir = clone.join(".github/ISSUE_TEMPLATE");
    let entries = fs::read_dir(&dir).ok()?;
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("md") | Some("yml") | Some("yaml")
            )
        })
        .collect();
    files.sort();
    for path in files {
        if let Ok(content) = fs::read_to_string(&path) {
            if template_matches_contract(&content) {
                let relative = path.strip_prefix(clone).unwrap_or(&path);
                return Some(relative.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn issue_template_note(clone: &Path, guidance: &[String]) -> String {
    let mut note = match find_matching_issue_template(clone) {
        Some(path) => format!("issue template matches the task contract: {path}"),
        None => "no issue template matches the task contract; copy docs/issue-template.md into .github/ISSUE_TEMPLATE/"
            .to_string(),
    };
    if !guidance.is_empty() {
        note.push_str(&format!(
            "; repository guidance read: {}",
            guidance.join(", ")
        ));
    }
    note
}

fn normalize_gh_config_dir(raw: &str) -> Result<String, LumenError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "-" {
        return Err(LumenError::Usage(
            "gh_config_dir must be a directory path".to_string(),
        ));
    }
    let expanded = if trimmed == "~" {
        PathBuf::from(std::env::var("HOME").unwrap_or_default())
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    let path = fs::canonicalize(&expanded).map_err(|e| {
        LumenError::Usage(format!(
            "gh_config_dir '{}' could not be read: {e}",
            expanded.display()
        ))
    })?;
    if !path.is_dir() {
        return Err(LumenError::Usage(format!(
            "gh_config_dir '{}' is not a directory",
            path.display()
        )));
    }
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| LumenError::Usage("gh_config_dir path is not valid UTF-8".to_string()))
}

pub fn repo_add(ctx: &Ctx, request: RepoAddRequest) -> Result<RepoSummary, LumenError> {
    parse_repo_name(&request.name)?;
    if request.validate_command.trim().is_empty() {
        return Err(LumenError::Usage(
            "validate command must not be empty".to_string(),
        ));
    }
    if let Some(base_branch) = &request.base_branch {
        if base_branch.trim().is_empty() {
            return Err(LumenError::Usage(
                "base branch must not be empty".to_string(),
            ));
        }
    }
    if let Some(label) = &request.ready_label {
        validate_ready_label(label)?;
    }
    if let Some(max_concurrent) = request.max_concurrent {
        if max_concurrent <= 0 {
            return Err(LumenError::Usage(
                "max_concurrent must be a positive integer".to_string(),
            ));
        }
    }
    if let Some(max_auto_diff_lines) = request.max_auto_diff_lines {
        if max_auto_diff_lines <= 0 {
            return Err(LumenError::Usage(
                "max_auto_diff_lines must be a positive integer".to_string(),
            ));
        }
    }
    merge::validate_high_risk_paths(&request.high_risk_paths)?;
    let gh_config_dir = match &request.gh_config_dir {
        Some(raw) => Some(normalize_gh_config_dir(raw)?),
        None => None,
    };
    let high_risk_paths: Vec<String> = request
        .high_risk_paths
        .iter()
        .map(|path| path.trim().to_string())
        .collect();
    let base_push_checks = if request.base_push_checks.is_empty() {
        None
    } else {
        Some(
            serde_json::to_string(&request.base_push_checks).map_err(|err| {
                LumenError::Runtime(format!("could not encode base push checks: {err}"))
            })?,
        )
    };
    let high_risk_paths = if high_risk_paths.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&high_risk_paths).map_err(|err| {
            LumenError::Runtime(format!("could not encode high-risk paths: {err}"))
        })?)
    };
    let pr_body_check = request
        .pr_body_check
        .clone()
        .filter(|check| !check.trim().is_empty());

    let store = Store::open(ctx)?;
    if store.get_repo(&request.name)?.is_some() {
        return Err(LumenError::Usage(format!(
            "repository '{}' is already configured; use 'lumen repo set {} max_concurrent <n>' to update it",
            request.name, request.name
        )));
    }

    let mut new_repo = NewRepo {
        name: request.name.clone(),
        base_branch: request
            .base_branch
            .clone()
            .unwrap_or_else(|| "pending".to_string()),
        validate_command: request.validate_command.clone(),
        ready_label: request.ready_label.clone(),
        max_concurrent: request.max_concurrent,
        max_auto_diff_lines: request.max_auto_diff_lines,
        pr_body_check,
        base_push_checks,
        high_risk_paths,
        agent_command: request.agent_command.clone(),
        gh_config_dir: gh_config_dir.clone(),
    };
    let mut preview = new_repo.resolve()?;

    github::auth_status_for(&preview)?;
    git::ls_remote(&preview)?;
    let base_branch = match &request.base_branch {
        Some(base_branch) => base_branch.clone(),
        None => github::default_branch(&preview)?,
    };
    preview.base_branch = base_branch.clone();
    new_repo.base_branch = base_branch;

    let (labels_present, labels_created) = ensure_desired_labels(&preview)?;

    let clone_path = git::ensure_clone(ctx, &preview)?;
    let guidance = read_repository_guidance(&clone_path);
    let template_note = issue_template_note(&clone_path, &guidance);

    let stored = store.insert_repo(&new_repo)?;
    ctx.ensure_state_dir()?;
    ensure_private_dir(&ctx.locks_dir())?;
    // The CLI is the only adapter that exposes repo add, so it is always the cli client.
    write_audit(
        ctx,
        Client::Cli,
        "repo_add",
        &[("repo", stored.name.clone())],
    )?;
    let mut summary = repo_summary(ctx, &stored)?;
    summary.clone_path = clone_path;
    summary.issue_template_note = Some(template_note);
    summary.labels_created = labels_created;
    summary.labels_present = labels_present;
    Ok(summary)
}

fn desired_labels(ready_label: &str) -> [(&str, &'static str, &'static str); 7] {
    [
        (ready_label, "0e8a16", "Issue is eligible for work."),
        (LABEL_WORKING, "fbca04", "One run owns the issue."),
        (LABEL_REVIEW, "1d76db", "PR is open and under review."),
        (LABEL_FIXING, "d4c5f9", "Run is fixing review findings."),
        (
            LABEL_CI_PENDING,
            "bfdadc",
            "PR checks are pending; run is parked.",
        ),
        (LABEL_BLOCKED, "d93f0b", "Human action is required."),
        (
            LABEL_HUMAN_REVIEW,
            "5319e7",
            "A person must review the PR before merge.",
        ),
    ]
}

fn ensure_desired_labels(repo: &Repo) -> Result<(Vec<String>, Vec<String>), LumenError> {
    let existing = github::list_labels(repo)?;
    let existing_lower: Vec<String> = existing
        .iter()
        .map(|label| label.to_ascii_lowercase())
        .collect();
    let mut labels_present = Vec::new();
    let mut labels_created = Vec::new();
    let mut ensured = HashSet::new();
    for (label, color, description) in desired_labels(&repo.ready_label) {
        let lower = label.to_ascii_lowercase();
        if !ensured.insert(lower.clone()) {
            continue;
        }
        if existing_lower.contains(&lower) {
            labels_present.push(label.to_string());
        } else {
            github::ensure_label(repo, label, color, description)?;
            labels_created.push(label.to_string());
        }
    }
    Ok((labels_present, labels_created))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrateReport {
    pub labels_created: Vec<String>,
    pub issues_updated: Vec<String>,
}

pub fn migrate(ctx: &Ctx) -> Result<MigrateReport, LumenError> {
    let mut report = MigrateReport::default();
    if !ctx.db_path().is_file() {
        return Ok(report);
    }
    let store = Store::open(ctx)?;
    let repos = store.list_repos()?;
    for repo in &repos {
        let (_present, created) = ensure_desired_labels(repo)?;
        for label in created {
            report.labels_created.push(format!("{}:{label}", repo.name));
        }
    }
    let remove_candidates = [LABEL_WORKING, LABEL_REVIEW, LABEL_FIXING];
    for run in store.list_ci_wait_runs()? {
        let Some(repo) = repos.iter().find(|repo| repo.name == run.repo) else {
            continue;
        };
        let details = github::issue_details(repo, run.issue)?;
        let has_target = details
            .labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case(LABEL_CI_PENDING));
        let remove = merge::label_removals_present(&details.labels, &remove_candidates);
        if has_target && remove.is_empty() {
            continue;
        }
        let add: &[&str] = if has_target { &[] } else { &[LABEL_CI_PENDING] };
        let remove_refs: Vec<&str> = remove.iter().map(String::as_str).collect();
        github::edit_issue_labels(repo, run.issue, add, &remove_refs)?;
        report
            .issues_updated
            .push(format!("{}#{}", run.repo, run.issue));
    }
    Ok(report)
}

pub fn repo_set_max_concurrent(
    ctx: &Ctx,
    repo: &str,
    value: i64,
    client: Client,
) -> Result<RepoSummary, LumenError> {
    parse_repo_name(repo)?;
    if value <= 0 {
        return Err(LumenError::Usage(
            "max_concurrent must be a positive integer".to_string(),
        ));
    }
    let store = Store::open(ctx)?;
    store.set_repo_max_concurrent(repo, value)?;
    let stored = store
        .get_repo(repo)?
        .ok_or_else(|| LumenError::NotFound(format!("repository '{repo}' not found")))?;
    write_audit(
        ctx,
        client,
        "repo_set_max_concurrent",
        &[
            ("repo", stored.name.clone()),
            ("key", "max_concurrent".to_string()),
            ("value", stored.max_concurrent.to_string()),
        ],
    )?;
    repo_summary(ctx, &stored)
}

pub fn repo_set_gh_config_dir(
    ctx: &Ctx,
    repo: &str,
    value: &str,
    client: Client,
) -> Result<RepoSummary, LumenError> {
    parse_repo_name(repo)?;
    let trimmed = value.trim();
    let gh_config_dir = if trimmed.is_empty() || trimmed == "-" {
        None
    } else {
        Some(normalize_gh_config_dir(trimmed)?)
    };
    let store = Store::open(ctx)?;
    store.set_repo_gh_config_dir(repo, gh_config_dir.as_deref())?;
    let stored = store
        .get_repo(repo)?
        .ok_or_else(|| LumenError::NotFound(format!("repository '{repo}' not found")))?;
    write_audit(
        ctx,
        client,
        "repo_set_gh_config_dir",
        &[
            ("repo", stored.name.clone()),
            ("key", "gh_config_dir".to_string()),
            (
                "value",
                stored
                    .gh_config_dir
                    .clone()
                    .unwrap_or_else(|| "-".to_string()),
            ),
        ],
    )?;
    repo_summary(ctx, &stored)
}

pub fn config_set(
    ctx: &Ctx,
    key: &str,
    value: &str,
    client: Client,
) -> Result<SettingResult, LumenError> {
    let store = Store::open(ctx)?;
    store.set_setting(key, value)?;
    let stored = store.get_setting(key)?.to_string();
    write_audit(
        ctx,
        client,
        "config_set",
        &[("key", key.to_string()), ("value", stored.clone())],
    )?;
    Ok(SettingResult {
        key: key.to_string(),
        value: stored,
    })
}

fn doc_check(name: impl Into<String>, ok: bool, detail: impl Into<String>) -> DoctorCheck {
    DoctorCheck {
        name: name.into(),
        ok,
        detail: detail.into(),
    }
}

// Doctor is read-only, so check directory write permission instead of creating a probe file.
// shortcut: permission bits only, upgrade if ACLs or read-only mounts must be detected.
fn dir_writable(dir: &Path) -> bool {
    fs::metadata(dir)
        .map(|meta| meta.is_dir() && (meta.permissions().mode() & 0o222 != 0))
        .unwrap_or(false)
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn check_agent_executable(command: &str) -> Result<(), String> {
    if command.contains('/') {
        let path = Path::new(command);
        if !path.is_file() {
            return Err("was not found".to_string());
        }
        if !is_executable(path) {
            return Err("is not executable".to_string());
        }
        return Ok(());
    }
    let Some(path_value) = std::env::var_os("PATH") else {
        return Err("was not found on PATH".to_string());
    };
    let mut found_non_executable = false;
    for dir in std::env::split_paths(&path_value) {
        let candidate = dir.join(command);
        if candidate.is_file() {
            if is_executable(&candidate) {
                return Ok(());
            }
            found_non_executable = true;
        }
    }
    if found_non_executable {
        Err("is not executable".to_string())
    } else {
        Err("was not found on PATH".to_string())
    }
}

fn unique_labels(repo: &Repo) -> Vec<String> {
    let mut labels = Vec::new();
    for (label, _, _) in desired_labels(&repo.ready_label) {
        if !labels.iter().any(|existing| existing == label) {
            labels.push(label.to_string());
        }
    }
    labels
}

pub fn doctor(ctx: &Ctx) -> Result<DoctorReport, LumenError> {
    let mut checks = Vec::new();

    checks.push(match github::auth_status() {
        Ok(()) => doc_check("gh auth", true, "gh is authenticated"),
        Err(_) => doc_check(
            "gh auth",
            false,
            "gh is not authenticated; run 'gh auth login'",
        ),
    });

    checks.push(match git::available() {
        Ok(()) => doc_check("git", true, "git is available"),
        Err(_) => doc_check(
            "git",
            false,
            "git is not available; install git and check PATH",
        ),
    });

    checks.push(if !ctx.state_dir.is_dir() {
        doc_check(
            "state dir",
            false,
            "state directory does not exist; run 'lumen repo add' first",
        )
    } else if dir_writable(&ctx.state_dir) {
        doc_check("state dir", true, "state directory is writable")
    } else {
        doc_check("state dir", false, "state directory is not writable")
    });

    let (db_check, repos) = if !ctx.db_path().is_file() {
        (
            doc_check(
                "state db",
                false,
                "state database does not exist; run 'lumen repo add' first",
            ),
            Vec::new(),
        )
    } else {
        match Store::open_existing(ctx) {
            Ok(store) => match store.schema_present() {
                Ok(true) => match store.list_repos() {
                    Ok(repos) => (
                        doc_check(
                            "state db",
                            true,
                            "state database is open with the expected schema",
                        ),
                        repos,
                    ),
                    Err(_) => (
                        doc_check(
                            "state db",
                            false,
                            "state database repositories could not be read",
                        ),
                        Vec::new(),
                    ),
                },
                Ok(false) => (
                    doc_check(
                        "state db",
                        false,
                        "state database is missing required schema objects",
                    ),
                    Vec::new(),
                ),
                Err(_) => (
                    doc_check(
                        "state db",
                        false,
                        "could not read the state database schema",
                    ),
                    Vec::new(),
                ),
            },
            Err(_) => (
                doc_check("state db", false, "state database could not be opened"),
                Vec::new(),
            ),
        }
    };
    checks.push(db_check);

    let mut agents: Vec<String> = Vec::new();
    for repo in &repos {
        if !agents.iter().any(|agent| agent == &repo.agent_command) {
            agents.push(repo.agent_command.clone());
        }
    }
    agents.sort();
    for agent in agents {
        let (ok, detail) = match check_agent_executable(&agent) {
            Ok(()) => (
                true,
                format!("agent executable '{agent}' is present and executable"),
            ),
            Err(reason) => (false, format!("agent executable '{agent}' {reason}")),
        };
        checks.push(doc_check(format!("agent {agent}"), ok, detail));
    }

    checks.push(if !ctx.locks_dir().is_dir() {
        doc_check(
            "locks",
            false,
            "lock directory does not exist; run 'lumen run' once to create it",
        )
    } else if !dir_writable(&ctx.locks_dir()) {
        doc_check("locks", false, "lock directory is not writable")
    } else {
        let mut lock_paths = vec![ctx.scheduler_lock_path()];
        for repo in &repos {
            if let Ok(path) = ctx.merge_lock_path(&repo.name) {
                lock_paths.push(path);
            }
        }
        let mut bad = Vec::new();
        for path in lock_paths {
            if path.exists()
                && OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .is_err()
            {
                if let Some(name) = path.file_name() {
                    bad.push(name.to_string_lossy().into_owned());
                }
            }
        }
        if bad.is_empty() {
            doc_check(
                "locks",
                true,
                "lock directory is writable and lock files can be opened",
            )
        } else {
            doc_check(
                "locks",
                false,
                format!(
                    "lock files could not be opened for writing: {}",
                    bad.join(", ")
                ),
            )
        }
    });

    checks.push(match read_pause_reason(ctx) {
        Some(reason) if reason.is_empty() => doc_check("pause", true, "queue is paused"),
        Some(reason) => doc_check("pause", true, format!("queue is paused: {reason}")),
        None => doc_check("pause", true, "queue is not paused"),
    });

    for repo in &repos {
        let (clone_ok, clone_detail) = match ctx.repo_dir(&repo.name) {
            Ok(path) if path.is_dir() => (
                true,
                format!("repository '{}' clone exists", repo.name),
            ),
            _ => (
                false,
                format!(
                    "repository '{}' clone is missing; run 'lumen repo add {} --validate <command>'",
                    repo.name, repo.name
                ),
            ),
        };
        checks.push(doc_check(
            format!("repo {} clone", repo.name),
            clone_ok,
            clone_detail,
        ));

        if repo.gh_config_dir.is_some() {
            checks.push(match github::auth_status_for(repo) {
                Ok(()) => doc_check(
                    format!("repo {} gh auth", repo.name),
                    true,
                    format!("repository '{}' gh auth works", repo.name),
                ),
                Err(_) => doc_check(
                    format!("repo {} gh auth", repo.name),
                    false,
                    format!(
                        "repository '{}' gh auth failed; check gh_config_dir '{}'",
                        repo.name,
                        repo.gh_config_dir.as_deref().unwrap_or("")
                    ),
                ),
            });
        }

        let desired = unique_labels(repo);
        let (labels_ok, labels_detail) = match github::list_labels(repo) {
            Ok(existing) => {
                let missing: Vec<String> = desired
                    .iter()
                    .filter(|label| !existing.iter().any(|have| have.eq_ignore_ascii_case(label)))
                    .cloned()
                    .collect();
                if missing.is_empty() {
                    (
                        true,
                        format!("repository '{}' labels are present", repo.name),
                    )
                } else {
                    (
                        false,
                        format!(
                            "repository '{}' is missing labels: {}",
                            repo.name,
                            missing.join(", ")
                        ),
                    )
                }
            }
            Err(_) => (
                false,
                format!(
                    "repository '{}' labels could not be listed; check gh access",
                    repo.name
                ),
            ),
        };
        checks.push(doc_check(
            format!("repo {} labels", repo.name),
            labels_ok,
            labels_detail,
        ));

        let (access_ok, access_detail) = match git::ls_remote(repo) {
            Ok(()) => (true, format!("repository '{}' git access works", repo.name)),
            Err(_) => (
                false,
                format!(
                    "repository '{}' git access failed; check credentials and network",
                    repo.name
                ),
            ),
        };
        checks.push(doc_check(
            format!("repo {} access", repo.name),
            access_ok,
            access_detail,
        ));
    }

    let ok = checks.iter().all(|check| check.ok);
    Ok(DoctorReport { ok, checks })
}

fn sanitize_audit_value(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if matches!(ch, '\n' | '\r' | '\t') {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

fn write_audit(
    ctx: &Ctx,
    client: Client,
    action: &str,
    fields: &[(&str, String)],
) -> Result<(), LumenError> {
    ctx.ensure_state_dir()?;
    let mut line = format!(
        "{}\tclient={}\taction={}",
        now_unix(),
        client.as_str(),
        action
    );
    for (key, value) in fields {
        line.push('\t');
        line.push_str(key);
        line.push('=');
        line.push_str(&sanitize_audit_value(value));
    }
    let path = ctx.state_log_path();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .map_err(|err| {
            LumenError::Runtime(format!(
                "could not open state log '{}': {err}",
                path.display()
            ))
        })?;
    writeln!(file, "{line}").map_err(|err| {
        LumenError::Runtime(format!(
            "could not write state log '{}': {err}",
            path.display()
        ))
    })?;
    eprintln!("{line}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentSession, AgentSessionConfig, RunLog};
    use crate::config::{PHASE_BLOCKED, PHASE_CI_WAIT, PHASE_DONE, PHASE_IMPLEMENT, PHASE_REVIEW};
    use crate::session::SessionRelay;
    use crate::test_support::PATH_LOCK as TEST_PATH_LOCK;
    use std::ffi::OsString;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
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
if [ "$1" = "issue" ] && [ "$2" = "view" ]; then
  f="$root/issue_view-$key-$3.json"
  if [ -f "$f" ]; then cat "$f"; else printf '{"title":"Task","body":"Body","state":"OPEN","labels":[],"comments":[]}\n'; fi
  exit 0
fi
if [ "$1" = "issue" ] && [ "$2" = "edit" ]; then
  exit 0
fi
exit 0
"#;

    const GIT_SCRIPT: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> '__ROOT__/git.log'
root='__ROOT__'
if [ "$1" = "--version" ]; then
  if [ -f "$root/git_version_fail" ]; then
    printf 'git is missing\n' >&2
    exit 1
  fi
  printf 'git version 2.0.0\n'
  exit 0
fi
if [ "$1" = "ls-remote" ]; then
  if [ -f "$root/ls_remote_fail" ]; then
    printf 'repository not found\n' >&2
    exit 1
  fi
  exit 0
fi
if [ "$1" = "clone" ]; then
  dest="$3"
  mkdir -p "$dest"
  if [ -f "$root/template_body" ]; then
    mkdir -p "$dest/.github/ISSUE_TEMPLATE"
    cp "$root/template_body" "$dest/.github/ISSUE_TEMPLATE/lumen-task.md"
  fi
  if [ -f "$root/agents_doc" ]; then
    cp "$root/agents_doc" "$dest/AGENTS.md"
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
  branch="${4#refs/heads/}"
  if [ -f "$root/local_branches" ] && grep -qxF "$branch" "$root/local_branches"; then
    exit 0
  fi
  exit 1
fi
if [ "$1" = "branch" ] && [ "$2" = "-D" ]; then
  if [ -f "$root/local_branches" ]; then
    grep -vxF "$3" "$root/local_branches" > "$root/local_branches.tmp" || true
    mv "$root/local_branches.tmp" "$root/local_branches"
  fi
  exit 0
fi
if [ "$1" = "for-each-ref" ]; then
  if [ "$3" = "refs/remotes/origin/lumen/" ] && [ -f "$root/remote_branches" ]; then
    cat "$root/remote_branches"
  fi
  exit 0
fi
if [ "$1" = "push" ] && [ "$2" = "origin" ] && [ "$3" = "--delete" ]; then
  if [ -f "$root/remote_branches" ]; then
    grep -vxF "origin/$4" "$root/remote_branches" > "$root/remote_branches.tmp" || true
    mv "$root/remote_branches.tmp" "$root/remote_branches"
  fi
  exit 0
fi
exit 0
"#;

    const FAKE_PI_RPC: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{"type":"response","id":"%s","success":true,"data":{"sessionId":"sess-1"}}\n' "$id"
      ;;
    *)
      printf '%s\n' "$line" >> '__LOG__'
      ;;
  esac
done
"#;

    fn write_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    struct FakeEnv {
        _guard: crate::test_support::PathGuard,
        _dir: TempDir,
        root: PathBuf,
        old_path: Option<OsString>,
    }

    impl FakeEnv {
        fn new() -> Self {
            let guard = TEST_PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

        fn write_issue_view(&self, repo: &str, number: i64, labels: &[&str]) {
            let entries: Vec<String> = labels
                .iter()
                .map(|label| format!(r#"{{"name":"{label}"}}"#))
                .collect();
            self.set_file(
                &format!("issue_view-{}-{number}.json", repo.replace('/', "_")),
                &format!(
                    r#"{{"title":"Task","body":"Body","state":"OPEN","labels":[{}],"comments":[]}}"#,
                    entries.join(",")
                ),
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

    fn insert_repo(store: &Store, name: &str, agent_command: Option<&str>) -> Repo {
        let mut repo = NewRepo::new(name, "main", "./validate");
        repo.agent_command = agent_command.map(ToString::to_string);
        store.insert_repo(&repo).unwrap()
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

    fn audit_lines(ctx: &Ctx) -> Vec<String> {
        fs::read_to_string(ctx.state_log_path())
            .unwrap_or_default()
            .lines()
            .map(ToString::to_string)
            .collect()
    }

    fn valid_repo_request() -> RepoAddRequest {
        RepoAddRequest {
            name: "owner/name".to_string(),
            validate_command: "./validate".to_string(),
            ..Default::default()
        }
    }

    fn wait_for_file_contains(path: &Path, needle: &str) -> String {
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

    fn check_by_name<'a>(report: &'a DoctorReport, name: &str) -> &'a DoctorCheck {
        report
            .checks
            .iter()
            .find(|check| check.name == name)
            .unwrap_or_else(|| {
                panic!(
                    "missing check '{name}' in {:?}",
                    report
                        .checks
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                )
            })
    }

    #[test]
    fn target_resolution_handles_single_repo_matching_run_explicit_and_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        let no_repos = read_log(
            &ctx,
            &Target {
                issue: 1,
                repo: None,
            },
            5,
        )
        .unwrap_err();
        assert!(matches!(no_repos, LumenError::NotFound(_)));
        assert!(no_repos
            .message()
            .contains("no repositories are configured"));
        insert_repo(&store, "a/repo", None);
        let run_a1 = insert_run(&store, "a/repo", 1, "lumen/issue-1-work", 500, 100);
        write_log(&ctx, run_a1, &["one".to_string()]);

        let single = read_log(
            &ctx,
            &Target {
                issue: 1,
                repo: None,
            },
            5,
        )
        .unwrap();
        assert_eq!(single.repo, "a/repo");

        insert_repo(&store, "b/repo", None);
        let run_b7 = insert_run(&store, "b/repo", 7, "lumen/issue-7-work", 500, 100);
        write_log(&ctx, run_b7, &["seven".to_string()]);
        let inferred = read_log(
            &ctx,
            &Target {
                issue: 7,
                repo: None,
            },
            5,
        )
        .unwrap();
        assert_eq!(inferred.repo, "b/repo");
        assert_eq!(inferred.run_id, run_b7);

        let run_a7 = insert_run(&store, "a/repo", 7, "lumen/issue-7-a", 500, 100);
        write_log(&ctx, run_a7, &["seven-a".to_string()]);
        let ambiguous = read_log(
            &ctx,
            &Target {
                issue: 7,
                repo: None,
            },
            5,
        )
        .unwrap_err();
        assert!(matches!(ambiguous, LumenError::Usage(_)));
        assert!(
            ambiguous.message().contains("a/repo, b/repo"),
            "message: {}",
            ambiguous.message()
        );
        let status_ambiguous = status(
            &ctx,
            StatusFilter {
                repo: None,
                issue: Some(7),
            },
        )
        .unwrap_err();
        assert!(matches!(status_ambiguous, LumenError::Usage(_)));
        assert!(status_ambiguous.message().contains("a/repo, b/repo"));

        let explicit = read_log(
            &ctx,
            &Target {
                issue: 7,
                repo: Some("b/repo".to_string()),
            },
            5,
        )
        .unwrap();
        assert_eq!(explicit.repo, "b/repo");
        assert_eq!(explicit.run_id, run_b7);

        let missing_repo = read_log(
            &ctx,
            &Target {
                issue: 1,
                repo: Some("missing/repo".to_string()),
            },
            5,
        )
        .unwrap_err();
        assert!(matches!(missing_repo, LumenError::NotFound(_)));
        assert!(missing_repo.message().contains("not configured"));

        let bad_name = read_log(
            &ctx,
            &Target {
                issue: 1,
                repo: Some("bad".to_string()),
            },
            5,
        )
        .unwrap_err();
        assert!(matches!(bad_name, LumenError::Usage(_)));

        let no_match = read_log(
            &ctx,
            &Target {
                issue: 99,
                repo: None,
            },
            5,
        )
        .unwrap_err();
        assert!(matches!(no_match, LumenError::NotFound(_)));
        assert!(no_match.message().contains("no repository has a run"));
        assert!(no_match.message().contains("lumen status"));

        let no_run_in_repo = read_log(
            &ctx,
            &Target {
                issue: 1,
                repo: Some("b/repo".to_string()),
            },
            5,
        )
        .unwrap_err();
        assert!(matches!(no_run_in_repo, LumenError::NotFound(_)));
        assert!(no_run_in_repo.message().contains("no run found"));

        let bad_issue = read_log(
            &ctx,
            &Target {
                issue: 0,
                repo: None,
            },
            5,
        )
        .unwrap_err();
        assert!(matches!(bad_issue, LumenError::Usage(_)));

        let status_missing = status(
            &ctx,
            StatusFilter {
                repo: Some("missing/repo".to_string()),
                issue: None,
            },
        )
        .unwrap_err();
        assert!(matches!(status_missing, LumenError::NotFound(_)));
    }

    #[test]
    fn status_hides_blocked_run_for_queued_ready_issue() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);
        let blocked = insert_run(&store, "owner/name", 1, "lumen/issue-1-work", 500, 100);
        store.set_run_pr_number(blocked, 42).unwrap();
        store.block_run(blocked, "needs retry").unwrap();
        env.write_issues(
            "owner/name",
            &[(1, "Requeued issue", "2026-01-01T00:00:00Z")],
        );

        let report = status(&ctx, StatusFilter::default()).unwrap();

        assert_eq!(report.queue.len(), 1);
        assert_eq!(report.queue[0].issue, 1);
        assert!(report.runs.is_empty(), "{:?}", report.runs);
    }

    #[test]
    fn read_log_tails_lines_uses_latest_run_and_rejects_bad_input() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);
        let old = insert_run(&store, "owner/name", 4, "lumen/issue-4-old", 500, 100);
        write_log(&ctx, old, &["old-line".to_string()]);
        store.finish_run(old).unwrap();
        let latest = insert_run(&store, "owner/name", 4, "lumen/issue-4-latest", 500, 200);
        store.set_run_phase(latest, PHASE_IMPLEMENT).unwrap();
        write_log(&ctx, latest, &numbered_lines(60));

        let result = read_log(
            &ctx,
            &Target {
                issue: 4,
                repo: None,
            },
            3,
        )
        .unwrap();
        assert_eq!(result.repo, "owner/name");
        assert_eq!(result.issue, 4);
        assert_eq!(result.run_id, latest);
        assert_eq!(result.phase, PHASE_IMPLEMENT);
        assert_eq!(result.log_path, ctx.log_path(latest));
        assert_eq!(result.total_lines, 60);
        assert_eq!(
            result.lines,
            vec![
                "line-58".to_string(),
                "line-59".to_string(),
                "line-60".to_string()
            ]
        );

        let default_tail = read_log(
            &ctx,
            &Target {
                issue: 4,
                repo: None,
            },
            DEFAULT_LOG_LINES,
        )
        .unwrap();
        assert_eq!(default_tail.total_lines, 60);
        assert_eq!(default_tail.lines.len(), 50);
        assert_eq!(default_tail.lines.first().unwrap(), "line-11");
        assert_eq!(default_tail.lines.last().unwrap(), "line-60");

        let all = read_log(
            &ctx,
            &Target {
                issue: 4,
                repo: None,
            },
            100,
        )
        .unwrap();
        assert_eq!(all.total_lines, 60);
        assert_eq!(all.lines.len(), 60);
        assert_eq!(all.lines.first().unwrap(), "line-1");

        let zero = read_log(
            &ctx,
            &Target {
                issue: 4,
                repo: None,
            },
            0,
        )
        .unwrap_err();
        assert!(matches!(zero, LumenError::Usage(_)));

        let missing_run = read_log(
            &ctx,
            &Target {
                issue: 99,
                repo: None,
            },
            5,
        )
        .unwrap_err();
        assert!(matches!(missing_run, LumenError::NotFound(_)));

        let no_log = insert_run(&store, "owner/name", 5, "lumen/issue-5-work", 500, 300);
        let missing_log = read_log(
            &ctx,
            &Target {
                issue: 5,
                repo: None,
            },
            5,
        )
        .unwrap();
        assert_eq!(missing_log.run_id, no_log);
        assert_eq!(missing_log.total_lines, 0);
        assert!(missing_log.lines.is_empty());
        assert!(!ctx.state_log_path().exists());
    }

    #[test]
    fn status_reports_repos_limits_queue_runs_pause_and_issue_filter() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "a/repo", None);
        insert_repo(&store, "b/repo", None);
        store
            .set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "3")
            .unwrap();
        let now = now_unix();

        let active_a = insert_run(
            &store,
            "a/repo",
            1,
            "lumen/issue-1-work",
            now + 1000,
            now - 10,
        );
        store.set_run_phase(active_a, PHASE_REVIEW).unwrap();
        store.set_run_session_id(active_a, "sess-1").unwrap();
        store.set_run_base_sha(active_a, "base-1").unwrap();
        store.set_run_head_sha(active_a, "head-1").unwrap();
        store.set_run_pr_number(active_a, 5).unwrap();

        let blocked_a = insert_run(&store, "a/repo", 2, "lumen/issue-2-work", now + 500, now);
        store.block_run(blocked_a, "needs input").unwrap();

        let done_first = insert_run(&store, "a/repo", 3, "lumen/issue-3-first", now, now - 100);
        store.finish_run(done_first).unwrap();
        let done_latest = insert_run(&store, "a/repo", 3, "lumen/issue-3-latest", now, now - 5);
        store.finish_run(done_latest).unwrap();

        let active_b = insert_run(
            &store,
            "b/repo",
            4,
            "lumen/issue-4-work",
            now - 50,
            now - 30,
        );
        store.set_run_phase(active_b, PHASE_IMPLEMENT).unwrap();

        env.write_issues(
            "a/repo",
            &[
                (12, "later", "2026-01-02T00:00:00Z"),
                (11, "earlier", "2026-01-01T00:00:00Z"),
            ],
        );
        env.write_issues("b/repo", &[(20, "b issue", "2026-01-03T00:00:00Z")]);
        fs::write(ctx.paused_path(), "main branch CI failed\n").unwrap();

        let report = status(&ctx, StatusFilter::default()).unwrap();
        assert_eq!(report.repos.len(), 2);
        assert_eq!(report.repos[0].name, "a/repo");
        assert_eq!(report.repos[0].base_branch, "main");
        assert_eq!(report.repos[0].ready_label, "ready");
        assert_eq!(report.repos[0].max_concurrent, 1);
        assert_eq!(report.repos[0].active_run_count, 1);
        assert_eq!(report.repos[1].name, "b/repo");
        assert_eq!(report.repos[1].active_run_count, 1);

        assert_eq!(report.limits.global_max_concurrent, 3);
        assert_eq!(report.limits.global_active, 2);
        assert_eq!(report.limits.remaining_slots, 1);

        let queue_issues: Vec<(String, i64)> = report
            .queue
            .iter()
            .map(|item| (item.repo.clone(), item.issue))
            .collect();
        assert_eq!(
            queue_issues,
            vec![
                ("a/repo".to_string(), 11),
                ("a/repo".to_string(), 12),
                ("b/repo".to_string(), 20)
            ]
        );
        assert_eq!(report.queue[0].title, "earlier");
        assert_eq!(report.queue[0].created_at, "2026-01-01T00:00:00Z");
        assert_eq!(report.queue[0].labels, vec!["ready".to_string()]);

        let run_ids: Vec<i64> = report.runs.iter().map(|run| run.id).collect();
        assert_eq!(run_ids, vec![active_a, blocked_a, active_b]);
        let run_a = report.runs.iter().find(|run| run.id == active_a).unwrap();
        assert_eq!(run_a.repo, "a/repo");
        assert_eq!(run_a.issue, 1);
        assert_eq!(run_a.phase, PHASE_REVIEW);
        assert_eq!(run_a.branch, "lumen/issue-1-work");
        assert_eq!(run_a.session_id.as_deref(), Some("sess-1"));
        assert_eq!(run_a.base_sha.as_deref(), Some("base-1"));
        assert_eq!(run_a.head_sha.as_deref(), Some("head-1"));
        assert_eq!(run_a.pr_number, Some(5));
        assert_eq!(run_a.started_at, now - 10);
        assert!(!run_a.lease_expired);
        assert!(run_a.age_seconds >= 10);
        let run_a_json = serde_json::to_value(run_a).unwrap();
        assert_eq!(run_a_json["session_id"], "sess-1");
        assert_eq!(run_a_json["pr_number"], 5);
        assert!(run_a_json.get("blocked_reason").is_none());

        let run_blocked = report.runs.iter().find(|run| run.id == blocked_a).unwrap();
        assert_eq!(run_blocked.phase, PHASE_BLOCKED);
        assert_eq!(run_blocked.blocked_reason.as_deref(), Some("needs input"));
        assert!(!run_blocked.lease_expired);
        let blocked_json = serde_json::to_value(run_blocked).unwrap();
        assert_eq!(blocked_json["blocked_reason"], "needs input");
        assert!(blocked_json.get("session_id").is_none());

        let run_b = report.runs.iter().find(|run| run.id == active_b).unwrap();
        assert_eq!(run_b.phase, PHASE_IMPLEMENT);
        assert!(run_b.lease_expired);
        assert!(run_b.age_seconds >= 30);

        assert_eq!(report.paused.as_deref(), Some("main branch CI failed"));
        let report_json = serde_json::to_value(&report).unwrap();
        assert_eq!(report_json["paused"], "main branch CI failed");

        store
            .set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "1")
            .unwrap();
        let scoped = status(
            &ctx,
            StatusFilter {
                repo: Some("b/repo".to_string()),
                issue: None,
            },
        )
        .unwrap();
        assert_eq!(scoped.repos.len(), 1);
        assert_eq!(scoped.repos[0].name, "b/repo");
        assert_eq!(scoped.queue.len(), 1);
        assert_eq!(scoped.queue[0].issue, 20);
        assert_eq!(scoped.runs.len(), 1);
        assert_eq!(scoped.runs[0].id, active_b);
        assert_eq!(scoped.limits.global_max_concurrent, 1);
        assert_eq!(scoped.limits.global_active, 2);
        assert_eq!(scoped.limits.remaining_slots, 0);

        let issue_report = status(
            &ctx,
            StatusFilter {
                repo: None,
                issue: Some(3),
            },
        )
        .unwrap();
        assert_eq!(issue_report.repos.len(), 1);
        assert_eq!(issue_report.repos[0].name, "a/repo");
        assert_eq!(issue_report.runs.len(), 1);
        assert_eq!(issue_report.runs[0].id, done_latest);
        assert_eq!(issue_report.runs[0].phase, PHASE_DONE);
        assert!(!issue_report.runs[0].lease_expired);
        assert_eq!(
            issue_report.paused.as_deref(),
            Some("main branch CI failed")
        );
        assert!(!ctx.state_log_path().exists());
    }

    #[test]
    fn attach_live_returns_connected_stream_and_read_only_rejects_steer() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);
        let run_id = insert_run(&store, "owner/name", 2, "lumen/issue-2-work", 500, 100);
        store.set_run_phase(run_id, PHASE_IMPLEMENT).unwrap();
        ctx.ensure_run_dir(run_id).unwrap();
        let listener = UnixListener::bind(ctx.socket_path(run_id)).unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            stream.write_all(b"{\"type\":\"event\"}\n").unwrap();
            line
        });

        let mut attached = attach(
            &ctx,
            &Target {
                issue: 2,
                repo: None,
            },
            false,
        )
        .unwrap();
        assert_eq!(attached.repo, "owner/name");
        assert_eq!(attached.issue, 2);
        assert_eq!(attached.run_id, run_id);
        assert_eq!(attached.phase, PHASE_IMPLEMENT);
        assert_eq!(attached.branch, "lumen/issue-2-work");
        assert_eq!(attached.log_path, ctx.log_path(run_id));
        assert!(!attached.read_only);
        attached.send_steer("steer me").unwrap();
        let received = handle.join().unwrap();
        assert_eq!(received.trim(), r#"{"type":"steer","message":"steer me"}"#);
        let mut event_line = String::new();
        BufReader::new(attached.try_clone_stream().unwrap())
            .read_line(&mut event_line)
            .unwrap();
        assert_eq!(event_line.trim(), r#"{"type":"event"}"#);
        drop(attached);

        let run_ro = insert_run(&store, "owner/name", 3, "lumen/issue-3-work", 500, 100);
        ctx.ensure_run_dir(run_ro).unwrap();
        let listener_ro = UnixListener::bind(ctx.socket_path(run_ro)).unwrap();
        let mut read_only = attach(
            &ctx,
            &Target {
                issue: 3,
                repo: None,
            },
            true,
        )
        .unwrap();
        assert!(read_only.read_only);
        assert!(matches!(
            read_only.send_steer("no"),
            Err(LumenError::Usage(_))
        ));
        drop(read_only);
        drop(listener_ro);
    }

    #[test]
    fn attach_not_live_reports_latest_run_phase_path_and_fifty_line_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);
        let done = insert_run(&store, "owner/name", 4, "lumen/issue-4-work", 500, 100);
        store.finish_run(done).unwrap();
        write_log(&ctx, done, &numbered_lines(60));

        let err = attach(
            &ctx,
            &Target {
                issue: 4,
                repo: None,
            },
            false,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 4);
        assert!(err.message().contains("lumen logs 4"));
        match err {
            AttachError::NotLive(info) => {
                assert_eq!(info.repo, "owner/name");
                assert_eq!(info.issue, 4);
                assert_eq!(info.run_id, Some(done));
                assert_eq!(info.phase.as_deref(), Some(PHASE_DONE));
                assert_eq!(info.log_path, Some(ctx.log_path(done)));
                assert_eq!(info.log_tail.len(), 50);
                assert_eq!(info.log_tail.first().unwrap(), "line-11");
                assert_eq!(info.log_tail.last().unwrap(), "line-60");
            }
            other => panic!("unexpected attach error: {other:?}"),
        }

        let active = insert_run(&store, "owner/name", 5, "lumen/issue-5-work", 500, 100);
        store.set_run_phase(active, PHASE_IMPLEMENT).unwrap();
        write_log(&ctx, active, &numbered_lines(3));
        let err = attach(
            &ctx,
            &Target {
                issue: 5,
                repo: None,
            },
            false,
        )
        .unwrap_err();
        match err {
            AttachError::NotLive(info) => {
                assert_eq!(info.run_id, Some(active));
                assert_eq!(info.phase.as_deref(), Some(PHASE_IMPLEMENT));
                assert_eq!(info.log_tail, numbered_lines(3));
            }
            other => panic!("unexpected attach error: {other:?}"),
        }

        fs::write(ctx.socket_path(active), "not a socket").unwrap();
        let err = attach(
            &ctx,
            &Target {
                issue: 5,
                repo: None,
            },
            false,
        )
        .unwrap_err();
        assert!(matches!(err, AttachError::NotLive(_)));

        let err = attach(
            &ctx,
            &Target {
                issue: 99,
                repo: None,
            },
            false,
        )
        .unwrap_err();
        match err {
            AttachError::NotLive(info) => {
                assert_eq!(info.run_id, None);
                assert_eq!(info.phase, None);
                assert_eq!(info.log_path, None);
                assert!(info.log_tail.is_empty());
            }
            other => panic!("unexpected attach error: {other:?}"),
        }

        let err = attach(
            &ctx,
            &Target {
                issue: 4,
                repo: Some("missing/repo".to_string()),
            },
            false,
        )
        .unwrap_err();
        assert!(matches!(err, AttachError::Service(LumenError::NotFound(_))));
        assert_eq!(err.exit_code(), 4);
    }

    #[test]
    fn nudge_sends_one_steer_line_logs_to_run_log_and_audits_client() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);
        let run_id = insert_run(&store, "owner/name", 8, "lumen/issue-8-work", 500, 100);
        store.set_run_phase(run_id, PHASE_IMPLEMENT).unwrap();

        let stdin_log = env.root.join("pi-stdin.log");
        let script_path = env.root.join("fake-pi");
        let script = FAKE_PI_RPC.replace("__LOG__", &stdin_log.display().to_string());
        write_script(&script_path, &script);
        let workdir = env.root.join("work");
        fs::create_dir_all(&workdir).unwrap();
        let log = RunLog::open(ctx.log_path(run_id)).unwrap();
        let session = AgentSession::spawn(
            &ctx,
            &AgentSessionConfig {
                run_id,
                repo: "owner/name".to_string(),
                issue: 8,
                agent_command: script_path.display().to_string(),
                workdir,
                resume_session_id: None,
            },
            log.clone(),
            None,
        )
        .unwrap();
        let relay = SessionRelay::bind(&ctx, run_id, session.writer(), log).unwrap();

        let result = nudge(
            &ctx,
            &Target {
                issue: 8,
                repo: None,
            },
            "use the existing helper",
            Client::Mcp,
        )
        .unwrap();
        assert_eq!(result.repo, "owner/name");
        assert_eq!(result.issue, 8);
        assert_eq!(result.run_id, run_id);
        assert_eq!(result.phase, PHASE_IMPLEMENT);
        assert!(result.delivered);

        let stdin_text = wait_for_file_contains(&stdin_log, "steer");
        let forwarded: Vec<String> = stdin_text.lines().map(ToString::to_string).collect();
        assert_eq!(
            forwarded,
            vec![r#"{"type":"steer","message":"use the existing helper"}"#.to_string()]
        );
        let run_log = wait_for_file_contains(&ctx.log_path(run_id), "nudge author=");
        let nudge_line = run_log
            .lines()
            .find(|line| line.contains("nudge author="))
            .unwrap();
        assert!(nudge_line.contains(r#"text="use the existing helper""#));
        let (timestamp, _) = nudge_line.split_once('\t').unwrap();
        assert!(timestamp.parse::<u64>().is_ok());

        let lines = audit_lines(&ctx);
        assert_eq!(lines.len(), 1);
        let fields: Vec<&str> = lines[0].split('\t').collect();
        assert!(fields[0].parse::<i64>().is_ok());
        assert!(fields.contains(&"client=mcp"));
        assert!(fields.contains(&"action=nudge"));
        assert!(fields.contains(&"repo=owner/name"));
        assert!(fields.contains(&"issue=8"));
        assert!(fields.contains(&format!("run_id={run_id}").as_str()));

        relay.close();
        session.shutdown().unwrap();
    }

    #[test]
    fn nudge_rejects_bad_text_and_missing_live_session() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);
        let active = insert_run(&store, "owner/name", 6, "lumen/issue-6-work", 500, 100);
        store.set_run_phase(active, PHASE_IMPLEMENT).unwrap();
        let done = insert_run(&store, "owner/name", 7, "lumen/issue-7-work", 500, 100);
        store.finish_run(done).unwrap();

        let empty = nudge(
            &ctx,
            &Target {
                issue: 6,
                repo: None,
            },
            "   ",
            Client::Cli,
        )
        .unwrap_err();
        assert!(matches!(empty, LumenError::Usage(_)));

        let no_socket = nudge(
            &ctx,
            &Target {
                issue: 6,
                repo: None,
            },
            "go on",
            Client::Cli,
        )
        .unwrap_err();
        assert!(matches!(no_socket, LumenError::NotFound(_)));
        assert!(no_socket.message().contains("lumen logs 6"));

        let no_active = nudge(
            &ctx,
            &Target {
                issue: 7,
                repo: None,
            },
            "go on",
            Client::Cli,
        )
        .unwrap_err();
        assert!(matches!(no_active, LumenError::NotFound(_)));
        assert!(no_active.message().contains("lumen logs 7"));
        assert!(!ctx.state_log_path().exists());
    }

    #[test]
    fn retry_expires_lease_for_active_run_and_audits_client() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);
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

        let before = now_unix();
        let result = retry(
            &ctx,
            &Target {
                issue: 5,
                repo: None,
            },
            Client::Mcp,
        )
        .unwrap();
        let after = now_unix();
        assert_eq!(result.repo, "owner/name");
        assert_eq!(result.issue, 5);
        assert_eq!(result.run_id, run_id);
        assert_eq!(result.phase, PHASE_IMPLEMENT);
        assert!(result.lease_expired);
        let run = store.get_run(run_id).unwrap().unwrap();
        assert!((before..=after).contains(&run.lease_until));
        assert_eq!(run.phase, PHASE_IMPLEMENT);
        assert_eq!(store.active_run_count().unwrap(), 1);
        assert_eq!(
            store.latest_run("owner/name", 5).unwrap().unwrap().id,
            run_id
        );

        store.set_run_lease(run_id, now + 1000).unwrap();
        retry(
            &ctx,
            &Target {
                issue: 5,
                repo: None,
            },
            Client::Cli,
        )
        .unwrap();
        let lines = audit_lines(&ctx);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("client=mcp"));
        assert!(lines[0].contains("action=retry"));
        assert!(lines[0].contains("repo=owner/name"));
        assert!(lines[0].contains("issue=5"));
        assert!(lines[0].contains(&format!("run_id={run_id}")));
        assert!(lines[1].contains("client=cli"));

        let done = insert_run(&store, "owner/name", 6, "lumen/issue-6-work", now, now);
        store.finish_run(done).unwrap();
        let blocked = insert_run(&store, "owner/name", 7, "lumen/issue-7-work", now, now);
        store.block_run(blocked, "waiting").unwrap();
        for issue in [6, 7] {
            let err = retry(&ctx, &Target { issue, repo: None }, Client::Cli).unwrap_err();
            assert!(matches!(err, LumenError::NotFound(_)));
            assert!(err.message().contains(&format!("lumen logs {issue}")));
        }
        assert_eq!(audit_lines(&ctx).len(), 2);
        assert_eq!(store.active_run_count().unwrap(), 1);
    }

    #[test]
    fn cancel_stops_fake_child_cleans_worktree_branch_and_labels() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);
        let now = now_unix();
        let branch = "lumen/issue-9-work";
        let run_id = insert_run(&store, "owner/name", 9, branch, now + 1000, now - 10);
        store.set_run_phase(run_id, PHASE_IMPLEMENT).unwrap();
        ctx.ensure_run_dir(run_id).unwrap();

        let clone = ctx.repo_dir("owner/name").unwrap();
        fs::create_dir_all(&clone).unwrap();
        let worktree = ctx.worktree_path("owner/name", 9, run_id).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(worktree.join("file.txt"), "work").unwrap();
        env.set_file("local_branches", &format!("{branch}\n"));
        env.set_file("remote_branches", &format!("origin/{branch}\n"));

        let mut child = Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        fs::write(ctx.pid_path(run_id), format!("{pid}\n")).unwrap();
        let reaper = thread::spawn(move || {
            let _ = child.wait();
        });

        let result = cancel(
            &ctx,
            &Target {
                issue: 9,
                repo: None,
            },
            Client::Cli,
        )
        .unwrap();
        assert_eq!(result.repo, "owner/name");
        assert_eq!(result.issue, 9);
        assert_eq!(result.run_id, run_id);
        assert!(result.cleaned_worktree);
        assert!(result.deleted_branch);
        assert_eq!(
            result.labels_removed,
            vec![
                "ready".to_string(),
                "working".to_string(),
                "review".to_string(),
                "fixing".to_string(),
                "ci-pending".to_string(),
                "blocked".to_string()
            ]
        );
        assert!(result.cancelled);

        let deadline = Instant::now() + Duration::from_secs(2);
        while run_kill("-0", pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if run_kill("-0", pid) {
            let _ = run_kill("-KILL", pid);
        }
        assert!(!run_kill("-0", pid), "fake child {pid} is still alive");
        let _ = reaper.join();

        let sentinel = fs::read_to_string(ctx.run_dir(run_id).join("cancel")).unwrap();
        assert_eq!(sentinel.lines().count(), 1);
        assert!(!sentinel.trim().is_empty());
        assert!(!worktree.exists());
        assert!(clone.exists());

        let run = store.get_run(run_id).unwrap().unwrap();
        assert_eq!(run.phase, PHASE_DONE);
        assert_eq!(run.blocked_reason.as_deref(), Some("cancelled"));
        assert_eq!(run.lease_until, 0);
        assert_eq!(store.active_run_count().unwrap(), 0);

        let lines = audit_lines(&ctx);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("client=cli"));
        assert!(lines[0].contains("action=cancel"));
        assert!(lines[0].contains("repo=owner/name"));
        assert!(lines[0].contains("issue=9"));
        assert!(lines[0].contains(&format!("run_id={run_id}")));

        let gh_log = env.gh_log();
        assert!(
            gh_log.contains(
                "issue edit 9 --remove-label ready,working,review,fixing,ci-pending,blocked --repo owner/name"
            ),
            "gh log: {gh_log}"
        );
        assert!(!gh_log.contains("human-review"));
        assert!(!gh_log.contains("--add-label"));
        let git_log = env.git_log();
        assert!(git_log.contains(&format!("worktree remove --force {}", worktree.display())));
        assert!(git_log.contains("worktree prune"));
        assert!(git_log.contains("show-ref --verify --quiet refs/heads/lumen/issue-9-work"));
        assert!(git_log.contains("branch -D lumen/issue-9-work"));
        assert!(
            git_log.contains("for-each-ref --format=%(refname:short) refs/remotes/origin/lumen/")
        );
        assert!(git_log.contains("push origin --delete lumen/issue-9-work"));

        let again = cancel(
            &ctx,
            &Target {
                issue: 9,
                repo: None,
            },
            Client::Cli,
        )
        .unwrap_err();
        assert!(matches!(again, LumenError::NotFound(_)));
        assert_eq!(audit_lines(&ctx).len(), 1);
    }

    #[test]
    fn cancel_works_without_pid_file_or_existing_worktree() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);
        let run_id = insert_run(&store, "owner/name", 10, "lumen/issue-10-work", 900, 100);
        store.set_run_phase(run_id, PHASE_IMPLEMENT).unwrap();
        fs::create_dir_all(ctx.repo_dir("owner/name").unwrap()).unwrap();

        let result = cancel(
            &ctx,
            &Target {
                issue: 10,
                repo: None,
            },
            Client::Mcp,
        )
        .unwrap();
        assert!(!result.cleaned_worktree);
        assert!(!result.deleted_branch);
        assert_eq!(result.labels_removed.len(), 6);
        assert!(result.cancelled);
        let run = store.get_run(run_id).unwrap().unwrap();
        assert_eq!(run.phase, PHASE_DONE);
        assert_eq!(run.blocked_reason.as_deref(), Some("cancelled"));
        let lines = audit_lines(&ctx);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("client=mcp"));
        assert!(lines[0].contains("action=cancel"));
        assert!(ctx.run_dir(run_id).join("cancel").exists());
    }

    #[test]
    fn repo_add_onboards_repo_creates_labels_clones_and_reports_template_status() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        env.set_file("default_branch", "trunk\n");
        env.write_labels("owner/name", &["ready"]);

        let request = RepoAddRequest {
            name: "owner/name".to_string(),
            validate_command: "./scripts/validate".to_string(),
            base_branch: None,
            ready_label: None,
            max_concurrent: Some(2),
            max_auto_diff_lines: Some(250),
            pr_body_check: Some("grep -q Summary".to_string()),
            base_push_checks: vec!["cargo test".to_string(), "cargo clippy".to_string()],
            high_risk_paths: vec!["internal/auth/".to_string(), "Cargo.lock".to_string()],
            agent_command: Some("custom-agent".to_string()),
            gh_config_dir: None,
        };
        let summary = repo_add(&ctx, request).unwrap();
        let clone_path = ctx.repo_dir("owner/name").unwrap();
        assert_eq!(summary.name, "owner/name");
        assert_eq!(summary.base_branch, "trunk");
        assert_eq!(summary.ready_label, "ready");
        assert_eq!(summary.max_concurrent, 2);
        assert_eq!(summary.max_auto_diff_lines, 250);
        assert_eq!(summary.validate_command, "./scripts/validate");
        assert_eq!(summary.pr_body_check.as_deref(), Some("grep -q Summary"));
        assert_eq!(
            summary.base_push_checks.as_deref(),
            Some(r#"["cargo test","cargo clippy"]"#)
        );
        assert_eq!(
            summary.high_risk_paths.as_deref(),
            Some(r#"["internal/auth/","Cargo.lock"]"#)
        );
        assert_eq!(summary.agent_command, "custom-agent");
        assert_eq!(summary.clone_path, clone_path);
        let note = summary.issue_template_note.as_deref().unwrap();
        assert!(note.contains("docs/issue-template.md"), "note: {note}");
        assert_eq!(
            summary.labels_created,
            vec![
                "working",
                "review",
                "fixing",
                "ci-pending",
                "blocked",
                "human-review"
            ]
        );
        assert_eq!(summary.labels_present, vec!["ready"]);
        assert!(clone_path.is_dir());
        assert_eq!(fs::read_dir(&clone_path).unwrap().count(), 0);

        let store = Store::open(&ctx).unwrap();
        let stored = store.get_repo("owner/name").unwrap().unwrap();
        assert_eq!(stored.base_branch, "trunk");
        assert_eq!(stored.max_concurrent, 2);
        assert_eq!(stored.max_auto_diff_lines, 250);
        assert_eq!(stored.validate_command, "./scripts/validate");
        assert_eq!(stored.pr_body_check.as_deref(), Some("grep -q Summary"));
        assert_eq!(
            stored.base_push_checks.as_deref(),
            Some(r#"["cargo test","cargo clippy"]"#)
        );
        assert_eq!(
            stored.high_risk_paths.as_deref(),
            Some(r#"["internal/auth/","Cargo.lock"]"#)
        );
        assert_eq!(stored.agent_command, "custom-agent");
        assert!(ctx.locks_dir().is_dir());

        let gh_log = env.gh_log();
        assert!(gh_log.contains("auth status"));
        assert!(gh_log.contains("repo view owner/name --json defaultBranchRef"));
        assert!(gh_log.contains("label list --limit 1000 --json name --repo owner/name"));
        assert!(gh_log.contains(
            "label create working --color fbca04 --description One run owns the issue. --repo owner/name"
        ));
        assert!(gh_log.contains(
            "label create review --color 1d76db --description PR is open and under review. --repo owner/name"
        ));
        assert!(gh_log.contains(
            "label create fixing --color d4c5f9 --description Run is fixing review findings. --repo owner/name"
        ));
        assert!(gh_log.contains(
            "label create ci-pending --color bfdadc --description PR checks are pending; run is parked. --repo owner/name"
        ));
        assert!(gh_log.contains(
            "label create blocked --color d93f0b --description Human action is required. --repo owner/name"
        ));
        assert!(gh_log.contains(
            "label create human-review --color 5319e7 --description A person must review the PR before merge. --repo owner/name"
        ));
        assert!(!gh_log.contains("label create ready"));
        let git_log = env.git_log();
        assert!(git_log.contains("ls-remote https://github.com/owner/name.git HEAD"));
        assert!(git_log.contains(&format!(
            "clone https://github.com/owner/name.git {}",
            clone_path.display()
        )));

        let lines = audit_lines(&ctx);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("client=cli"));
        assert!(lines[0].contains("action=repo_add"));
        assert!(lines[0].contains("repo=owner/name"));
    }

    #[test]
    fn repo_add_reports_matching_template_and_reads_guidance_without_modifying_files() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let template = include_str!("../docs/issue-template.md");
        env.set_file("template_body", template);
        env.set_file("agents_doc", "follow repository rules\n");
        env.write_labels(
            "owner/name",
            &[
                "go",
                "working",
                "review",
                "fixing",
                "ci-pending",
                "blocked",
                "human-review",
            ],
        );

        let request = RepoAddRequest {
            name: "owner/name".to_string(),
            validate_command: "./validate".to_string(),
            base_branch: Some("develop".to_string()),
            ready_label: Some("go".to_string()),
            ..Default::default()
        };
        let summary = repo_add(&ctx, request).unwrap();
        assert_eq!(summary.base_branch, "develop");
        assert_eq!(summary.ready_label, "go");
        assert_eq!(summary.max_concurrent, 1);
        assert_eq!(summary.max_auto_diff_lines, 400);
        assert_eq!(summary.agent_command, "pi");
        assert_eq!(summary.base_push_checks, None);
        assert_eq!(summary.high_risk_paths, None);
        assert!(summary.labels_created.is_empty());
        assert_eq!(
            summary.labels_present,
            vec![
                "go",
                "working",
                "review",
                "fixing",
                "ci-pending",
                "blocked",
                "human-review"
            ]
        );
        let note = summary.issue_template_note.as_deref().unwrap();
        assert!(note.contains("matches the task contract"), "note: {note}");
        assert!(
            note.contains(".github/ISSUE_TEMPLATE/lumen-task.md"),
            "note: {note}"
        );
        assert!(
            note.contains("repository guidance read: AGENTS.md"),
            "note: {note}"
        );

        let clone = ctx.repo_dir("owner/name").unwrap();
        assert_eq!(
            fs::read_to_string(clone.join(".github/ISSUE_TEMPLATE/lumen-task.md")).unwrap(),
            template
        );
        assert_eq!(
            fs::read_to_string(clone.join("AGENTS.md")).unwrap(),
            "follow repository rules\n"
        );
        let gh_log = env.gh_log();
        assert!(!gh_log.contains("repo view"));
        assert!(!gh_log.contains("label create"));
    }

    #[test]
    fn repo_add_rejects_invalid_requests_before_side_effects() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let mut cases = Vec::new();
        let mut request = valid_repo_request();
        request.name = "owner".to_string();
        cases.push(request);
        let mut request = valid_repo_request();
        request.validate_command = "  ".to_string();
        cases.push(request);
        let mut request = valid_repo_request();
        request.base_branch = Some("  ".to_string());
        cases.push(request);
        let mut request = valid_repo_request();
        request.ready_label = Some("".to_string());
        cases.push(request);
        let mut request = valid_repo_request();
        request.ready_label = Some(" ready ".to_string());
        cases.push(request);
        let mut request = valid_repo_request();
        request.ready_label = Some("bad\nlabel".to_string());
        cases.push(request);
        let mut request = valid_repo_request();
        request.ready_label = Some("x".repeat(51));
        cases.push(request);
        let mut request = valid_repo_request();
        request.max_concurrent = Some(0);
        cases.push(request);
        let mut request = valid_repo_request();
        request.max_auto_diff_lines = Some(-1);
        cases.push(request);
        let mut request = valid_repo_request();
        request.high_risk_paths = vec!["../secret".to_string()];
        cases.push(request);
        let mut request = valid_repo_request();
        request.high_risk_paths = vec!["*.rs".to_string()];
        cases.push(request);
        let mut request = valid_repo_request();
        request.agent_command = Some("  ".to_string());
        cases.push(request);

        for request in cases {
            let err = repo_add(&ctx, request).unwrap_err();
            assert!(matches!(err, LumenError::Usage(_)), "error: {err:?}");
        }
        assert!(env.gh_log().is_empty());
        assert!(env.git_log().is_empty());
        assert!(!ctx.state_log_path().exists());
        let store = Store::open(&ctx).unwrap();
        assert!(store.list_repos().unwrap().is_empty());

        let existing = Store::open(&ctx).unwrap();
        insert_repo(&existing, "owner/name", None);
        let err = repo_add(&ctx, valid_repo_request()).unwrap_err();
        assert!(matches!(err, LumenError::Usage(_)));
        assert!(err.message().contains("lumen repo set"));
        assert!(env.gh_log().is_empty());
        assert!(env.git_log().is_empty());
        assert!(!ctx.state_log_path().exists());
    }

    #[test]
    fn repo_add_verifies_auth_and_git_before_creating_labels_or_cloning() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        env.set_file("gh_auth_fail", "1");
        let err = repo_add(&ctx, valid_repo_request()).unwrap_err();
        assert!(matches!(err, LumenError::CommandFailed { .. }));
        assert!(env.gh_log().contains("auth status"));
        assert!(!env.gh_log().contains("label"));
        assert!(env.git_log().is_empty());
        assert!(!ctx.state_log_path().exists());
        let store = Store::open(&ctx).unwrap();
        assert!(store.list_repos().unwrap().is_empty());

        fs::remove_file(env.root.join("gh_auth_fail")).unwrap();
        env.set_file("ls_remote_fail", "1");
        let err = repo_add(&ctx, valid_repo_request()).unwrap_err();
        assert!(matches!(err, LumenError::CommandFailed { .. }));
        assert!(env.git_log().contains("ls-remote"));
        assert!(!env.gh_log().contains("repo view"));
        assert!(!env.gh_log().contains("label"));
        assert!(!ctx.state_log_path().exists());
        let store = Store::open(&ctx).unwrap();
        assert!(store.list_repos().unwrap().is_empty());
    }

    #[test]
    fn repo_set_max_concurrent_updates_repo_and_audits_clients() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);

        let summary = repo_set_max_concurrent(&ctx, "owner/name", 4, Client::Cli).unwrap();
        assert_eq!(summary.name, "owner/name");
        assert_eq!(summary.max_concurrent, 4);
        assert_eq!(summary.base_branch, "main");
        assert_eq!(summary.ready_label, "ready");
        assert_eq!(summary.clone_path, ctx.repo_dir("owner/name").unwrap());
        assert!(summary.issue_template_note.is_none());
        assert!(summary.labels_created.is_empty());
        assert_eq!(
            store
                .get_repo("owner/name")
                .unwrap()
                .unwrap()
                .max_concurrent,
            4
        );

        let summary = repo_set_max_concurrent(&ctx, "owner/name", 5, Client::Mcp).unwrap();
        assert_eq!(summary.max_concurrent, 5);
        let lines = audit_lines(&ctx);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("client=cli"));
        assert!(lines[0].contains("action=repo_set_max_concurrent"));
        assert!(lines[0].contains("repo=owner/name"));
        assert!(lines[0].contains("key=max_concurrent"));
        assert!(lines[0].contains("value=4"));
        assert!(lines[1].contains("client=mcp"));
        assert!(lines[1].contains("value=5"));

        for bad in [0, -2] {
            let err = repo_set_max_concurrent(&ctx, "owner/name", bad, Client::Cli).unwrap_err();
            assert!(matches!(err, LumenError::Usage(_)));
        }
        let bad_name = repo_set_max_concurrent(&ctx, "bad", 2, Client::Cli).unwrap_err();
        assert!(matches!(bad_name, LumenError::Usage(_)));
        let missing = repo_set_max_concurrent(&ctx, "owner/missing", 2, Client::Cli).unwrap_err();
        assert!(matches!(missing, LumenError::NotFound(_)));
        assert_eq!(audit_lines(&ctx).len(), 2);
        assert_eq!(
            store
                .get_repo("owner/name")
                .unwrap()
                .unwrap()
                .max_concurrent,
            5
        );
    }

    #[test]
    fn repo_set_gh_config_dir_updates_clears_and_audits() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);
        let config_dir = tmp.path().join("gh-config");
        fs::create_dir_all(&config_dir).unwrap();
        let expected = fs::canonicalize(&config_dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let summary = repo_set_gh_config_dir(
            &ctx,
            "owner/name",
            &config_dir.to_string_lossy(),
            Client::Cli,
        )
        .unwrap();
        assert_eq!(summary.gh_config_dir.as_deref(), Some(expected.as_str()));
        assert_eq!(
            store
                .get_repo("owner/name")
                .unwrap()
                .unwrap()
                .gh_config_dir
                .as_deref(),
            Some(expected.as_str())
        );
        let lines = audit_lines(&ctx);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("action=repo_set_gh_config_dir"));
        assert!(lines[0].contains("key=gh_config_dir"));

        let missing = tmp.path().join("missing");
        let err =
            repo_set_gh_config_dir(&ctx, "owner/name", &missing.to_string_lossy(), Client::Cli)
                .unwrap_err();
        assert!(matches!(err, LumenError::Usage(_)));

        let cleared = repo_set_gh_config_dir(&ctx, "owner/name", "-", Client::Cli).unwrap();
        assert_eq!(cleared.gh_config_dir, None);
        assert_eq!(
            store.get_repo("owner/name").unwrap().unwrap().gh_config_dir,
            None
        );
    }

    #[test]
    fn config_set_rejects_unknown_keys_and_non_positive_values() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        assert_eq!(store.get_setting(SETTING_GLOBAL_MAX_CONCURRENT).unwrap(), 1);

        let result = config_set(&ctx, "global_max_concurrent", "4", Client::Mcp).unwrap();
        assert_eq!(result.key, "global_max_concurrent");
        assert_eq!(result.value, "4");
        assert_eq!(store.get_setting(SETTING_GLOBAL_MAX_CONCURRENT).unwrap(), 4);
        let lines = audit_lines(&ctx);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("client=mcp"));
        assert!(lines[0].contains("action=config_set"));
        assert!(lines[0].contains("key=global_max_concurrent"));
        assert!(lines[0].contains("value=4"));

        for bad_key in ["unknown", "", "global_max_concurrent_2"] {
            let err = config_set(&ctx, bad_key, "2", Client::Cli).unwrap_err();
            assert!(matches!(err, LumenError::Usage(_)), "key {bad_key}");
        }
        for bad_value in ["0", "-1", "abc", "", " 2"] {
            let err =
                config_set(&ctx, "global_max_concurrent", bad_value, Client::Cli).unwrap_err();
            assert!(matches!(err, LumenError::Usage(_)), "value {bad_value}");
        }
        assert_eq!(store.get_setting(SETTING_GLOBAL_MAX_CONCURRENT).unwrap(), 4);
        assert_eq!(audit_lines(&ctx).len(), 1);

        let result = config_set(&ctx, "global_max_concurrent", "2", Client::Cli).unwrap();
        assert_eq!(result.value, "2");
        assert_eq!(audit_lines(&ctx).len(), 2);
        assert!(audit_lines(&ctx)[1].contains("client=cli"));
    }

    #[test]
    fn doctor_reports_health_without_mutating_state() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", Some("pi"));
        insert_repo(&store, "owner/other", None);
        for repo in ["owner/name", "owner/other"] {
            fs::create_dir_all(ctx.repo_dir(repo).unwrap()).unwrap();
            env.write_labels(
                repo,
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
        }
        fs::write(
            ctx.repo_dir("owner/name").unwrap().join("marker.txt"),
            "untouched\n",
        )
        .unwrap();
        ctx.ensure_state_dir().unwrap();
        ensure_private_dir(&ctx.locks_dir()).unwrap();
        fs::write(ctx.scheduler_lock_path(), "lock\n").unwrap();
        fs::write(ctx.merge_lock_path("owner/name").unwrap(), "merge-lock\n").unwrap();

        let repos_before = store.list_repos().unwrap();
        let report = doctor(&ctx).unwrap();
        assert!(report.ok, "doctor checks: {:?}", report.checks);
        assert_eq!(
            report
                .checks
                .iter()
                .filter(|check| check.name.starts_with("agent "))
                .count(),
            1
        );
        assert!(check_by_name(&report, "gh auth").ok);
        assert!(check_by_name(&report, "git").ok);
        assert!(check_by_name(&report, "state dir").ok);
        assert!(check_by_name(&report, "state db").ok);
        assert!(check_by_name(&report, "agent pi").ok);
        assert!(check_by_name(&report, "locks").ok);
        assert_eq!(
            check_by_name(&report, "pause").detail,
            "queue is not paused"
        );
        assert!(check_by_name(&report, "repo owner/name clone").ok);
        assert!(check_by_name(&report, "repo owner/name labels").ok);
        assert!(check_by_name(&report, "repo owner/name access").ok);
        assert!(check_by_name(&report, "repo owner/other labels").ok);

        assert_eq!(
            fs::read_to_string(ctx.repo_dir("owner/name").unwrap().join("marker.txt")).unwrap(),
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
        assert!(gh_log.contains("label list"));
        assert!(!gh_log.contains("label create"));
        assert!(!gh_log.contains("repo view"));
        let git_log = env.git_log();
        assert!(git_log.contains("--version"));
        assert!(git_log.contains("ls-remote"));
        assert!(!git_log.contains("clone"));
        assert!(!git_log.contains("fetch"));
        assert!(!ctx.state_log_path().exists());
        assert_eq!(store.list_repos().unwrap(), repos_before);
        assert!(store.list_active_runs().unwrap().is_empty());

        fs::write(ctx.paused_path(), "base CI failed\nsecond line\n").unwrap();
        let report = doctor(&ctx).unwrap();
        assert!(report.ok);
        let pause = check_by_name(&report, "pause");
        assert!(pause.ok);
        assert!(
            pause.detail.contains("base CI failed"),
            "detail: {}",
            pause.detail
        );
    }

    #[test]
    fn doctor_collects_independent_failures_without_aborting_or_mutating() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        let repo = insert_repo(&store, "owner/name", Some("missing-agent-xyz"));
        env.set_file("gh_auth_fail", "1");
        env.set_file("git_version_fail", "1");
        env.set_file("ls_remote_fail", "1");
        env.write_labels("owner/name", &["ready"]);
        fs::write(ctx.paused_path(), "paused by operator\n").unwrap();

        let report = doctor(&ctx).unwrap();
        assert!(!report.ok);
        let gh_auth = check_by_name(&report, "gh auth");
        assert!(!gh_auth.ok);
        assert!(gh_auth.detail.contains("gh auth login"));
        let git = check_by_name(&report, "git");
        assert!(!git.ok);
        assert!(git.detail.contains("git is not available"));
        assert!(check_by_name(&report, "state dir").ok);
        assert!(check_by_name(&report, "state db").ok);
        let agent = check_by_name(&report, "agent missing-agent-xyz");
        assert!(!agent.ok);
        assert!(agent.detail.contains("was not found"));
        let locks = check_by_name(&report, "locks");
        assert!(!locks.ok);
        assert!(locks.detail.contains("lock directory"));
        let pause = check_by_name(&report, "pause");
        assert!(pause.ok);
        assert!(pause.detail.contains("paused by operator"));
        let clone = check_by_name(&report, "repo owner/name clone");
        assert!(!clone.ok);
        assert!(clone.detail.contains("clone is missing"));
        let labels = check_by_name(&report, "repo owner/name labels");
        assert!(!labels.ok);
        assert!(labels.detail.contains("working"));
        assert!(labels.detail.contains("review"));
        assert!(labels.detail.contains("fixing"));
        assert!(labels.detail.contains("ci-pending"));
        assert!(labels.detail.contains("blocked"));
        assert!(labels.detail.contains("human-review"));
        let access = check_by_name(&report, "repo owner/name access");
        assert!(!access.ok);
        assert!(access.detail.contains("git access failed"));

        assert!(!env.gh_log().contains("label create"));
        assert!(!env.git_log().contains("clone"));
        assert!(!ctx.locks_dir().exists());
        assert!(!ctx.state_log_path().exists());
        let stored = store.get_repo("owner/name").unwrap().unwrap();
        assert_eq!(stored, repo);
    }

    #[test]
    fn migrate_is_noop_without_state_database() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let report = migrate(&ctx).unwrap();
        assert_eq!(report, MigrateReport::default());
        assert!(env.gh_log().is_empty());
    }

    #[test]
    fn migrate_creates_missing_labels_and_pending_ci_label_on_parked_issues() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name", None);
        let run_id = insert_run(&store, "owner/name", 1, "lumen/issue-1-work", 900, 100);
        store.set_run_phase(run_id, PHASE_CI_WAIT).unwrap();
        env.write_labels(
            "owner/name",
            &["ready", "working", "review", "blocked", "human-review"],
        );
        env.write_issue_view("owner/name", 1, &["working", "review"]);

        let report = migrate(&ctx).unwrap();
        assert_eq!(
            report.labels_created,
            vec!["owner/name:fixing", "owner/name:ci-pending"]
        );
        assert_eq!(report.issues_updated, vec!["owner/name#1"]);
        let gh_log = env.gh_log();
        assert!(gh_log.contains(
            "issue edit 1 --add-label ci-pending --remove-label working,review --repo owner/name"
        ));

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
        env.write_issue_view("owner/name", 1, &["ci-pending"]);
        let second = migrate(&ctx).unwrap();
        assert!(second.labels_created.is_empty());
        assert!(second.issues_updated.is_empty());
        assert_eq!(env.gh_log().matches("issue edit").count(), 1);
    }

    #[test]
    fn doctor_reports_incomplete_database_without_creating_schema() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        ctx.ensure_state_dir().unwrap();
        ensure_private_dir(&ctx.locks_dir()).unwrap();
        fs::write(ctx.db_path(), "").unwrap();

        let report = doctor(&ctx).unwrap();
        assert!(!report.ok);
        let db = check_by_name(&report, "state db");
        assert!(!db.ok);
        assert!(
            db.detail.contains("schema") || db.detail.contains("open"),
            "detail: {}",
            db.detail
        );
        let store = Store::open_existing(&ctx).unwrap();
        assert!(!store.schema_present().unwrap());
        assert!(!ctx.state_log_path().exists());
    }

    #[test]
    fn read_operations_do_not_write_audit_or_change_rows() {
        let env = FakeEnv::new();
        let ctx = env.ctx();
        let store = Store::open(&ctx).unwrap();
        let repo = insert_repo(&store, "owner/name", None);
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
        fs::create_dir_all(ctx.repo_dir("owner/name").unwrap()).unwrap();
        ctx.ensure_state_dir().unwrap();
        ensure_private_dir(&ctx.locks_dir()).unwrap();

        let repos_before = store.list_repos().unwrap();
        let run_before = store.get_run(run_id).unwrap().unwrap();
        let setting_before = store.get_setting(SETTING_GLOBAL_MAX_CONCURRENT).unwrap();

        let log = read_log(
            &ctx,
            &Target {
                issue: 4,
                repo: None,
            },
            2,
        )
        .unwrap();
        assert_eq!(log.lines.len(), 2);
        let report = status(&ctx, StatusFilter::default()).unwrap();
        assert_eq!(report.runs.len(), 1);
        let health = doctor(&ctx).unwrap();
        assert!(health.ok, "doctor checks: {:?}", health.checks);

        assert!(!ctx.state_log_path().exists());
        assert_eq!(store.list_repos().unwrap(), repos_before);
        assert_eq!(store.get_repo("owner/name").unwrap().unwrap(), repo);
        assert_eq!(store.get_run(run_id).unwrap().unwrap(), run_before);
        assert_eq!(
            store.get_setting(SETTING_GLOBAL_MAX_CONCURRENT).unwrap(),
            setting_before
        );
        let gh_log = env.gh_log();
        assert!(!gh_log.contains("label create"));
        assert!(!gh_log.contains("issue edit"));
        let git_log = env.git_log();
        assert!(!git_log.contains("clone"));
        assert!(!git_log.contains("fetch"));
        assert!(!git_log.contains("worktree"));
    }

    #[test]
    fn claim_and_spawn_delegates_to_queue_tick() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        ctx.ensure_state_dir().unwrap();
        fs::write(ctx.paused_path(), "paused\n").unwrap();
        let report = claim_and_spawn(&ctx).unwrap();
        assert_eq!(report, TickReport::default());
        assert!(ctx.scheduler_lock_path().exists());
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["claimed"], serde_json::json!([]));
        assert_eq!(json["resumed"], serde_json::json!([]));
        assert!(!ctx.state_log_path().exists());
    }
}
