use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::agent::{
    build_conflict_prompt, build_continuation_prompt, build_implement_prompt, AgentResult,
    AgentSession, AgentSessionConfig, EventCallback, Question, RunLog,
};
use crate::config::{
    is_active_phase, Ctx, CHILD_TIMEOUT_SECS, COMMENT_MARKER_PREFIX, HEARTBEAT_SECS, LABEL_BLOCKED,
    LABEL_CI_PENDING, LABEL_FIXING, LABEL_HUMAN_REVIEW, LABEL_READY, LABEL_REVIEW, LABEL_WORKING,
    LEASE_SECS, PHASE_BLOCKED, PHASE_CI_WAIT, PHASE_CLAIM, PHASE_DONE, PHASE_FIX, PHASE_IMPLEMENT,
    PHASE_MERGE, PHASE_PR, PHASE_PREPARE, PHASE_REVIEW,
};
use crate::error::LumenError;
use crate::git;
use crate::github;
use crate::merge;
use crate::pr_body;
use crate::review::{self, Finding, ReviewRoundTracker, ReviewSummary, Severity, Verdict};
use crate::session::SessionRelay;
use crate::store::{Repo, Run, Store};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

const MAX_LOG_OUTPUT_BYTES: usize = 4000;
const REBASE_CONFLICT_ROUNDS: usize = 5;

fn bounded(text: &str) -> String {
    if text.len() <= MAX_LOG_OUTPUT_BYTES {
        return text.to_string();
    }
    let mut end = MAX_LOG_OUTPUT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n...[truncated]", &text[..end])
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn run_shell(
    _ctx: &Ctx,
    log: &RunLog,
    cwd: &Path,
    command: &str,
    timeout_secs: u64,
    stdin: Option<&str>,
) -> Result<CommandResult, LumenError> {
    log.log(&format!("command: {command}"));
    let mut child = Command::new("timeout")
        .arg(timeout_secs.to_string())
        .arg("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| LumenError::Runtime(format!("could not run command '{command}': {e}")))?;
    if let Some(input) = stdin {
        if let Some(mut handle) = child.stdin.take() {
            if let Err(e) = handle.write_all(input.as_bytes()) {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    return Err(LumenError::Runtime(format!(
                        "could not write stdin for command '{command}': {e}"
                    )));
                }
            }
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|e| LumenError::Runtime(format!("could not wait for command '{command}': {e}")))?;
    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    log.command(command, exit_code);
    if !stdout.trim().is_empty() {
        log.log(&format!("stdout: {}", bounded(stdout.trim())));
    }
    if !stderr.trim().is_empty() {
        log.log(&format!("stderr: {}", bounded(stderr.trim())));
    }
    Ok(CommandResult {
        command: command.to_string(),
        exit_code,
        stdout,
        stderr,
    })
}

fn parse_json_vec(value: &Option<String>, what: &str) -> Result<Vec<String>, LumenError> {
    match value {
        None => Ok(Vec::new()),
        Some(text) if text.trim().is_empty() => Ok(Vec::new()),
        Some(text) => serde_json::from_str(text)
            .map_err(|e| LumenError::Runtime(format!("could not parse {what}: {e}"))),
    }
}

fn rule_files(repo_root: &Path) -> Vec<String> {
    let mut candidates = vec![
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
        "validation.yaml",
        "validation.yml",
        "Makefile",
        "justfile",
        "package.json",
        "Cargo.toml",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>();
    let workflows = repo_root.join(".github/workflows");
    if let Ok(entries) = fs::read_dir(&workflows) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .map(|name| format!(".github/workflows/{name}"))
            .collect();
        names.sort();
        candidates.extend(names);
    }
    candidates
        .into_iter()
        .filter(|rel| repo_root.join(rel).is_file())
        .collect()
}

fn section_or_empty(body: &str, heading: &str) -> String {
    merge::parse_issue_section(body, &[heading])
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn build_plan(
    repo_name: &str,
    issue_number: i64,
    issue_body: &str,
    repo: &Repo,
    rules: &[String],
) -> String {
    let scope = merge::parse_task_scope(issue_body);
    let files_to_change = if scope.files_or_areas.is_empty() {
        "To be identified inside the task contract".to_string()
    } else {
        scope
            .files_or_areas
            .iter()
            .map(|e| format!("- {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let allowed_areas = if scope.files_or_areas.is_empty() {
        "None".to_string()
    } else {
        scope.files_or_areas.join("\n")
    };
    let allowed_new = if scope.allowed_new_files.is_empty() {
        "None".to_string()
    } else {
        scope.allowed_new_files.join("\n")
    };
    let verification = section_or_empty(issue_body, "Verification");
    let mut plan = String::new();
    plan.push_str(&format!("# Plan: {repo_name} issue #{issue_number}\n\n"));
    plan.push_str("## Acceptance criteria\n");
    plan.push_str(&section_or_empty(issue_body, "Acceptance criteria"));
    plan.push_str("\n\n## Decisions already made\n");
    plan.push_str(&section_or_empty(issue_body, "Decisions already made"));
    plan.push_str("\n\n## Out of scope\n");
    plan.push_str(&section_or_empty(issue_body, "Out of scope"));
    plan.push_str("\n\n## Allowed files or areas\n");
    plan.push_str(&allowed_areas);
    plan.push_str("\n\n## Allowed new files or symbols\n");
    plan.push_str(&allowed_new);
    plan.push_str("\n\n## Files to change\n");
    plan.push_str(&files_to_change);
    plan.push_str("\n\n## Verification commands\n");
    plan.push_str(&format!("- {}\n", repo.validate_command));
    if !verification.is_empty() {
        plan.push_str(&verification);
        plan.push('\n');
    }
    plan.push_str("\n## Repository rules read\n");
    if rules.is_empty() {
        plan.push_str("None\n");
    } else {
        for rule in rules {
            plan.push_str(&format!("- {rule}\n"));
        }
    }
    plan.push_str("\n## Risks and unknowns\n");
    plan.push_str("- Design gaps must stop as blocked instead of guessing.\n");
    if scope.has_files_or_areas {
        plan.push_str("- New files outside the allowed files or areas are out of scope.\n");
    } else {
        plan.push_str("- New files outside directories touched by the diff are out of scope.\n");
    }
    plan
}

fn unique_question_comment(comments: &[github::IssueComment]) -> Option<&github::IssueComment> {
    comments.iter().find(|comment| {
        comment.body.contains(COMMENT_MARKER_PREFIX) && comment.body.contains(":blocked -->")
    })
}

fn blocked_comment_body(
    run_id: i64,
    issue: i64,
    reason: &str,
    question: &Question,
    log_path: &Path,
) -> String {
    let mut body = String::new();
    body.push_str(reason.trim());
    body.push_str("\n\n");
    body.push_str(question.summary.trim());
    body.push_str("\n\nOptions:\n");
    for (index, option) in question.options.iter().enumerate() {
        let marker = if index == question.recommended {
            " (recommended)"
        } else {
            ""
        };
        body.push_str(&format!("{}. {option}{marker}\n", index + 1));
    }
    body.push_str(&format!(
        "\nLog file: `{}`\nUse `lumen logs {issue}` to read the tail.\n\n{}\
run={run_id}:blocked -->",
        log_path.display(),
        COMMENT_MARKER_PREFIX
    ));
    body
}

pub fn cleanup_run_dir_artifacts(ctx: &Ctx, run_id: i64) {
    let _ = fs::remove_file(ctx.pid_path(run_id));
}

fn cleanup_run_worktree(ctx: &Ctx, repo: &Repo, run: &Run) -> Result<(), LumenError> {
    if let Ok(path) = ctx.worktree_path(&repo.name, run.issue, run.id) {
        if path.exists() {
            let _ = git::remove_worktree(ctx, &repo.name, &path);
        }
    }
    let _ = git::delete_local_branch(ctx, &repo.name, &run.branch);
    let _ = git::delete_remote_branch(ctx, repo, &run.branch);
    Ok(())
}

fn prune_after_run(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    skip_run_id: i64,
) -> Result<(), LumenError> {
    let mut keep_paths = Vec::new();
    let mut keep_branches = Vec::new();
    let all_runs = store.list_unfinished_runs()?;
    for run in all_runs {
        if run.id == skip_run_id {
            continue;
        }
        if let Ok(path) = ctx.worktree_path(&run.repo, run.issue, run.id) {
            keep_paths.push(path);
        }
        if let Ok(path) = merge::merge_worktree_path(ctx, &run.repo, run.id) {
            keep_paths.push(path);
        }
        keep_branches.push(run.branch.clone());
    }
    git::prune_stale(ctx, repo, &keep_paths, &keep_branches)
}

fn block_flow(
    ctx: &Ctx,
    store: &Store,
    log: &RunLog,
    repo: &Repo,
    run: &Run,
    reason: &str,
    question: &Question,
) -> Result<(), LumenError> {
    log.decision(&format!("blocked: {reason}"));
    log.log(&format!("question: {}", question.summary));
    store.block_run(run.id, reason)?;
    let details = github::issue_details(repo, run.issue)?;
    let remove_candidates = [
        repo.ready_label.as_str(),
        LABEL_READY,
        LABEL_WORKING,
        LABEL_REVIEW,
        LABEL_FIXING,
        LABEL_CI_PENDING,
    ];
    let remove = merge::label_removals_present(&details.labels, &remove_candidates);
    let remove_refs: Vec<&str> = remove.iter().map(String::as_str).collect();
    github::edit_issue_labels(repo, run.issue, &[LABEL_BLOCKED], &remove_refs)?;
    let comments = github::list_comments(repo, run.issue)?;
    let body = blocked_comment_body(run.id, run.issue, reason, question, &ctx.log_path(run.id));
    match unique_question_comment(&comments) {
        Some(existing) => github::update_comment(repo, &existing.id, &body)?,
        None => github::create_comment(repo, run.issue, &body)?,
    }
    if run.pr_number.is_none() {
        cleanup_run_worktree(ctx, repo, run)?;
        prune_after_run(ctx, store, repo, run.id)?;
    }
    Ok(())
}

pub(crate) fn block_ci_timeout(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    pending: &[merge::CheckFailure],
) -> Result<(), LumenError> {
    let log = RunLog::open(ctx.log_path(run.id))?;
    let keys: Vec<String> = pending.iter().map(|c| c.name.clone()).collect();
    let question = Question {
        summary: "PR checks did not finish before the deadline. Should I retry or take over?"
            .to_string(),
        options: vec![
            "Retry".to_string(),
            "Take over manually".to_string(),
            "Cancel".to_string(),
        ],
        recommended: 0,
    };
    block_flow(
        ctx,
        store,
        &log,
        repo,
        run,
        &format!("PR checks timed out: {}", keys.join(", ")),
        &question,
    )
}

pub(crate) fn issue_closed_without_run_pr(repo: &Repo, run: &Run) -> Result<bool, LumenError> {
    let details = github::issue_details(repo, run.issue)?;
    if !details.state.eq_ignore_ascii_case("CLOSED") {
        return Ok(false);
    }
    if let Some(number) = run.pr_number {
        let view = github::view_pr(repo, number)?;
        if view.state.eq_ignore_ascii_case("OPEN") || view.state.eq_ignore_ascii_case("MERGED") {
            return Ok(false);
        }
    }
    if let Some(pr) = github::find_open_pr_for_issue(repo, run.issue)? {
        if pr.head_branch == run.branch || run.pr_number == Some(pr.number) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn finish_run_for_closed_issue(
    store: &Store,
    run: &Run,
    log: &RunLog,
) -> Result<(), LumenError> {
    log.log(&format!(
        "issue #{} is closed and no open pull request belongs to run {}; closing run",
        run.issue, run.id
    ));
    if let Some(current) = store.get_run(run.id)? {
        if is_active_phase(&current.phase) {
            store.finish_run(run.id)?;
        }
    }
    Ok(())
}

fn close_run_if_issue_closed(
    store: &Store,
    repo: &Repo,
    run: &Run,
    log: &RunLog,
) -> Result<bool, LumenError> {
    if !issue_closed_without_run_pr(repo, run)? {
        return Ok(false);
    }
    finish_run_for_closed_issue(store, run, log)?;
    Ok(true)
}

fn phase_error_question() -> Question {
    Question {
        summary: "The run stopped because of an error. How should I proceed?".to_string(),
        options: vec![
            "Retry".to_string(),
            "Take over manually".to_string(),
            "Cancel".to_string(),
        ],
        recommended: 0,
    }
}

fn handle_phase_error(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    log: &RunLog,
    err: LumenError,
) -> Result<(), LumenError> {
    let reason = err.message();
    log.log(&format!("phase error: {reason}"));
    if let Some(current) = store.get_run(run.id)? {
        if is_active_phase(&current.phase) {
            let question = phase_error_question();
            if let Err(block_err) = block_flow(ctx, store, log, repo, &current, &reason, &question)
            {
                log.log(&format!(
                    "could not post blocked question: {}",
                    block_err.message()
                ));
                store.block_run(current.id, &reason)?;
            }
        }
    }
    Ok(())
}

struct LeaseMonitor {
    stop: Arc<AtomicBool>,
    signal: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    timed_out: Arc<AtomicBool>,
}

impl LeaseMonitor {
    fn start(
        ctx: Ctx,
        run_id: i64,
        log: RunLog,
        agent_pid: Arc<AtomicU32>,
    ) -> Result<Self, LumenError> {
        Self::start_with(
            ctx,
            run_id,
            log,
            agent_pid,
            Duration::from_secs(HEARTBEAT_SECS),
            LEASE_SECS,
        )
    }

    fn start_with(
        ctx: Ctx,
        run_id: i64,
        log: RunLog,
        agent_pid: Arc<AtomicU32>,
        heartbeat: Duration,
        lease_secs: i64,
    ) -> Result<Self, LumenError> {
        let stop = Arc::new(AtomicBool::new(false));
        let signal = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&signal));
        let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&signal));
        let stop_thread = Arc::clone(&stop);
        let signal_thread = Arc::clone(&signal);
        let handle = thread::spawn(move || {
            let store = match Store::open(&ctx) {
                Ok(store) => store,
                Err(_) => return,
            };
            let cancel_path = ctx.run_dir(run_id).join("cancel");
            let mut last_heartbeat = Instant::now();
            loop {
                if stop_thread.load(Ordering::SeqCst) {
                    break;
                }
                let now = now_unix();
                if signal_thread.load(Ordering::SeqCst) || cancel_path.exists() {
                    signal_thread.store(true, Ordering::SeqCst);
                    log.log("signal or cancel received; stopping agent and expiring lease");
                    let pid = agent_pid.load(Ordering::SeqCst);
                    if pid != 0 {
                        let _ = Command::new("kill")
                            .arg("-TERM")
                            .arg(pid.to_string())
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                    let _ = store.set_run_lease(run_id, now);
                    break;
                }
                if last_heartbeat.elapsed() >= heartbeat {
                    let _ = store.set_run_lease(run_id, now + lease_secs);
                    last_heartbeat = Instant::now();
                }
                let elapsed = last_heartbeat.elapsed();
                let sleep_for = heartbeat
                    .saturating_sub(elapsed)
                    .min(Duration::from_secs(1));
                thread::sleep(sleep_for);
            }
        });
        Ok(Self {
            stop,
            signal,
            handle: Some(handle),
            timed_out,
        })
    }

    fn was_interrupted(&self) -> bool {
        self.signal.load(Ordering::SeqCst) || self.timed_out.load(Ordering::SeqCst)
    }
}

impl Drop for LeaseMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn start_agent_session(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    workdir: &Path,
    log: &RunLog,
    agent_pid: &Arc<AtomicU32>,
) -> Result<(AgentSession, Arc<SessionRelay>), LumenError> {
    let holder: Arc<std::sync::Mutex<Option<Arc<SessionRelay>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let callback_holder = Arc::clone(&holder);
    let callback: EventCallback = Arc::new(move |line: &str| {
        if let Some(relay) = callback_holder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            relay.broadcast(line);
        }
    });
    let session = AgentSession::spawn(
        ctx,
        &AgentSessionConfig {
            run_id: run.id,
            repo: run.repo.clone(),
            issue: run.issue,
            agent_command: repo.agent_command.clone(),
            workdir: workdir.to_path_buf(),
            resume_session_id: run.session_id.clone(),
        },
        log.clone(),
        Some(callback),
    )?;
    let relay = Arc::new(SessionRelay::bind(
        ctx,
        run.id,
        session.writer(),
        log.clone(),
    )?);
    *holder.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&relay));
    store.set_run_session_id(run.id, session.session_id())?;
    if let Some(pid) = session.pid() {
        agent_pid.store(pid, Ordering::SeqCst);
    }
    Ok((session, relay))
}

fn correct_worktree(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    log: &RunLog,
    session: &AgentSession,
    workdir: &Path,
    title: &str,
) -> Result<(), LumenError> {
    let mut corrected = false;
    if !git::clean_status(workdir)? {
        let prompt = format!(
            "The worktree has uncommitted changes. Commit intended changes or remove artifacts, then return the required JSON result line."
        );
        let _ = session.run_structured_turn(&prompt, Duration::from_secs(CHILD_TIMEOUT_SECS));
        corrected = true;
        if !git::clean_status(workdir)? {
            log.log("worktree is still dirty; committing all changes");
            let status = git::git(&["status", "--porcelain"], workdir)?;
            if !status.stdout.trim().is_empty() {
                let _ = git::git(&["add", "-A"], workdir)?;
                let message = format!("Issue #{}: {title}", run.issue);
                let _ = git::git(&["commit", "-m", &message], workdir)?;
            }
        }
    }
    let base_sha = run
        .base_sha
        .clone()
        .ok_or_else(|| LumenError::Runtime("run has no base SHA".to_string()))?;
    if git::commit_count(workdir, &base_sha)? == 0 {
        if !corrected {
            let prompt = "There are no commits for the task. Implement and commit the task, then return the required JSON result line.";
            let _ = session.run_structured_turn(prompt, Duration::from_secs(CHILD_TIMEOUT_SECS));
        }
        if git::commit_count(workdir, &base_sha)? == 0 {
            let question = Question {
                summary:
                    "The worktree has no commits for this task. Should I retry or clarify the task?"
                        .to_string(),
                options: vec![
                    "Retry".to_string(),
                    "Clarify the task".to_string(),
                    "Cancel".to_string(),
                ],
                recommended: 0,
            };
            block_flow(
                ctx,
                store,
                log,
                repo,
                run,
                "the agent produced no commits",
                &question,
            )?;
            return Err(LumenError::Blocked(
                "the agent produced no commits".to_string(),
            ));
        }
    }
    let head = git::head_sha(workdir)?;
    store.set_run_head_sha(run.id, &head)?;
    Ok(())
}

fn run_validation(
    ctx: &Ctx,
    repo: &Repo,
    log: &RunLog,
    worktree: &Path,
) -> Result<(CommandResult, String), LumenError> {
    let result = run_shell(
        ctx,
        log,
        worktree,
        &repo.validate_command,
        CHILD_TIMEOUT_SECS,
        None,
    )?;
    let summary = format!("- `{}` -> exit code {}", result.command, result.exit_code);
    Ok((result, summary))
}

fn build_pr_input(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    details: &github::IssueDetails,
    worktree: &Path,
) -> Result<pr_body::PrBodyInput, LumenError> {
    let head = git::head_sha(worktree)?;
    store.set_run_head_sha(run.id, &head)?;
    let base = run
        .base_sha
        .clone()
        .ok_or_else(|| LumenError::Runtime("run has no base SHA".to_string()))?;
    let numstat = git::diff_numstat(worktree, &base, &head)?;
    let added_lines: u64 = numstat.iter().map(|s| s.added).sum();
    let deleted_lines: u64 = numstat.iter().map(|s| s.deleted).sum();
    let high_risk = parse_json_vec(&repo.high_risk_paths, "high risk paths")?;
    let scope_report = merge::classify_diff(
        ctx,
        &run.repo,
        &base,
        &head,
        &details.body,
        &high_risk,
        repo.max_auto_diff_lines.max(0) as u32,
    )?;
    let log = RunLog::open(ctx.log_path(run.id))?;
    let plan = fs::read_to_string(ctx.plan_path(run.id)).unwrap_or_default();
    let template = pr_body::find_pr_template(worktree)?;
    let mut input = pr_body::PrBodyInput {
        issue: pr_body::IssueInput {
            number: run.issue,
            title: details.title.clone(),
            body: details.body.clone(),
        },
        plan,
        diff_facts: pr_body::DiffFacts {
            added_lines,
            deleted_lines,
        },
        changed_files: scope_report.changed_files.clone(),
        scope_report,
        verification: pr_body::VerificationFacts::default(),
        agent_notes: pr_body::AgentNotes {
            summary: details.title.trim().to_string(),
            ..Default::default()
        },
        template,
        worktree: worktree.to_path_buf(),
    };
    let preview = pr_body::build_body(&input)?;
    pr_body::validate_body(&preview, &input.issue)?;
    let (validation_result, _) = run_validation(ctx, repo, &log, worktree)?;
    input.verification.commands = vec![validation_result];
    Ok(input)
}

fn prepare_pr_body(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    details: &github::IssueDetails,
    log: &RunLog,
    worktree: &Path,
) -> Result<pr_body::BodyCheckOutcome, LumenError> {
    let config = pr_body::BodyCheckConfig {
        ctx,
        log,
        repo: &run.repo,
        run_id: run.id,
        agent_command: &repo.agent_command,
        check_command: repo.pr_body_check.as_deref(),
    };
    pr_body::check_and_repair_body(&config, || {
        build_pr_input(ctx, store, repo, run, details, worktree)
    })
}

fn prepare_pr_body_for_run(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    details: &github::IssueDetails,
    log: &RunLog,
    worktree: &Path,
) -> Result<Option<pr_body::BodyCheckOutcome>, LumenError> {
    match prepare_pr_body(ctx, store, repo, run, details, log, worktree) {
        Ok(outcome) => Ok(Some(outcome)),
        Err(LumenError::Blocked(reason)) => {
            let question = Question {
                summary: format!(
                    "{reason}. Should I update the issue contract to authorize this change?"
                ),
                options: vec![
                    "Update the issue contract".to_string(),
                    "Cancel".to_string(),
                ],
                recommended: 0,
            };
            block_flow(ctx, store, log, repo, run, &reason, &question)?;
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn handle_pr_phase(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    log: &RunLog,
) -> Result<(), LumenError> {
    log.phase(PHASE_PR);
    let details = github::issue_details(repo, run.issue)?;
    let worktree = ctx.worktree_path(&run.repo, run.issue, run.id)?;
    if !worktree.exists() {
        return Err(LumenError::Runtime(format!(
            "worktree '{}' is missing in PR phase",
            worktree.display()
        )));
    }
    let Some(outcome) = prepare_pr_body_for_run(ctx, store, repo, run, &details, log, &worktree)?
    else {
        return Ok(());
    };
    let body = match outcome {
        pr_body::BodyCheckOutcome::Accepted(body) => body,
        pr_body::BodyCheckOutcome::Blocked { reason, question } => {
            block_flow(ctx, store, log, repo, run, &reason, &question)?;
            return Ok(());
        }
    };
    let head_before = store.get_run(run.id)?.and_then(|r| r.head_sha);
    if let Some(h) = &head_before {
        store.set_run_head_sha(run.id, h)?;
    }
    let body_path = ctx.run_dir(run.id).join("pr-body.md");
    fs::write(&body_path, &body)
        .map_err(|e| LumenError::Runtime(format!("could not write pr-body.md: {e}")))?;
    git::push_force_with_lease(&worktree, &run.branch, repo)?;
    let title = details.title.trim().to_string();

    let pr_number = if let Some(number) = run.pr_number {
        let view = github::view_pr(repo, number)?;
        if view.state.eq_ignore_ascii_case("MERGED") {
            log.log("PR is already merged; advancing to merge phase");
            store.set_run_phase(run.id, PHASE_MERGE)?;
            return Ok(());
        }
        if !view.state.eq_ignore_ascii_case("OPEN") {
            let question = Question {
                summary: "The pull request is closed without merge. Should I reopen it or cancel?"
                    .to_string(),
                options: vec![
                    "Reopen the pull request".to_string(),
                    "Take over manually".to_string(),
                    "Cancel".to_string(),
                ],
                recommended: 0,
            };
            block_flow(
                ctx,
                store,
                log,
                repo,
                run,
                &format!("PR #{number} is closed without merge"),
                &question,
            )?;
            return Ok(());
        }
        if view.body.trim() != body.trim() {
            github::edit_pr_body(repo, number, &body_path)?;
        }
        number
    } else if let Some(existing) = github::find_open_pr_for_issue(repo, run.issue)? {
        if existing.head_branch != run.branch {
            let question = Question {
                summary:
                    "An open pull request for this issue uses another branch. What should I do?"
                        .to_string(),
                options: vec!["Take over manually".to_string(), "Cancel".to_string()],
                recommended: 0,
            };
            block_flow(
                ctx,
                store,
                log,
                repo,
                run,
                &format!(
                    "an open PR #{} exists on branch '{}'",
                    existing.number, existing.head_branch
                ),
                &question,
            )?;
            return Ok(());
        }
        if existing.body.trim() != body.trim() {
            github::edit_pr_body(repo, existing.number, &body_path)?;
        }
        store.set_run_pr_number(run.id, existing.number)?;
        existing.number
    } else {
        let number = github::create_pr(repo, &repo.base_branch, &run.branch, &title, &body_path)?;
        store.set_run_pr_number(run.id, number)?;
        number
    };
    let label_candidates = [
        repo.ready_label.as_str(),
        LABEL_READY,
        LABEL_WORKING,
        LABEL_BLOCKED,
        LABEL_HUMAN_REVIEW,
        LABEL_FIXING,
        LABEL_CI_PENDING,
    ];
    let remove = merge::label_removals_present(&details.labels, &label_candidates);
    let remove_refs: Vec<&str> = remove.iter().map(String::as_str).collect();
    github::edit_issue_labels(repo, run.issue, &[LABEL_REVIEW], &remove_refs)?;
    log.log(&format!("pull request #{pr_number} is ready for review"));
    store.clear_run_session_id(run.id)?;
    store.set_run_phase(run.id, PHASE_REVIEW)?;
    Ok(())
}

fn handle_review_phase(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    mut run: Run,
    log: &RunLog,
    tracker: &mut ReviewRoundTracker,
) -> Result<bool, LumenError> {
    log.phase(PHASE_REVIEW);
    let details = github::issue_details(repo, run.issue)?;
    let worktree = ctx.worktree_path(&run.repo, run.issue, run.id)?;
    let head = git::head_sha(&worktree)?;
    store.set_run_head_sha(run.id, &head)?;
    run.head_sha = Some(head.clone());
    git::push_force_with_lease(&worktree, &run.branch, repo)?;
    let base = run
        .base_sha
        .clone()
        .ok_or_else(|| LumenError::Runtime("run has no base SHA".to_string()))?;
    let plan = fs::read_to_string(ctx.plan_path(run.id)).unwrap_or_default();
    let diff_text = git::diff_text(&worktree, &base, &head)?;
    let high_risk = parse_json_vec(&repo.high_risk_paths, "high risk paths")?;
    let scope = merge::classify_diff(
        ctx,
        &run.repo,
        &base,
        &head,
        &details.body,
        &high_risk,
        repo.max_auto_diff_lines.max(0) as u32,
    )?;
    let (_validation, verification_text) = run_validation(ctx, repo, log, &worktree)?;
    let prompt =
        review::build_review_prompt(&details, &plan, &diff_text, &scope, &verification_text);
    let resume = run.session_id.clone();
    let config = AgentSessionConfig {
        run_id: run.id,
        repo: run.repo.clone(),
        issue: run.issue,
        agent_command: repo.agent_command.clone(),
        workdir: worktree.clone(),
        resume_session_id: resume,
    };
    let turn = match review::run_review_turn(ctx, store, &config, log, &prompt, &verification_text)
    {
        Ok(turn) => turn,
        Err(err) => {
            let message = err.message();
            if message == review::INVALID_VERDICT_REASON || message.contains("invalid verdict") {
                let block = review::invalid_verdict_block();
                block_flow(
                    ctx,
                    store,
                    log,
                    repo,
                    &run,
                    &block.reason,
                    &block.to_agent_question(),
                )?;
                return Ok(false);
            }
            return Err(err);
        }
    };
    let _ = &head;
    let summary = ReviewSummary {
        run_id: run.id,
        head_sha: head.clone(),
        verdict: turn.verdict.clone(),
        evidence: turn.evidence.clone(),
    };
    let pr_number = run
        .pr_number
        .ok_or_else(|| LumenError::Runtime("run has no PR number in review".to_string()))?;
    let _ = pr_number;
    match turn.verdict.verdict {
        Verdict::Pass => {
            review::post_or_update_summary(ctx, repo, pr_number, &summary)?;
            store.set_run_phase(run.id, PHASE_MERGE)?;
            Ok(true)
        }
        Verdict::HumanQuestion => {
            review::post_or_update_summary(ctx, repo, pr_number, &summary)?;
            let question = turn
                .verdict
                .question
                .as_ref()
                .map(|q| q.to_agent_question())
                .unwrap_or(Question {
                    summary: "The reviewer needs a human decision. How should I proceed?"
                        .to_string(),
                    options: vec!["Take over manually".to_string(), "Cancel".to_string()],
                    recommended: 0,
                });
            block_flow(
                ctx,
                store,
                log,
                repo,
                &run,
                "reviewer needs a human decision",
                &question,
            )?;
            Ok(false)
        }
        Verdict::Findings => {
            if let Err(block) = tracker.begin_fix_round(&turn.verdict.findings) {
                let q = block.to_agent_question();
                block_flow(ctx, store, log, repo, &run, &block.reason, &q)?;
                return Ok(false);
            }
            let fix_config = AgentSessionConfig {
                run_id: run.id,
                repo: run.repo.clone(),
                issue: run.issue,
                agent_command: repo.agent_command.clone(),
                workdir: worktree.clone(),
                resume_session_id: None,
            };
            github::edit_issue_labels(repo, run.issue, &[LABEL_FIXING], &[LABEL_REVIEW])?;
            let result = review::fix_round(
                ctx,
                store,
                &fix_config,
                log,
                &ctx.plan_path(run.id),
                &turn.verdict.findings,
                &scope,
            )?;
            match result {
                AgentResult::Blocked { reason, question } => {
                    block_flow(ctx, store, log, repo, &run, &reason, &question)?;
                    return Ok(false);
                }
                AgentResult::NeedsSplit {
                    reason,
                    proposed_split,
                } => {
                    let question = Question {
                        summary: format!(
                            "The fix session proposed this split: {proposed_split}. Should I split the task?"
                        ),
                        options: vec![
                            "Split as proposed".to_string(),
                            "Keep as one issue".to_string(),
                            "Cancel".to_string(),
                        ],
                        recommended: 0,
                    };
                    block_flow(
                        ctx,
                        store,
                        log,
                        repo,
                        &run,
                        &format!("needs split: {reason}"),
                        &question,
                    )?;
                    return Ok(false);
                }
                AgentResult::Done { .. } => {}
            }
            if !git::clean_status(&worktree)? {
                let _ = git::git(&["add", "-A"], &worktree)?;
                let message = format!("Issue #{}: apply review fixes", run.issue);
                let _ = git::git(&["commit", "-m", &message], &worktree)?;
            }
            let new_head = git::head_sha(&worktree)?;
            if new_head == head {
                let question = Question {
                    summary:
                        "The fix session produced no new commits. Should I retry the review fix?"
                            .to_string(),
                    options: vec![
                        "Retry".to_string(),
                        "Take over manually".to_string(),
                        "Cancel".to_string(),
                    ],
                    recommended: 0,
                };
                block_flow(
                    ctx,
                    store,
                    log,
                    repo,
                    &run,
                    "the fix session produced no new commits",
                    &question,
                )?;
                return Ok(false);
            }
            store.set_run_head_sha(run.id, &new_head)?;
            git::push_force_with_lease(&worktree, &run.branch, repo)?;
            let Some(body_outcome) =
                prepare_pr_body_for_run(ctx, store, repo, &run, &details, log, &worktree)?
            else {
                return Ok(false);
            };
            let body = match body_outcome {
                pr_body::BodyCheckOutcome::Accepted(body) => body,
                pr_body::BodyCheckOutcome::Blocked { reason, question } => {
                    block_flow(ctx, store, log, repo, &run, &reason, &question)?;
                    return Ok(false);
                }
            };
            let body_path = ctx.run_dir(run.id).join("pr-body.md");
            fs::write(&body_path, &body)
                .map_err(|e| LumenError::Runtime(format!("could not write pr-body.md: {e}")))?;
            github::edit_pr_body(repo, pr_number, &body_path)?;
            github::edit_issue_labels(repo, run.issue, &[LABEL_REVIEW], &[LABEL_FIXING])?;
            store.clear_run_session_id(run.id)?;
            store.set_run_phase(run.id, PHASE_REVIEW)?;
            Ok(true)
        }
    }
}

enum MergeStep {
    Done,
    ReviewAgain,
}

fn synthetic_finding(note: String, fix: String) -> Finding {
    Finding {
        severity: Severity::Major,
        path: ".".to_string(),
        line: 0,
        note,
        fix,
    }
}

fn finish_gate_fix(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    log: &RunLog,
    findings: Vec<Finding>,
) -> Result<MergeStep, LumenError> {
    let worktree = ctx.worktree_path(&run.repo, run.issue, run.id)?;
    let details = github::issue_details(repo, run.issue)?;
    let base = run
        .base_sha
        .clone()
        .ok_or_else(|| LumenError::Runtime("run has no base SHA".to_string()))?;
    let head = run
        .head_sha
        .clone()
        .ok_or_else(|| LumenError::Runtime("run has no head SHA".to_string()))?;
    let high_risk = parse_json_vec(&repo.high_risk_paths, "high risk paths")?;
    let scope = merge::classify_diff(
        ctx,
        &run.repo,
        &base,
        &head,
        &details.body,
        &high_risk,
        repo.max_auto_diff_lines.max(0) as u32,
    )?;
    let fix_config = AgentSessionConfig {
        run_id: run.id,
        repo: run.repo.clone(),
        issue: run.issue,
        agent_command: repo.agent_command.clone(),
        workdir: worktree.clone(),
        resume_session_id: None,
    };
    github::edit_issue_labels(repo, run.issue, &[LABEL_FIXING], &[LABEL_REVIEW])?;
    let result = review::fix_round(
        ctx,
        store,
        &fix_config,
        log,
        &ctx.plan_path(run.id),
        &findings,
        &scope,
    )?;
    match result {
        AgentResult::Blocked { reason, question } => {
            block_flow(ctx, store, log, repo, run, &reason, &question)?;
            return Ok(MergeStep::Done);
        }
        AgentResult::NeedsSplit {
            reason,
            proposed_split,
        } => {
            let question = Question {
                summary: format!(
                    "The fix session proposed this split: {proposed_split}. Should I split the task?"
                ),
                options: vec![
                    "Split as proposed".to_string(),
                    "Keep as one issue".to_string(),
                    "Cancel".to_string(),
                ],
                recommended: 0,
            };
            block_flow(
                ctx,
                store,
                log,
                repo,
                run,
                &format!("needs split: {reason}"),
                &question,
            )?;
            return Ok(MergeStep::Done);
        }
        AgentResult::Done { .. } => {}
    }
    if !git::clean_status(&worktree)? {
        let _ = git::git(&["add", "-A"], &worktree)?;
        let message = format!("Issue #{}: apply review fixes", run.issue);
        let _ = git::git(&["commit", "-m", &message], &worktree)?;
    }
    let new_head = git::head_sha(&worktree)?;
    store.set_run_head_sha(run.id, &new_head)?;
    git::push_force_with_lease(&worktree, &run.branch, repo)?;
    let mut fresh_run = run.clone();
    fresh_run.head_sha = Some(new_head.clone());
    let Some(body_outcome) =
        prepare_pr_body_for_run(ctx, store, repo, &fresh_run, &details, log, &worktree)?
    else {
        return Ok(MergeStep::Done);
    };
    let body = match body_outcome {
        pr_body::BodyCheckOutcome::Accepted(body) => body,
        pr_body::BodyCheckOutcome::Blocked { reason, question } => {
            block_flow(ctx, store, log, repo, &fresh_run, &reason, &question)?;
            return Ok(MergeStep::Done);
        }
    };
    let body_path = ctx.run_dir(run.id).join("pr-body.md");
    fs::write(&body_path, &body)
        .map_err(|e| LumenError::Runtime(format!("could not write pr-body.md: {e}")))?;
    if let Some(pr_number) = run.pr_number {
        github::edit_pr_body(repo, pr_number, &body_path)?;
    }
    github::edit_issue_labels(repo, run.issue, &[LABEL_REVIEW], &[LABEL_FIXING])?;
    store.clear_run_session_id(run.id)?;
    store.set_run_phase(run.id, PHASE_REVIEW)?;
    Ok(MergeStep::ReviewAgain)
}

fn finish_branch_update_for_review(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    pr_number: i64,
    log: &RunLog,
) -> Result<MergeStep, LumenError> {
    let details = github::issue_details(repo, run.issue)?;
    let fresh = store
        .get_run(run.id)?
        .ok_or_else(|| LumenError::NotFound(format!("run {} not found", run.id)))?;
    let worktree = ctx.worktree_path(&run.repo, run.issue, run.id)?;
    let Some(body_outcome) =
        prepare_pr_body_for_run(ctx, store, repo, &fresh, &details, log, &worktree)?
    else {
        return Ok(MergeStep::Done);
    };
    let body = match body_outcome {
        pr_body::BodyCheckOutcome::Accepted(body) => body,
        pr_body::BodyCheckOutcome::Blocked { reason, question } => {
            block_flow(ctx, store, log, repo, &fresh, &reason, &question)?;
            return Ok(MergeStep::Done);
        }
    };
    let body_path = ctx.run_dir(run.id).join("pr-body.md");
    fs::write(&body_path, &body)
        .map_err(|e| LumenError::Runtime(format!("could not write pr-body.md: {e}")))?;
    github::edit_pr_body(repo, pr_number, &body_path)?;
    store.clear_run_session_id(run.id)?;
    store.set_run_phase(run.id, PHASE_REVIEW)?;
    Ok(MergeStep::ReviewAgain)
}

fn abort_rebase_best_effort(log: &RunLog, worktree: &Path) {
    if let Err(err) = merge::abort_rebase(worktree) {
        log.log(&format!("could not abort rebase: {}", err.message()));
    }
}

fn resolve_rebase_conflicts(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    log: &RunLog,
    worktree: &Path,
    pr_number: i64,
    initial_output: String,
) -> Result<MergeStep, LumenError> {
    let mut conflict_output = initial_output;
    for round in 1..=REBASE_CONFLICT_ROUNDS {
        log.log(&format!(
            "rebase conflict: asking the agent to resolve (round {round}/{REBASE_CONFLICT_ROUNDS})"
        ));
        let prompt = build_conflict_prompt(
            &run.repo,
            run.issue,
            ctx.plan_path(run.id),
            worktree,
            &conflict_output,
        );
        let config = AgentSessionConfig {
            run_id: run.id,
            repo: run.repo.clone(),
            issue: run.issue,
            agent_command: repo.agent_command.clone(),
            workdir: worktree.to_path_buf(),
            resume_session_id: None,
        };
        github::edit_issue_labels(repo, run.issue, &[LABEL_FIXING], &[LABEL_REVIEW])?;
        store.set_run_phase(run.id, PHASE_FIX)?;
        log.phase(PHASE_FIX);
        let session = AgentSession::spawn(ctx, &config, log.clone(), None)?;
        store.set_run_session_id(run.id, session.session_id())?;
        let result = session.run_structured_turn(&prompt, Duration::from_secs(CHILD_TIMEOUT_SECS));
        let _ = session.shutdown();
        match result? {
            AgentResult::Blocked { reason, question } => {
                abort_rebase_best_effort(log, worktree);
                block_flow(ctx, store, log, repo, run, &reason, &question)?;
                return Ok(MergeStep::Done);
            }
            AgentResult::NeedsSplit {
                reason,
                proposed_split,
            } => {
                abort_rebase_best_effort(log, worktree);
                let question = Question {
                    summary: format!(
                        "The conflict resolution session proposed this split: {proposed_split}. Should I split the task?"
                    ),
                    options: vec![
                        "Split as proposed".to_string(),
                        "Keep as one issue".to_string(),
                        "Cancel".to_string(),
                    ],
                    recommended: 0,
                };
                block_flow(
                    ctx,
                    store,
                    log,
                    repo,
                    run,
                    &format!("needs split: {reason}"),
                    &question,
                )?;
                return Ok(MergeStep::Done);
            }
            AgentResult::Done { .. } => {}
        }
        if !git::clean_status(worktree)? {
            let _ = git::git(&["add", "-A"], worktree)?;
        }
        match merge::update_branch_from_base(ctx, log, store, run, repo, worktree, &run.branch)? {
            merge::BranchUpdateOutcome::UpToDate | merge::BranchUpdateOutcome::Rebased { .. } => {
                github::edit_issue_labels(repo, run.issue, &[LABEL_REVIEW], &[LABEL_FIXING])?;
                return finish_branch_update_for_review(ctx, store, repo, run, pr_number, log);
            }
            merge::BranchUpdateOutcome::Conflict { output } => {
                conflict_output = output;
            }
        }
    }
    abort_rebase_best_effort(log, worktree);
    let question = Question {
        summary:
            "The rebase conflicts are still unresolved. Should I continue one more round or take over?"
                .to_string(),
        options: vec![
            "Continue one more round".to_string(),
            "Take over manually".to_string(),
            "Cancel".to_string(),
        ],
        recommended: 1,
    };
    block_flow(
        ctx,
        store,
        log,
        repo,
        run,
        &format!("rebase conflict remained after {REBASE_CONFLICT_ROUNDS} agent rounds"),
        &question,
    )?;
    Ok(MergeStep::Done)
}

fn handle_merge_phase(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    run: &Run,
    log: &RunLog,
    tracker: &mut ReviewRoundTracker,
    failures: &mut merge::FailureTracker,
) -> Result<MergeStep, LumenError> {
    log.phase(PHASE_MERGE);
    let _lock = merge::MergeLock::acquire(ctx, &run.repo, log)?;
    if merge::check_queue_pause(ctx, log, store, run.id)? {
        return Ok(MergeStep::Done);
    }
    let pr_number = run
        .pr_number
        .ok_or_else(|| LumenError::Runtime("run has no PR number in merge phase".to_string()))?;
    let pr = match merge::check_merge_gate(repo, run, log)? {
        merge::GateDecision::Ready { pr } => pr,
        merge::GateDecision::AlreadyMerged { pr } => {
            let merge_commit = pr.merge_commit.clone().ok_or_else(|| {
                LumenError::Runtime(format!(
                    "PR #{} is merged but has no merge commit SHA",
                    pr.number
                ))
            })?;
            merge::closeout(ctx, log, store, run.id, &pr.url, &merge_commit, None)?;
            return Ok(MergeStep::Done);
        }
        merge::GateDecision::Blocked { reason, question } => {
            block_flow(ctx, store, log, repo, run, &reason, &question)?;
            return Ok(MergeStep::Done);
        }
        merge::GateDecision::ReviewRequired { .. } => {
            store.clear_run_session_id(run.id)?;
            store.set_run_phase(run.id, PHASE_REVIEW)?;
            return Ok(MergeStep::ReviewAgain);
        }
    };
    let worktree = ctx.worktree_path(&run.repo, run.issue, run.id)?;
    match merge::update_branch_from_base(ctx, log, store, run, repo, &worktree, &run.branch)? {
        merge::BranchUpdateOutcome::UpToDate => {}
        merge::BranchUpdateOutcome::Rebased { .. } => {
            return finish_branch_update_for_review(ctx, store, repo, run, pr_number, log);
        }
        merge::BranchUpdateOutcome::Conflict { output } => {
            return resolve_rebase_conflicts(
                ctx, store, repo, run, log, &worktree, pr_number, output,
            );
        }
    }
    match merge::check_pr_checks(repo, pr_number)? {
        merge::PrCheckState::Passed => {
            log.log(&format!("PR checks passed for PR #{pr_number}"));
        }
        merge::PrCheckState::Pending { pending } => {
            let names: Vec<&str> = pending.iter().map(|c| c.name.as_str()).collect();
            github::edit_issue_labels(repo, run.issue, &[LABEL_CI_PENDING], &[LABEL_REVIEW])?;
            let deadline = now_unix() + CHILD_TIMEOUT_SECS as i64;
            store.set_run_phase(run.id, PHASE_CI_WAIT)?;
            store.set_run_lease(run.id, deadline)?;
            log.log(&format!(
                "parked in ci_wait while PR checks run for PR #{pr_number}: {}",
                names.join(", ")
            ));
            return Ok(MergeStep::Done);
        }
        merge::PrCheckState::Failed { checks } => {
            let keys: Vec<String> = checks.iter().map(|c| c.name.clone()).collect();
            if failures.record(&keys) {
                let question = Question {
                    summary: "The same PR check failed twice. Should I continue or take over?"
                        .to_string(),
                    options: vec![
                        "Continue one more round".to_string(),
                        "Take over manually".to_string(),
                        "Cancel".to_string(),
                    ],
                    recommended: 1,
                };
                block_flow(
                    ctx,
                    store,
                    log,
                    repo,
                    run,
                    &format!("PR checks failed twice: {}", keys.join(", ")),
                    &question,
                )?;
                return Ok(MergeStep::Done);
            }
            let note = format!(
                "PR checks failed: {}",
                checks
                    .iter()
                    .map(|c| match &c.link {
                        Some(link) => format!("{} ({link})", c.name),
                        None => c.name.clone(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let finding = synthetic_finding(note, "Fix the failing PR checks".to_string());
            if let Err(block) = tracker.begin_fix_round(&[finding.clone()]) {
                let q = block.to_agent_question();
                block_flow(ctx, store, log, repo, run, &block.reason, &q)?;
                return Ok(MergeStep::Done);
            }
            return finish_gate_fix(ctx, store, repo, run, log, vec![finding]);
        }
    }
    match merge::run_merged_tree_checks(ctx, log, repo, run.id, &run.branch, CHILD_TIMEOUT_SECS)? {
        merge::MergedTreeOutcome::Passed => {}
        merge::MergedTreeOutcome::Failed {
            command,
            exit_code,
            output,
        } => {
            if failures.record(&[command.clone()]) {
                let question = Question {
                    summary:
                        "The same merged-tree check failed twice. Should I continue or take over?"
                            .to_string(),
                    options: vec![
                        "Continue one more round".to_string(),
                        "Take over manually".to_string(),
                        "Cancel".to_string(),
                    ],
                    recommended: 1,
                };
                block_flow(
                    ctx,
                    store,
                    log,
                    repo,
                    run,
                    &format!("merged-tree check failed twice: {command}"),
                    &question,
                )?;
                return Ok(MergeStep::Done);
            }
            let note = format!(
                "Merged-tree check '{command}' failed with exit code {exit_code}:\n{output}"
            );
            let finding = synthetic_finding(note, "Fix the failure on the merged tree".to_string());
            if let Err(block) = tracker.begin_fix_round(&[finding.clone()]) {
                let q = block.to_agent_question();
                block_flow(ctx, store, log, repo, run, &block.reason, &q)?;
                return Ok(MergeStep::Done);
            }
            return finish_gate_fix(ctx, store, repo, run, log, vec![finding]);
        }
    }
    let risk = merge::risk_gate_for_run(ctx, log, store, run.id)?;
    if risk.blocked {
        return Ok(MergeStep::Done);
    }
    let merge_commit = merge::squash_merge(log, repo, pr_number)?;
    let watch = merge::post_merge_watch(
        ctx,
        log,
        repo,
        pr_number,
        &pr.url,
        &merge_commit,
        now_unix() + CHILD_TIMEOUT_SECS as i64,
    )?;
    merge::closeout(
        ctx,
        log,
        store,
        run.id,
        &pr.url,
        &merge_commit,
        watch.follow_up_issue.as_ref(),
    )?;
    Ok(MergeStep::Done)
}

pub fn run_issue(ctx: &Ctx, run_id: i64) -> Result<(), LumenError> {
    let store = Store::open(ctx)?;
    let Some(run) = store.get_run(run_id)? else {
        return Err(LumenError::NotFound(format!("run {run_id} not found")));
    };
    if !is_active_phase(&run.phase) {
        return Ok(());
    }
    let Some(repo) = store.get_repo(&run.repo)? else {
        return Err(LumenError::NotFound(format!(
            "repository '{}' not found",
            run.repo
        )));
    };
    ctx.ensure_run_dir(run_id)?;
    let log = RunLog::open(ctx.log_path(run_id))?;
    let _ = fs::write(ctx.pid_path(run_id), format!("{}\n", std::process::id()));
    let result = match run_issue_inner(ctx, &store, &repo, &run, &log) {
        Ok(()) => Ok(()),
        Err(err) => handle_phase_error(ctx, &store, &repo, &run, &log, err),
    };
    cleanup_run_dir_artifacts(ctx, run_id);
    result
}

fn run_issue_inner(
    ctx: &Ctx,
    store: &Store,
    repo: &Repo,
    initial_run: &Run,
    log: &RunLog,
) -> Result<(), LumenError> {
    let mut run = initial_run.clone();
    if close_run_if_issue_closed(store, repo, &run, log)? {
        return Ok(());
    }
    let agent_pid = Arc::new(AtomicU32::new(0));
    let monitor = LeaseMonitor::start(ctx.clone(), run.id, log.clone(), Arc::clone(&agent_pid))?;

    // Claim phase.
    if run.phase == PHASE_CLAIM {
        log.phase(PHASE_CLAIM);
        git::ensure_clone(ctx, repo)?;
        git::fetch_origin(ctx, repo)?;
        store.set_run_phase(run.id, PHASE_PREPARE)?;
        run.phase = PHASE_PREPARE.to_string();
    }

    // Prepare phase.
    if run.phase == PHASE_PREPARE {
        if close_run_if_issue_closed(store, repo, &run, log)? {
            return Ok(());
        }
        log.phase(PHASE_PREPARE);
        let details = github::issue_details(repo, run.issue)?;
        let clone = ctx.repo_dir(&run.repo)?;
        let rules = rule_files(&clone);
        let plan = build_plan(&run.repo, run.issue, &details.body, repo, &rules);
        fs::write(ctx.plan_path(run.id), plan)
            .map_err(|e| LumenError::Runtime(format!("could not write plan: {e}")))?;
        store.set_run_phase(run.id, PHASE_IMPLEMENT)?;
        run.phase = PHASE_IMPLEMENT.to_string();
    }

    // Implement phase.
    if run.phase == PHASE_IMPLEMENT {
        if close_run_if_issue_closed(store, repo, &run, log)? {
            return Ok(());
        }
        log.phase(PHASE_IMPLEMENT);
        let details = github::issue_details(repo, run.issue)?;
        let workdir = ctx.worktree_path(&run.repo, run.issue, run.id)?;
        if !workdir.exists() {
            if git::branch_exists(ctx, &run.repo, &run.branch)? {
                let old_paths: Vec<std::path::PathBuf> = git::list_worktrees(ctx, &run.repo)?
                    .into_iter()
                    .filter(|wt| wt.branch.as_deref() == Some(run.branch.as_str()))
                    .map(|wt| wt.path)
                    .filter(|path| path != &workdir && path.starts_with(ctx.worktrees_dir()))
                    .collect();
                for path in old_paths {
                    git::remove_worktree(ctx, &run.repo, &path)?;
                }
                git::worktree_add_existing(ctx, &run.repo, &run.branch, &workdir)?;
            } else {
                git::worktree_add(ctx, &run.repo, &run.branch, &workdir, &repo.base_branch)?;
            }
        }
        if run.base_sha.is_none() {
            let base_sha = git::rev_parse(&workdir, &format!("origin/{}", repo.base_branch))?;
            store.set_run_base_sha(run.id, &base_sha)?;
            run.base_sha = Some(base_sha);
        }
        let (session, relay) =
            start_agent_session(ctx, store, repo, &run, &workdir, log, &agent_pid)?;
        let prompt = if run.session_id.is_some() {
            build_continuation_prompt(&run.repo, run.issue, ctx.plan_path(run.id), &workdir)
        } else {
            build_implement_prompt(&run.repo, run.issue, ctx.plan_path(run.id), &workdir)
        };
        let turn = session.run_structured_turn(&prompt, Duration::from_secs(CHILD_TIMEOUT_SECS));
        let interrupted = monitor.was_interrupted();
        let result = match turn {
            Ok(result) => result,
            Err(err) => {
                if interrupted {
                    let _ = session.shutdown();
                    relay.close();
                    return Ok(());
                }
                let _ = session.shutdown();
                relay.close();
                return Err(err);
            }
        };
        match result {
            AgentResult::Blocked { reason, question } => {
                let _ = session.shutdown();
                relay.close();
                block_flow(ctx, store, log, repo, &run, &reason, &question)?;
                return Ok(());
            }
            AgentResult::NeedsSplit {
                reason,
                proposed_split,
            } => {
                let _ = session.shutdown();
                relay.close();
                let block_reason = format!("needs split: {reason}");
                let question = Question {
                    summary: format!(
                        "This task is too large for one PR. Proposed split: {proposed_split}. Should I split it as proposed?"
                    ),
                    options: vec![
                        "Split as proposed".to_string(),
                        "Keep as one issue".to_string(),
                        "Cancel".to_string(),
                    ],
                    recommended: 0,
                };
                block_flow(ctx, store, log, repo, &run, &block_reason, &question)?;
                return Ok(());
            }
            AgentResult::Done { .. } => {}
        }
        let corrected = correct_worktree(
            ctx,
            store,
            repo,
            &run,
            log,
            &session,
            &workdir,
            &details.title,
        );
        let _ = session.shutdown();
        relay.close();
        if let Err(err) = corrected {
            if matches!(err, LumenError::Blocked(_)) {
                return Ok(());
            }
            return Err(err);
        }
        run.head_sha = store.get_run(run.id)?.and_then(|r| r.head_sha);
        store.set_run_phase(run.id, PHASE_PR)?;
        run.phase = PHASE_PR.to_string();
    }

    let mut tracker = ReviewRoundTracker::new(log.clone());
    let mut failures = merge::FailureTracker::new();
    loop {
        run = store
            .get_run(run.id)?
            .ok_or_else(|| LumenError::NotFound(format!("run {} not found", run.id)))?;
        if is_active_phase(&run.phase) && close_run_if_issue_closed(store, repo, &run, log)? {
            return Ok(());
        }
        match run.phase.as_str() {
            PHASE_PR => {
                handle_pr_phase(ctx, store, repo, &run, log)?;
            }
            PHASE_REVIEW | PHASE_FIX => {
                let again = handle_review_phase(ctx, store, repo, run.clone(), log, &mut tracker)?;
                if !again {
                    return Ok(());
                }
            }
            PHASE_MERGE => {
                match handle_merge_phase(ctx, store, repo, &run, log, &mut tracker, &mut failures)?
                {
                    MergeStep::Done => return Ok(()),
                    MergeStep::ReviewAgain => {}
                }
            }
            PHASE_CI_WAIT => return Ok(()),
            PHASE_DONE | PHASE_BLOCKED => return Ok(()),
            other => {
                return Err(LumenError::Runtime(format!("unknown run phase '{other}'")));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_shell_captures_output_stdin_and_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log_path = tmp.path().join("run.log");
        let log = RunLog::open(&log_path).unwrap();
        let result = run_shell(&ctx, &log, tmp.path(), "cat", 5, Some("hello\n")).unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "hello\n");
        let text = std::fs::read_to_string(&log_path).unwrap();
        assert!(text.contains("command: cat"));
        assert!(text.contains("hello"));
    }

    #[test]
    fn run_shell_reports_nonzero_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let result = run_shell(&ctx, &log, tmp.path(), "exit 7", 5, None).unwrap();
        assert_eq!(result.exit_code, 7);
    }

    #[test]
    fn run_shell_returns_child_exit_status_when_stdin_closes_early() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let input = "x".repeat(1024 * 1024);
        let result = run_shell(&ctx, &log, tmp.path(), "exit 3", 5, Some(&input)).unwrap();
        assert_eq!(result.exit_code, 3);
    }

    #[test]
    fn lease_monitor_heartbeats_active_run() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        let run_id = store
            .insert_run("o/r", 1, "lumen/issue-1-work", 100, 10)
            .unwrap();
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let pid = Arc::new(AtomicU32::new(0));
        let monitor =
            LeaseMonitor::start_with(ctx, run_id, log, pid, Duration::from_millis(20), 300)
                .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let run = store.get_run(run_id).unwrap().unwrap();
            if run.lease_until > 100 {
                break;
            }
            assert!(Instant::now() < deadline, "lease did not heartbeats");
            thread::sleep(Duration::from_millis(20));
        }
        drop(monitor);
    }

    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use crate::store::NewRepo;
    use crate::test_support::PATH_LOCK;

    struct FakePath {
        _guard: crate::test_support::PathGuard,
        old: Option<OsString>,
    }

    impl FakePath {
        fn new(dir: &Path) -> Self {
            let guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let old = std::env::var_os("PATH");
            let mut paths = vec![dir.as_os_str().to_os_string()];
            if let Some(old) = &old {
                paths.extend(std::env::split_paths(old).map(|p| p.into_os_string()));
            }
            std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
            Self { _guard: guard, old }
        }
    }

    impl Drop for FakePath {
        fn drop(&mut self) {
            match &self.old {
                Some(old) => std::env::set_var("PATH", old),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    fn run_git(cwd: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        ctx: Ctx,
        store: Store,
        gh_log: PathBuf,
        pi_argv_log: PathBuf,
        run_id: i64,
        _path: FakePath,
    }

    const BLOCKED_RESULT: &str = "{\"status\":\"blocked\",\"reason\":\"needs a design decision\",\"question\":{\"summary\":\"Which library should I use?\",\"options\":[\"Existing helper\",\"Cancel\"],\"recommended\":0}}";

    fn valid_body(extra_scope: bool) -> String {
        let mut body = "## Problem\nMissing feature.\n\n## Expected behavior\nAdd it.\n\n## Acceptance criteria\n- It works.\n\n## Decisions already made\nUse std.\n\n## Out of scope\nNothing.\n\n## Verification\n- cargo test\n".to_string();
        if extra_scope {
            body.push_str("\n## Files or areas\n- src/\n");
        }
        body
    }

    fn make_gh(
        dir: &Path,
        issue_json: &str,
        comments_json: &str,
        log: &Path,
        clone: &Path,
        branch: &str,
    ) -> PathBuf {
        let state_dir = dir.join("gh-state");
        fs::create_dir_all(&state_dir).unwrap();
        let issue_json_path = state_dir.join("issue.json");
        fs::write(&issue_json_path, issue_json).unwrap();
        let states = state_dir.join("comments.json");
        let initial = serde_json::json!({
            "1": serde_json::from_str::<serde_json::Value>(comments_json).unwrap(),
            "5": []
        });
        fs::write(&states, initial.to_string()).unwrap();
        let merged = state_dir.join("merged");
        let config_path = state_dir.join("config.json");
        let config = serde_json::json!({
            "log": log.display().to_string(),
            "issue_json": issue_json_path.display().to_string(),
            "comments": states.display().to_string(),
            "merged": merged.display().to_string(),
            "clone": clone.display().to_string(),
            "branch": branch,
            "next_id": 100
        });
        fs::write(&config_path, config.to_string()).unwrap();
        let py_path = dir.join("gh.py");
        let py = r#"import json, subprocess, sys, pathlib
cfg = json.load(open(sys.argv[1]))
args = sys.argv[2:]
with open(cfg["log"], "a") as f:
    f.write(" ".join(args) + "\n")
def field(name):
    if name in args:
        return args[args.index(name) + 1]
    return ""
def load_comments():
    return json.loads(pathlib.Path(cfg["comments"]).read_text())
def save_comments(data):
    pathlib.Path(cfg["comments"]).write_text(json.dumps(data))
if len(args) >= 2 and args[0] == "issue" and args[1] == "list":
    print("[]")
    sys.exit(0)
if len(args) >= 2 and args[0] == "issue" and args[1] == "view":
    print(pathlib.Path(cfg["issue_json"]).read_text())
    sys.exit(0)
if len(args) >= 2 and args[0] == "issue" and args[1] == "edit":
    issue_path = pathlib.Path(cfg["issue_json"])
    issue = json.loads(issue_path.read_text())
    labels = issue.get("labels", [])
    if "--add-label" in args:
        for name in field("--add-label").split(","):
            if name and not any(l.get("name", "").lower() == name.lower() for l in labels):
                labels.append({"name": name})
    if "--remove-label" in args:
        removals = {n.lower() for n in field("--remove-label").split(",")}
        labels = [l for l in labels if l.get("name", "").lower() not in removals]
    issue["labels"] = labels
    issue_path.write_text(json.dumps(issue))
    sys.exit(0)
if len(args) >= 2 and args[0] == "issue" and args[1] == "create":
    print("https://github.com/o/r/issues/99")
    sys.exit(0)
if len(args) >= 2 and args[0] == "pr" and args[1] == "list":
    print("[]")
    sys.exit(0)
if len(args) >= 2 and args[0] == "pr" and args[1] == "create":
    print("https://github.com/o/r/pull/5")
    sys.exit(0)
if len(args) >= 2 and args[0] == "pr" and args[1] == "edit":
    sys.exit(0)
if len(args) >= 2 and args[0] == "pr" and args[1] == "checks":
    print("[]")
    sys.exit(0)
if len(args) >= 2 and args[0] == "pr" and args[1] == "merge":
    pathlib.Path(cfg["merged"]).write_text("1")
    sys.exit(0)
if len(args) >= 2 and args[0] == "pr" and args[1] == "view":
    merged = pathlib.Path(cfg["merged"]).exists()
    head = subprocess.check_output(["git", "-C", cfg["clone"], "rev-parse", cfg["branch"]], text=True).strip()
    issue = json.loads(pathlib.Path(cfg["issue_json"]).read_text())
    obj = {
        "state": "MERGED" if merged else "OPEN",
        "number": 5,
        "url": "https://github.com/o/r/pull/5",
        "body": "",
        "headRefName": cfg["branch"],
        "headRefOid": head,
        "baseRefName": "main",
        "title": issue.get("title", ""),
    }
    if merged:
        obj["mergeCommit"] = {"oid": "a" * 40}
    print(json.dumps(obj))
    sys.exit(0)
if args and args[0] == "api":
    endpoint = args[1]
    if "check-runs" in endpoint:
        print(json.dumps({"check_runs": [], "html_url": "https://github.com/o/r/commit/x"}))
        sys.exit(0)
    if "/issues/comments/" in endpoint:
        cid = endpoint.rsplit("/", 1)[1]
        body = field("--raw-field")
        if body.startswith("body="):
            body = body[len("body="):]
        data = load_comments()
        for num, items in data.items():
            for item in items:
                if str(item.get("id")) == cid:
                    item["body"] = body
        save_comments(data)
        sys.exit(0)
    if "/issues/" in endpoint and "/comments" in endpoint:
        num = endpoint.split("/issues/", 1)[1].split("/", 1)[0]
        if "--method" in args and "POST" in args:
            raw = field("--raw-field")
            body = raw[len("body="):] if raw.startswith("body=") else raw
            data = load_comments()
            item = {
                "id": str(cfg["next_id"]),
                "user": {"login": "lumen"},
                "body": body,
                "created_at": "2026-01-01T00:00:00Z",
            }
            cfg["next_id"] += 1
            pathlib.Path(sys.argv[1]).write_text(json.dumps(cfg))
            data.setdefault(num, []).append(item)
            save_comments(data)
            sys.exit(0)
        data = load_comments()
        print(json.dumps(data.get(num, [])))
        sys.exit(0)
sys.exit(0)
"#;
        fs::write(&py_path, py).unwrap();
        let wrapper = format!(
            "#!/bin/sh\nexec python3 '{}' '{}' \"$@\"\n",
            py_path.display(),
            config_path.display()
        );
        let path = dir.join("gh");
        fs::write(&path, wrapper).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn make_pi(dir: &Path, action: &str, result_json: &str, argv_log: &Path) -> PathBuf {
        let result_literal = serde_json::to_string(result_json).unwrap();
        let review_literal =
            serde_json::to_string("{\"verdict\":\"pass\",\"summary\":\"Checked the change and tests pass.\",\"findings\":[],\"question\":null}")
                .unwrap();
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nis_review=0\nresult='{}'\nreview='{}'\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n  case \"$line\" in\n    *'\"type\":\"get_state\"'*)\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"sessionId\":\"sess-1\",\"sessionFile\":\"/tmp/sess.jsonl\"}}}}\\n' \"$id\" ;;\n    *'\"type\":\"prompt\"'*)\n      case \"$line\" in\n        *'independent reviewer'*) is_review=1 ;;\n      esac\n      if printf '%s' \"$line\" | grep -q 'implementer for'; then\n        {action}\n      fi\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{}}}}\\n' \"$id\"\n      printf '{{\"type\":\"agent_settled\"}}\\n' ;;\n    *'\"type\":\"get_last_assistant_text\"'*)\n      if [ \"$is_review\" = \"1\" ]; then result=\"$review\"; fi\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"text\":%s}}}}\\n' \"$id\" \"$result\" ;;\n  esac\ndone\n",
            argv_log.display(),
            result_literal,
            review_literal
        );
        let path = dir.join("pi");
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn setup(
        issue_body: &str,
        comments_json: &str,
        pi_action: &str,
        result_json: &str,
        extra_scope: bool,
    ) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let ctx = Ctx::with_state_dir(&state);
        let remote = tmp.path().join("remote.git");
        let seed = tmp.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git(
            tmp.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                remote.to_str().unwrap(),
            ],
        );
        run_git(&seed, &["init", "-q", "-b", "main"]);
        run_git(&seed, &["config", "user.name", "Test"]);
        run_git(&seed, &["config", "user.email", "test@example.com"]);
        fs::write(seed.join("README.md"), "hello\n").unwrap();
        run_git(&seed, &["add", "."]);
        run_git(&seed, &["commit", "-q", "-m", "initial"]);
        run_git(
            &seed,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        run_git(&seed, &["push", "-q", "origin", "main"]);
        let clone = ctx.repo_dir("o/r").unwrap();
        fs::create_dir_all(clone.parent().unwrap()).unwrap();
        run_git(
            tmp.path(),
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        run_git(&clone, &["config", "user.name", "Test"]);
        run_git(&clone, &["config", "user.email", "test@example.com"]);

        let gh_dir = tmp.path().join("bin");
        fs::create_dir_all(&gh_dir).unwrap();
        let gh_log = tmp.path().join("gh.log");
        let issue_json = serde_json::json!({
            "title": "Add the feature",
            "body": issue_body,
            "state": "OPEN",
            "labels": [],
            "comments": [],
        })
        .to_string();
        let branch_for_gh = git::branch_name(1, "Add the feature");
        make_gh(
            &gh_dir,
            &issue_json,
            comments_json,
            &gh_log,
            &clone,
            &branch_for_gh,
        );
        let pi_argv_log = tmp.path().join("pi-argv.log");
        let pi_script = make_pi(&gh_dir, pi_action, result_json, &pi_argv_log);
        let path = FakePath::new(&gh_dir);

        let store = Store::open(&ctx).unwrap();
        let mut repo = NewRepo::new("o/r", "main", "true");
        repo.agent_command = Some(pi_script.display().to_string());
        repo.ready_label = Some("go".to_string());
        store.insert_repo(&repo).unwrap();
        let now = now_unix();
        let branch = git::branch_name(1, "Add the feature");
        let run_id = store
            .insert_run("o/r", 1, &branch, now + LEASE_SECS, now)
            .unwrap();
        let _ = extra_scope;
        Fixture {
            _tmp: tmp,
            ctx,
            store,
            gh_log,
            pi_argv_log,
            run_id,
            _path: path,
        }
    }

    #[test]
    fn blocked_flow_removes_configured_ready_label() {
        let fix = setup(&valid_body(false), "[]", ":", BLOCKED_RESULT, false);
        let issue_json_path = fix._tmp.path().join("bin/gh-state/issue.json");
        let mut issue_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&issue_json_path).unwrap()).unwrap();
        issue_json["labels"] = serde_json::json!([
            {"name": "go"},
            {"name": "ready"},
            {"name": "working"},
            {"name": "review"},
            {"name": "fixing"},
            {"name": "ci-pending"}
        ]);
        fs::write(&issue_json_path, issue_json.to_string()).unwrap();

        run_issue(&fix.ctx, fix.run_id).unwrap();

        let gh = fs::read_to_string(&fix.gh_log).unwrap();
        assert!(
            gh.contains(
                "issue edit 1 --add-label blocked --remove-label go,ready,working,review,fixing,ci-pending"
            ),
            "gh log: {gh}"
        );
        let labels: Vec<String> = serde_json::from_str::<serde_json::Value>(
            &fs::read_to_string(&issue_json_path).unwrap(),
        )
        .unwrap()["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|label| label["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(labels, vec!["blocked"]);
    }

    #[test]
    fn blocked_comment_updates_existing_marker_instead_of_posting_again() {
        let existing = serde_json::json!([{
            "id": "77",
            "user": {"login": "lumen"},
            "body": "old\n<!-- lumen:run=1:blocked -->",
            "created_at": "2026-01-01T00:00:00Z"
        }])
        .to_string();
        let fix = setup(&valid_body(false), &existing, ":", BLOCKED_RESULT, false);
        run_issue(&fix.ctx, fix.run_id).unwrap();
        let gh = fs::read_to_string(&fix.gh_log).unwrap();
        assert!(gh.contains("--method PATCH"));
        assert!(gh.contains("issues/comments/77"));
        assert!(!gh.contains("--method POST"));
    }

    #[test]
    fn valid_issue_writes_plan_and_creates_pr_phase_after_agent_commit() {
        let action = "printf 'fn add(a: i32, b: i32) -> i32 { a + b }\\n' > src_lib.rs; mkdir -p src; mv src_lib.rs src/lib.rs; git add -A; git commit -q -m 'Add feature'";
        let fix = setup(
            &valid_body(true),
            "[]",
            action,
            "{\"status\":\"done\",\"summary\":\"added\"}",
            true,
        );
        let issue_json_path = fix._tmp.path().join("bin/gh-state/issue.json");
        let mut issue_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&issue_json_path).unwrap()).unwrap();
        issue_json["labels"] = serde_json::json!([
            {"name": "go"},
            {"name": "ready"},
            {"name": "working"},
            {"name": "blocked"},
            {"name": "human-review"}
        ]);
        fs::write(&issue_json_path, issue_json.to_string()).unwrap();
        run_issue(&fix.ctx, fix.run_id).unwrap();
        let run = fix.store.get_run(fix.run_id).unwrap().unwrap();
        assert_eq!(run.phase, "done");
        let plan = fs::read_to_string(fix.ctx.plan_path(fix.run_id)).unwrap();
        for heading in [
            "# Plan: o/r issue #1",
            "## Acceptance criteria",
            "## Decisions already made",
            "## Out of scope",
            "## Allowed files or areas",
            "## Allowed new files or symbols",
            "## Files to change",
            "## Verification commands",
            "## Repository rules read",
            "## Risks and unknowns",
        ] {
            assert!(plan.contains(heading), "plan missing {heading}");
        }
        assert!(plan.contains("It works."));
        assert!(plan.contains("true"));
        assert!(run.head_sha.is_some());
        assert!(run.base_sha.is_some());
        let log = fs::read_to_string(fix.ctx.log_path(fix.run_id)).unwrap();
        assert!(log.contains("phase=implement"));
        let gh = fs::read_to_string(&fix.gh_log).unwrap();
        assert!(
            gh.contains(
                "issue edit 1 --add-label review --remove-label go,ready,working,blocked,human-review"
            ),
            "gh log: {gh}"
        );
        let argv = fs::read_to_string(&fix.pi_argv_log).unwrap();
        assert!(!argv.lines().any(|line| line == "--session"));
    }

    #[test]
    fn out_of_scope_new_file_is_left_to_reviewer() {
        let action = "mkdir -p other; printf 'x\\n' > other/file.txt; git add -A; git commit -q -m 'Out of scope'";
        let fix = setup(
            &valid_body(true),
            "[]",
            action,
            "{\"status\":\"done\",\"summary\":\"done\"}",
            true,
        );
        run_issue(&fix.ctx, fix.run_id).unwrap();
        let run = fix.store.get_run(fix.run_id).unwrap().unwrap();
        assert_eq!(run.phase, "done");
        assert!(run.blocked_reason.is_none());
        let log = fs::read_to_string(fix.ctx.log_path(fix.run_id)).unwrap();
        assert!(!log.contains("scope violation"));
    }

    #[test]
    fn needs_split_blocks_with_proposed_split() {
        let result = "{\"status\":\"needs_split\",\"reason\":\"too large\",\"proposed_split\":\"part one and part two\"}";
        let fix = setup(&valid_body(false), "[]", ":", result, false);
        run_issue(&fix.ctx, fix.run_id).unwrap();
        let run = fix.store.get_run(fix.run_id).unwrap().unwrap();
        assert_eq!(run.phase, "blocked");
        assert!(run.blocked_reason.unwrap().contains("needs split"));
        let log = fs::read_to_string(fix.ctx.log_path(fix.run_id)).unwrap();
        assert!(log.contains("part one and part two"));
    }

    #[test]
    fn dirty_worktree_gets_correction_or_fallback_commit() {
        let action = "mkdir -p src; printf 'fn x() {}\\n' > src/lib.rs; git add -A; git commit -q -m 'First commit'; printf 'dirty\\n' > src/scratch.txt";
        let fix = setup(
            &valid_body(true),
            "[]",
            action,
            "{\"status\":\"done\",\"summary\":\"done\"}",
            true,
        );
        run_issue(&fix.ctx, fix.run_id).unwrap();
        let run = fix.store.get_run(fix.run_id).unwrap().unwrap();
        assert_eq!(run.phase, "done");
        let worktree = fix.ctx.worktree_path("o/r", 1, fix.run_id).unwrap();
        assert!(!worktree.exists());
    }

    #[test]
    fn cancel_file_stops_run_and_expires_lease() {
        let action = "sleep 5";
        let fix = setup(
            &valid_body(true),
            "[]",
            action,
            "{\"status\":\"done\",\"summary\":\"done\"}",
            true,
        );
        let cancel = fix.ctx.run_dir(fix.run_id).join("cancel");
        fs::create_dir_all(cancel.parent().unwrap()).unwrap();
        let cancel_thread = thread::spawn({
            let run_dir = fix.ctx.run_dir(fix.run_id);
            move || {
                thread::sleep(Duration::from_millis(300));
                let _ = fs::write(run_dir.join("cancel"), "stop\n");
            }
        });
        run_issue(&fix.ctx, fix.run_id).unwrap();
        cancel_thread.join().unwrap();
        let run = fix.store.get_run(fix.run_id).unwrap().unwrap();
        assert_eq!(run.phase, "implement");
        assert!(run.lease_until <= now_unix());
    }

    #[test]
    fn resumed_run_reuses_worktree_and_passes_session_when_file_exists() {
        let fix = setup(
            &valid_body(true),
            "[]",
            ":",
            "{\"status\":\"done\",\"summary\":\"done\"}",
            true,
        );
        let clone = fix.ctx.repo_dir("o/r").unwrap();
        run_git(&clone, &["fetch", "-q", "origin"]);
        let branch = git::branch_name(1, "Add the feature");
        let worktree = fix.ctx.worktree_path("o/r", 1, fix.run_id).unwrap();
        let base = git::rev_parse(&clone, "origin/main").unwrap();
        git::worktree_add(&fix.ctx, "o/r", &branch, &worktree, "main").unwrap();
        fs::create_dir_all(worktree.join("src")).unwrap();
        fs::write(worktree.join("src/lib.rs"), "fn x() {}\n").unwrap();
        run_git(&worktree, &["add", "-A"]);
        run_git(&worktree, &["commit", "-q", "-m", "Existing work"]);
        fix.store.set_run_base_sha(fix.run_id, &base).unwrap();
        fix.store
            .set_run_phase(fix.run_id, PHASE_IMPLEMENT)
            .unwrap();
        fix.store.set_run_session_id(fix.run_id, "sess-1").unwrap();
        let session_file = fix.ctx.session_dir(fix.run_id).join("nested/sess.jsonl");
        fs::create_dir_all(session_file.parent().unwrap()).unwrap();
        fs::write(&session_file, "{\"id\":\"sess-1\"}\n{}\n").unwrap();

        run_issue(&fix.ctx, fix.run_id).unwrap();
        let run = fix.store.get_run(fix.run_id).unwrap().unwrap();
        assert_eq!(run.phase, "done");
        let argv: Vec<String> = fs::read_to_string(&fix.pi_argv_log)
            .unwrap()
            .lines()
            .map(ToString::to_string)
            .collect();
        let pos = argv
            .iter()
            .position(|a| a == "--session")
            .expect("--session");
        assert_eq!(argv[pos + 1], session_file.display().to_string());
    }
    #[test]
    fn validate_body_runtime_error_blocks_run_logs_reason_and_does_not_resume() {
        let issue_body = "## Problem\nTODO replace this text.\n\n## Expected behavior\n- Build the body from facts.\n\n## Acceptance criteria\n- It works.\n\n## Decisions already made\nUse std.\n\n## Out of scope\nNothing.\n\n## Verification\n- cargo test\n";
        let action = "mkdir -p src; printf 'fn x() {}\\n' > src/lib.rs; git add -A; git commit -q -m 'Add feature'";
        let fix = setup(
            issue_body,
            "[]",
            action,
            "{\"status\":\"done\",\"summary\":\"added\"}",
            false,
        );
        let marker = fix._tmp.path().join("validation-ran");
        let validate_cmd = format!("touch '{}'", marker.display());
        let conn = rusqlite::Connection::open(fix.ctx.db_path()).unwrap();
        conn.execute(
            "UPDATE repos SET validate_command = ?1 WHERE name = ?2",
            rusqlite::params![validate_cmd, "o/r"],
        )
        .unwrap();
        drop(conn);

        run_issue(&fix.ctx, fix.run_id).unwrap();

        let run = fix.store.get_run(fix.run_id).unwrap().unwrap();
        assert_eq!(run.phase, PHASE_BLOCKED);
        let reason = run.blocked_reason.unwrap();
        assert!(reason.contains("placeholder"), "{reason}");
        let log = fs::read_to_string(fix.ctx.log_path(fix.run_id)).unwrap();
        assert!(log.contains(&reason), "log: {log}");
        assert!(
            !marker.exists(),
            "validation ran before local PR body validation passed"
        );
        let report = crate::queue::tick(&fix.ctx).unwrap();
        assert!(report.resumed.is_empty());
        assert_eq!(fix.store.active_run_count().unwrap(), 0);
    }

    #[test]
    fn closed_issue_before_pr_phase_closes_run_without_validation_or_pr() {
        let action = "mkdir -p src; printf 'fn x() {}\\n' > src/lib.rs; git add -A; git commit -q -m 'Add feature'";
        let fix = setup(
            &valid_body(true),
            "[]",
            action,
            "{\"status\":\"done\",\"summary\":\"added\"}",
            true,
        );
        let issue_json_path = fix._tmp.path().join("bin/gh-state/issue.json");
        let mut issue_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&issue_json_path).unwrap()).unwrap();
        issue_json["state"] = serde_json::json!("CLOSED");
        fs::write(&issue_json_path, issue_json.to_string()).unwrap();
        let marker = fix._tmp.path().join("validation-ran");
        let validate_cmd = format!("touch '{}'", marker.display());
        let conn = rusqlite::Connection::open(fix.ctx.db_path()).unwrap();
        conn.execute(
            "UPDATE repos SET validate_command = ?1 WHERE name = ?2",
            rusqlite::params![validate_cmd, "o/r"],
        )
        .unwrap();
        drop(conn);
        fix.store.set_run_phase(fix.run_id, PHASE_PR).unwrap();

        run_issue(&fix.ctx, fix.run_id).unwrap();

        let run = fix.store.get_run(fix.run_id).unwrap().unwrap();
        assert_eq!(run.phase, PHASE_DONE);
        assert_eq!(fix.store.active_run_count().unwrap(), 0);
        assert!(!marker.exists());
        let gh = fs::read_to_string(&fix.gh_log).unwrap();
        assert!(!gh.contains("pr create"), "gh log: {gh}");
        let log = fs::read_to_string(fix.ctx.log_path(fix.run_id)).unwrap();
        assert!(log.contains("closed"), "log: {log}");
    }
}
