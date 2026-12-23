use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::{parse_repo_name, Ctx};
use crate::error::{CommandOutput, LumenError};
use crate::store::Repo;

const GIT_PROGRAM: &str = "git";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub status: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffNumStat {
    pub path: String,
    pub added: u64,
    pub deleted: u64,
}

/// Runs git with separate argv entries and returns the raw output.
/// Non-zero exits are logged to stderr; callers use `git_ok` when success is required.
pub fn git(args: &[&str], cwd: &Path) -> Result<CommandOutput, LumenError> {
    run_git(args, cwd, None)
}

fn git_with_repo(args: &[&str], cwd: &Path, repo: &Repo) -> Result<CommandOutput, LumenError> {
    run_git(args, cwd, Some(repo))
}

fn run_git(args: &[&str], cwd: &Path, repo: Option<&Repo>) -> Result<CommandOutput, LumenError> {
    let mut command = Command::new(GIT_PROGRAM);
    command.args(args).current_dir(cwd);
    if let Some(repo) = repo {
        repo.apply_auth(&mut command);
    }
    let output = command.output().map_err(|e| {
        LumenError::Runtime(format!("could not run git in '{}': {e}", cwd.display()))
    })?;
    let out = CommandOutput {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        code: output.status.code().unwrap_or(-1),
    };
    if !out.success() {
        let argv = if args.is_empty() {
            GIT_PROGRAM.to_string()
        } else {
            format!("{GIT_PROGRAM} {}", args.join(" "))
        };
        eprintln!(
            "{argv} in {} exited with code {}: {}",
            cwd.display(),
            out.code,
            out.stderr.trim()
        );
    }
    Ok(out)
}

fn git_ok(args: &[&str], cwd: &Path) -> Result<CommandOutput, LumenError> {
    let out = git(args, cwd)?;
    if out.success() {
        Ok(out)
    } else {
        Err(command_failed(args, out))
    }
}

fn git_ok_repo(repo: &Repo, args: &[&str], cwd: &Path) -> Result<CommandOutput, LumenError> {
    let out = git_with_repo(args, cwd, repo)?;
    if out.success() {
        Ok(out)
    } else {
        Err(command_failed(args, out))
    }
}

fn command_failed(args: &[&str], out: CommandOutput) -> LumenError {
    LumenError::CommandFailed {
        program: GIT_PROGRAM.to_string(),
        args: args.iter().map(|a| (*a).to_string()).collect(),
        stdout: out.stdout,
        stderr: out.stderr,
        code: out.code,
    }
}

fn path_arg(path: &Path) -> Result<String, LumenError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| LumenError::Runtime(format!("path '{}' is not valid UTF-8", path.display())))
}

fn ensure_parent(path: &Path) -> Result<(), LumenError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                LumenError::Runtime(format!(
                    "could not create directory '{}': {e}",
                    parent.display()
                ))
            })?;
        }
    }
    Ok(())
}

fn repo_url(repo: &str) -> Result<String, LumenError> {
    parse_repo_name(repo)?;
    Ok(format!("https://github.com/{repo}.git"))
}

pub fn available() -> Result<(), LumenError> {
    git_ok(&["--version"], Path::new("."))?;
    Ok(())
}

pub fn ls_remote(repo: &Repo) -> Result<(), LumenError> {
    let url = repo_url(&repo.name)?;
    git_ok_repo(repo, &["ls-remote", &url, "HEAD"], Path::new("."))?;
    Ok(())
}

pub fn ensure_clone(ctx: &Ctx, repo: &Repo) -> Result<PathBuf, LumenError> {
    let clone = ctx.repo_dir(&repo.name)?;
    if clone.exists() {
        fetch_origin(ctx, repo)?;
        return Ok(clone);
    }
    ctx.ensure_state_dir()?;
    ensure_parent(&clone)?;
    let url = repo_url(&repo.name)?;
    let clone_arg = path_arg(&clone)?;
    git_ok_repo(repo, &["clone", &url, &clone_arg], &ctx.state_dir)?;
    Ok(clone)
}

pub fn fetch_origin(ctx: &Ctx, repo: &Repo) -> Result<(), LumenError> {
    let clone = ctx.repo_dir(&repo.name)?;
    git_ok_repo(repo, &["fetch", "--prune", "origin"], &clone)?;
    Ok(())
}

pub fn rev_parse(cwd: &Path, rev: &str) -> Result<String, LumenError> {
    let out = git_ok(&["rev-parse", rev], cwd)?;
    Ok(out.stdout.trim().to_string())
}

pub fn head_sha(cwd: &Path) -> Result<String, LumenError> {
    rev_parse(cwd, "HEAD")
}

pub fn is_ancestor(cwd: &Path, ancestor: &str, descendant: &str) -> Result<bool, LumenError> {
    let args = ["merge-base", "--is-ancestor", ancestor, descendant];
    let out = git(&args, cwd)?;
    match out.code {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(command_failed(&args, out)),
    }
}

pub fn branch_name(issue: i64, title: &str) -> String {
    let lowered = title.to_lowercase();
    let mut slug = String::new();
    let mut pending_dash = false;
    for ch in lowered.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(ch);
        } else {
            pending_dash = true;
        }
    }
    let truncated: String = slug.chars().take(40).collect();
    let trimmed = truncated.trim_end_matches('-');
    let slug = if trimmed.is_empty() { "task" } else { trimmed };
    format!("lumen/issue-{issue}-{slug}")
}

pub fn worktree_add(
    ctx: &Ctx,
    repo: &str,
    branch: &str,
    path: &Path,
    base_branch: &str,
) -> Result<(), LumenError> {
    let clone = ctx.repo_dir(repo)?;
    ensure_parent(path)?;
    let path_arg = path_arg(path)?;
    let base_ref = format!("origin/{base_branch}");
    git_ok(
        &["worktree", "add", "-b", branch, &path_arg, &base_ref],
        &clone,
    )?;
    Ok(())
}

pub fn worktree_add_existing(
    ctx: &Ctx,
    repo: &str,
    branch: &str,
    path: &Path,
) -> Result<(), LumenError> {
    let clone = ctx.repo_dir(repo)?;
    ensure_parent(path)?;
    let path_arg = path_arg(path)?;
    git_ok(&["worktree", "add", &path_arg, branch], &clone)?;
    Ok(())
}

pub fn worktree_add_detached(
    ctx: &Ctx,
    repo: &str,
    path: &Path,
    ref_name: &str,
) -> Result<(), LumenError> {
    let clone = ctx.repo_dir(repo)?;
    ensure_parent(path)?;
    let path_arg = path_arg(path)?;
    git_ok(
        &["worktree", "add", "--detach", &path_arg, ref_name],
        &clone,
    )?;
    Ok(())
}

pub fn remove_worktree(ctx: &Ctx, repo: &str, path: &Path) -> Result<(), LumenError> {
    let clone = ctx.repo_dir(repo)?;
    let path_arg = path_arg(path)?;
    if path.exists() {
        let args = ["worktree", "remove", "--force", &path_arg];
        let out = git(&args, &clone)?;
        if !out.success() && path.exists() {
            return Err(command_failed(&args, out));
        }
    }
    git_ok(&["worktree", "prune"], &clone)?;
    Ok(())
}

pub fn list_worktrees(ctx: &Ctx, repo: &str) -> Result<Vec<Worktree>, LumenError> {
    let clone = ctx.repo_dir(repo)?;
    let out = git_ok(&["worktree", "list", "--porcelain"], &clone)?;
    let mut worktrees = Vec::new();
    let mut current: Option<Worktree> = None;
    for line in out.stdout.lines() {
        if let Some(rest) = line.strip_prefix("worktree ") {
            if let Some(prev) = current.take() {
                worktrees.push(prev);
            }
            current = Some(Worktree {
                path: PathBuf::from(rest),
                branch: None,
            });
        } else if let Some(rest) = line.strip_prefix("branch ") {
            if let Some(wt) = current.as_mut() {
                wt.branch = Some(rest.strip_prefix("refs/heads/").unwrap_or(rest).to_string());
            }
        } else if line.is_empty() {
            if let Some(prev) = current.take() {
                worktrees.push(prev);
            }
        }
    }
    if let Some(prev) = current.take() {
        worktrees.push(prev);
    }
    Ok(worktrees)
}

pub fn branch_exists(ctx: &Ctx, repo: &str, branch: &str) -> Result<bool, LumenError> {
    let clone = ctx.repo_dir(repo)?;
    let full = format!("refs/heads/{branch}");
    let args = ["show-ref", "--verify", "--quiet", &full];
    let out = git(&args, &clone)?;
    match out.code {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(command_failed(&args, out)),
    }
}

pub fn delete_local_branch(ctx: &Ctx, repo: &str, branch: &str) -> Result<(), LumenError> {
    let clone = ctx.repo_dir(repo)?;
    git_ok(&["branch", "-D", branch], &clone)?;
    Ok(())
}

pub fn delete_remote_branch(ctx: &Ctx, repo: &Repo, branch: &str) -> Result<(), LumenError> {
    let clone = ctx.repo_dir(&repo.name)?;
    let args = ["push", "origin", "--delete", branch];
    let out = git_with_repo(&args, &clone, repo)?;
    if out.success() {
        return Ok(());
    }
    if out
        .stderr
        .to_ascii_lowercase()
        .contains("remote ref does not exist")
    {
        return Ok(());
    }
    Err(command_failed(&args, out))
}

pub fn list_lumen_branches(ctx: &Ctx, repo: &str) -> Result<Vec<String>, LumenError> {
    let clone = ctx.repo_dir(repo)?;
    let out = git_ok(
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads/lumen/",
        ],
        &clone,
    )?;
    Ok(out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("lumen/"))
        .map(str::to_owned)
        .collect())
}

pub fn list_remote_lumen_branches(ctx: &Ctx, repo: &str) -> Result<Vec<String>, LumenError> {
    let clone = ctx.repo_dir(repo)?;
    let out = git_ok(
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/remotes/origin/lumen/",
        ],
        &clone,
    )?;
    let mut branches = Vec::new();
    for line in out.stdout.lines() {
        let name = line.trim();
        if name.is_empty() {
            continue;
        }
        let branch = name.strip_prefix("origin/").unwrap_or(name);
        if branch.starts_with("lumen/") {
            branches.push(branch.to_string());
        }
    }
    Ok(branches)
}

pub fn push_branch(cwd: &Path, branch: &str, repo: &Repo) -> Result<(), LumenError> {
    git_ok_repo(repo, &["push", "origin", branch], cwd)?;
    Ok(())
}

pub fn push_force_with_lease(cwd: &Path, branch: &str, repo: &Repo) -> Result<(), LumenError> {
    git_ok_repo(repo, &["push", "--force-with-lease", "origin", branch], cwd)?;
    Ok(())
}

pub fn clean_status(cwd: &Path) -> Result<bool, LumenError> {
    let out = git_ok(&["status", "--porcelain"], cwd)?;
    Ok(out.stdout.trim().is_empty())
}

pub fn commit_count(cwd: &Path, base_sha: &str) -> Result<u64, LumenError> {
    let range = format!("{base_sha}..HEAD");
    let out = git_ok(&["rev-list", "--count", &range], cwd)?;
    let text = out.stdout.trim();
    text.parse::<u64>().map_err(|_| {
        LumenError::Runtime(format!(
            "could not parse commit count '{text}' from git rev-list"
        ))
    })
}

pub fn diff_name_status(cwd: &Path, base: &str, head: &str) -> Result<Vec<DiffEntry>, LumenError> {
    let range = format!("{base}..{head}");
    let out = git_ok(&["diff", "--name-status", "--no-renames", &range], cwd)?;
    let mut entries = Vec::new();
    for line in out.stdout.lines() {
        if line.is_empty() {
            continue;
        }
        let (status, path) = line.split_once('\t').ok_or_else(|| {
            LumenError::Runtime(format!(
                "could not parse git diff --name-status line '{line}'"
            ))
        })?;
        entries.push(DiffEntry {
            status: status.trim().to_string(),
            path: path.to_string(),
        });
    }
    Ok(entries)
}

pub fn diff_numstat(cwd: &Path, base: &str, head: &str) -> Result<Vec<DiffNumStat>, LumenError> {
    let range = format!("{base}..{head}");
    let out = git_ok(&["diff", "--numstat", "--no-renames", &range], cwd)?;
    let mut stats = Vec::new();
    for line in out.stdout.lines() {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, '\t');
        let added = parts.next().ok_or_else(|| {
            LumenError::Runtime(format!("could not parse git diff --numstat line '{line}'"))
        })?;
        let deleted = parts.next().ok_or_else(|| {
            LumenError::Runtime(format!("could not parse git diff --numstat line '{line}'"))
        })?;
        let path = parts.next().ok_or_else(|| {
            LumenError::Runtime(format!("could not parse git diff --numstat line '{line}'"))
        })?;
        stats.push(DiffNumStat {
            path: path.to_string(),
            added: parse_numstat_count(added, line)?,
            deleted: parse_numstat_count(deleted, line)?,
        });
    }
    Ok(stats)
}

fn parse_numstat_count(raw: &str, line: &str) -> Result<u64, LumenError> {
    if raw == "-" {
        return Ok(0);
    }
    raw.parse::<u64>().map_err(|_| {
        LumenError::Runtime(format!("could not parse git diff --numstat line '{line}'"))
    })
}

pub fn diff_text(cwd: &Path, base: &str, head: &str) -> Result<String, LumenError> {
    let range = format!("{base}..{head}");
    let out = git_ok(&["diff", "--no-renames", &range], cwd)?;
    Ok(out.stdout)
}

pub fn rebase_onto(cwd: &Path, ref_name: &str) -> Result<(), LumenError> {
    git_ok(&["rebase", ref_name], cwd)?;
    Ok(())
}

pub fn merge_squash_no_commit(cwd: &Path, branch: &str) -> Result<(), LumenError> {
    git_ok(&["merge", "--squash", "--no-commit", branch], cwd)?;
    Ok(())
}

pub fn prune_stale(
    ctx: &Ctx,
    repo: &Repo,
    keep_worktree_paths: &[PathBuf],
    keep_branches: &[String],
) -> Result<(), LumenError> {
    let clone = ctx.repo_dir(&repo.name)?;
    if !clone.exists() {
        return Ok(());
    }
    let worktrees_root = ctx.worktrees_dir();
    for wt in list_worktrees(ctx, &repo.name)? {
        if !wt.path.starts_with(&worktrees_root) {
            continue;
        }
        if keep_worktree_paths.iter().any(|path| path == &wt.path) {
            continue;
        }
        match remove_worktree(ctx, &repo.name, &wt.path) {
            Ok(()) => eprintln!("removed worktree {}", wt.path.display()),
            Err(e) if !wt.path.exists() => {
                eprintln!("worktree {} is already gone: {e}", wt.path.display());
            }
            Err(e) => return Err(e),
        }
    }
    for branch in list_lumen_branches(ctx, &repo.name)? {
        if keep_branches.iter().any(|kept| kept == &branch) {
            continue;
        }
        match delete_local_branch(ctx, &repo.name, &branch) {
            Ok(()) => eprintln!("removed local branch {branch}"),
            Err(e) if !branch_exists(ctx, &repo.name, &branch).unwrap_or(true) => {
                eprintln!("local branch {branch} is already gone: {e}");
            }
            Err(e) => return Err(e),
        }
    }
    for branch in list_remote_lumen_branches(ctx, &repo.name)? {
        if keep_branches.iter().any(|kept| kept == &branch) {
            continue;
        }
        delete_remote_branch(ctx, repo, &branch)?;
        eprintln!("removed remote branch {branch}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_repo, PATH_LOCK};
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::MutexGuard;
    use tempfile::TempDir;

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
            let joined = std::env::join_paths(paths).unwrap();
            std::env::set_var("PATH", joined);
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

    struct FakeGit {
        _dir: TempDir,
        log: PathBuf,
        _path: FakePath,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Call {
        cwd: PathBuf,
        args: Vec<String>,
    }

    impl FakeGit {
        fn new(body: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("git.log");
            let script = format!(
                "#!/bin/sh\n{{\n  printf 'CWD\\t%s\\n' \"$(pwd -P)\"\n  for a in \"$@\"; do printf 'ARG\\t%s\\n' \"$a\"; done\n  printf 'END\\n'\n}} >> '{}'\n{body}\n",
                log.display()
            );
            let path = dir.path().join("git");
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            let path_guard = FakePath::new(dir.path());
            Self {
                _dir: dir,
                log,
                _path: path_guard,
            }
        }

        fn calls(&self) -> Vec<Call> {
            let text = fs::read_to_string(&self.log).unwrap_or_default();
            let mut calls = Vec::new();
            let mut cwd = PathBuf::new();
            let mut args = Vec::new();
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("CWD\t") {
                    cwd = PathBuf::from(rest);
                    args.clear();
                } else if let Some(rest) = line.strip_prefix("ARG\t") {
                    args.push(rest.to_string());
                } else if line == "END" {
                    calls.push(Call {
                        cwd: cwd.clone(),
                        args: std::mem::take(&mut args),
                    });
                }
            }
            calls
        }
    }

    fn test_ctx(tmp: &TempDir) -> Ctx {
        Ctx::with_state_dir_and_bin(tmp.path().join("state"), "/bin/true")
    }

    fn create_clone(ctx: &Ctx, repo: &str) -> PathBuf {
        let clone = ctx.repo_dir(repo).unwrap();
        fs::create_dir_all(&clone).unwrap();
        clone
    }

    fn canonical(path: &Path) -> PathBuf {
        fs::canonicalize(path).unwrap()
    }

    fn expected_args(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_string()).collect()
    }

    fn assert_call(call: &Call, cwd: &Path, args: &[&str]) {
        assert_eq!(call.cwd, cwd, "unexpected cwd for {:?}", call.args);
        assert_eq!(call.args, expected_args(args));
    }

    fn has_call(calls: &[Call], cwd: &Path, args: &[&str]) -> bool {
        calls
            .iter()
            .any(|call| call.cwd == cwd && call.args == expected_args(args))
    }

    #[test]
    fn remote_git_commands_apply_repo_gh_config_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let env_file = tmp.path().join("gh_config_dir.txt");
        let fake = FakeGit::new(&format!(
            "printf '%s' \"$GH_CONFIG_DIR\" > '{}'\nexit 0",
            env_file.display()
        ));
        let ctx = test_ctx(&tmp);
        let repo = "owner/name";
        let clone = create_clone(&ctx, repo);
        let mut target = test_repo(repo);
        target.gh_config_dir = Some("/tmp/gh-example".to_string());

        fetch_origin(&ctx, &target).unwrap();

        assert_eq!(fs::read_to_string(&env_file).unwrap(), "/tmp/gh-example");
        assert_eq!(fake.calls()[0].cwd, canonical(&clone));
    }

    #[test]
    fn ensure_clone_clones_then_fetches_with_exact_argv_and_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeGit::new("exit 0");
        let ctx = test_ctx(&tmp);
        let repo = "owner/name";
        let expected_clone = ctx.repo_dir(repo).unwrap();

        let clone = ensure_clone(&ctx, &test_repo(repo)).unwrap();
        assert_eq!(clone, expected_clone);
        assert!(clone.parent().unwrap().is_dir());

        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        let clone_arg = expected_clone.to_string_lossy().to_string();
        assert_call(
            &calls[0],
            &canonical(&ctx.state_dir),
            &["clone", "https://github.com/owner/name.git", &clone_arg],
        );

        fs::create_dir_all(&expected_clone).unwrap();
        let clone_again = ensure_clone(&ctx, &test_repo(repo)).unwrap();
        assert_eq!(clone_again, expected_clone);

        let calls = fake.calls();
        assert_eq!(calls.len(), 2);
        assert_call(
            &calls[1],
            &canonical(&expected_clone),
            &["fetch", "--prune", "origin"],
        );
    }

    #[test]
    fn fetch_origin_runs_in_clone() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeGit::new("exit 0");
        let ctx = test_ctx(&tmp);
        let repo = "owner/name";
        let clone = create_clone(&ctx, repo);

        fetch_origin(&ctx, &test_repo(repo)).unwrap();

        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_call(
            &calls[0],
            &canonical(&clone),
            &["fetch", "--prune", "origin"],
        );
    }

    #[test]
    fn ls_remote_checks_github_https_url() {
        let fake = FakeGit::new("exit 0");
        ls_remote(&test_repo("owner/name")).unwrap();

        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].args,
            expected_args(&["ls-remote", "https://github.com/owner/name.git", "HEAD"])
        );
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(calls[0].cwd, canonical(&cwd));

        assert!(matches!(
            ls_remote(&test_repo("bad-name")),
            Err(LumenError::Usage(_))
        ));
    }

    #[test]
    fn worktree_helpers_use_exact_argv_and_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeGit::new("exit 0");
        let ctx = test_ctx(&tmp);
        let repo = "owner/name";
        let clone = create_clone(&ctx, repo);
        let clone_cwd = canonical(&clone);
        let wt = ctx.worktree_path(repo, 5, 9).unwrap();
        let wt_str = wt.to_string_lossy().to_string();

        worktree_add(&ctx, repo, "lumen/issue-5-fix", &wt, "main").unwrap();
        let calls = fake.calls();
        assert_call(
            &calls[0],
            &clone_cwd,
            &[
                "worktree",
                "add",
                "-b",
                "lumen/issue-5-fix",
                &wt_str,
                "origin/main",
            ],
        );

        let existing = ctx.worktree_path(repo, 6, 10).unwrap();
        let existing_str = existing.to_string_lossy().to_string();
        worktree_add_existing(&ctx, repo, "lumen/issue-6-old", &existing).unwrap();
        let calls = fake.calls();
        assert_call(
            &calls[1],
            &clone_cwd,
            &["worktree", "add", &existing_str, "lumen/issue-6-old"],
        );

        let detached = ctx.worktree_path(repo, 7, 11).unwrap();
        let detached_str = detached.to_string_lossy().to_string();
        worktree_add_detached(&ctx, repo, &detached, "origin/main").unwrap();
        let calls = fake.calls();
        assert_call(
            &calls[2],
            &clone_cwd,
            &["worktree", "add", "--detach", &detached_str, "origin/main"],
        );

        fs::create_dir_all(&wt).unwrap();
        remove_worktree(&ctx, repo, &wt).unwrap();
        let calls = fake.calls();
        assert_eq!(calls.len(), 5);
        assert_call(
            &calls[3],
            &clone_cwd,
            &["worktree", "remove", "--force", &wt_str],
        );
        assert_call(&calls[4], &clone_cwd, &["worktree", "prune"]);
    }

    #[test]
    fn list_worktrees_parses_porcelain() {
        let tmp = tempfile::tempdir().unwrap();
        let body = r#"if [ "$1" = "worktree" ] && [ "$2" = "list" ]; then
cat <<'EOF'
worktree /tmp/owner-repo-1
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /tmp/owner-repo-2
HEAD 2222222222222222222222222222222222222222
branch refs/heads/lumen/issue-1-fix

worktree /tmp/owner-repo-3
HEAD 3333333333333333333333333333333333333333
detached
EOF
fi
exit 0"#;
        let fake = FakeGit::new(body);
        let ctx = test_ctx(&tmp);
        let repo = "owner/name";
        let clone = create_clone(&ctx, repo);

        let worktrees = list_worktrees(&ctx, repo).unwrap();
        assert_eq!(
            worktrees,
            vec![
                Worktree {
                    path: PathBuf::from("/tmp/owner-repo-1"),
                    branch: Some("main".into())
                },
                Worktree {
                    path: PathBuf::from("/tmp/owner-repo-2"),
                    branch: Some("lumen/issue-1-fix".into()),
                },
                Worktree {
                    path: PathBuf::from("/tmp/owner-repo-3"),
                    branch: None
                },
            ]
        );
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_call(
            &calls[0],
            &canonical(&clone),
            &["worktree", "list", "--porcelain"],
        );
    }

    #[test]
    fn list_lumen_branches_reads_local_and_remote_names() {
        let tmp = tempfile::tempdir().unwrap();
        let body = r#"if [ "$1" = "for-each-ref" ]; then
  case "$3" in
    refs/heads/lumen/)
      printf 'lumen/issue-1-keep\nlumen/issue-2-stale\nmain\n'
      ;;
    refs/remotes/origin/lumen/)
      printf 'origin/lumen/issue-1-keep\norigin/lumen/issue-3-remote\n'
      ;;
  esac
fi
exit 0"#;
        let fake = FakeGit::new(body);
        let ctx = test_ctx(&tmp);
        let repo = "owner/name";
        let clone = create_clone(&ctx, repo);

        assert_eq!(
            list_lumen_branches(&ctx, repo).unwrap(),
            vec![
                "lumen/issue-1-keep".to_string(),
                "lumen/issue-2-stale".to_string()
            ]
        );
        assert_eq!(
            list_remote_lumen_branches(&ctx, repo).unwrap(),
            vec![
                "lumen/issue-1-keep".to_string(),
                "lumen/issue-3-remote".to_string()
            ]
        );
        let calls = fake.calls();
        assert_eq!(
            calls[0].args,
            expected_args(&[
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads/lumen/"
            ])
        );
        assert_eq!(
            calls[1].args,
            expected_args(&[
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/remotes/origin/lumen/"
            ])
        );
        assert_eq!(calls[0].cwd, canonical(&clone));
    }

    #[test]
    fn branch_helpers_use_exact_argv_and_treat_missing_remote_as_success() {
        let tmp = tempfile::tempdir().unwrap();
        let body = r#"if [ "$1" = "show-ref" ]; then
  case "$4" in
    refs/heads/exists) exit 0 ;;
    *) exit 1 ;;
  esac
fi
if [ "$1" = "push" ] && [ "$4" = "lumen/missing" ]; then
  printf "error: unable to delete 'lumen/missing': remote ref does not exist\n" >&2
  exit 1
fi
exit 0"#;
        let fake = FakeGit::new(body);
        let ctx = test_ctx(&tmp);
        let repo = "owner/name";
        let clone = create_clone(&ctx, repo);
        let cwd = canonical(&clone);

        assert!(branch_exists(&ctx, repo, "exists").unwrap());
        assert!(!branch_exists(&ctx, repo, "missing").unwrap());

        delete_local_branch(&ctx, repo, "lumen/issue-1-fix").unwrap();
        delete_remote_branch(&ctx, &test_repo(repo), "lumen/issue-1-fix").unwrap();
        delete_remote_branch(&ctx, &test_repo(repo), "lumen/missing").unwrap();

        let calls = fake.calls();
        assert_call(
            &calls[0],
            &cwd,
            &["show-ref", "--verify", "--quiet", "refs/heads/exists"],
        );
        assert_call(
            &calls[1],
            &cwd,
            &["show-ref", "--verify", "--quiet", "refs/heads/missing"],
        );
        assert_call(&calls[2], &cwd, &["branch", "-D", "lumen/issue-1-fix"]);
        assert_call(
            &calls[3],
            &cwd,
            &["push", "origin", "--delete", "lumen/issue-1-fix"],
        );
        assert_call(
            &calls[4],
            &cwd,
            &["push", "origin", "--delete", "lumen/missing"],
        );
    }

    #[test]
    fn push_rebase_and_squash_merge_use_exact_argv_and_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeGit::new("exit 0");
        let wt = tmp.path().join("worktree");
        fs::create_dir_all(&wt).unwrap();
        let cwd = canonical(&wt);

        push_branch(&wt, "lumen/issue-1-fix", &test_repo("owner/name")).unwrap();
        push_force_with_lease(&wt, "lumen/issue-1-fix", &test_repo("owner/name")).unwrap();
        rebase_onto(&wt, "origin/main").unwrap();
        merge_squash_no_commit(&wt, "lumen/issue-1-fix").unwrap();

        let calls = fake.calls();
        assert_eq!(calls.len(), 4);
        assert_call(&calls[0], &cwd, &["push", "origin", "lumen/issue-1-fix"]);
        assert_call(
            &calls[1],
            &cwd,
            &["push", "--force-with-lease", "origin", "lumen/issue-1-fix"],
        );
        assert_call(&calls[2], &cwd, &["rebase", "origin/main"]);
        assert_call(
            &calls[3],
            &cwd,
            &["merge", "--squash", "--no-commit", "lumen/issue-1-fix"],
        );
    }

    #[test]
    fn rev_parse_head_sha_and_is_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let body = r#"if [ "$1" = "rev-parse" ]; then
  printf 'abc123\n'
  exit 0
fi
if [ "$1" = "merge-base" ]; then
  if [ "$4" = "descendant" ]; then exit 0; fi
  if [ "$4" = "unrelated" ]; then exit 1; fi
  exit 128
fi
exit 0"#;
        let fake = FakeGit::new(body);
        let wt = tmp.path().join("worktree");
        fs::create_dir_all(&wt).unwrap();
        let cwd = canonical(&wt);

        assert_eq!(rev_parse(&wt, "origin/main").unwrap(), "abc123");
        assert_eq!(head_sha(&wt).unwrap(), "abc123");
        assert!(is_ancestor(&wt, "base", "descendant").unwrap());
        assert!(!is_ancestor(&wt, "base", "unrelated").unwrap());
        assert!(matches!(
            is_ancestor(&wt, "base", "broken"),
            Err(LumenError::CommandFailed { .. })
        ));

        let calls = fake.calls();
        assert_call(&calls[0], &cwd, &["rev-parse", "origin/main"]);
        assert_call(&calls[1], &cwd, &["rev-parse", "HEAD"]);
        assert_call(
            &calls[2],
            &cwd,
            &["merge-base", "--is-ancestor", "base", "descendant"],
        );
        assert_call(
            &calls[3],
            &cwd,
            &["merge-base", "--is-ancestor", "base", "unrelated"],
        );
        assert_call(
            &calls[4],
            &cwd,
            &["merge-base", "--is-ancestor", "base", "broken"],
        );
    }

    #[test]
    fn clean_status_and_commit_count() {
        let tmp = tempfile::tempdir().unwrap();
        let body = r#"if [ "$1" = "status" ]; then
  printf ' M src/lib.rs\n'
  exit 0
fi
if [ "$1" = "rev-list" ]; then
  printf '4\n'
  exit 0
fi
exit 0"#;
        let fake = FakeGit::new(body);
        let wt = tmp.path().join("worktree");
        fs::create_dir_all(&wt).unwrap();
        let cwd = canonical(&wt);

        assert!(!clean_status(&wt).unwrap());
        assert_eq!(commit_count(&wt, "base123").unwrap(), 4);

        let calls = fake.calls();
        assert_call(&calls[0], &cwd, &["status", "--porcelain"]);
        assert_call(&calls[1], &cwd, &["rev-list", "--count", "base123..HEAD"]);
    }

    #[test]
    fn clean_status_is_true_for_empty_porcelain() {
        let _fake = FakeGit::new("exit 0");
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("worktree");
        fs::create_dir_all(&wt).unwrap();
        assert!(clean_status(&wt).unwrap());
    }

    #[test]
    fn diff_helpers_use_exact_argv_and_parse_binary_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let body = r#"case "$2" in
  --name-status)
    cat <<'EOF'
A	src/new.rs
M	src/lib.rs
D	old.txt
EOF
    ;;
  --numstat)
    cat <<'EOF'
12	3	src/lib.rs
-	-	assets/logo.png
EOF
    ;;
  --no-renames)
    printf 'diff --git a/src/lib.rs b/src/lib.rs\n+hello\n'
    ;;
esac
exit 0"#;
        let fake = FakeGit::new(body);
        let wt = tmp.path().join("worktree");
        fs::create_dir_all(&wt).unwrap();
        let cwd = canonical(&wt);

        let entries = diff_name_status(&wt, "base", "head").unwrap();
        assert_eq!(
            entries,
            vec![
                DiffEntry {
                    status: "A".into(),
                    path: "src/new.rs".into()
                },
                DiffEntry {
                    status: "M".into(),
                    path: "src/lib.rs".into()
                },
                DiffEntry {
                    status: "D".into(),
                    path: "old.txt".into()
                },
            ]
        );

        let stats = diff_numstat(&wt, "base", "head").unwrap();
        assert_eq!(
            stats,
            vec![
                DiffNumStat {
                    path: "src/lib.rs".into(),
                    added: 12,
                    deleted: 3
                },
                DiffNumStat {
                    path: "assets/logo.png".into(),
                    added: 0,
                    deleted: 0
                },
            ]
        );

        let text = diff_text(&wt, "base", "head").unwrap();
        assert!(text.contains("+hello"));

        let calls = fake.calls();
        assert_call(
            &calls[0],
            &cwd,
            &["diff", "--name-status", "--no-renames", "base..head"],
        );
        assert_call(
            &calls[1],
            &cwd,
            &["diff", "--numstat", "--no-renames", "base..head"],
        );
        assert_call(&calls[2], &cwd, &["diff", "--no-renames", "base..head"]);
    }

    #[test]
    fn branch_name_covers_edge_cases() {
        assert_eq!(branch_name(12, "Fix the bug"), "lumen/issue-12-fix-the-bug");
        assert_eq!(branch_name(7, ""), "lumen/issue-7-task");
        assert_eq!(branch_name(7, "!!!"), "lumen/issue-7-task");
        assert_eq!(branch_name(7, "你好 世界"), "lumen/issue-7-task");
        assert_eq!(branch_name(8, "  Trail --- "), "lumen/issue-8-trail");
        assert_eq!(
            branch_name(9, "Hello --- World!!!"),
            "lumen/issue-9-hello-world"
        );
        assert_eq!(branch_name(10, "---Leading"), "lumen/issue-10-leading");
        assert_eq!(
            branch_name(11, "Feature: add foo/bar (v2)!"),
            "lumen/issue-11-feature-add-foo-bar-v2"
        );
        assert_eq!(
            branch_name(13, "Fix café bug"),
            "lumen/issue-13-fix-caf-bug"
        );

        let long_letters = "a".repeat(50);
        let name = branch_name(14, &long_letters);
        assert_eq!(name, format!("lumen/issue-14-{}", "a".repeat(40)));

        let long_words = "word ".repeat(20);
        let name = branch_name(15, &long_words);
        let slug = name.strip_prefix("lumen/issue-15-").unwrap();
        assert_eq!(slug.len(), 39);
        assert_eq!(slug, "word-word-word-word-word-word-word-word");
    }

    const NONZERO_TEST_NAME: &str =
        "git::tests::non_zero_exit_logs_argv_exit_code_and_returns_typed_error";

    #[test]
    fn non_zero_exit_logs_argv_exit_code_and_returns_typed_error() {
        if std::env::var_os("LUMEN_TEST_GIT_NONZERO_CHILD").is_some() {
            let tmp = tempfile::tempdir().unwrap();
            let _fake = FakeGit::new("printf 'fatal: bad revision\\n' >&2\nexit 42");
            let wt = tmp.path().join("worktree");
            fs::create_dir_all(&wt).unwrap();

            let raw = git(&["rev-parse", "HEAD"], &wt).unwrap();
            assert_eq!(raw.code, 42);
            assert!(raw.stderr.contains("fatal: bad revision"));

            let err = rev_parse(&wt, "HEAD").unwrap_err();
            match err {
                LumenError::CommandFailed {
                    program,
                    args,
                    stdout,
                    stderr,
                    code,
                } => {
                    assert_eq!(program, "git");
                    assert_eq!(args, vec!["rev-parse".to_string(), "HEAD".to_string()]);
                    assert!(stdout.is_empty());
                    assert!(stderr.contains("fatal: bad revision"));
                    assert_eq!(code, 42);
                }
                other => panic!("expected CommandFailed, got {other:?}"),
            }
            return;
        }

        let exe = std::env::current_exe().unwrap();
        let output = Command::new(exe)
            .arg(NONZERO_TEST_NAME)
            .arg("--exact")
            .arg("--nocapture")
            .env("LUMEN_TEST_GIT_NONZERO_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child test failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("git rev-parse HEAD"), "stderr: {stderr}");
        assert!(stderr.contains("exited with code 42"), "stderr: {stderr}");
        assert!(stderr.contains("fatal: bad revision"), "stderr: {stderr}");
    }

    #[test]
    fn prune_stale_keeps_protected_and_removes_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(&tmp);
        let repo = "owner/name";
        let clone = create_clone(&ctx, repo);
        let clone_cwd = canonical(&clone);

        let keep_path = ctx.worktree_path(repo, 1, 1).unwrap();
        let stale_path = ctx.worktree_path(repo, 2, 2).unwrap();
        let missing_path = ctx.worktree_path(repo, 3, 3).unwrap();
        let outside_path = tmp.path().join("outside-worktree");
        fs::create_dir_all(&keep_path).unwrap();
        fs::create_dir_all(&stale_path).unwrap();
        fs::create_dir_all(&outside_path).unwrap();

        let keep_path_str = keep_path.to_string_lossy().to_string();
        let stale_path_str = stale_path.to_string_lossy().to_string();
        let missing_path_str = missing_path.to_string_lossy().to_string();
        let outside_path_str = outside_path.to_string_lossy().to_string();

        let porcelain = format!(
            "worktree {}\nHEAD 111\nbranch refs/heads/main\n\n\
             worktree {}\nHEAD 222\nbranch refs/heads/lumen/issue-1-keep\n\n\
             worktree {}\nHEAD 333\nbranch refs/heads/lumen/issue-2-stale\n\n\
             worktree {}\nHEAD 444\nbranch refs/heads/lumen/issue-3-missing\n\n\
             worktree {}\nHEAD 555\nbranch refs/heads/lumen/issue-4-outside\n",
            clone.display(),
            keep_path.display(),
            stale_path.display(),
            missing_path.display(),
            outside_path.display(),
        );
        let body = format!(
            r#"if [ "$1" = "worktree" ] && [ "$2" = "list" ]; then
cat <<'EOF'
{porcelain}EOF
exit 0
fi
if [ "$1" = "for-each-ref" ]; then
  case "$3" in
    refs/heads/lumen/)
      printf 'lumen/issue-1-keep\nlumen/issue-2-stale\nlumen/issue-6-local-gone\nmain\n'
      ;;
    refs/remotes/origin/lumen/)
      printf 'origin/lumen/issue-1-keep\norigin/lumen/issue-3-remote-stale\norigin/lumen/issue-5-remote-gone\n'
      ;;
  esac
  exit 0
fi
if [ "$1" = "branch" ]; then
  if [ "$3" = "lumen/issue-6-local-gone" ]; then
    printf "error: branch 'lumen/issue-6-local-gone' not found.\n" >&2
    exit 1
  fi
  exit 0
fi
if [ "$1" = "show-ref" ]; then
  case "$4" in
    refs/heads/lumen/issue-6-local-gone) exit 1 ;;
    *) exit 0 ;;
  esac
fi
if [ "$1" = "push" ]; then
  if [ "$4" = "lumen/issue-5-remote-gone" ]; then
    printf "error: unable to delete 'lumen/issue-5-remote-gone': remote ref does not exist\n" >&2
    exit 1
  fi
  exit 0
fi
exit 0"#
        );
        let fake = FakeGit::new(&body);

        let keep_paths = vec![keep_path.clone()];
        let keep_branches = vec!["lumen/issue-1-keep".to_string()];
        prune_stale(&ctx, &test_repo(repo), &keep_paths, &keep_branches).unwrap();

        let calls = fake.calls();
        assert!(has_call(
            &calls,
            &clone_cwd,
            &["worktree", "list", "--porcelain"]
        ));
        assert!(has_call(
            &calls,
            &clone_cwd,
            &["worktree", "remove", "--force", &stale_path_str]
        ));
        assert!(!calls.iter().any(|call| call.args.contains(&keep_path_str)));
        assert!(!calls
            .iter()
            .any(|call| call.args.contains(&missing_path_str)));
        assert!(!calls
            .iter()
            .any(|call| call.args.contains(&outside_path_str)));

        let prune_calls = calls
            .iter()
            .filter(|call| call.args == expected_args(&["worktree", "prune"]))
            .count();
        assert_eq!(prune_calls, 2);

        assert!(has_call(
            &calls,
            &clone_cwd,
            &["branch", "-D", "lumen/issue-2-stale"]
        ));
        assert!(has_call(
            &calls,
            &clone_cwd,
            &["branch", "-D", "lumen/issue-6-local-gone"]
        ));
        assert!(has_call(
            &calls,
            &clone_cwd,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                "refs/heads/lumen/issue-6-local-gone"
            ]
        ));
        assert!(!calls
            .iter()
            .any(|call| call.args.contains(&"lumen/issue-1-keep".to_string())));
        assert!(!calls
            .iter()
            .any(|call| call.args.contains(&"main".to_string())));

        assert!(has_call(
            &calls,
            &clone_cwd,
            &["push", "origin", "--delete", "lumen/issue-3-remote-stale"]
        ));
        assert!(has_call(
            &calls,
            &clone_cwd,
            &["push", "origin", "--delete", "lumen/issue-5-remote-gone"]
        ));
    }

    #[test]
    fn prune_stale_tolerates_missing_clone() {
        let tmp = tempfile::tempdir().unwrap();
        let _fake = FakeGit::new("exit 1");
        let ctx = test_ctx(&tmp);
        let keep_paths: Vec<PathBuf> = Vec::new();
        let keep_branches: Vec<String> = Vec::new();
        prune_stale(&ctx, &test_repo("owner/name"), &keep_paths, &keep_branches).unwrap();
    }
}
