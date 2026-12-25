use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::error::LumenError;

#[allow(dead_code)]
pub const POLL_INTERVAL_SECS: u64 = 60;
pub const CHECK_POLL_SECS: u64 = 10;
pub const LEASE_SECS: i64 = 300;
pub const HEARTBEAT_SECS: u64 = 30;
pub const CHILD_TIMEOUT_SECS: u64 = 3600;
pub const REVIEW_ROUNDS: u32 = 3;
pub const TRANSIENT_RETRIES: u32 = 3;

pub const DEFAULT_GLOBAL_MAX_CONCURRENT: u32 = 1;
pub const DEFAULT_REPO_MAX_CONCURRENT: u32 = 1;
pub const DEFAULT_MAX_AUTO_DIFF_LINES: u32 = 400;
pub const DEFAULT_AGENT_COMMAND: &str = "pi";

pub const LABEL_READY: &str = "ready";
pub const LABEL_WORKING: &str = "working";
pub const LABEL_REVIEW: &str = "review";
pub const LABEL_FIXING: &str = "fixing";
pub const LABEL_CI_PENDING: &str = "ci-pending";
pub const LABEL_BLOCKED: &str = "blocked";
pub const LABEL_HUMAN_REVIEW: &str = "human-review";
pub const LABEL_SECURITY: &str = "security";

pub const SETTING_GLOBAL_MAX_CONCURRENT: &str = "global_max_concurrent";

pub const PHASE_CLAIM: &str = "claim";
pub const PHASE_PREPARE: &str = "prepare";
pub const PHASE_IMPLEMENT: &str = "implement";
pub const PHASE_PR: &str = "pr";
pub const PHASE_REVIEW: &str = "review";
pub const PHASE_FIX: &str = "fix";
pub const PHASE_MERGE: &str = "merge";
pub const PHASE_CI_WAIT: &str = "ci_wait";
pub const PHASE_DONE: &str = "done";
pub const PHASE_BLOCKED: &str = "blocked";

#[cfg(test)]
pub const ACTIVE_PHASES: [&str; 7] = [
    PHASE_CLAIM,
    PHASE_PREPARE,
    PHASE_IMPLEMENT,
    PHASE_PR,
    PHASE_REVIEW,
    PHASE_FIX,
    PHASE_MERGE,
];

pub const COMMENT_MARKER_PREFIX: &str = "<!-- lumen:";

pub fn is_active_phase(phase: &str) -> bool {
    !matches!(phase, PHASE_DONE | PHASE_BLOCKED | PHASE_CI_WAIT)
}

pub fn valid_phases() -> &'static [&'static str] {
    &[
        PHASE_CLAIM,
        PHASE_PREPARE,
        PHASE_IMPLEMENT,
        PHASE_PR,
        PHASE_REVIEW,
        PHASE_FIX,
        PHASE_MERGE,
        PHASE_CI_WAIT,
        PHASE_DONE,
        PHASE_BLOCKED,
    ]
}

#[derive(Debug, Clone)]
pub struct Ctx {
    pub state_dir: PathBuf,
    pub lumen_bin: PathBuf,
}

impl Ctx {
    pub fn from_env() -> Self {
        let state_dir = match std::env::var("LUMEN_STATE_DIR") {
            Ok(v) if !v.is_empty() => PathBuf::from(v),
            _ => match std::env::var("XDG_STATE_HOME") {
                Ok(v) if !v.is_empty() => PathBuf::from(v).join("lumen"),
                _ => {
                    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                    PathBuf::from(home).join(".local/state/lumen")
                }
            },
        };
        let lumen_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lumen"));
        Self {
            state_dir,
            lumen_bin,
        }
    }

    #[cfg(test)]
    pub fn with_state_dir(state_dir: impl Into<PathBuf>) -> Self {
        let lumen_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lumen"));
        Self {
            state_dir: state_dir.into(),
            lumen_bin,
        }
    }

    #[cfg(test)]
    pub fn with_state_dir_and_bin(
        state_dir: impl Into<PathBuf>,
        lumen_bin: impl Into<PathBuf>,
    ) -> Self {
        Self {
            state_dir: state_dir.into(),
            lumen_bin: lumen_bin.into(),
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.state_dir.join("lumen.db")
    }
    pub fn state_log_path(&self) -> PathBuf {
        self.state_dir.join("state.log")
    }
    pub fn paused_path(&self) -> PathBuf {
        self.state_dir.join("queue.paused")
    }
    pub fn runs_dir(&self) -> PathBuf {
        self.state_dir.join("runs")
    }
    pub fn run_dir(&self, run_id: i64) -> PathBuf {
        self.runs_dir().join(run_id.to_string())
    }
    pub fn plan_path(&self, run_id: i64) -> PathBuf {
        self.run_dir(run_id).join("plan.md")
    }
    pub fn log_path(&self, run_id: i64) -> PathBuf {
        self.run_dir(run_id).join("run.log")
    }
    pub fn session_dir(&self, run_id: i64) -> PathBuf {
        self.run_dir(run_id).join("session")
    }
    pub fn socket_path(&self, run_id: i64) -> PathBuf {
        self.run_dir(run_id).join("agent.sock")
    }
    pub fn pid_path(&self, run_id: i64) -> PathBuf {
        self.run_dir(run_id).join("run.pid")
    }
    pub fn worktrees_dir(&self) -> PathBuf {
        self.state_dir.join("worktrees")
    }
    pub fn locks_dir(&self) -> PathBuf {
        self.state_dir.join("locks")
    }
    pub fn scheduler_lock_path(&self) -> PathBuf {
        self.locks_dir().join("scheduler.lock")
    }

    pub fn repo_dir(&self, repo: &str) -> Result<PathBuf, LumenError> {
        let (owner, name) = parse_repo_name(repo)?;
        Ok(self.state_dir.join("repos").join(owner).join(name))
    }

    pub fn worktree_path(
        &self,
        repo: &str,
        issue: i64,
        run_id: i64,
    ) -> Result<PathBuf, LumenError> {
        let (owner, name) = parse_repo_name(repo)?;
        Ok(self
            .worktrees_dir()
            .join(format!("{owner}__{name}-{issue}-{run_id}")))
    }

    pub fn merge_lock_path(&self, repo: &str) -> Result<PathBuf, LumenError> {
        let (owner, name) = parse_repo_name(repo)?;
        Ok(self.locks_dir().join(format!("merge-{owner}__{name}.lock")))
    }

    pub fn ensure_state_dir(&self) -> Result<(), LumenError> {
        ensure_private_dir(&self.state_dir)
    }

    pub fn ensure_run_dir(&self, run_id: i64) -> Result<(), LumenError> {
        self.ensure_state_dir()?;
        ensure_private_dir(&self.runs_dir())?;
        ensure_private_dir(&self.run_dir(run_id))
    }
}

pub fn parse_repo_name(repo: &str) -> Result<(&str, &str), LumenError> {
    let mut parts = repo.split('/');
    let (owner, name) = match (parts.next(), parts.next(), parts.next()) {
        (Some(o), Some(n), None) if valid_name_part(o) && valid_name_part(n) => (o, n),
        _ => {
            return Err(LumenError::Usage(format!(
                "repository '{repo}' must have the form owner/name"
            )))
        }
    };
    Ok((owner, name))
}

#[cfg(test)]
pub fn valid_repo_name(repo: &str) -> bool {
    parse_repo_name(repo).is_ok()
}

fn valid_name_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && !part.contains(|c: char| c.is_whitespace() || c == ':' || c == '\\')
}

pub fn ensure_private_dir(path: &Path) -> Result<(), LumenError> {
    if !path.exists() {
        fs::create_dir_all(path).map_err(|e| io_error("create directory", path, e))?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|e| io_error("set directory permissions", path, e))
}

pub fn set_private_file_permissions(path: &Path) -> Result<(), LumenError> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| io_error("set file permissions", path, e))
}

fn io_error(action: &str, path: &Path, err: io::Error) -> LumenError {
    LumenError::Runtime(format!("could not {action} '{}': {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::LumenError;

    #[test]
    fn defaults_match_spec() {
        assert_eq!(POLL_INTERVAL_SECS, 60);
        assert_eq!(HEARTBEAT_SECS, 30);
        assert_eq!(LEASE_SECS, 300);
        assert_eq!(DEFAULT_GLOBAL_MAX_CONCURRENT, 1);
        assert_eq!(DEFAULT_AGENT_COMMAND, "pi");
    }

    #[test]
    fn review_label_is_fixed() {
        assert_eq!(LABEL_REVIEW, "review");
        assert_eq!(LABEL_FIXING, "fixing");
        assert_eq!(LABEL_CI_PENDING, "ci-pending");
    }

    #[test]
    fn active_phase_predicate() {
        for p in ACTIVE_PHASES {
            assert!(is_active_phase(p), "{p} must be active");
        }
        assert!(is_active_phase("legacy"));
        assert!(!is_active_phase("done"));
        assert!(!is_active_phase("blocked"));
        assert!(!is_active_phase("ci_wait"));
    }

    #[test]
    fn path_helpers_are_derived_from_state_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir_and_bin(tmp.path(), "/bin/true");
        assert_eq!(ctx.db_path(), tmp.path().join("lumen.db"));
        assert_eq!(ctx.state_log_path(), tmp.path().join("state.log"));
        assert_eq!(ctx.paused_path(), tmp.path().join("queue.paused"));
        assert_eq!(ctx.repo_dir("a/b").unwrap(), tmp.path().join("repos/a/b"));
        assert_eq!(ctx.run_dir(7), tmp.path().join("runs/7"));
        assert_eq!(ctx.plan_path(7), tmp.path().join("runs/7/plan.md"));
        assert_eq!(ctx.log_path(7), tmp.path().join("runs/7/run.log"));
        assert_eq!(ctx.session_dir(7), tmp.path().join("runs/7/session"));
        assert_eq!(ctx.socket_path(7), tmp.path().join("runs/7/agent.sock"));
        assert_eq!(ctx.pid_path(7), tmp.path().join("runs/7/run.pid"));
        assert_eq!(
            ctx.worktree_path("a/b", 2, 9).unwrap(),
            tmp.path().join("worktrees/a__b-2-9")
        );
        assert_eq!(
            ctx.scheduler_lock_path(),
            tmp.path().join("locks/scheduler.lock")
        );
        assert_eq!(
            ctx.merge_lock_path("a/b").unwrap(),
            tmp.path().join("locks/merge-a__b.lock")
        );
    }

    #[test]
    fn repo_name_validation() {
        assert!(valid_repo_name("owner/name"));
        for bad in [
            "owner", "owner/", "/name", "a/b/c", "a b/c", "a/..", "../x", "a\\b/c",
        ] {
            assert!(!valid_repo_name(bad), "{bad} should be invalid");
        }
        assert!(matches!(
            Ctx::with_state_dir("/tmp/x").repo_dir("bad"),
            Err(LumenError::Usage(_))
        ));
    }

    #[test]
    fn state_and_run_dirs_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        ctx.ensure_run_dir(3).unwrap();
        let mode = std::fs::metadata(ctx.run_dir(3))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        let mode = std::fs::metadata(tmp.path().join("state"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn error_exit_codes() {
        assert_eq!(LumenError::Usage("x".into()).exit_code(), 2);
        assert_eq!(LumenError::Runtime("x".into()).exit_code(), 1);
        assert_eq!(LumenError::Blocked("x".into()).exit_code(), 3);
        assert_eq!(LumenError::NotFound("x".into()).exit_code(), 4);
        let failed = LumenError::CommandFailed {
            program: "git".into(),
            args: vec!["fetch".into()],
            stdout: String::new(),
            stderr: "boom".into(),
            code: 128,
        };
        assert_eq!(failed.exit_code(), 1);
        assert!(failed.message().contains("git fetch"));
        assert!(failed.message().contains("128"));
    }
}
