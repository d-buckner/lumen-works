use std::path::Path;
use std::process::Command;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::error::{CommandOutput, LumenError};
use crate::store::Repo;

const ISSUE_LIST_LIMIT: usize = 1000;
const LABEL_LIST_LIMIT: &str = "1000";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadyIssue {
    pub number: i64,
    pub title: String,
    pub labels: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IssueComment {
    pub id: String,
    pub author: Option<String>,
    pub body: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IssueDetails {
    pub title: String,
    pub body: String,
    pub state: String,
    pub labels: Vec<String>,
    pub comments: Vec<IssueComment>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenPr {
    pub number: i64,
    pub head_branch: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrView {
    pub state: String,
    pub number: i64,
    pub url: String,
    pub body: String,
    pub head_branch: String,
    pub head_sha: String,
    pub base_branch: String,
    pub merge_commit: Option<String>,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrCheck {
    pub name: String,
    pub state: String,
    #[serde(default)]
    pub bucket: Option<String>,
    #[serde(default, deserialize_with = "null_to_empty")]
    pub link: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommitCheckRun {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub link: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommitCheckRuns {
    pub commit_url: Option<String>,
    pub check_runs: Vec<CommitCheckRun>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreatedIssue {
    pub number: i64,
    pub url: String,
}

fn execute_gh(full_args: &[String], repo: Option<&Repo>) -> Result<CommandOutput, LumenError> {
    let mut command = Command::new("gh");
    command.args(full_args);
    if let Some(repo) = repo {
        repo.apply_auth(&mut command);
    }
    let output = command
        .output()
        .map_err(|e| LumenError::Runtime(format!("could not run gh: {e}")))?;
    let result = CommandOutput {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        code: output.status.code().unwrap_or(-1),
    };
    if !result.success() {
        eprintln!("{}", failure_summary(full_args, &result));
    }
    Ok(result)
}

fn gh_ok_full(full_args: &[String], repo: Option<&Repo>) -> Result<CommandOutput, LumenError> {
    let output = execute_gh(full_args, repo)?;
    if output.success() {
        Ok(output)
    } else {
        Err(LumenError::CommandFailed {
            program: "gh".to_string(),
            args: full_args.to_vec(),
            stdout: output.stdout,
            stderr: output.stderr,
            code: output.code,
        })
    }
}

pub fn gh(args: &[&str], repo: Option<&Repo>) -> Result<CommandOutput, LumenError> {
    let full_args = build_gh_args(args, repo.map(|r| r.name.as_str()));
    execute_gh(&full_args, repo)
}

fn gh_ok(args: &[&str], repo: Option<&Repo>) -> Result<CommandOutput, LumenError> {
    let full_args = build_gh_args(args, repo.map(|r| r.name.as_str()));
    gh_ok_full(&full_args, repo)
}

fn gh_raw_ok(args: &[&str], repo: Option<&Repo>) -> Result<CommandOutput, LumenError> {
    let full_args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    gh_ok_full(&full_args, repo)
}

fn build_gh_args(args: &[&str], repo: Option<&str>) -> Vec<String> {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.extend(args.iter().map(|arg| (*arg).to_string()));
    if let Some(repo) = repo {
        full.push("--repo".to_string());
        full.push(repo.to_string());
    }
    full
}

fn failure_summary(full_args: &[String], output: &CommandOutput) -> String {
    let command = if full_args.is_empty() {
        "gh".to_string()
    } else {
        format!("gh {}", full_args.join(" "))
    };
    let detail = output.stderr.trim();
    if detail.is_empty() {
        format!("command '{command}' exited with code {}", output.code)
    } else {
        format!(
            "command '{command}' exited with code {}: {detail}",
            output.code
        )
    }
}

fn parse_json<T: DeserializeOwned>(context: &str, stdout: &str) -> Result<T, LumenError> {
    serde_json::from_str(stdout)
        .map_err(|e| LumenError::Runtime(format!("could not parse {context} JSON: {e}")))
}

fn null_to_empty<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

pub fn auth_status() -> Result<(), LumenError> {
    gh_raw_ok(&["auth", "status"], None)?;
    Ok(())
}

pub fn auth_status_for(repo: &Repo) -> Result<(), LumenError> {
    gh_raw_ok(&["auth", "status"], Some(repo))?;
    Ok(())
}

pub fn default_branch(repo: &Repo) -> Result<String, LumenError> {
    let out = gh_raw_ok(
        &["repo", "view", &repo.name, "--json", "defaultBranchRef"],
        Some(repo),
    )?;
    let view: RawRepoView = parse_json("gh repo view", &out.stdout)?;
    let name = view
        .default_branch_ref
        .and_then(|branch| branch.name)
        .unwrap_or_default();
    if name.trim().is_empty() {
        return Err(LumenError::Runtime(format!(
            "repository '{}' has no default branch",
            repo.name
        )));
    }
    Ok(name)
}

pub fn list_ready_issues(repo: &Repo, label: &str) -> Result<Vec<ReadyIssue>, LumenError> {
    let limit = ISSUE_LIST_LIMIT.to_string();
    let out = gh_ok(
        &[
            "issue",
            "list",
            "--state",
            "open",
            "--label",
            label,
            "--limit",
            &limit,
            "--json",
            "number,title,labels,createdAt,blockedBy",
        ],
        Some(repo),
    )?;
    let raw: Vec<RawReadyIssue> = parse_json("gh issue list", &out.stdout)?;
    if raw.len() >= ISSUE_LIST_LIMIT {
        return Err(LumenError::Runtime(format!(
            "gh issue list returned {ISSUE_LIST_LIMIT} issues; the ready queue may be incomplete"
        )));
    }
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut trusted_logins = vec![repo
        .name
        .split_once('/')
        .map(|(owner, _)| owner.to_string())
        .unwrap_or_default()];
    if let Some(login) = authenticated_login(repo)? {
        if !trusted_logins
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&login))
        {
            trusted_logins.push(login);
        }
    }
    let mut issues = Vec::new();
    for issue in raw {
        if blocked_by_open_issue(&issue.blocked_by) {
            continue;
        }
        if !label_applied_by_trusted_actor(repo, issue.number, label, &trusted_logins)? {
            continue;
        }
        issues.push(ReadyIssue {
            number: issue.number,
            title: issue.title,
            labels: issue.labels.into_iter().map(|label| label.name).collect(),
            created_at: issue.created_at,
        });
    }
    Ok(issues)
}

fn authenticated_login(repo: &Repo) -> Result<Option<String>, LumenError> {
    let out = gh_raw_ok(&["api", "user"], Some(repo))?;
    let value: Value = parse_json("gh api user", &out.stdout)?;
    Ok(value
        .get("login")
        .and_then(Value::as_str)
        .map(str::to_string))
}

fn label_applied_by_trusted_actor(
    repo: &Repo,
    number: i64,
    label: &str,
    trusted_logins: &[String],
) -> Result<bool, LumenError> {
    let endpoint = format!("repos/{}/issues/{number}/events?per_page=100", repo.name);
    let out = gh_raw_ok(&["api", &endpoint, "--paginate", "--slurp"], Some(repo))?;
    let pages: Vec<Vec<RawIssueEvent>> = parse_json("gh api issue events", &out.stdout)?;
    let latest = pages
        .into_iter()
        .flatten()
        .filter(|event| {
            event
                .label
                .as_ref()
                .is_some_and(|event_label| event_label.name.eq_ignore_ascii_case(label))
        })
        .filter(|event| matches!(event.event.as_deref(), Some("labeled") | Some("unlabeled")))
        .last();
    let Some(event) = latest else {
        return Ok(false);
    };
    if event.event.as_deref() != Some("labeled") {
        return Ok(false);
    }
    let actor = event
        .actor
        .as_ref()
        .and_then(|actor| actor.login.as_deref())
        .unwrap_or("");
    Ok(trusted_logins
        .iter()
        .any(|login| login.eq_ignore_ascii_case(actor)))
}

pub fn issue_details(repo: &Repo, number: i64) -> Result<IssueDetails, LumenError> {
    let number_s = number.to_string();
    let out = gh_ok(
        &[
            "issue",
            "view",
            &number_s,
            "--json",
            "title,body,state,labels,comments",
        ],
        Some(repo),
    )?;
    let raw: RawIssueDetails = parse_json("gh issue view", &out.stdout)?;
    Ok(IssueDetails {
        title: raw.title,
        body: raw.body,
        state: raw.state,
        labels: raw.labels.into_iter().map(|label| label.name).collect(),
        comments: raw
            .comments
            .into_iter()
            .map(RawComment::into_comment)
            .collect(),
    })
}

pub fn edit_issue_labels(
    repo: &Repo,
    number: i64,
    add: &[&str],
    remove: &[&str],
) -> Result<(), LumenError> {
    if add.is_empty() && remove.is_empty() {
        return Ok(());
    }
    let number_s = number.to_string();
    let add_s = add.join(",");
    let remove_s = remove.join(",");
    let mut args: Vec<&str> = vec!["issue", "edit", &number_s];
    if !add.is_empty() {
        args.push("--add-label");
        args.push(&add_s);
    }
    if !remove.is_empty() {
        args.push("--remove-label");
        args.push(&remove_s);
    }
    gh_ok(&args, Some(repo))?;
    Ok(())
}

pub fn list_labels(repo: &Repo) -> Result<Vec<String>, LumenError> {
    let out = gh_ok(
        &[
            "label",
            "list",
            "--limit",
            LABEL_LIST_LIMIT,
            "--json",
            "name",
        ],
        Some(repo),
    )?;
    let raw: Vec<RawLabel> = parse_json("gh label list", &out.stdout)?;
    Ok(raw.into_iter().map(|label| label.name).collect())
}

pub fn ensure_label(
    repo: &Repo,
    name: &str,
    color: &str,
    description: &str,
) -> Result<(), LumenError> {
    if list_labels(repo)?
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(name))
    {
        return Ok(());
    }
    gh_ok(
        &[
            "label",
            "create",
            name,
            "--color",
            color,
            "--description",
            description,
        ],
        Some(repo),
    )?;
    Ok(())
}

pub fn find_open_pr_for_issue(repo: &Repo, issue: i64) -> Result<Option<OpenPr>, LumenError> {
    let limit = ISSUE_LIST_LIMIT.to_string();
    let out = gh_ok(
        &[
            "pr",
            "list",
            "--state",
            "open",
            "--limit",
            &limit,
            "--json",
            "number,body,headRefName",
        ],
        Some(repo),
    )?;
    let raw: Vec<RawOpenPr> = parse_json("gh pr list", &out.stdout)?;
    Ok(raw
        .into_iter()
        .find(|pr| body_fixes_issue(&pr.body, issue))
        .map(|pr| OpenPr {
            number: pr.number,
            head_branch: pr.head_ref_name,
            body: pr.body,
        }))
}

fn body_fixes_issue(body: &str, issue: i64) -> bool {
    let expected = format!("Fixes #{issue}");
    body.lines().any(|line| line.trim() == expected)
}

pub fn create_pr(
    repo: &Repo,
    base: &str,
    head: &str,
    title: &str,
    body_file: &Path,
) -> Result<i64, LumenError> {
    let body_file_s = body_file.to_string_lossy().into_owned();
    let out = gh_ok(
        &[
            "pr",
            "create",
            "--base",
            base,
            "--head",
            head,
            "--title",
            title,
            "--body-file",
            &body_file_s,
        ],
        Some(repo),
    )?;
    let url = last_output_line(&out.stdout);
    trailing_url_number(url).ok_or_else(|| {
        let shown = if url.is_empty() { "<empty>" } else { url };
        LumenError::Runtime(format!(
            "gh pr create did not print a pull request URL: {shown}"
        ))
    })
}

pub fn view_pr(repo: &Repo, number: i64) -> Result<PrView, LumenError> {
    let number_s = number.to_string();
    let out = gh_ok(
        &[
            "pr",
            "view",
            &number_s,
            "--json",
            "state,number,url,body,headRefName,headRefOid,baseRefName,mergeCommit,title",
        ],
        Some(repo),
    )?;
    let raw: RawPrView = parse_json("gh pr view", &out.stdout)?;
    Ok(PrView {
        state: raw.state,
        number: raw.number,
        url: raw.url,
        body: raw.body,
        head_branch: raw.head_ref_name,
        head_sha: raw.head_ref_oid,
        base_branch: raw.base_ref_name,
        merge_commit: raw
            .merge_commit
            .and_then(|commit| commit.oid)
            .filter(|oid| !oid.is_empty()),
        title: raw.title,
    })
}

pub fn edit_pr_body(repo: &Repo, number: i64, body_file: &Path) -> Result<(), LumenError> {
    let number_s = number.to_string();
    let body_file_s = body_file.to_string_lossy().into_owned();
    gh_ok(
        &["pr", "edit", &number_s, "--body-file", &body_file_s],
        Some(repo),
    )?;
    Ok(())
}

pub fn list_pr_checks(repo: &Repo, number: i64) -> Result<Vec<PrCheck>, LumenError> {
    let number_s = number.to_string();
    let args = [
        "pr",
        "checks",
        &number_s,
        "--json",
        "name,state,bucket,link",
    ];
    let full_args = build_gh_args(&args, Some(&repo.name));
    let out = gh(&args, Some(repo))?;
    match serde_json::from_str::<Vec<PrCheck>>(&out.stdout) {
        Ok(checks) => Ok(checks),
        Err(e) => {
            if out.success() {
                Err(LumenError::Runtime(format!(
                    "could not parse gh pr checks JSON: {e}"
                )))
            } else {
                Err(LumenError::CommandFailed {
                    program: "gh".to_string(),
                    args: full_args,
                    stdout: out.stdout,
                    stderr: out.stderr,
                    code: out.code,
                })
            }
        }
    }
}

pub fn list_comments(repo: &Repo, number: i64) -> Result<Vec<IssueComment>, LumenError> {
    let endpoint = format!("repos/{}/issues/{number}/comments?per_page=100", repo.name);
    let out = gh_raw_ok(&["api", &endpoint], Some(repo))?;
    let raw: Vec<RawComment> = parse_json("gh api issue comments", &out.stdout)?;
    Ok(raw.into_iter().map(RawComment::into_comment).collect())
}

pub fn create_comment(repo: &Repo, number: i64, body: &str) -> Result<(), LumenError> {
    let endpoint = format!("repos/{}/issues/{number}/comments", repo.name);
    let field = format!("body={body}");
    gh_raw_ok(
        &["api", &endpoint, "--method", "POST", "--raw-field", &field],
        Some(repo),
    )?;
    Ok(())
}

pub fn update_comment(repo: &Repo, comment_id: &str, body: &str) -> Result<(), LumenError> {
    let endpoint = format!("repos/{}/issues/comments/{comment_id}", repo.name);
    let field = format!("body={body}");
    gh_raw_ok(
        &["api", &endpoint, "--method", "PATCH", "--raw-field", &field],
        Some(repo),
    )?;
    Ok(())
}

pub fn merge_pr_squash(repo: &Repo, number: i64, delete_branch: bool) -> Result<(), LumenError> {
    let number_s = number.to_string();
    let mut args: Vec<&str> = vec!["pr", "merge", &number_s, "--squash"];
    if delete_branch {
        args.push("--delete-branch");
    }
    gh_ok(&args, Some(repo))?;
    Ok(())
}

pub fn commit_check_runs(repo: &Repo, sha: &str) -> Result<CommitCheckRuns, LumenError> {
    let endpoint = format!("repos/{}/commits/{sha}/check-runs?per_page=100", repo.name);
    let out = gh_raw_ok(&["api", &endpoint], Some(repo))?;
    let raw: RawCheckRunsResponse = parse_json("gh api commit check runs", &out.stdout)?;
    let commit_url = raw
        .commit_url
        .filter(|url| !url.is_empty())
        .or_else(|| raw.html_url.filter(|url| !url.is_empty()))
        .unwrap_or_else(|| format!("https://github.com/{}/commit/{sha}", repo.name));
    let check_runs = raw
        .check_runs
        .into_iter()
        .map(|run| CommitCheckRun {
            name: run.name,
            status: run.status,
            conclusion: run.conclusion.filter(|value| !value.is_empty()),
            link: run
                .details_url
                .filter(|value| !value.is_empty())
                .or_else(|| run.html_url.filter(|value| !value.is_empty())),
        })
        .collect();
    Ok(CommitCheckRuns {
        commit_url: Some(commit_url),
        check_runs,
    })
}

pub fn create_issue(repo: &Repo, title: &str, body: &str) -> Result<CreatedIssue, LumenError> {
    let out = gh_ok(
        &["issue", "create", "--title", title, "--body", body],
        Some(repo),
    )?;
    let url = last_output_line(&out.stdout);
    let number = trailing_url_number(url).ok_or_else(|| {
        let shown = if url.is_empty() { "<empty>" } else { url };
        LumenError::Runtime(format!(
            "gh issue create did not print an issue URL: {shown}"
        ))
    })?;
    Ok(CreatedIssue {
        number,
        url: url.to_string(),
    })
}

fn last_output_line(stdout: &str) -> &str {
    stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or("")
}

fn trailing_url_number(url: &str) -> Option<i64> {
    let clean = url.trim_end_matches('/');
    let last = clean.rsplit('/').next()?;
    last.parse::<i64>().ok().filter(|number| *number > 0)
}

#[derive(Debug, Deserialize)]
struct RawLabel {
    name: String,
}

#[derive(Debug, Deserialize)]
struct RawReadyIssue {
    number: i64,
    title: String,
    #[serde(default)]
    labels: Vec<RawLabel>,
    #[serde(rename = "createdAt")]
    created_at: String,
    #[serde(rename = "blockedBy", default)]
    blocked_by: RawBlockedBy,
}

#[derive(Debug, Default, Deserialize)]
struct RawBlockedBy {
    #[serde(default)]
    nodes: Vec<RawBlockedByNode>,
    #[serde(rename = "totalCount", default)]
    total_count: usize,
}

#[derive(Debug, Deserialize)]
struct RawBlockedByNode {
    #[serde(default)]
    state: String,
}

// GitHub caps blockedBy nodes; a truncated list could hide an open blocker.
fn blocked_by_open_issue(blocked_by: &RawBlockedBy) -> bool {
    blocked_by.total_count > blocked_by.nodes.len()
        || blocked_by
            .nodes
            .iter()
            .any(|node| !node.state.eq_ignore_ascii_case("CLOSED"))
}

#[derive(Debug, Deserialize)]
struct RawIssueEvent {
    event: Option<String>,
    #[serde(default)]
    label: Option<RawLabel>,
    #[serde(default)]
    actor: Option<RawLogin>,
}

#[derive(Debug, Deserialize)]
struct RawIssueDetails {
    title: String,
    #[serde(default, deserialize_with = "null_to_empty")]
    body: String,
    state: String,
    #[serde(default)]
    labels: Vec<RawLabel>,
    #[serde(default)]
    comments: Vec<RawComment>,
}

#[derive(Debug, Deserialize)]
struct RawRepoView {
    #[serde(rename = "defaultBranchRef", default)]
    default_branch_ref: Option<RawDefaultBranchRef>,
}

#[derive(Debug, Deserialize)]
struct RawDefaultBranchRef {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawLogin {
    #[serde(default)]
    login: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawComment {
    #[serde(deserialize_with = "deserialize_id")]
    id: String,
    #[serde(default, alias = "user")]
    author: Option<RawLogin>,
    #[serde(default, deserialize_with = "null_to_empty")]
    body: String,
    #[serde(default, alias = "createdAt", deserialize_with = "null_to_empty")]
    created_at: String,
    #[serde(default)]
    url: Option<String>,
}

impl RawComment {
    fn into_comment(self) -> IssueComment {
        let id = extract_numeric_comment_id(self.url.as_deref()).unwrap_or(self.id);
        IssueComment {
            id,
            author: self
                .author
                .and_then(|author| author.login)
                .filter(|login| !login.is_empty()),
            body: self.body,
            created_at: self.created_at,
        }
    }
}

fn deserialize_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum IdValue {
        Number(i64),
        Text(String),
    }

    Ok(match IdValue::deserialize(deserializer)? {
        IdValue::Number(number) => number.to_string(),
        IdValue::Text(text) => text,
    })
}

fn extract_numeric_comment_id(url: Option<&str>) -> Option<String> {
    let url = url?;
    let fragment = url.rsplit('#').next()?;
    let digits = fragment.strip_prefix("issuecomment-")?;
    if !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit()) {
        Some(digits.to_string())
    } else {
        None
    }
}

#[derive(Debug, Deserialize)]
struct RawOpenPr {
    number: i64,
    #[serde(default, deserialize_with = "null_to_empty")]
    body: String,
    #[serde(rename = "headRefName")]
    head_ref_name: String,
}

#[derive(Debug, Deserialize)]
struct RawPrView {
    state: String,
    number: i64,
    url: String,
    #[serde(default, deserialize_with = "null_to_empty")]
    body: String,
    #[serde(rename = "headRefName")]
    head_ref_name: String,
    #[serde(rename = "headRefOid")]
    head_ref_oid: String,
    #[serde(rename = "baseRefName")]
    base_ref_name: String,
    #[serde(rename = "mergeCommit", default)]
    merge_commit: Option<RawMergeCommit>,
    title: String,
}

#[derive(Debug, Deserialize)]
struct RawMergeCommit {
    #[serde(default)]
    oid: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawCheckRunsResponse {
    #[serde(default)]
    commit_url: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    check_runs: Vec<RawCheckRun>,
}

#[derive(Debug, Deserialize)]
struct RawCheckRun {
    name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    details_url: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str) -> Repo {
        crate::test_support::test_repo(name)
    }
    use crate::test_support::PATH_LOCK;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct FakeGh {
        _guard: crate::test_support::PathGuard,
        _dir: tempfile::TempDir,
        log_path: PathBuf,
        original_path: Option<std::ffi::OsString>,
    }

    impl FakeGh {
        fn new(body: &str) -> Self {
            let guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let original_path = std::env::var_os("PATH");
            let dir = tempfile::tempdir().unwrap();
            let bin_dir = dir.path().join("bin");
            fs::create_dir(&bin_dir).unwrap();
            let log_path = dir.path().join("argv.log");
            let script_path = bin_dir.join("gh");
            let mut script = String::new();
            script.push_str("#!/bin/sh\n");
            script.push_str(&format!(
                "printf '%s\\0' \"$@\" >> '{}'\nprintf '[[END]]\\0' >> '{}'\n",
                log_path.display(),
                log_path.display()
            ));
            script.push_str(body);
            script.push('\n');
            fs::write(&script_path, script).unwrap();
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();

            let mut paths = vec![bin_dir];
            if let Some(old) = &original_path {
                paths.extend(std::env::split_paths(old));
            }
            std::env::set_var("PATH", std::env::join_paths(paths).unwrap());

            Self {
                _guard: guard,
                _dir: dir,
                log_path,
                original_path,
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            let bytes = match fs::read(&self.log_path) {
                Ok(bytes) => bytes,
                Err(_) => return Vec::new(),
            };
            let mut calls = Vec::new();
            let mut current = Vec::new();
            for part in bytes.split(|byte| *byte == 0) {
                if part.is_empty() {
                    continue;
                }
                let text = String::from_utf8_lossy(part).into_owned();
                if text == "[[END]]" {
                    calls.push(std::mem::take(&mut current));
                } else {
                    current.push(text);
                }
            }
            calls
        }

        fn only_call(&self) -> Vec<String> {
            let calls = self.calls();
            assert_eq!(calls.len(), 1, "expected one gh call, got {calls:?}");
            calls.into_iter().next().unwrap()
        }
    }

    impl Drop for FakeGh {
        fn drop(&mut self) {
            match &self.original_path {
                Some(path) => std::env::set_var("PATH", path),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    #[test]
    fn command_failure_logs_command_code_and_stderr() {
        let _fake = FakeGh::new("echo boom >&2\nexit 7\n");
        let full_args = build_gh_args(&["issue", "edit", "1"], Some("owner/name"));
        let output = gh(&["issue", "edit", "1"], Some(&repo("owner/name"))).unwrap();
        assert_eq!(output.code, 7);
        assert_eq!(output.stderr, "boom\n");
        let summary = failure_summary(&full_args, &output);
        assert!(summary.contains("gh issue edit 1 --repo owner/name"));
        assert!(summary.contains("code 7"));
        assert!(summary.contains("boom"));
    }

    #[test]
    fn repo_gh_config_dir_is_applied_to_gh_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let env_file = tmp.path().join("env.txt");
        let _fake = FakeGh::new(&format!(
            "printf '%s' \"$GH_CONFIG_DIR\" > '{}'\nprintf '[]'\n",
            env_file.display()
        ));
        let mut target = repo("owner/name");
        target.gh_config_dir = Some("/tmp/gh-example".to_string());

        assert!(list_labels(&target).unwrap().is_empty());

        assert_eq!(fs::read_to_string(&env_file).unwrap(), "/tmp/gh-example");
    }

    #[test]
    fn auth_status_returns_typed_error_on_failure() {
        let _fake = FakeGh::new("echo not logged in >&2\nexit 1\n");
        let err = auth_status().unwrap_err();
        assert!(matches!(err, LumenError::CommandFailed { ref code, .. } if *code == 1));
        let message = err.message();
        assert!(message.contains("gh auth status"));
        assert!(message.contains("code 1"));
        assert!(message.contains("not logged in"));
        assert_eq!(_fake.only_call(), vec!["auth", "status"]);
    }

    #[test]
    fn auth_status_succeeds() {
        let fake = FakeGh::new("exit 0\n");
        auth_status().unwrap();
        assert_eq!(fake.only_call(), vec!["auth", "status"]);
        drop(fake);
    }

    #[test]
    fn default_branch_parses_name() {
        let fake = FakeGh::new(
            r#"printf '%s' '{"defaultBranchRef":{"name":"trunk"}}'
"#,
        );
        assert_eq!(default_branch(&repo("owner/name")).unwrap(), "trunk");
        assert_eq!(
            fake.only_call(),
            vec!["repo", "view", "owner/name", "--json", "defaultBranchRef"]
        );
    }

    #[test]
    fn default_branch_rejects_missing_name() {
        let _fake = FakeGh::new(
            r#"printf '%s' '{"defaultBranchRef":{}}'
"#,
        );
        let err = default_branch(&repo("owner/name")).unwrap_err();
        assert!(err.message().contains("no default branch"));
    }

    #[test]
    fn list_ready_issues_parses_fields_and_sets_high_limit() {
        let body = r#"case "$*" in
  *"api user"*) printf '%s' '{"login":"owner"}' ;;
  *"/events"*) printf '%s' '[[{"event":"labeled","label":{"name":"ready"},"actor":{"login":"owner"}}]]' ;;
  *) printf '%s' '[{"number":12,"title":"Fix bug","labels":[{"name":"ready"},{"name":"security"}],"createdAt":"2024-01-02T03:04:05Z"}]' ;;
esac
"#;
        let fake = FakeGh::new(body);
        let issues = list_ready_issues(&repo("owner/name"), "ready").unwrap();
        assert_eq!(
            issues,
            vec![ReadyIssue {
                number: 12,
                title: "Fix bug".to_string(),
                labels: vec!["ready".to_string(), "security".to_string()],
                created_at: "2024-01-02T03:04:05Z".to_string(),
            }]
        );
        let calls = fake.calls();
        assert_eq!(
            calls[0],
            vec![
                "issue",
                "list",
                "--state",
                "open",
                "--label",
                "ready",
                "--limit",
                "1000",
                "--json",
                "number,title,labels,createdAt,blockedBy",
                "--repo",
                "owner/name"
            ]
        );
        assert_eq!(calls[1], vec!["api", "user"]);
        assert_eq!(
            calls[2],
            vec![
                "api",
                "repos/owner/name/issues/12/events?per_page=100",
                "--paginate",
                "--slurp"
            ]
        );
    }

    #[test]
    fn list_ready_issues_requires_trusted_ready_label_actor() {
        let body = r#"case "$*" in
  *"api user"*) printf '%s' '{"login":"maintainer"}' ;;
  *"issues/12/events"*) printf '%s' '[[{"event":"labeled","label":{"name":"ready"},"actor":{"login":"owner"}}]]' ;;
  *"issues/13/events"*) printf '%s' '[[{"event":"labeled","label":{"name":"ready"},"actor":{"login":"attacker"}}]]' ;;
  *"issues/14/events"*) printf '%s' '[[{"event":"labeled","label":{"name":"ready"},"actor":{"login":"owner"}},{"event":"unlabeled","label":{"name":"ready"},"actor":{"login":"attacker"}}]]' ;;
  *"issues/15/events"*) printf '%s' '[[{"event":"labeled","label":{"name":"ready"},"actor":{"login":"maintainer"}}]]' ;;
  *"issues/16/events"*) printf '%s' '[[{"event":"labeled","label":{"name":"other"},"actor":{"login":"owner"}}]]' ;;
  *) printf '%s' '[{"number":12,"title":"One","labels":[{"name":"ready"}],"createdAt":"2024-01-01T00:00:01Z"},{"number":13,"title":"Two","labels":[{"name":"ready"}],"createdAt":"2024-01-01T00:00:02Z"},{"number":14,"title":"Three","labels":[{"name":"ready"}],"createdAt":"2024-01-01T00:00:03Z"},{"number":15,"title":"Four","labels":[{"name":"ready"}],"createdAt":"2024-01-01T00:00:04Z"},{"number":16,"title":"Five","labels":[{"name":"ready"}],"createdAt":"2024-01-01T00:00:05Z"}]' ;;
esac
"#;
        let _fake = FakeGh::new(body);
        let issues = list_ready_issues(&repo("owner/name"), "ready").unwrap();
        let numbers: Vec<i64> = issues.iter().map(|issue| issue.number).collect();
        assert_eq!(numbers, vec![12, 15]);
    }

    #[test]
    fn list_ready_issues_skips_issues_blocked_by_open_dependency() {
        let body = r#"case "$*" in
  *"api user"*) printf '%s' '{"login":"owner"}' ;;
  *"/events"*) printf '%s' '[[{"event":"labeled","label":{"name":"ready"},"actor":{"login":"owner"}}]]' ;;
  *) printf '%s' '[{"number":12,"title":"Open blocker","labels":[{"name":"ready"}],"createdAt":"2024-01-01T00:00:01Z","blockedBy":{"nodes":[{"number":10,"state":"OPEN"}],"totalCount":1}},{"number":13,"title":"Closed blocker","labels":[{"name":"ready"}],"createdAt":"2024-01-01T00:00:02Z","blockedBy":{"nodes":[{"number":10,"state":"CLOSED"}],"totalCount":1}},{"number":14,"title":"No blocker","labels":[{"name":"ready"}],"createdAt":"2024-01-01T00:00:03Z","blockedBy":{"nodes":[],"totalCount":0}},{"number":15,"title":"Truncated blockers","labels":[{"name":"ready"}],"createdAt":"2024-01-01T00:00:04Z","blockedBy":{"nodes":[{"number":11,"state":"CLOSED"}],"totalCount":51}}]' ;;
esac
"#;
        let _fake = FakeGh::new(body);
        let issues = list_ready_issues(&repo("owner/name"), "ready").unwrap();
        let numbers: Vec<i64> = issues.iter().map(|issue| issue.number).collect();
        assert_eq!(numbers, vec![13, 14]);
    }

    #[test]
    fn issue_details_parses_labels_and_comments() {
        let body = r#"printf '%s' '{"title":"Task","body":"Details","state":"OPEN","labels":[{"name":"ready"}],"comments":[{"id":"IC_node","author":{"login":"alice"},"body":"hi","createdAt":"2024-02-03T04:05:06Z","url":"https://github.com/owner/name/issues/5#issuecomment-999"},{"id":77,"user":{"login":"bob"},"body":"ok","created_at":"2024-02-04T00:00:00Z"}]}'
"#;
        let fake = FakeGh::new(body);
        let details = issue_details(&repo("owner/name"), 5).unwrap();
        assert_eq!(details.title, "Task");
        assert_eq!(details.body, "Details");
        assert_eq!(details.state, "OPEN");
        assert_eq!(details.labels, vec!["ready".to_string()]);
        assert_eq!(
            details.comments,
            vec![
                IssueComment {
                    id: "999".to_string(),
                    author: Some("alice".to_string()),
                    body: "hi".to_string(),
                    created_at: "2024-02-03T04:05:06Z".to_string(),
                },
                IssueComment {
                    id: "77".to_string(),
                    author: Some("bob".to_string()),
                    body: "ok".to_string(),
                    created_at: "2024-02-04T00:00:00Z".to_string(),
                },
            ]
        );
        assert_eq!(
            fake.only_call(),
            vec![
                "issue",
                "view",
                "5",
                "--json",
                "title,body,state,labels,comments",
                "--repo",
                "owner/name"
            ]
        );
    }

    #[test]
    fn edit_issue_labels_exact_argv_and_empty_lists() {
        let fake = FakeGh::new("exit 0\n");
        edit_issue_labels(&repo("owner/name"), 12, &["working"], &["ready", "blocked"]).unwrap();
        assert_eq!(
            fake.only_call(),
            vec![
                "issue",
                "edit",
                "12",
                "--add-label",
                "working",
                "--remove-label",
                "ready,blocked",
                "--repo",
                "owner/name"
            ]
        );
        drop(fake);

        let fake = FakeGh::new("exit 0\n");
        edit_issue_labels(&repo("owner/name"), 12, &[], &["ready"]).unwrap();
        assert_eq!(
            fake.only_call(),
            vec![
                "issue",
                "edit",
                "12",
                "--remove-label",
                "ready",
                "--repo",
                "owner/name"
            ]
        );
        drop(fake);

        let fake = FakeGh::new("exit 0\n");
        edit_issue_labels(&repo("owner/name"), 12, &[], &[]).unwrap();
        assert!(fake.calls().is_empty());
        drop(fake);
    }

    #[test]
    fn list_and_ensure_labels() {
        let fake = FakeGh::new(
            r#"printf '%s' '[{"name":"Ready"},{"name":"blocked"}]'
"#,
        );
        assert_eq!(
            list_labels(&repo("owner/name")).unwrap(),
            vec!["Ready".to_string(), "blocked".to_string()]
        );
        assert_eq!(
            fake.only_call(),
            vec![
                "label",
                "list",
                "--limit",
                "1000",
                "--json",
                "name",
                "--repo",
                "owner/name"
            ]
        );
        drop(fake);

        let fake = FakeGh::new(
            r#"printf '%s' '[{"name":"ready"}]'
"#,
        );
        ensure_label(&repo("owner/name"), "Ready", "0e8a16", "Ready for work").unwrap();
        assert_eq!(fake.calls().len(), 1);
        drop(fake);

        let fake = FakeGh::new(
            r#"if [ "$1" = "label" ] && [ "$2" = "list" ]; then
  printf '%s' '[{"name":"ready"}]'
else
  exit 0
fi
"#,
        );
        ensure_label(
            &repo("owner/name"),
            "working",
            "fbca04",
            "One run owns the issue",
        )
        .unwrap();
        let calls = fake.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1],
            vec![
                "label",
                "create",
                "working",
                "--color",
                "fbca04",
                "--description",
                "One run owns the issue",
                "--repo",
                "owner/name"
            ]
        );
        drop(fake);
    }

    #[test]
    fn find_open_pr_matches_only_exact_fixes_line() {
        let body = r#"printf '%s' '[{"number":1,"body":"This fixes #12 inline","headRefName":"other"},{"number":2,"body":"Fixes #123\n","headRefName":"other2"},{"number":3,"body":"Summary\n\nFixes #12\n\nMore text","headRefName":"lumen/issue-12-fix"}]'
"#;
        let fake = FakeGh::new(body);
        let pr = find_open_pr_for_issue(&repo("owner/name"), 12)
            .unwrap()
            .unwrap();
        assert_eq!(pr.number, 3);
        assert_eq!(pr.head_branch, "lumen/issue-12-fix");
        assert_eq!(
            fake.only_call(),
            vec![
                "pr",
                "list",
                "--state",
                "open",
                "--limit",
                "1000",
                "--json",
                "number,body,headRefName",
                "--repo",
                "owner/name"
            ]
        );
    }

    #[test]
    fn find_open_pr_returns_none_without_exact_line() {
        let _fake = FakeGh::new(
            r#"printf '%s' '[{"number":1,"body":"Fixes #123","headRefName":"b"},{"number":2,"body":"See Fixes #12 above","headRefName":"c"}]'
"#,
        );
        assert!(find_open_pr_for_issue(&repo("owner/name"), 12)
            .unwrap()
            .is_none());
    }

    #[test]
    fn create_pr_exact_argv_and_parses_number() {
        let fake = FakeGh::new("echo 'https://github.com/owner/name/pull/42'\n");
        let path = Path::new("/tmp/pr-body.md");
        let number = create_pr(
            &repo("owner/name"),
            "main",
            "lumen/issue-12-fix",
            "Fix bug",
            path,
        )
        .unwrap();
        assert_eq!(number, 42);
        assert_eq!(
            fake.only_call(),
            vec![
                "pr",
                "create",
                "--base",
                "main",
                "--head",
                "lumen/issue-12-fix",
                "--title",
                "Fix bug",
                "--body-file",
                "/tmp/pr-body.md",
                "--repo",
                "owner/name"
            ]
        );
    }

    #[test]
    fn view_pr_parses_fields_and_missing_merge_commit() {
        let fake = FakeGh::new(
            r#"printf '%s' '{"state":"OPEN","number":42,"url":"https://github.com/owner/name/pull/42","body":"Fixes #12","headRefName":"lumen/issue-12-fix","headRefOid":"abc123","baseRefName":"main","title":"Fix bug"}'
"#,
        );
        let view = view_pr(&repo("owner/name"), 42).unwrap();
        assert_eq!(view.state, "OPEN");
        assert_eq!(view.number, 42);
        assert_eq!(view.url, "https://github.com/owner/name/pull/42");
        assert_eq!(view.body, "Fixes #12");
        assert_eq!(view.head_branch, "lumen/issue-12-fix");
        assert_eq!(view.head_sha, "abc123");
        assert_eq!(view.base_branch, "main");
        assert_eq!(view.merge_commit, None);
        assert_eq!(view.title, "Fix bug");
        assert_eq!(
            fake.only_call(),
            vec![
                "pr",
                "view",
                "42",
                "--json",
                "state,number,url,body,headRefName,headRefOid,baseRefName,mergeCommit,title",
                "--repo",
                "owner/name"
            ]
        );
        drop(fake);

        let _fake = FakeGh::new(
            r#"printf '%s' '{"state":"MERGED","number":42,"url":"u","body":null,"headRefName":"b","headRefOid":"abc","baseRefName":"main","mergeCommit":{"oid":"def456"},"title":"t"}'
"#,
        );
        let view = view_pr(&repo("owner/name"), 42).unwrap();
        assert_eq!(view.merge_commit, Some("def456".to_string()));
        assert_eq!(view.body, "");
    }

    #[test]
    fn edit_pr_body_exact_argv() {
        let fake = FakeGh::new("exit 0\n");
        edit_pr_body(&repo("owner/name"), 42, Path::new("/tmp/pr-body.md")).unwrap();
        assert_eq!(
            fake.only_call(),
            vec![
                "pr",
                "edit",
                "42",
                "--body-file",
                "/tmp/pr-body.md",
                "--repo",
                "owner/name"
            ]
        );
    }

    #[test]
    fn list_pr_checks_parses_pending_and_failing_json_on_nonzero_exit() {
        let body = r#"printf '%s' '[{"name":"test","state":"PENDING","bucket":"pending","link":"https://example.test/1"},{"name":"lint","state":"FAILURE","bucket":"fail","link":"https://example.test/2"}]'
exit 8
"#;
        let fake = FakeGh::new(body);
        let checks = list_pr_checks(&repo("owner/name"), 42).unwrap();
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].name, "test");
        assert_eq!(checks[0].state, "PENDING");
        assert_eq!(checks[0].bucket.as_deref(), Some("pending"));
        assert_eq!(checks[0].link, "https://example.test/1");
        assert_eq!(checks[1].bucket.as_deref(), Some("fail"));
        assert_eq!(
            fake.only_call(),
            vec![
                "pr",
                "checks",
                "42",
                "--json",
                "name,state,bucket,link",
                "--repo",
                "owner/name"
            ]
        );
    }

    #[test]
    fn list_pr_checks_rejects_malformed_json() {
        let fake = FakeGh::new("echo 'not json'\nexit 0\n");
        let err = list_pr_checks(&repo("owner/name"), 42).unwrap_err();
        assert!(matches!(err, LumenError::Runtime(_)));
        assert!(err.message().contains("could not parse"));
        drop(fake);

        let _fake = FakeGh::new("echo 'not json'\nexit 2\n");
        let err = list_pr_checks(&repo("owner/name"), 42).unwrap_err();
        assert!(matches!(err, LumenError::CommandFailed { code: 2, .. }));
    }

    #[test]
    fn comment_commands_exact_argv() {
        let fake = FakeGh::new(
            r#"printf '%s' '[{"id":55,"user":{"login":"alice"},"body":"first","created_at":"2024-01-01T00:00:00Z"}]'
"#,
        );
        let comments = list_comments(&repo("owner/name"), 12).unwrap();
        assert_eq!(
            comments,
            vec![IssueComment {
                id: "55".to_string(),
                author: Some("alice".to_string()),
                body: "first".to_string(),
                created_at: "2024-01-01T00:00:00Z".to_string(),
            }]
        );
        assert_eq!(
            fake.only_call(),
            vec!["api", "repos/owner/name/issues/12/comments?per_page=100"]
        );
        drop(fake);

        let fake = FakeGh::new("exit 0\n");
        create_comment(&repo("owner/name"), 12, "hello\nworld").unwrap();
        assert_eq!(
            fake.only_call(),
            vec![
                "api",
                "repos/owner/name/issues/12/comments",
                "--method",
                "POST",
                "--raw-field",
                "body=hello\nworld"
            ]
        );
        drop(fake);

        let fake = FakeGh::new("exit 0\n");
        update_comment(&repo("owner/name"), "55", "updated").unwrap();
        assert_eq!(
            fake.only_call(),
            vec![
                "api",
                "repos/owner/name/issues/comments/55",
                "--method",
                "PATCH",
                "--raw-field",
                "body=updated"
            ]
        );
        drop(fake);
    }

    #[test]
    fn merge_pr_squash_exact_argv() {
        let fake = FakeGh::new("exit 0\n");
        merge_pr_squash(&repo("owner/name"), 42, true).unwrap();
        assert_eq!(
            fake.only_call(),
            vec![
                "pr",
                "merge",
                "42",
                "--squash",
                "--delete-branch",
                "--repo",
                "owner/name"
            ]
        );
        drop(fake);

        let fake = FakeGh::new("exit 0\n");
        merge_pr_squash(&repo("owner/name"), 42, false).unwrap();
        assert_eq!(
            fake.only_call(),
            vec!["pr", "merge", "42", "--squash", "--repo", "owner/name"]
        );
        drop(fake);
    }

    #[test]
    fn commit_check_runs_exact_argv_and_parsing() {
        let fake = FakeGh::new(
            r#"printf '%s' '{"total_count":2,"check_runs":[{"name":"build","status":"completed","conclusion":"success","details_url":"https://example.test/build"},{"name":"test","status":"in_progress","conclusion":null,"html_url":"https://example.test/test"}]}'
"#,
        );
        let result = commit_check_runs(&repo("owner/name"), "abc123").unwrap();
        assert_eq!(
            result.commit_url.as_deref(),
            Some("https://github.com/owner/name/commit/abc123")
        );
        assert_eq!(
            result.check_runs,
            vec![
                CommitCheckRun {
                    name: "build".to_string(),
                    status: "completed".to_string(),
                    conclusion: Some("success".to_string()),
                    link: Some("https://example.test/build".to_string()),
                },
                CommitCheckRun {
                    name: "test".to_string(),
                    status: "in_progress".to_string(),
                    conclusion: None,
                    link: Some("https://example.test/test".to_string()),
                },
            ]
        );
        assert_eq!(
            fake.only_call(),
            vec![
                "api",
                "repos/owner/name/commits/abc123/check-runs?per_page=100"
            ]
        );
        drop(fake);

        let _fake = FakeGh::new(
            r#"printf '%s' '{"commit_url":"https://github.example/commit/abc123","check_runs":[]}'
"#,
        );
        let result = commit_check_runs(&repo("owner/name"), "abc123").unwrap();
        assert_eq!(
            result.commit_url.as_deref(),
            Some("https://github.example/commit/abc123")
        );
        assert!(result.check_runs.is_empty());
    }

    #[test]
    fn create_issue_exact_argv_and_parses_number_and_url() {
        let fake = FakeGh::new("echo 'https://github.com/owner/name/issues/77'\n");
        let issue = create_issue(
            &repo("owner/name"),
            "Base branch CI failed",
            "See #42\nMerge abc",
        )
        .unwrap();
        assert_eq!(
            issue,
            CreatedIssue {
                number: 77,
                url: "https://github.com/owner/name/issues/77".to_string(),
            }
        );
        assert_eq!(
            fake.only_call(),
            vec![
                "issue",
                "create",
                "--title",
                "Base branch CI failed",
                "--body",
                "See #42\nMerge abc",
                "--repo",
                "owner/name"
            ]
        );
    }
}
