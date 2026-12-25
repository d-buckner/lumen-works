use std::collections::HashMap;
use std::fs::{self, OpenOptions, TryLockError};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::SigId;

use crate::agent::RunLog;
use crate::config::{
    ensure_private_dir, is_active_phase, Ctx, LABEL_BLOCKED, LABEL_CI_PENDING, LABEL_FIXING,
    LABEL_REVIEW, LABEL_WORKING, LEASE_SECS, PHASE_BLOCKED, PHASE_CI_WAIT, PHASE_MERGE,
    SETTING_GLOBAL_MAX_CONCURRENT, TRANSIENT_RETRIES,
};
use crate::error::LumenError;
use crate::git;
use crate::github;
use crate::merge;
use crate::store::{Repo, Run, Store};

const LABEL_RETRY_DELAY: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    pub run_id: i64,
    pub repo: String,
    pub issue: i64,
    pub branch: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickReport {
    pub claimed: Vec<RunSummary>,
    pub resumed: Vec<RunSummary>,
}

struct Candidate {
    repo: Repo,
    issue: github::ReadyIssue,
}

#[derive(Default)]
struct DeferredMerges {
    global: i64,
    by_repo: HashMap<String, i64>,
}

impl DeferredMerges {
    fn reserve(&mut self, repo: &str) {
        self.global += 1;
        *self.by_repo.entry(repo.to_string()).or_insert(0) += 1;
    }

    fn for_repo(&self, repo: &str) -> i64 {
        self.by_repo.get(repo).copied().unwrap_or(0)
    }
}

enum ClaimOutcome {
    Claimed(i64),
    GlobalFull,
    RepoFull,
    AlreadyActive,
}

struct InterruptFlag {
    flag: Arc<AtomicBool>,
    ids: Vec<SigId>,
}

impl InterruptFlag {
    fn register() -> Self {
        let flag = Arc::new(AtomicBool::new(false));
        let mut ids = Vec::new();
        for signal in [SIGTERM, SIGINT] {
            if let Ok(id) = signal_hook::flag::register(signal, Arc::clone(&flag)) {
                ids.push(id);
            }
        }
        Self { flag, ids }
    }

    fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

impl Drop for InterruptFlag {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

pub fn tick(ctx: &Ctx) -> Result<TickReport, LumenError> {
    let interrupted = InterruptFlag::register();
    ctx.ensure_state_dir()?;
    ensure_private_dir(&ctx.locks_dir())?;
    let lock_path = ctx.scheduler_lock_path();
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| {
            LumenError::Runtime(format!(
                "could not open scheduler lock '{}': {e}",
                lock_path.display()
            ))
        })?;
    match lock_file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            eprintln!("another scheduler tick holds the lock; skipping");
            return Ok(TickReport::default());
        }
        Err(TryLockError::Error(e)) => {
            return Err(LumenError::Runtime(format!(
                "could not lock scheduler lock '{}': {e}",
                lock_path.display()
            )));
        }
    }
    let _scheduler_lock = lock_file;

    let store = Store::open(ctx)?;
    if ctx.paused_path().exists() {
        let text = fs::read_to_string(ctx.paused_path()).unwrap_or_default();
        if auto_unpause_if_base_green(ctx, &store, &text) {
            eprintln!("queue unpaused: base branch checks passed");
        } else {
            let reason = text.lines().next().unwrap_or("").trim();
            if reason.is_empty() {
                eprintln!("queue is paused: {}", ctx.paused_path().display());
            } else {
                eprintln!("queue is paused: {reason}");
            }
            return Ok(TickReport::default());
        }
    }

    let now = unix_now();
    let repos = store.list_repos()?;
    let mut report = TickReport::default();

    prune_stale_work(ctx, &store, &repos)?;
    if interrupted.is_set() {
        return Ok(report);
    }
    resume_stale_runs(ctx, &store, &repos, now, &mut report)?;
    if interrupted.is_set() {
        return Ok(report);
    }
    let deferred_merges = resume_parked_runs(ctx, &store, &repos, now, &mut report)?;
    if interrupted.is_set() {
        return Ok(report);
    }
    claim_ready_issues(
        ctx,
        &store,
        &repos,
        now,
        &mut report,
        &deferred_merges,
        &interrupted,
    )?;

    Ok(report)
}

fn prune_stale_work(ctx: &Ctx, store: &Store, repos: &[Repo]) -> Result<(), LumenError> {
    let mut keep_paths = Vec::new();
    let mut keep_branches = Vec::new();
    for run in store.list_unfinished_runs()? {
        if is_active_phase(&run.phase) || run.phase == PHASE_CI_WAIT || run.phase == PHASE_BLOCKED {
            keep_paths.push(ctx.worktree_path(&run.repo, run.issue, run.id)?);
            keep_paths.push(merge::merge_worktree_path(ctx, &run.repo, run.id)?);
            keep_branches.push(run.branch);
        }
    }
    for repo in repos {
        git::prune_stale(ctx, repo, &keep_paths, &keep_branches)?;
    }
    Ok(())
}

fn resume_stale_runs(
    ctx: &Ctx,
    store: &Store,
    repos: &[Repo],
    now: i64,
    report: &mut TickReport,
) -> Result<(), LumenError> {
    let stale_runs = store.stale_active_runs(now)?;
    if stale_runs.is_empty() {
        return Ok(());
    }
    let mut eligible = Vec::new();
    for stale in stale_runs {
        if let Some(repo) = repos.iter().find(|repo| repo.name == stale.repo) {
            if crate::run::issue_closed_without_run_pr(repo, &stale)? {
                let log = RunLog::open(ctx.log_path(stale.id))?;
                crate::run::finish_run_for_closed_issue(store, &stale, &log)?;
                continue;
            }
        }
        eligible.push(stale);
    }
    if eligible.is_empty() {
        return Ok(());
    }
    let resumed = store.immediate_transaction(|tx| -> Result<Vec<Run>, LumenError> {
        let mut resumed = Vec::new();
        for stale in &eligible {
            let current = tx.get_run(stale.id)?;
            match current {
                Some(run) if is_active_phase(&run.phase) && run.lease_until <= now => {
                    tx.set_run_lease(run.id, now + LEASE_SECS)?;
                    resumed.push(stale.clone());
                }
                _ => {}
            }
        }
        Ok(resumed)
    })?;
    for stale in resumed {
        let summary = RunSummary {
            run_id: stale.id,
            repo: stale.repo.clone(),
            issue: stale.issue,
            branch: stale.branch.clone(),
        };
        match spawn_child(ctx, stale.id) {
            Ok(()) => report.resumed.push(summary),
            Err(err) => {
                eprintln!("could not resume run {}: {err}", stale.id);
                store.set_run_lease(stale.id, now)?;
            }
        }
    }
    Ok(())
}

fn pause_target(text: &str) -> Option<(String, String)> {
    let mut repo = None;
    let mut merge_commit = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("repo:") {
            repo = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("merge_commit:") {
            merge_commit = Some(value.trim().to_string());
        }
    }
    match (repo, merge_commit) {
        (Some(repo), Some(merge_commit)) if !repo.is_empty() && !merge_commit.is_empty() => {
            Some((repo, merge_commit))
        }
        _ => None,
    }
}

fn auto_unpause_if_base_green(ctx: &Ctx, store: &Store, text: &str) -> bool {
    let Some((repo_name, merge_commit)) = pause_target(text) else {
        return false;
    };
    let Ok(Some(repo)) = store.get_repo(&repo_name) else {
        return false;
    };
    match merge::base_checks_passed(&repo, &merge_commit) {
        Ok(true) => {}
        Ok(false) => return false,
        Err(err) => {
            eprintln!("could not check base branch checks for {merge_commit}: {err}");
            return false;
        }
    }
    match fs::read_to_string(ctx.paused_path()) {
        Ok(current) if current != text => return false,
        Ok(_) => {}
        Err(_) => return false,
    }
    match fs::remove_file(ctx.paused_path()) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            eprintln!(
                "could not remove queue pause file '{}': {err}",
                ctx.paused_path().display()
            );
            false
        }
    }
}

fn resume_parked_runs(
    ctx: &Ctx,
    store: &Store,
    repos: &[Repo],
    now: i64,
    report: &mut TickReport,
) -> Result<DeferredMerges, LumenError> {
    let mut deferred = DeferredMerges::default();
    let parked = store.list_ci_wait_runs()?;
    if parked.is_empty() {
        return Ok(deferred);
    }
    let global_max = store.get_setting(SETTING_GLOBAL_MAX_CONCURRENT)?;
    for run in parked {
        let Some(repo) = repos.iter().find(|repo| repo.name == run.repo) else {
            continue;
        };
        if crate::run::issue_closed_without_run_pr(repo, &run)? {
            let log = RunLog::open(ctx.log_path(run.id))?;
            crate::run::finish_run_for_closed_issue(store, &run, &log)?;
            continue;
        }
        let Some(pr_number) = run.pr_number else {
            continue;
        };
        match merge::check_pr_checks(repo, pr_number) {
            Ok(merge::PrCheckState::Pending { pending }) => {
                if now < run.lease_until {
                    continue;
                }
                if let Err(err) = crate::run::block_ci_timeout(ctx, store, repo, &run, &pending) {
                    eprintln!("could not block timed-out run {}: {err}", run.id);
                }
                continue;
            }
            Ok(_) => {}
            Err(err) => {
                eprintln!("could not check PR checks for parked run {}: {err}", run.id);
                continue;
            }
        }
        enum ParkOutcome {
            Resumed,
            NoSlot,
            Skipped,
        }
        let outcome = store.immediate_transaction(|tx| -> Result<ParkOutcome, LumenError> {
            let Some(current) = tx.get_run(run.id)? else {
                return Ok(ParkOutcome::Skipped);
            };
            if current.phase != PHASE_CI_WAIT {
                return Ok(ParkOutcome::Skipped);
            }
            if tx.active_run_count()? >= global_max
                || tx.active_run_count_for_repo(&repo.name)? >= repo.max_concurrent
            {
                return Ok(ParkOutcome::NoSlot);
            }
            tx.set_run_phase(run.id, PHASE_MERGE)?;
            tx.set_run_lease(run.id, now + LEASE_SECS)?;
            Ok(ParkOutcome::Resumed)
        })?;
        match outcome {
            ParkOutcome::Resumed => {}
            ParkOutcome::NoSlot => {
                deferred.reserve(&repo.name);
                continue;
            }
            ParkOutcome::Skipped => continue,
        }
        if let Err(err) =
            github::edit_issue_labels(repo, run.issue, &[LABEL_REVIEW], &[LABEL_CI_PENDING])
        {
            eprintln!("could not swap label on resumed run {}: {err}", run.id);
            let _ = store.set_run_phase(run.id, PHASE_CI_WAIT);
            let _ = store.set_run_lease(run.id, run.lease_until);
            deferred.reserve(&repo.name);
            continue;
        }
        let summary = RunSummary {
            run_id: run.id,
            repo: run.repo.clone(),
            issue: run.issue,
            branch: run.branch.clone(),
        };
        match spawn_child(ctx, run.id) {
            Ok(()) => report.resumed.push(summary),
            Err(err) => {
                eprintln!("could not resume parked run {}: {err}", run.id);
                let _ = github::edit_issue_labels(
                    repo,
                    run.issue,
                    &[LABEL_CI_PENDING],
                    &[LABEL_REVIEW],
                );
                let _ = store.set_run_phase(run.id, PHASE_CI_WAIT);
                let _ = store.set_run_lease(run.id, run.lease_until);
                deferred.reserve(&repo.name);
            }
        }
    }
    Ok(deferred)
}

fn claim_ready_issues(
    ctx: &Ctx,
    store: &Store,
    repos: &[Repo],
    now: i64,
    report: &mut TickReport,
    deferred: &DeferredMerges,
    interrupted: &InterruptFlag,
) -> Result<(), LumenError> {
    let mut candidates = Vec::new();
    for repo in repos {
        for issue in github::list_ready_issues(&repo, &repo.ready_label)? {
            candidates.push(Candidate {
                repo: repo.clone(),
                issue,
            });
        }
    }
    candidates.sort_by(|a, b| {
        a.issue
            .created_at
            .cmp(&b.issue.created_at)
            .then_with(|| a.repo.name.cmp(&b.repo.name))
            .then_with(|| a.issue.number.cmp(&b.issue.number))
    });

    for candidate in &candidates {
        if let Err(err) = store.supersede_blocked_runs_without_pr(
            &candidate.repo.name,
            candidate.issue.number,
            now,
        ) {
            eprintln!(
                "could not clear blocked run for {}#{}: {err}",
                candidate.repo.name, candidate.issue.number
            );
        }
    }

    let global_max = store.get_setting(SETTING_GLOBAL_MAX_CONCURRENT)?;
    let mut global_active = store.active_run_count()?;
    let mut repo_active: HashMap<String, i64> = HashMap::new();
    for repo in repos {
        repo_active.insert(
            repo.name.clone(),
            store.active_run_count_for_repo(&repo.name)?,
        );
    }

    for candidate in candidates {
        if interrupted.is_set() {
            break;
        }
        let repo = candidate.repo;
        let issue = candidate.issue;
        if global_active + deferred.global >= global_max {
            break;
        }
        let active_for_repo = repo_active.get(&repo.name).copied().unwrap_or(0);
        if active_for_repo + deferred.for_repo(&repo.name) >= repo.max_concurrent {
            continue;
        }
        if store.active_run(&repo.name, issue.number)?.is_some() {
            continue;
        }
        let branch = match choose_branch(store, &repo, &issue)? {
            Some(branch) => branch,
            None => continue,
        };
        let outcome = store.immediate_transaction(|tx| -> Result<ClaimOutcome, LumenError> {
            if tx.active_run_count()? + deferred.global >= global_max {
                return Ok(ClaimOutcome::GlobalFull);
            }
            if tx.active_run_count_for_repo(&repo.name)? + deferred.for_repo(&repo.name)
                >= repo.max_concurrent
            {
                return Ok(ClaimOutcome::RepoFull);
            }
            if tx.active_run(&repo.name, issue.number)?.is_some() {
                return Ok(ClaimOutcome::AlreadyActive);
            }
            let run_id = tx.insert_run(&repo.name, issue.number, &branch, now + LEASE_SECS, now)?;
            Ok(ClaimOutcome::Claimed(run_id))
        })?;
        let run_id = match outcome {
            ClaimOutcome::Claimed(run_id) => run_id,
            ClaimOutcome::GlobalFull => break,
            ClaimOutcome::RepoFull => {
                repo_active.insert(repo.name.clone(), repo.max_concurrent);
                continue;
            }
            ClaimOutcome::AlreadyActive => continue,
        };
        let remove_labels = [
            repo.ready_label.as_str(),
            LABEL_BLOCKED,
            LABEL_REVIEW,
            LABEL_FIXING,
            LABEL_CI_PENDING,
        ];
        if let Err(err) =
            edit_labels_with_retry(&repo, issue.number, &[LABEL_WORKING], &remove_labels)
        {
            eprintln!(
                "label swap failed for {}#{}: {err}",
                repo.name, issue.number
            );
            store.delete_run(run_id)?;
            continue;
        }
        if let Err(err) = store.supersede_blocked_runs(&repo.name, issue.number, now) {
            eprintln!(
                "could not supersede blocked runs for {}#{}: {err}",
                repo.name, issue.number
            );
        }
        *repo_active.entry(repo.name.clone()).or_insert(0) += 1;
        global_active += 1;
        let summary = RunSummary {
            run_id,
            repo: repo.name.clone(),
            issue: issue.number,
            branch,
        };
        match spawn_child(ctx, run_id) {
            Ok(()) => report.claimed.push(summary),
            Err(err) => {
                eprintln!(
                    "could not spawn run {run_id} for {}#{}: {err}",
                    repo.name, issue.number
                );
                report.claimed.push(summary);
                store.set_run_lease(run_id, now)?;
            }
        }
    }
    Ok(())
}

fn choose_branch(
    store: &Store,
    repo: &Repo,
    issue: &github::ReadyIssue,
) -> Result<Option<String>, LumenError> {
    let default_branch = git::branch_name(issue.number, &issue.title);
    let Some(pr) = github::find_open_pr_for_issue(repo, issue.number)? else {
        return Ok(Some(default_branch));
    };
    let prefix = format!("lumen/issue-{}-", issue.number);
    if !pr.head_branch.starts_with(&prefix) {
        return Ok(None);
    }
    match store.latest_run(&repo.name, issue.number)? {
        Some(run) if run.phase == PHASE_BLOCKED => Ok(Some(pr.head_branch)),
        _ => Ok(None),
    }
}

fn edit_labels_with_retry(
    repo: &Repo,
    issue: i64,
    add: &[&str],
    remove: &[&str],
) -> Result<(), LumenError> {
    let mut retries: u32 = 0;
    loop {
        match github::edit_issue_labels(repo, issue, add, remove) {
            Ok(()) => return Ok(()),
            Err(err) if retries < TRANSIENT_RETRIES => {
                retries += 1;
                eprintln!(
                    "label edit for {}#{issue} failed; retry {retries}/{TRANSIENT_RETRIES}: {err}",
                    repo.name
                );
                thread::sleep(LABEL_RETRY_DELAY);
            }
            Err(err) => return Err(err),
        }
    }
}

fn spawn_child(ctx: &Ctx, run_id: i64) -> Result<(), LumenError> {
    Command::new(&ctx.lumen_bin)
        .arg("run-issue")
        .arg(run_id.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .process_group(0)
        .spawn()
        .map(|_| ())
        .map_err(|e| {
            LumenError::Runtime(format!(
                "could not spawn '{} run-issue {run_id}': {e}",
                ctx.lumen_bin.display()
            ))
        })
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        ensure_private_dir, PHASE_DONE, PHASE_IMPLEMENT, PHASE_PR, PHASE_PREPARE, PHASE_REVIEW,
    };
    use crate::store::NewRepo;
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Barrier;
    use std::time::Instant;

    use crate::test_support::PATH_LOCK as TEST_PATH_LOCK;

    struct FakeQueue {
        _guard: crate::test_support::PathGuard,
        _dir: tempfile::TempDir,
        root: PathBuf,
        lumen_bin: PathBuf,
        old_path: Option<OsString>,
    }

    impl FakeQueue {
        fn new() -> Self {
            let guard = TEST_PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let old_path = std::env::var_os("PATH");
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let bin_dir = root.join("bin");
            fs::create_dir_all(&bin_dir).unwrap();

            let gh_log = root.join("gh.log");
            let git_log = root.join("git.log");
            let lumen_log = root.join("lumen.log");
            let gh_script = format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{gh_log}'
repo=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--repo" ]; then repo="$a"; fi
  prev="$a"
done
key=$(printf '%s' "$repo" | tr '/' '_')
case "$1 $2" in
  "issue view")
    number="$3"
    view='{root}/issue_views/'"$key"'_'"$number"'.json'
    if [ -f "$view" ]; then
      cat "$view"
    elif [ -f '{root}/issues/'"$key"'.json' ]; then
      python3 -c 'import json,sys
data=json.load(open(sys.argv[1]))
items=data if isinstance(data,list) else []
item=next((i for i in items if str(i.get("number"))==sys.argv[2]),{{}})
labels=[{{"name": l}} if isinstance(l,str) else l for l in item.get("labels",[])]
print(json.dumps({{"title":item.get("title","Task"),"body":item.get("body","Task body"),"state":item.get("state","OPEN"),"labels":labels,"comments":item.get("comments",[])}}))' '{root}/issues/'"$key"'.json' "$number"
    else
      printf '{{"title":"Task","body":"Task body","state":"OPEN","labels":[],"comments":[]}}'
    fi
    ;;
  "issue list")
    if [ -f '{root}/issues/'"$key"'.json' ]; then
      cat '{root}/issues/'"$key"'.json'
    else
      printf '[]'
    fi
    ;;
  "api user")
    printf '{{"login":"owner"}}'
    ;;
  "api repos"*)
    case "$2" in
      */events*)
        owner=$(printf '%s' "$2" | cut -d/ -f2)
        printf '[[{{"event":"labeled","label":{{"name":"ready"}},"actor":{{"login":"%s"}}}},{{"event":"labeled","label":{{"name":"go"}},"actor":{{"login":"%s"}}}}]]' "$owner" "$owner"
        ;;
      */commits/*/check-runs*)
        if [ -f '{root}/base_checks.json' ]; then
          cat '{root}/base_checks.json'
        else
          printf '{{"check_runs":[]}}'
        fi
        ;;
    esac
    ;;
  "pr view")
    number="$3"
    view='{root}/pr_views/'"$key"'_'"$number"'.json'
    if [ -f "$view" ]; then
      cat "$view"
    elif [ -f '{root}/prs/'"$key"'.json' ]; then
      python3 -c 'import json,sys
data=json.load(open(sys.argv[1]))
items=data if isinstance(data,list) else []
item=next((i for i in items if str(i.get("number"))==sys.argv[2]),None)
if item is None:
    print(json.dumps({{"state":"CLOSED","number":int(sys.argv[2]),"url":"","body":"","headRefName":"","headRefOid":"","baseRefName":"main","title":""}}))
else:
    print(json.dumps({{"state":item.get("state","OPEN"),"number":item.get("number",int(sys.argv[2])),"url":item.get("url",""),"body":item.get("body",""),"headRefName":item.get("headRefName",""),"headRefOid":item.get("headRefOid",""),"baseRefName":item.get("baseRefName","main"),"title":item.get("title","")}}))' '{root}/prs/'"$key"'.json' "$number"
    else
      printf '{{"state":"CLOSED","number":%s,"url":"","body":"","headRefName":"","headRefOid":"","baseRefName":"main","title":""}}' "$number"
    fi
    ;;
  "pr list")
    if [ -f '{root}/prs/'"$key"'.json' ]; then
      cat '{root}/prs/'"$key"'.json'
    else
      printf '[]'
    fi
    ;;
  "pr checks")
    if [ -f '{root}/pr_checks_'"$3"'.json' ]; then
      cat '{root}/pr_checks_'"$3"'.json'
    else
      printf '[]'
    fi
    ;;
  "issue edit")
    if [ -f '{root}/label_failures' ]; then
      n=$(cat '{root}/label_failures')
      case "$n" in
        ''|*[!0-9]*) n=0 ;;
      esac
      if [ "$n" -gt 0 ]; then
        printf '%s' "$((n - 1))" > '{root}/label_failures'
        if [ -f '{root}/label_stderr' ]; then
          cat '{root}/label_stderr' >&2
        else
          printf 'label edit failed\n' >&2
        fi
        exit 1
      fi
    fi
    ;;
esac
exit 0
"#,
                gh_log = gh_log.display(),
                root = root.display(),
            );
            let git_script = format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{git_log}'
if [ "$1" = "worktree" ] && [ "$2" = "list" ]; then
  if [ -f '{root}/git_worktrees.txt' ]; then cat '{root}/git_worktrees.txt'; fi
  exit 0
fi
if [ "$1" = "for-each-ref" ]; then
  case "$3" in
    refs/heads/lumen/)
      if [ -f '{root}/git_local_branches.txt' ]; then cat '{root}/git_local_branches.txt'; fi
      ;;
    refs/remotes/origin/lumen/)
      if [ -f '{root}/git_remote_branches.txt' ]; then cat '{root}/git_remote_branches.txt'; fi
      ;;
  esac
  exit 0
fi
exit 0
"#,
                git_log = git_log.display(),
                root = root.display(),
            );
            let lumen_bin = bin_dir.join("lumen");
            let lumen_script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                lumen_log.display()
            );
            write_script(&bin_dir.join("gh"), &gh_script);
            write_script(&bin_dir.join("git"), &git_script);
            write_script(&lumen_bin, &lumen_script);

            let mut paths = vec![bin_dir.as_os_str().to_os_string()];
            if let Some(old) = &old_path {
                paths.extend(std::env::split_paths(old).map(|p| p.into_os_string()));
            }
            std::env::set_var("PATH", std::env::join_paths(paths).unwrap());

            Self {
                _guard: guard,
                _dir: dir,
                root,
                lumen_bin,
                old_path,
            }
        }

        fn ctx(&self) -> Ctx {
            Ctx::with_state_dir_and_bin(self.root.join("state"), &self.lumen_bin)
        }

        fn ctx_with_bin(&self, lumen_bin: PathBuf) -> Ctx {
            Ctx::with_state_dir_and_bin(self.root.join("state"), lumen_bin)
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
            let dir = self.root.join("issues");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{}.json", repo.replace('/', "_")));
            fs::write(path, format!("[{}]", entries.join(","))).unwrap();
        }

        fn write_issue_view(&self, repo: &str, number: i64, state: &str) {
            let dir = self.root.join("issue_views");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{}_{}.json", repo.replace('/', "_"), number));
            fs::write(
                path,
                format!(
                    r#"{{"title":"Issue {number}","body":"Issue body","state":"{state}","labels":[],"comments":[]}}"#
                ),
            )
            .unwrap();
        }

        fn write_prs(&self, repo: &str, prs: &[(i64, &str, &str)]) {
            let entries: Vec<String> = prs
                .iter()
                .map(|(number, body, branch)| {
                    format!(r#"{{"number":{number},"body":"{body}","headRefName":"{branch}"}}"#)
                })
                .collect();
            let dir = self.root.join("prs");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{}.json", repo.replace('/', "_")));
            fs::write(path, format!("[{}]", entries.join(","))).unwrap();
        }

        fn write_pr_checks(&self, pr_number: i64, checks: &str) {
            fs::write(
                self.root.join(format!("pr_checks_{pr_number}.json")),
                checks,
            )
            .unwrap();
        }

        fn write_base_checks(&self, checks: &str) {
            fs::write(self.root.join("base_checks.json"), checks).unwrap();
        }

        fn set_label_failures(&self, failures: u32, stderr: &str) {
            fs::write(self.root.join("label_failures"), failures.to_string()).unwrap();
            fs::write(self.root.join("label_stderr"), stderr).unwrap();
        }

        fn gh_calls(&self) -> Vec<String> {
            read_lines(&self.root.join("gh.log"))
        }

        fn git_calls(&self) -> Vec<String> {
            read_lines(&self.root.join("git.log"))
        }

        fn lumen_calls(&self) -> Vec<String> {
            read_lines(&self.root.join("lumen.log"))
        }

        fn wait_for_lumen_calls(&self, expected: usize) -> Vec<String> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let calls = self.lumen_calls();
                if calls.len() >= expected || Instant::now() >= deadline {
                    return calls;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for FakeQueue {
        fn drop(&mut self) {
            match &self.old_path {
                Some(path) => std::env::set_var("PATH", path),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    fn write_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn read_lines(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn add_repo(store: &Store, name: &str, max_concurrent: i64, ready_label: Option<&str>) -> Repo {
        let mut repo = NewRepo::new(name, "main", "./validate");
        repo.max_concurrent = Some(max_concurrent);
        repo.ready_label = ready_label.map(str::to_owned);
        store.insert_repo(&repo).unwrap()
    }

    #[test]
    fn claims_issue_with_configured_ready_label_and_spawns_child() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 1, Some("go"));
        fake.write_issues("owner/a", &[(7, "Fix bug: crash!", "2024-01-01T00:00:00Z")]);

        let report = tick(&ctx).unwrap();

        assert_eq!(report.claimed.len(), 1);
        assert!(report.resumed.is_empty());
        let summary = &report.claimed[0];
        assert_eq!(summary.repo, "owner/a");
        assert_eq!(summary.issue, 7);
        assert_eq!(summary.branch, "lumen/issue-7-fix-bug-crash");
        let run = store.get_run(summary.run_id).unwrap().unwrap();
        assert_eq!(run.phase, "claim");
        assert_eq!(run.branch, "lumen/issue-7-fix-bug-crash");
        assert_eq!(run.repo, "owner/a");
        assert_eq!(run.issue, 7);
        assert!(run.lease_until > unix_now());

        let gh_calls = fake.gh_calls();
        assert!(gh_calls.iter().any(|call| call.contains("issue list")
            && call.contains("--label go")
            && call.contains("--repo owner/a")));
        assert!(gh_calls.iter().any(|call| {
            call == "issue edit 7 --add-label working --remove-label go,blocked,review,fixing,ci-pending --repo owner/a"
        }));

        let lumen_calls = fake.wait_for_lumen_calls(1);
        assert_eq!(lumen_calls, vec![format!("run-issue {}", summary.run_id)]);
    }

    #[test]
    fn ready_issue_with_blocked_run_and_no_pr_is_cleared_when_slots_full() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 1, None);
        let now = unix_now();
        let active = store
            .insert_run("owner/a", 2, "lumen/issue-2-active", now + 300, now)
            .unwrap();
        let blocked = store
            .insert_run("owner/a", 1, "lumen/issue-1-blocked", now - 10, now - 20)
            .unwrap();
        store.block_run(blocked, "needs a decision").unwrap();
        fake.write_issues("owner/a", &[(1, "Queued issue", "2024-01-01T00:00:00Z")]);

        let report = tick(&ctx).unwrap();

        assert!(report.claimed.is_empty());
        assert_eq!(store.get_run(blocked).unwrap().unwrap().phase, PHASE_DONE);
        assert!(store.active_run("owner/a", 2).unwrap().is_some());
        assert_eq!(store.get_run(active).unwrap().unwrap().phase, "claim");
    }

    #[test]
    fn claims_oldest_ready_issue_across_repositories() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 2, None);
        add_repo(&store, "owner/b", 2, None);
        store
            .set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "2")
            .unwrap();
        fake.write_issues(
            "owner/a",
            &[
                (9, "Later same day", "2024-01-02T00:00:00Z"),
                (3, "Earlier same day", "2024-01-02T00:00:00Z"),
                (1, "Newest", "2024-01-03T00:00:00Z"),
            ],
        );
        fake.write_issues("owner/b", &[(2, "Oldest", "2024-01-01T00:00:00Z")]);

        let report = tick(&ctx).unwrap();

        let claimed: Vec<(String, i64)> = report
            .claimed
            .iter()
            .map(|run| (run.repo.clone(), run.issue))
            .collect();
        assert_eq!(
            claimed,
            vec![("owner/b".to_string(), 2), ("owner/a".to_string(), 3),]
        );
        assert_eq!(fake.wait_for_lumen_calls(2).len(), 2);
    }

    #[test]
    fn global_limit_caps_claims_and_slot_frees_for_next_issue() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 2, None);
        add_repo(&store, "owner/b", 1, None);
        store
            .set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "2")
            .unwrap();
        fake.write_issues(
            "owner/a",
            &[
                (1, "A one", "2024-01-01T00:00:00Z"),
                (2, "A two", "2024-01-02T00:00:00Z"),
                (3, "A three", "2024-01-03T00:00:00Z"),
            ],
        );
        fake.write_issues("owner/b", &[(1, "B one", "2024-01-04T00:00:00Z")]);

        let first = tick(&ctx).unwrap();
        assert_eq!(first.claimed.len(), 2);
        assert_eq!(store.active_run_count().unwrap(), 2);
        assert_eq!(store.active_run_count_for_repo("owner/a").unwrap(), 2);
        assert_eq!(fake.wait_for_lumen_calls(2).len(), 2);

        fake.write_issues("owner/a", &[(3, "A three", "2024-01-03T00:00:00Z")]);
        let first_a = first
            .claimed
            .iter()
            .find(|run| run.repo == "owner/a")
            .unwrap();
        store.finish_run(first_a.run_id).unwrap();

        let second = tick(&ctx).unwrap();
        assert_eq!(second.claimed.len(), 1);
        assert_eq!(second.claimed[0].repo, "owner/a");
        assert_eq!(second.claimed[0].issue, 3);
        assert_eq!(store.active_run_count().unwrap(), 2);
        assert_eq!(fake.wait_for_lumen_calls(3).len(), 3);

        let other_a = first
            .claimed
            .iter()
            .find(|run| run.repo == "owner/a" && run.issue == 2)
            .unwrap();
        store.finish_run(other_a.run_id).unwrap();
        let third = tick(&ctx).unwrap();
        assert_eq!(third.claimed.len(), 1);
        assert_eq!(third.claimed[0].repo, "owner/b");
        assert_eq!(third.claimed[0].issue, 1);
        assert_eq!(fake.wait_for_lumen_calls(4).len(), 4);
    }

    #[test]
    fn repo_limit_starts_three_issues_together_and_fourth_waits_for_slot() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 2, None);
        add_repo(&store, "owner/b", 1, None);
        store
            .set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "3")
            .unwrap();
        fake.write_issues(
            "owner/a",
            &[
                (1, "A one", "2024-01-01T00:00:00Z"),
                (2, "A two", "2024-01-02T00:00:00Z"),
                (3, "A three", "2024-01-03T00:00:00Z"),
            ],
        );
        fake.write_issues("owner/b", &[(1, "B one", "2024-01-04T00:00:00Z")]);

        let first = tick(&ctx).unwrap();
        let claimed: Vec<(String, i64)> = first
            .claimed
            .iter()
            .map(|run| (run.repo.clone(), run.issue))
            .collect();
        assert_eq!(
            claimed,
            vec![
                ("owner/a".to_string(), 1),
                ("owner/a".to_string(), 2),
                ("owner/b".to_string(), 1),
            ]
        );
        assert_eq!(store.active_run_count_for_repo("owner/a").unwrap(), 2);
        assert_eq!(store.active_run_count_for_repo("owner/b").unwrap(), 1);
        assert_eq!(fake.wait_for_lumen_calls(3).len(), 3);

        let a_one = first
            .claimed
            .iter()
            .find(|run| run.repo == "owner/a" && run.issue == 1)
            .unwrap();
        store.finish_run(a_one.run_id).unwrap();
        fake.write_issues("owner/a", &[(3, "A three", "2024-01-03T00:00:00Z")]);

        let second = tick(&ctx).unwrap();
        assert_eq!(second.claimed.len(), 1);
        assert_eq!(second.claimed[0].repo, "owner/a");
        assert_eq!(second.claimed[0].issue, 3);
        assert_eq!(fake.wait_for_lumen_calls(4).len(), 4);
    }

    #[test]
    fn lowered_limits_do_not_kill_active_runs_or_claim_new_work() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 2, None);
        store
            .set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "3")
            .unwrap();
        let now = unix_now();
        let first = store
            .insert_run("owner/a", 10, "lumen/issue-10-one", now + 300, now)
            .unwrap();
        let second = store
            .insert_run("owner/a", 11, "lumen/issue-11-two", now + 300, now)
            .unwrap();
        store.set_run_phase(first, PHASE_PREPARE).unwrap();
        store.set_run_phase(second, PHASE_REVIEW).unwrap();
        store.set_repo_max_concurrent("owner/a", 1).unwrap();
        store
            .set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "1")
            .unwrap();
        fake.write_issues("owner/a", &[(12, "New work", "2024-01-01T00:00:00Z")]);

        let report = tick(&ctx).unwrap();

        assert!(report.claimed.is_empty());
        assert!(report.resumed.is_empty());
        assert_eq!(store.active_run_count().unwrap(), 2);
        assert_eq!(store.get_run(first).unwrap().unwrap().phase, PHASE_PREPARE);
        assert_eq!(store.get_run(second).unwrap().unwrap().phase, PHASE_REVIEW);
        assert!(fake.lumen_calls().is_empty());
        assert!(!fake
            .gh_calls()
            .iter()
            .any(|call| call.starts_with("issue edit")));
    }

    #[test]
    fn racing_ticks_never_exceed_global_or_repo_limits() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 2, None);
        add_repo(&store, "owner/b", 1, None);
        store
            .set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "2")
            .unwrap();
        fake.write_issues(
            "owner/a",
            &[
                (1, "A one", "2024-01-01T00:00:00Z"),
                (2, "A two", "2024-01-02T00:00:00Z"),
                (3, "A three", "2024-01-03T00:00:00Z"),
            ],
        );
        fake.write_issues("owner/b", &[(1, "B one", "2024-01-04T00:00:00Z")]);
        let barrier = Barrier::new(2);
        let reports: Vec<TickReport> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let barrier = &barrier;
                    let ctx = &ctx;
                    scope.spawn(move || {
                        barrier.wait();
                        tick(ctx).unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });

        let claimed_total: usize = reports.iter().map(|r| r.claimed.len()).sum();
        assert_eq!(claimed_total, 2);
        assert_eq!(store.active_run_count().unwrap(), 2);
        assert!(store.active_run_count_for_repo("owner/a").unwrap() <= 2);
        assert!(store.active_run_count_for_repo("owner/b").unwrap() <= 1);
        assert_eq!(fake.wait_for_lumen_calls(2).len(), 2);
        let mut identities: Vec<(String, i64)> = reports
            .iter()
            .flat_map(|report| &report.claimed)
            .map(|run| (run.repo.clone(), run.issue))
            .collect();
        identities.sort();
        identities.dedup();
        assert_eq!(identities.len(), 2);
    }

    #[test]
    fn scheduler_lock_makes_second_tick_exit_without_work() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 2, None);
        fake.write_issues("owner/a", &[(1, "Work", "2024-01-01T00:00:00Z")]);
        let now = unix_now();
        let stale = store
            .insert_run("owner/a", 9, "lumen/issue-9-stale", now - 10, now - 20)
            .unwrap();
        store.set_run_phase(stale, PHASE_PREPARE).unwrap();

        ctx.ensure_state_dir().unwrap();
        ensure_private_dir(&ctx.locks_dir()).unwrap();
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(ctx.scheduler_lock_path())
            .unwrap();
        lock_file.try_lock().unwrap();

        let report = tick(&ctx).unwrap();

        assert_eq!(report, TickReport::default());
        assert!(fake.gh_calls().is_empty());
        assert!(fake.git_calls().is_empty());
        assert!(fake.lumen_calls().is_empty());
        assert_eq!(store.get_run(stale).unwrap().unwrap().lease_until, now - 10);

        drop(lock_file);
        let report = tick(&ctx).unwrap();
        assert_eq!(report.resumed.len(), 1);
        assert_eq!(report.resumed[0].run_id, stale);
        assert_eq!(fake.wait_for_lumen_calls(1).len(), 1);
    }

    #[test]
    fn paused_sentinel_skips_claims_resume_and_prune() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 2, None);
        fake.write_issues("owner/a", &[(1, "Ready", "2024-01-01T00:00:00Z")]);
        fs::create_dir_all(ctx.repo_dir("owner/a").unwrap()).unwrap();
        fs::create_dir_all(ctx.worktrees_dir()).unwrap();
        let now = unix_now();
        let stale = store
            .insert_run("owner/a", 8, "lumen/issue-8-stale", now - 5, now - 20)
            .unwrap();
        store.set_run_phase(stale, PHASE_PREPARE).unwrap();
        fs::write(ctx.paused_path(), "main is red\nsecond line ignored\n").unwrap();

        let report = tick(&ctx).unwrap();

        assert_eq!(report, TickReport::default());
        assert!(fake.gh_calls().is_empty());
        assert!(fake.git_calls().is_empty());
        assert!(fake.lumen_calls().is_empty());
        assert_eq!(store.get_run(stale).unwrap().unwrap().lease_until, now - 5);

        fs::remove_file(ctx.paused_path()).unwrap();
        let report = tick(&ctx).unwrap();
        assert_eq!(report.resumed.len(), 1);
        assert_eq!(report.resumed[0].run_id, stale);
        assert_eq!(fake.wait_for_lumen_calls(1).len(), 1);
    }

    #[test]
    fn stale_lease_resumes_same_run_once_and_extends_lease() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 2, None);
        let before = unix_now();
        let first = store
            .insert_run("owner/a", 3, "lumen/issue-3-first", before - 1, before - 20)
            .unwrap();
        let second = store
            .insert_run("owner/a", 4, "lumen/issue-4-second", before, before - 20)
            .unwrap();
        store.set_run_phase(first, PHASE_PREPARE).unwrap();
        store.set_run_phase(second, PHASE_REVIEW).unwrap();

        let report = tick(&ctx).unwrap();
        let after = unix_now();

        assert_eq!(
            report
                .resumed
                .iter()
                .map(|run| run.run_id)
                .collect::<Vec<_>>(),
            vec![first, second]
        );
        for run_id in [first, second] {
            let run = store.get_run(run_id).unwrap().unwrap();
            assert!(run.lease_until >= before + LEASE_SECS);
            assert!(run.lease_until <= after + LEASE_SECS);
        }
        assert_eq!(fake.wait_for_lumen_calls(2).len(), 2);

        let second_report = tick(&ctx).unwrap();
        assert!(second_report.resumed.is_empty());
        thread::sleep(Duration::from_millis(100));
        assert_eq!(fake.lumen_calls().len(), 2);
    }

    #[test]
    fn blocked_issue_with_lumen_pr_claims_pr_branch_and_other_prs_are_skipped() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 5, None);
        store
            .set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "5")
            .unwrap();
        let now = unix_now();
        let blocked = store
            .insert_run("owner/a", 1, "lumen/issue-1-first", now - 10, now - 20)
            .unwrap();
        store.set_run_pr_number(blocked, 11).unwrap();
        store.block_run(blocked, "needs a decision").unwrap();
        let done = store
            .insert_run("owner/a", 3, "lumen/issue-3-done", now - 10, now - 20)
            .unwrap();
        store.finish_run(done).unwrap();
        fake.write_issues(
            "owner/a",
            &[
                (1, "Blocked issue", "2024-01-01T00:00:00Z"),
                (2, "Foreign PR issue", "2024-01-02T00:00:00Z"),
                (3, "Done issue", "2024-01-03T00:00:00Z"),
            ],
        );
        fake.write_prs(
            "owner/a",
            &[
                (11, "Fixes #1", "lumen/issue-1-original-pr"),
                (12, "Fixes #2", "feature/not-lumen"),
                (13, "Fixes #3", "lumen/issue-3-old-pr"),
            ],
        );

        let report = tick(&ctx).unwrap();

        assert_eq!(report.claimed.len(), 1);
        let summary = &report.claimed[0];
        assert_eq!(summary.issue, 1);
        assert_eq!(summary.branch, "lumen/issue-1-original-pr");
        let active = store.active_run("owner/a", 1).unwrap().unwrap();
        assert_eq!(active.branch, "lumen/issue-1-original-pr");
        assert_eq!(store.get_run(blocked).unwrap().unwrap().phase, PHASE_DONE);
        assert!(store.active_run("owner/a", 2).unwrap().is_none());
        assert!(store.active_run("owner/a", 3).unwrap().is_none());
        assert_eq!(store.get_run(done).unwrap().unwrap().phase, PHASE_DONE);
        let edits: Vec<String> = fake
            .gh_calls()
            .into_iter()
            .filter(|call| call.starts_with("issue edit"))
            .collect();
        assert_eq!(edits.len(), 1);
        assert!(edits[0].starts_with("issue edit 1 "));
        assert_eq!(fake.wait_for_lumen_calls(1).len(), 1);
    }

    #[test]
    fn label_edit_failure_rolls_back_claim_row_and_leaves_issue_ready() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 1, None);
        fake.write_issues("owner/a", &[(1, "Task", "2024-01-01T00:00:00Z")]);
        fake.set_label_failures(999, "rate limit exceeded\n");

        let report = tick(&ctx).unwrap();

        assert!(report.claimed.is_empty());
        assert!(store.active_run("owner/a", 1).unwrap().is_none());
        assert!(store.latest_run("owner/a", 1).unwrap().is_none());
        assert!(fake.lumen_calls().is_empty());
        let edits: Vec<String> = fake
            .gh_calls()
            .into_iter()
            .filter(|call| call.starts_with("issue edit"))
            .collect();
        assert_eq!(edits.len(), 1 + TRANSIENT_RETRIES as usize);

        fake.set_label_failures(0, "");
        let report = tick(&ctx).unwrap();
        assert_eq!(report.claimed.len(), 1);
        assert_eq!(report.claimed[0].issue, 1);
        assert_eq!(fake.wait_for_lumen_calls(1).len(), 1);
    }

    #[test]
    fn transient_label_failure_retries_then_succeeds() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 1, None);
        fake.write_issues("owner/a", &[(1, "Task", "2024-01-01T00:00:00Z")]);
        fake.set_label_failures(2, "temporary failure\n");

        let report = tick(&ctx).unwrap();

        assert_eq!(report.claimed.len(), 1);
        assert!(store.active_run("owner/a", 1).unwrap().is_some());
        let edits: Vec<String> = fake
            .gh_calls()
            .into_iter()
            .filter(|call| call.starts_with("issue edit"))
            .collect();
        assert_eq!(edits.len(), 3);
        assert_eq!(fake.wait_for_lumen_calls(1).len(), 1);
    }

    #[test]
    fn stale_resume_spawn_failure_sets_lease_now_and_next_tick_retries() {
        let fake = FakeQueue::new();
        let good_ctx = fake.ctx();
        let missing_ctx = fake.ctx_with_bin(fake.root.join("missing-lumen"));
        let store = Store::open(&good_ctx).unwrap();
        add_repo(&store, "owner/a", 1, None);
        let now = unix_now();
        let stale = store
            .insert_run("owner/a", 5, "lumen/issue-5-stale", now - 10, now - 20)
            .unwrap();
        store.set_run_phase(stale, PHASE_PREPARE).unwrap();

        let report = tick(&missing_ctx).unwrap();
        assert!(report.resumed.is_empty());
        let run = store.get_run(stale).unwrap().unwrap();
        assert!(run.lease_until >= now && run.lease_until <= unix_now());
        assert!(fake.lumen_calls().is_empty());

        let report = tick(&good_ctx).unwrap();
        assert_eq!(report.resumed.len(), 1);
        assert_eq!(report.resumed[0].run_id, stale);
        assert_eq!(fake.wait_for_lumen_calls(1).len(), 1);
        assert_eq!(fake.lumen_calls(), vec![format!("run-issue {stale}")]);
    }

    #[test]
    fn claim_spawn_failure_sets_lease_now_and_next_tick_resumes_same_run() {
        let fake = FakeQueue::new();
        let good_ctx = fake.ctx();
        let missing_ctx = fake.ctx_with_bin(fake.root.join("missing-lumen"));
        let store = Store::open(&good_ctx).unwrap();
        add_repo(&store, "owner/a", 1, None);
        fake.write_issues("owner/a", &[(6, "Task", "2024-01-01T00:00:00Z")]);
        let before = unix_now();

        let report = tick(&missing_ctx).unwrap();
        assert_eq!(report.claimed.len(), 1);
        let run = store.active_run("owner/a", 6).unwrap().unwrap();
        assert!(run.lease_until >= before && run.lease_until <= unix_now());
        assert!(fake.lumen_calls().is_empty());

        let report = tick(&good_ctx).unwrap();
        assert_eq!(report.claimed.len(), 0);
        assert_eq!(report.resumed.len(), 1);
        assert_eq!(report.resumed[0].run_id, run.id);
        let latest = store.latest_run("owner/a", 6).unwrap().unwrap();
        assert_eq!(latest.id, run.id);
        assert_eq!(fake.wait_for_lumen_calls(1).len(), 1);
        assert_eq!(fake.lumen_calls(), vec![format!("run-issue {}", run.id)]);
    }

    #[test]
    fn prune_keeps_active_and_blocked_runs_and_removes_stale_work() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 1, None);
        let now = unix_now();
        let active = store
            .insert_run("owner/a", 1, "lumen/issue-1-active", now + 300, now)
            .unwrap();
        store.set_run_phase(active, PHASE_PREPARE).unwrap();
        let blocked = store
            .insert_run("owner/a", 2, "lumen/issue-2-blocked", now + 300, now)
            .unwrap();
        store.block_run(blocked, "needs a decision").unwrap();
        let done = store
            .insert_run("owner/a", 3, "lumen/issue-3-done", now + 300, now)
            .unwrap();
        store.finish_run(done).unwrap();

        let clone = ctx.repo_dir("owner/a").unwrap();
        fs::create_dir_all(&clone).unwrap();
        let active_path = ctx.worktree_path("owner/a", 1, active).unwrap();
        let blocked_path = ctx.worktree_path("owner/a", 2, blocked).unwrap();
        let done_path = ctx.worktree_path("owner/a", 3, done).unwrap();
        let stale_path = ctx.worktree_path("owner/a", 4, 99).unwrap();
        let active_merge = crate::merge::merge_worktree_path(&ctx, "owner/a", active).unwrap();
        let stale_merge = crate::merge::merge_worktree_path(&ctx, "owner/a", 99).unwrap();
        let outside_path = fake.root.join("outside");
        for path in [
            &active_path,
            &blocked_path,
            &done_path,
            &stale_path,
            &active_merge,
            &stale_merge,
            &outside_path,
        ] {
            fs::create_dir_all(path).unwrap();
        }
        let worktrees = format!(
            "worktree {}\nHEAD 111\nbranch refs/heads/main\n\n\
             worktree {}\nHEAD 222\nbranch refs/heads/lumen/issue-1-active\n\n\
             worktree {}\nHEAD 333\nbranch refs/heads/lumen/issue-2-blocked\n\n\
             worktree {}\nHEAD 444\nbranch refs/heads/lumen/issue-3-done\n\n\
             worktree {}\nHEAD 555\nbranch refs/heads/lumen/issue-4-stale\n\n\
             worktree {}\nHEAD 777\nbranch refs/heads/lumen/issue-1-merge\n\n\
             worktree {}\nHEAD 888\nbranch refs/heads/lumen/issue-6-merge\n\n\
             worktree {}\nHEAD 666\nbranch refs/heads/lumen/issue-5-outside\n",
            clone.display(),
            active_path.display(),
            blocked_path.display(),
            done_path.display(),
            stale_path.display(),
            active_merge.display(),
            stale_merge.display(),
            outside_path.display(),
        );
        fs::write(fake.root.join("git_worktrees.txt"), worktrees).unwrap();
        let branches = "lumen/issue-1-active\nlumen/issue-2-blocked\nlumen/issue-3-done\nlumen/issue-4-stale\nmain\n";
        let remote = "origin/lumen/issue-1-active\norigin/lumen/issue-2-blocked\norigin/lumen/issue-3-done\norigin/lumen/issue-4-stale\n";
        fs::write(fake.root.join("git_local_branches.txt"), branches).unwrap();
        fs::write(fake.root.join("git_remote_branches.txt"), remote).unwrap();

        tick(&ctx).unwrap();

        let calls = fake.git_calls();
        assert!(calls
            .iter()
            .any(|call| call == &format!("worktree remove --force {}", done_path.display())));
        assert!(calls
            .iter()
            .any(|call| call == &format!("worktree remove --force {}", stale_path.display())));
        assert!(!calls
            .iter()
            .any(|call| call.contains(&active_path.display().to_string())));
        assert!(!calls
            .iter()
            .any(|call| call.contains(&blocked_path.display().to_string())));
        assert!(calls
            .iter()
            .any(|call| call == &format!("worktree remove --force {}", stale_merge.display())));
        assert!(!calls
            .iter()
            .any(|call| call.contains(&active_merge.display().to_string())));
        assert!(!calls
            .iter()
            .any(|call| call.contains(&outside_path.display().to_string())));
        assert!(calls
            .iter()
            .any(|call| call == "branch -D lumen/issue-3-done"));
        assert!(calls
            .iter()
            .any(|call| call == "branch -D lumen/issue-4-stale"));
        assert!(!calls
            .iter()
            .any(|call| call.contains("lumen/issue-1-active")));
        assert!(!calls
            .iter()
            .any(|call| call.contains("lumen/issue-2-blocked")));
        assert!(calls
            .iter()
            .any(|call| call == "push origin --delete lumen/issue-3-done"));
        assert!(calls
            .iter()
            .any(|call| call == "push origin --delete lumen/issue-4-stale"));
        assert_eq!(store.get_run(active).unwrap().unwrap().phase, PHASE_PREPARE);
        assert_eq!(
            store.get_run(blocked).unwrap().unwrap().phase,
            PHASE_BLOCKED
        );
    }

    #[test]
    fn paused_queue_auto_unpauses_when_recorded_base_checks_pass() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 2, None);
        fake.write_issues("owner/a", &[(1, "Ready", "2024-01-01T00:00:00Z")]);
        fs::write(
            ctx.paused_path(),
            "timestamp: 10\nrepo: owner/a\npr: 5\nmerge_commit: merge123\nfailing_checks: ci\n",
        )
        .unwrap();
        fake.write_base_checks(
            r#"{"check_runs":[{"name":"ci","status":"in_progress","conclusion":null,"details_url":""}]}"#,
        );

        let report = tick(&ctx).unwrap();
        assert_eq!(report, TickReport::default());
        assert!(ctx.paused_path().exists());
        assert!(report.claimed.is_empty());

        fake.write_base_checks(
            r#"{"check_runs":[{"name":"ci","status":"completed","conclusion":"failure","details_url":""}]}"#,
        );
        let report = tick(&ctx).unwrap();
        assert_eq!(report, TickReport::default());
        assert!(ctx.paused_path().exists());

        fake.write_base_checks(
            r#"{"check_runs":[{"name":"ci","status":"completed","conclusion":"success","details_url":""}]}"#,
        );
        let report = tick(&ctx).unwrap();
        assert!(!ctx.paused_path().exists());
        assert_eq!(report.claimed.len(), 1);
        assert_eq!(report.claimed[0].issue, 1);
    }

    #[test]
    fn parked_ci_wait_run_frees_slot_and_resumes_before_new_claims() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 1, None);
        let now = unix_now();
        let parked = store
            .insert_run("owner/a", 1, "lumen/issue-1-parked", now + 300, now)
            .unwrap();
        store.set_run_phase(parked, PHASE_CI_WAIT).unwrap();
        store.set_run_pr_number(parked, 5).unwrap();
        fake.write_pr_checks(
            5,
            r#"[{"name":"build","state":"pending","bucket":"pending","link":""}]"#,
        );
        fake.write_issues("owner/a", &[(2, "Next issue", "2024-01-02T00:00:00Z")]);

        let first = tick(&ctx).unwrap();
        assert_eq!(store.get_run(parked).unwrap().unwrap().phase, PHASE_CI_WAIT);
        assert_eq!(first.resumed.len(), 0);
        assert_eq!(first.claimed.len(), 1);
        assert_eq!(first.claimed[0].issue, 2);
        assert_eq!(store.active_run_count().unwrap(), 1);
        let claimed_id = first.claimed[0].run_id;
        store.finish_run(claimed_id).unwrap();

        fake.write_pr_checks(
            5,
            r#"[{"name":"build","state":"success","bucket":"pass","link":""}]"#,
        );
        fake.write_issues("owner/a", &[(3, "Third issue", "2024-01-03T00:00:00Z")]);
        let second = tick(&ctx).unwrap();
        assert_eq!(second.resumed.len(), 1);
        assert_eq!(second.resumed[0].run_id, parked);
        assert_eq!(store.get_run(parked).unwrap().unwrap().phase, PHASE_MERGE);
        assert!(second.claimed.is_empty());
        assert!(store.active_run("owner/a", 3).unwrap().is_none());
        assert!(fake.gh_calls().iter().any(|call| {
            call == "issue edit 1 --add-label review --remove-label ci-pending --repo owner/a"
        }));
    }
    #[test]
    fn deferred_ready_merge_reserves_slot_before_new_claims() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        let repo = add_repo(&store, "owner/a", 1, None);
        store
            .set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "2")
            .unwrap();
        let now = unix_now();
        let active = store
            .insert_run("owner/a", 10, "lumen/issue-10-active", now + 300, now)
            .unwrap();
        let parked = store
            .insert_run("owner/a", 1, "lumen/issue-1-parked", now + 300, now)
            .unwrap();
        store.set_run_phase(parked, PHASE_CI_WAIT).unwrap();
        store.set_run_pr_number(parked, 5).unwrap();
        fake.write_pr_checks(
            5,
            r#"[{"name":"build","state":"success","bucket":"pass","link":""}]"#,
        );
        fake.write_issues("owner/a", &[(2, "Next issue", "2024-01-02T00:00:00Z")]);

        let repos = vec![repo];
        let mut report = TickReport::default();
        let deferred = resume_parked_runs(&ctx, &store, &repos, now, &mut report).unwrap();
        assert_eq!(store.get_run(parked).unwrap().unwrap().phase, PHASE_CI_WAIT);
        assert_eq!(deferred.global, 1);
        assert_eq!(deferred.for_repo("owner/a"), 1);
        assert!(report.resumed.is_empty());

        store.finish_run(active).unwrap();
        let interrupted = InterruptFlag::register();
        claim_ready_issues(
            &ctx,
            &store,
            &repos,
            now,
            &mut report,
            &deferred,
            &interrupted,
        )
        .unwrap();
        assert!(report.claimed.is_empty());
        assert!(store.active_run("owner/a", 2).unwrap().is_none());
        assert!(fake.lumen_calls().is_empty());
    }

    #[test]
    fn closed_issue_before_pr_phase_releases_slot_without_spawning_run() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 1, None);
        let now = unix_now();
        let stale = store
            .insert_run("owner/a", 1, "lumen/issue-1-work", now - 10, now - 20)
            .unwrap();
        store.set_run_phase(stale, PHASE_IMPLEMENT).unwrap();
        fake.write_issue_view("owner/a", 1, "CLOSED");

        let report = tick(&ctx).unwrap();

        assert!(report.resumed.is_empty());
        assert!(report.claimed.is_empty());
        assert_eq!(store.get_run(stale).unwrap().unwrap().phase, PHASE_DONE);
        assert_eq!(store.active_run_count().unwrap(), 0);
        assert!(fake.lumen_calls().is_empty());
        assert!(!fake
            .gh_calls()
            .iter()
            .any(|call| call.contains("pr create")));
    }

    #[test]
    fn tick_does_not_respawn_run_after_phase_error() {
        let fake = FakeQueue::new();
        let ctx = fake.ctx();
        let store = Store::open(&ctx).unwrap();
        add_repo(&store, "owner/a", 1, None);
        let now = unix_now();
        let stale = store
            .insert_run("owner/a", 1, "lumen/issue-1-work", now - 10, now - 20)
            .unwrap();
        store.set_run_phase(stale, PHASE_PR).unwrap();
        store
            .block_run(stale, "PR body contains placeholder text 'todo'")
            .unwrap();

        let report = tick(&ctx).unwrap();

        assert!(report.resumed.is_empty());
        assert!(fake.lumen_calls().is_empty());
        assert_eq!(store.active_run_count().unwrap(), 0);
        let run = store.get_run(stale).unwrap().unwrap();
        assert_eq!(run.phase, PHASE_BLOCKED);
        assert!(run
            .blocked_reason
            .as_deref()
            .unwrap()
            .contains("placeholder"));
    }
}
