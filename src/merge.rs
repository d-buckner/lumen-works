use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::{Question, RunLog};
use crate::config::{self, Ctx};
use crate::error::LumenError;
use crate::git;
use crate::github::{self, CreatedIssue, IssueComment};
use crate::run;
use crate::store::{Repo, Run, Store};

const HIGH_RISK_WORDS: &[&str] = &[
    "auth",
    "oauth",
    "oidc",
    "session",
    "secret",
    "crypto",
    "password",
    "token",
    "login",
    "permission",
    "rbac",
    "acl",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScopeReport {
    pub changed_files: Vec<String>,
    pub line_count: u64,
    pub high_risk_paths: Vec<String>,
    pub new_dependencies: Vec<String>,
    pub new_files: Vec<String>,
    pub out_of_scope_new_files: Vec<String>,
    pub schema_changes: Vec<String>,
    pub public_contract_changes: Vec<String>,
    pub unplanned_abstractions: Vec<String>,
    pub risk_reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskDecision {
    pub requires_human: bool,
    pub reasons: Vec<String>,
    pub report: ScopeReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskScope {
    pub has_files_or_areas: bool,
    pub files_or_areas: Vec<String>,
    pub allowed_new_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiffLine {
    path: String,
    added: bool,
    text: String,
}

fn issue_section(body: &str, headings: &[&str]) -> Option<String> {
    let mut lines = body.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_end();
        if let Some(title) = trimmed.strip_prefix("## ") {
            let title = title.trim();
            if headings.iter().any(|h| h.eq_ignore_ascii_case(title)) {
                let mut out = Vec::new();
                for next in lines.by_ref() {
                    if next.trim_start().starts_with('#') {
                        break;
                    }
                    out.push(next);
                }
                return Some(out.join("\n"));
            }
        }
    }
    None
}

pub fn parse_issue_section(body: &str, headings: &[&str]) -> Option<String> {
    issue_section(body, headings)
}

fn parse_bullets(section: &str) -> Vec<String> {
    let mut items = Vec::new();
    for line in section.lines() {
        let trimmed = line.trim();
        let bullet = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "));
        let Some(rest) = bullet else { continue };
        let mut item = rest.trim();
        if let Some(after) = item.strip_prefix('`') {
            if let Some(end) = after.find('`') {
                item = &after[..end];
            }
        } else if let Some(first) = item.split_whitespace().next() {
            item = first;
        }
        let item = item.trim();
        if !item.is_empty() {
            items.push(item.to_string());
        }
    }
    items
}

fn looks_like_path(entry: &str) -> bool {
    if entry.ends_with('/') || entry.contains('/') {
        return true;
    }
    entry
        .rsplit('/')
        .next()
        .is_some_and(|name| name.contains('.'))
}

pub fn parse_task_scope(body: &str) -> TaskScope {
    let files_section = issue_section(body, &["Files or areas", "Files", "Areas"]);
    let has_files_or_areas = files_section.is_some();
    let files_or_areas = files_section.map(|s| parse_bullets(&s)).unwrap_or_default();
    let allowed_new_files = issue_section(body, &["Allowed new files or symbols"])
        .map(|s| {
            parse_bullets(&s)
                .into_iter()
                .filter(|e| looks_like_path(e))
                .collect()
        })
        .unwrap_or_default();
    TaskScope {
        has_files_or_areas,
        files_or_areas,
        allowed_new_files,
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

fn contains_whole_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let h: Vec<char> = haystack.chars().collect();
    let n: Vec<char> = needle.chars().collect();
    if n.len() > h.len() {
        return false;
    }
    let lower_h: Vec<char> = h.iter().map(|c| c.to_ascii_lowercase()).collect();
    let lower_n: Vec<char> = n.iter().map(|c| c.to_ascii_lowercase()).collect();
    let mut i = 0;
    while i + n.len() <= h.len() {
        if lower_h[i..i + n.len()] == lower_n[..] {
            let before_ok = i == 0 || !is_word_char(h[i - 1]);
            let after = i + n.len();
            let after_ok = after == h.len() || !is_word_char(h[after]);
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn matches_allowed_path(path: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|entry| {
        if entry.ends_with('/') {
            path.starts_with(entry.as_str())
        } else {
            path == entry
        }
    })
}

pub fn validate_high_risk_paths(entries: &[String]) -> Result<(), LumenError> {
    for raw in entries {
        let entry = raw.trim();
        if entry.is_empty() {
            return Err(LumenError::Usage(
                "high-risk path must not be empty".to_string(),
            ));
        }
        if entry.starts_with('/') {
            return Err(LumenError::Usage(format!(
                "high-risk path '{raw}' must be relative"
            )));
        }
        if entry
            .chars()
            .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
        {
            return Err(LumenError::Usage(format!(
                "high-risk path '{raw}' must not contain glob characters"
            )));
        }
        let check = entry.trim_end_matches('/');
        if check.is_empty() {
            return Err(LumenError::Usage(format!(
                "high-risk path '{raw}' is not valid"
            )));
        }
        for segment in check.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(LumenError::Usage(format!(
                    "high-risk path '{raw}' has an invalid segment"
                )));
            }
        }
    }
    Ok(())
}

fn path_hits_high_risk(path: &str, entries: &[String]) -> bool {
    for entry in entries {
        if entry.ends_with('/') {
            if path.starts_with(entry.as_str()) {
                return true;
            }
        } else if path == entry {
            return true;
        }
    }
    let lower = path.to_ascii_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| !token.is_empty() && HIGH_RISK_WORDS.contains(&token))
}

fn is_manifest(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(
        name,
        "Cargo.toml"
            | "Cargo.lock"
            | "package.json"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lockb"
            | "go.mod"
            | "go.sum"
            | "pyproject.toml"
            | "poetry.lock"
            | "Pipfile"
            | "Pipfile.lock"
            | "Gemfile"
            | "Gemfile.lock"
            | "composer.json"
            | "composer.lock"
    ) || (name.starts_with("requirements") && name.ends_with(".txt"))
}

fn is_lockfile(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(
        name,
        "Cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lockb"
            | "go.sum"
            | "poetry.lock"
            | "Pipfile.lock"
            | "Gemfile.lock"
            | "composer.lock"
    )
}

fn first_identifier_token(line: &str) -> Option<String> {
    let chars: Vec<char> = line.trim().chars().collect();
    let mut i = 0;
    while i < chars.len() && !(chars[i].is_alphabetic() || chars[i] == '_') {
        i += 1;
    }
    if i >= chars.len() {
        return None;
    }
    let start = i;
    while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '-') {
        i += 1;
    }
    Some(chars[start..i].iter().collect())
}

fn is_comment_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('#') || t.starts_with("//") || t.starts_with(';')
}

fn parse_diff_lines(diff: &str) -> Vec<DiffLine> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut old_path: Option<String> = None;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let mut parts = rest.split_whitespace();
            if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
                let a = a.strip_prefix("a/").unwrap_or(a);
                let b = b.strip_prefix("b/").unwrap_or(b);
                current = if b == "/dev/null" || b.is_empty() {
                    a.to_string()
                } else {
                    b.to_string()
                };
            }
            old_path = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            let path = rest.split('\t').next().unwrap_or(rest).trim();
            let path = path.strip_prefix("a/").unwrap_or(path);
            old_path = Some(path.to_string());
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            let path = rest.split('\t').next().unwrap_or(rest).trim();
            if path == "/dev/null" {
                if let Some(old) = &old_path {
                    current = old.clone();
                }
            } else {
                current = path.strip_prefix("b/").unwrap_or(path).to_string();
            }
            continue;
        }
        if line.starts_with('+') && !line.starts_with("+++") {
            out.push(DiffLine {
                path: current.clone(),
                added: true,
                text: line[1..].to_string(),
            });
        } else if line.starts_with('-') && !line.starts_with("---") {
            out.push(DiffLine {
                path: current.clone(),
                added: false,
                text: line[1..].to_string(),
            });
        }
    }
    out
}

fn contains_ddl(line: &str) -> bool {
    let upper = line.to_ascii_uppercase();
    ["CREATE TABLE", "ALTER TABLE", "DROP TABLE", "CREATE INDEX"]
        .iter()
        .any(|kw| upper.contains(kw))
}

fn is_public_contract_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.starts_with("api/")
        || lower.contains("/api/")
        || lower.starts_with("proto/")
        || lower.contains("/proto/")
        || lower.contains("openapi")
}

fn public_decl_line(line: &str, path: &str) -> bool {
    if path.starts_with("tests/") || path.contains("/tests/") {
        return false;
    }
    let t = line.trim_start();
    if t.starts_with("pub(crate)") || t.starts_with("pub(super)") {
        return false;
    }
    const RUST_PREFIXES: &[&str] = &[
        "pub fn ",
        "pub struct ",
        "pub enum ",
        "pub trait ",
        "pub const ",
        "pub static ",
        "pub type ",
        "pub mod ",
    ];
    if RUST_PREFIXES.iter().any(|p| t.starts_with(p)) {
        return true;
    }
    if let Some(rest) = t.strip_prefix("func ") {
        return rest.chars().next().is_some_and(|c| c.is_uppercase());
    }
    if let Some(rest) = t.strip_prefix("type ") {
        return rest.chars().next().is_some_and(|c| c.is_uppercase());
    }
    false
}

fn abstraction_name(line: &str) -> Option<String> {
    let t = line.trim_start();
    let rest = t
        .strip_prefix("pub trait ")
        .or_else(|| t.strip_prefix("trait "))
        .or_else(|| t.strip_prefix("interface "))
        .or_else(|| t.strip_prefix("export interface "))
        .or_else(|| t.strip_prefix("abstract class "))
        .or_else(|| t.strip_prefix("export abstract class "))?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn is_unplanned_abstraction_path(path: &str) -> bool {
    path.starts_with("plugins/")
        || path.contains("/plugins/")
        || path.starts_with("framework/")
        || path.contains("/framework/")
}

pub fn classify_diff(
    ctx: &Ctx,
    repo: &str,
    base: &str,
    head: &str,
    issue_body: &str,
    high_risk_paths: &[String],
    _max_auto_diff_lines: u32,
) -> Result<ScopeReport, LumenError> {
    validate_high_risk_paths(high_risk_paths)?;
    let clone = ctx.repo_dir(repo)?;
    let entries = git::diff_name_status(&clone, base, head)?;
    let stats = git::diff_numstat(&clone, base, head)?;
    let diff_text = git::diff_text(&clone, base, head)?;
    let lines = parse_diff_lines(&diff_text);
    let scope = parse_task_scope(issue_body);

    let changed_files: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
    let new_files: Vec<String> = entries
        .iter()
        .filter(|e| e.status.starts_with('A'))
        .map(|e| e.path.clone())
        .collect();
    let line_count: u64 = stats.iter().map(|s| s.added + s.deleted).sum();

    let high_risk: Vec<String> = changed_files
        .iter()
        .filter(|p| path_hits_high_risk(p, high_risk_paths))
        .cloned()
        .collect();

    let mut out_of_scope_new_files = Vec::new();
    for path in &new_files {
        let allowed_by_scope = matches_allowed_path(path, &scope.files_or_areas)
            || matches_allowed_path(path, &scope.allowed_new_files);
        if allowed_by_scope {
            continue;
        }
        if !scope.has_files_or_areas && scope.allowed_new_files.is_empty() {
            let parent = path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            let dir_has_changed = changed_files.iter().any(|other| {
                other != path && other.rsplit_once('/').map(|(p, _)| p).unwrap_or("") == parent
            });
            if dir_has_changed {
                continue;
            }
        }
        out_of_scope_new_files.push(path.clone());
    }

    let mut new_dependencies = Vec::new();
    let mut manifest_paths_with_added: Vec<String> = Vec::new();
    for line in &lines {
        if !line.added || !is_manifest(&line.path) {
            continue;
        }
        if is_lockfile(&line.path) {
            if !manifest_paths_with_added.contains(&line.path) {
                manifest_paths_with_added.push(line.path.clone());
            }
            continue;
        }
        if line.text.trim().is_empty() || is_comment_line(&line.text) {
            continue;
        }
        let token = first_identifier_token(&line.text).unwrap_or_default();
        let authorized = !token.is_empty() && contains_whole_word(issue_body, &token);
        if !authorized {
            let entry = format!("{}: {}", line.path, line.text.trim());
            if !new_dependencies.contains(&entry) {
                new_dependencies.push(entry);
            }
        }
    }
    for lock in manifest_paths_with_added {
        if !contains_whole_word(issue_body, &lock) {
            if !new_dependencies.contains(&lock) {
                new_dependencies.push(lock);
            }
        }
    }

    let mut schema_changes = Vec::new();
    for path in &changed_files {
        let lower = path.to_ascii_lowercase();
        let name = lower.rsplit('/').next().unwrap_or(&lower);
        if lower.split('/').any(|s| s == "migrations")
            || name.contains("migration")
            || name.ends_with(".sql")
        {
            if !schema_changes.contains(path) {
                schema_changes.push(path.clone());
            }
        }
    }
    for line in &lines {
        if contains_ddl(&line.text) && !schema_changes.contains(&line.path) {
            schema_changes.push(line.path.clone());
        }
    }

    let mut public_contract_changes = Vec::new();
    for path in &changed_files {
        if is_public_contract_path(path) && !public_contract_changes.contains(path) {
            public_contract_changes.push(path.clone());
        }
    }
    for line in &lines {
        if public_decl_line(&line.text, &line.path) && !public_contract_changes.contains(&line.path)
        {
            public_contract_changes.push(line.path.clone());
        }
    }

    let mut unplanned_abstractions = Vec::new();
    for path in &new_files {
        if is_unplanned_abstraction_path(path)
            && !contains_whole_word(issue_body, path)
            && !matches_allowed_path(path, &scope.files_or_areas)
            && !matches_allowed_path(path, &scope.allowed_new_files)
            && !unplanned_abstractions.contains(path)
        {
            unplanned_abstractions.push(path.clone());
        }
    }
    for line in &lines {
        if !line.added {
            continue;
        }
        if let Some(name) = abstraction_name(&line.text) {
            let authorized = contains_whole_word(issue_body, &name)
                || contains_whole_word(issue_body, &line.path)
                || matches_allowed_path(&line.path, &scope.files_or_areas)
                || matches_allowed_path(&line.path, &scope.allowed_new_files);
            if !authorized && !unplanned_abstractions.contains(&line.path) {
                unplanned_abstractions.push(line.path.clone());
            }
        }
    }

    let mut report = ScopeReport {
        changed_files,
        line_count,
        high_risk_paths: high_risk,
        new_dependencies,
        new_files,
        out_of_scope_new_files,
        schema_changes,
        public_contract_changes,
        unplanned_abstractions,
        risk_reasons: Vec::new(),
    };
    report.risk_reasons = base_risk_reasons(&report);
    Ok(report)
}

fn base_risk_reasons(report: &ScopeReport) -> Vec<String> {
    let mut reasons = Vec::new();
    for path in &report.high_risk_paths {
        reasons.push(format!("changed file '{path}' touches a high-risk path"));
    }
    for path in &report.schema_changes {
        reasons.push(format!("schema or migration change in '{path}'"));
    }
    for entry in &report.new_dependencies {
        reasons.push(format!("unauthorized dependency change: {entry}"));
    }
    reasons
}

pub fn risk_gate(
    mut report: ScopeReport,
    issue_labels: &[String],
    max_auto_diff_lines: u32,
) -> RiskDecision {
    let mut reasons = base_risk_reasons(&report);
    if report.line_count > u64::from(max_auto_diff_lines) {
        reasons.push(format!(
            "diff has {} changed lines, above the limit of {}",
            report.line_count, max_auto_diff_lines
        ));
    }
    for label in issue_labels {
        if label.eq_ignore_ascii_case(config::LABEL_SECURITY)
            || label.eq_ignore_ascii_case(config::LABEL_HUMAN_REVIEW)
        {
            reasons.push(format!("issue has the '{label}' label"));
        }
    }
    let mut dedup: Vec<String> = Vec::new();
    for reason in reasons {
        if !dedup.contains(&reason) {
            dedup.push(reason);
        }
    }
    report.risk_reasons = dedup.clone();
    RiskDecision {
        requires_human: !dedup.is_empty(),
        reasons: dedup,
        report,
    }
}

const TRANSIENT_RETRY_SLEEP_SECS: u64 = 1;

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn combine_output(stdout: &str, stderr: &str) -> String {
    let mut parts = Vec::new();
    if !stderr.trim().is_empty() {
        parts.push(stderr.trim().to_string());
    }
    if !stdout.trim().is_empty() {
        parts.push(stdout.trim().to_string());
    }
    parts.join("\n")
}

fn parse_string_list(raw: Option<&str>, field: &str) -> Result<Vec<String>, LumenError> {
    match raw.map(str::trim) {
        None | Some("") => Ok(Vec::new()),
        Some(text) => serde_json::from_str::<Vec<String>>(text).map_err(|e| {
            LumenError::Runtime(format!(
                "repository {field} is not a JSON string array: {e}"
            ))
        }),
    }
}

pub struct MergeLock {
    file: File,
    #[cfg(test)]
    path: PathBuf,
}

impl MergeLock {
    pub fn acquire(ctx: &Ctx, repo: &str, log: &RunLog) -> Result<Self, LumenError> {
        let path = ctx.merge_lock_path(repo)?;
        config::ensure_private_dir(&ctx.locks_dir())?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| {
                LumenError::Runtime(format!(
                    "could not open merge lock '{}': {e}",
                    path.display()
                ))
            })?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                log.log(&format!("waiting for merge lock for {repo}"));
                file.lock().map_err(|e| {
                    LumenError::Runtime(format!(
                        "could not lock merge lock '{}': {e}",
                        path.display()
                    ))
                })?;
            }
            Err(TryLockError::Error(e)) => {
                return Err(LumenError::Runtime(format!(
                    "could not lock merge lock '{}': {e}",
                    path.display()
                )))
            }
        }
        log.log(&format!("acquired merge lock for {repo}"));
        Ok(Self {
            file,
            #[cfg(test)]
            path,
        })
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for MergeLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub fn paused_reason(ctx: &Ctx) -> Result<Option<String>, LumenError> {
    match fs::read_to_string(ctx.paused_path()) {
        Ok(text) => Ok(Some(text.trim().to_string())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(LumenError::Runtime(format!(
            "could not read queue pause file '{}': {e}",
            ctx.paused_path().display()
        ))),
    }
}

pub fn check_queue_pause(
    ctx: &Ctx,
    log: &RunLog,
    store: &Store,
    run_id: i64,
) -> Result<bool, LumenError> {
    let Some(reason) = paused_reason(ctx)? else {
        return Ok(false);
    };
    if reason.is_empty() {
        log.log("queue is paused");
    } else {
        log.log(&format!("queue is paused: {reason}"));
    }
    store.set_run_lease(run_id, unix_now())?;
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    Ready { pr: github::PrView },
    AlreadyMerged { pr: github::PrView },
    Blocked { reason: String, question: Question },
    ReviewRequired { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewSummary {
    pub run_id: Option<i64>,
    pub head_sha: String,
    pub verdict: String,
    pub findings: Vec<Value>,
    pub evidence: Vec<String>,
}

fn parse_review_marker(body: &str) -> Option<ReviewSummary> {
    let start = body.find("<!-- lumen:review")?;
    let rest = &body[start + "<!-- lumen:review".len()..];
    let end = rest.find("-->")?;
    let inner = rest[..end].trim();
    let mut tokens = inner.split_whitespace();
    let first = tokens.next()?;
    let second = tokens.next()?;
    let json_text = tokens.collect::<Vec<_>>().join(" ");
    let run_id = first.strip_prefix("run=").and_then(|v| v.parse().ok());
    let head_sha = second.strip_prefix("head=")?.to_string();
    if json_text.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(&json_text).ok()?;
    let verdict = value.get("verdict")?.as_str()?.to_string();
    let findings = value
        .get("findings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let evidence = value
        .get("evidence")
        .or_else(|| value.get("commands"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some(ReviewSummary {
        run_id,
        head_sha,
        verdict,
        findings,
        evidence,
    })
}

fn latest_review_summary(comments: &[IssueComment]) -> Option<ReviewSummary> {
    let mut latest = None;
    for comment in comments {
        if let Some(summary) = parse_review_marker(&comment.body) {
            latest = Some(summary);
        }
    }
    latest
}

pub fn check_merge_gate(repo: &Repo, run: &Run, log: &RunLog) -> Result<GateDecision, LumenError> {
    let pr_number = run
        .pr_number
        .ok_or_else(|| LumenError::Runtime(format!("run {} has no pull request number", run.id)))?;
    let pr = github::view_pr(repo, pr_number)?;
    if pr.state.eq_ignore_ascii_case("MERGED") {
        log.log(&format!("merge gate: PR #{pr_number} is already merged"));
        return Ok(GateDecision::AlreadyMerged { pr });
    }
    if !pr.state.eq_ignore_ascii_case("OPEN") {
        let reason = format!("PR #{pr_number} is {} and not open for merge", pr.state);
        log.log(&format!("merge gate blocked: {reason}"));
        return Ok(GateDecision::Blocked {
            reason,
            question: Question {
                summary: "The pull request is closed without merge. Should I reopen it or cancel?"
                    .to_string(),
                options: vec![
                    "Reopen the pull request".to_string(),
                    "Take over manually".to_string(),
                    "Cancel".to_string(),
                ],
                recommended: 0,
            },
        });
    }
    let expected_head = run
        .head_sha
        .clone()
        .ok_or_else(|| LumenError::Runtime(format!("run {} has no reviewed head SHA", run.id)))?;
    if pr.head_sha != expected_head {
        let reason = format!(
            "PR head {} does not match the reviewed head {expected_head}",
            pr.head_sha
        );
        log.log(&format!("merge gate blocked: {reason}"));
        return Ok(GateDecision::Blocked {
            reason,
            question: Question {
                summary: "PR head changed after review. Should I review the new head or take over?"
                    .to_string(),
                options: vec![
                    "Review new head".to_string(),
                    "Take over manually".to_string(),
                    "Cancel".to_string(),
                ],
                recommended: 0,
            },
        });
    }
    let comments = github::list_comments(repo, pr_number)?;
    let Some(summary) = latest_review_summary(&comments) else {
        let reason = format!("PR #{pr_number} has no review summary marker");
        log.log(&format!("merge gate needs review: {reason}"));
        return Ok(GateDecision::ReviewRequired { reason });
    };
    if summary.head_sha != pr.head_sha {
        let reason = format!(
            "latest review covers head {}, not {}",
            summary.head_sha, pr.head_sha
        );
        log.log(&format!("merge gate needs review: {reason}"));
        return Ok(GateDecision::ReviewRequired { reason });
    }
    if !summary.verdict.eq_ignore_ascii_case("pass") {
        let reason = format!("latest review verdict is '{}'", summary.verdict);
        log.log(&format!("merge gate needs review: {reason}"));
        return Ok(GateDecision::ReviewRequired { reason });
    }
    if !summary.findings.is_empty() {
        let reason = format!(
            "review summary for {} has {} unresolved findings",
            pr.head_sha,
            summary.findings.len()
        );
        log.log(&format!("merge gate needs review: {reason}"));
        return Ok(GateDecision::ReviewRequired { reason });
    }
    log.log(&format!(
        "merge gate ready: PR #{pr_number} is open at {}",
        pr.head_sha
    ));
    Ok(GateDecision::Ready { pr })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchUpdateOutcome {
    UpToDate,
    Rebased { head_sha: String, base_sha: String },
    Conflict { output: String },
}

fn worktree_git_dir(worktree: &Path) -> Result<PathBuf, LumenError> {
    let out = git::git(&["rev-parse", "--git-dir"], worktree)?;
    if !out.success() {
        return Err(LumenError::Runtime(format!(
            "could not resolve git directory for '{}': {}",
            worktree.display(),
            out.stderr.trim()
        )));
    }
    let raw = PathBuf::from(out.stdout.trim());
    Ok(if raw.is_absolute() {
        raw
    } else {
        worktree.join(raw)
    })
}

fn rebase_in_progress(worktree: &Path) -> Result<bool, LumenError> {
    let dir = worktree_git_dir(worktree)?;
    Ok(dir.join("rebase-merge").exists() || dir.join("rebase-apply").exists())
}

fn unmerged_files(worktree: &Path) -> Result<String, LumenError> {
    let out = git::git(&["diff", "--name-only", "--diff-filter=U"], worktree)?;
    if !out.success() {
        return Err(LumenError::Runtime(format!(
            "could not list unmerged files in '{}': {}",
            worktree.display(),
            out.stderr.trim()
        )));
    }
    let files: Vec<&str> = out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    Ok(files.join("\n"))
}

pub fn abort_rebase(worktree: &Path) -> Result<(), LumenError> {
    if !rebase_in_progress(worktree)? {
        return Ok(());
    }
    let out = git::git(&["rebase", "--abort"], worktree)?;
    if !out.success() {
        return Err(LumenError::Runtime(format!(
            "could not abort rebase in '{}': {}",
            worktree.display(),
            out.stderr.trim()
        )));
    }
    Ok(())
}

pub fn update_branch_from_base(
    ctx: &Ctx,
    log: &RunLog,
    store: &Store,
    run: &Run,
    repo: &Repo,
    worktree: &Path,
    branch: &str,
) -> Result<BranchUpdateOutcome, LumenError> {
    git::fetch_origin(ctx, repo)?;
    let base_ref = format!("origin/{}", repo.base_branch);
    let clone = ctx.repo_dir(&repo.name)?;
    if rebase_in_progress(worktree)? {
        let unmerged = unmerged_files(worktree)?;
        if !unmerged.is_empty() {
            return Ok(BranchUpdateOutcome::Conflict {
                output: format!("unresolved rebase conflicts in:\n{unmerged}"),
            });
        }
        log.log("continuing an interrupted rebase");
        let out = git::git(
            &["-c", "core.editor=true", "rebase", "--continue"],
            worktree,
        )?;
        if !out.success() {
            return Ok(BranchUpdateOutcome::Conflict {
                output: combine_output(&out.stdout, &out.stderr),
            });
        }
    }
    let current_head = git::head_sha(worktree)?;
    let base_sha = git::rev_parse(&clone, &base_ref)?;
    let contains_base = git::is_ancestor(worktree, &base_ref, &current_head)?;
    let mut rebased = false;
    if !contains_base {
        log.log(&format!("rebasing '{branch}' onto {base_ref}"));
        match git::rebase_onto(worktree, &base_ref) {
            Ok(()) => rebased = true,
            Err(LumenError::CommandFailed { stdout, stderr, .. }) => {
                return Ok(BranchUpdateOutcome::Conflict {
                    output: combine_output(&stdout, &stderr),
                });
            }
            Err(e) => return Err(e),
        }
    }
    let new_head = git::head_sha(worktree)?;
    let head_changed = run.head_sha.as_deref() != Some(new_head.as_str());
    if !rebased && !head_changed {
        if run.base_sha.as_deref() != Some(base_sha.as_str()) {
            store.set_run_base_sha(run.id, &base_sha)?;
        }
        return Ok(BranchUpdateOutcome::UpToDate);
    }
    store.set_run_head_sha(run.id, &new_head)?;
    store.set_run_base_sha(run.id, &base_sha)?;
    log.log(&format!(
        "force-pushing rebased branch '{branch}' at {new_head}"
    ));
    git::push_force_with_lease(worktree, branch, repo)?;
    Ok(BranchUpdateOutcome::Rebased {
        head_sha: new_head,
        base_sha,
    })
}

#[cfg(test)]
pub fn finish_base_update_for_review(
    log: &RunLog,
    store: &Store,
    run_id: i64,
    worktree: &Path,
    update_body: &mut impl FnMut(&Path) -> Result<(), LumenError>,
) -> Result<(), LumenError> {
    update_body(worktree)?;
    store.set_run_phase(run_id, config::PHASE_REVIEW)?;
    log.log("base update returned the run to review");
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckFailure {
    pub name: String,
    pub link: Option<String>,
}

fn check_failure(name: &str, link: &str) -> CheckFailure {
    CheckFailure {
        name: name.to_string(),
        link: {
            let trimmed = link.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        },
    }
}

fn failure_names(checks: &[CheckFailure]) -> String {
    checks
        .iter()
        .map(|check| check.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn retry_github<T, F>(
    log: &RunLog,
    what: &str,
    retry_sleep_secs: u64,
    mut op: F,
) -> Result<T, LumenError>
where
    F: FnMut() -> Result<T, LumenError>,
{
    let mut attempt = 0u32;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(e) => {
                if attempt >= config::TRANSIENT_RETRIES {
                    return Err(e);
                }
                attempt += 1;
                log.log(&format!(
                    "transient GitHub failure while {what} (retry {attempt}/{}): {}",
                    config::TRANSIENT_RETRIES,
                    e.message()
                ));
                if retry_sleep_secs > 0 {
                    std::thread::sleep(Duration::from_secs(retry_sleep_secs));
                }
            }
        }
    }
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrCheckOutcome {
    Passed,
    Failed { checks: Vec<CheckFailure> },
    TimedOut { pending: Vec<CheckFailure> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrCheckState {
    Passed,
    Failed { checks: Vec<CheckFailure> },
    Pending { pending: Vec<CheckFailure> },
}

#[derive(Debug, Default)]
pub struct FailureTracker {
    seen: Vec<String>,
}

impl FailureTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, keys: &[String]) -> bool {
        let repeated = keys.iter().any(|key| self.seen.contains(key));
        for key in keys {
            if !self.seen.contains(key) {
                self.seen.push(key.clone());
            }
        }
        repeated
    }
}

fn pr_check_failed(check: &github::PrCheck) -> bool {
    let bucket = check.bucket.as_deref().unwrap_or("").to_ascii_lowercase();
    let state = check.state.to_ascii_lowercase();
    bucket == "fail"
        || bucket == "cancel"
        || matches!(
            state.as_str(),
            "failure"
                | "error"
                | "timed_out"
                | "cancelled"
                | "canceled"
                | "action_required"
                | "startup_failure"
        )
}

fn pr_check_pending(check: &github::PrCheck) -> bool {
    let bucket = check.bucket.as_deref().unwrap_or("").to_ascii_lowercase();
    let state = check.state.to_ascii_lowercase();
    bucket == "pending"
        || matches!(
            state.as_str(),
            "pending" | "queued" | "in_progress" | "waiting" | "expected" | "requested"
        )
}

fn classify_pr_checks(checks: &[github::PrCheck]) -> PrCheckState {
    let mut failed = Vec::new();
    let mut pending = Vec::new();
    for check in checks {
        if pr_check_failed(check) {
            failed.push(check_failure(&check.name, &check.link));
        } else if pr_check_pending(check) {
            pending.push(check_failure(&check.name, &check.link));
        }
    }
    if !failed.is_empty() {
        PrCheckState::Failed { checks: failed }
    } else if !pending.is_empty() {
        PrCheckState::Pending { pending }
    } else {
        PrCheckState::Passed
    }
}

pub fn check_pr_checks(repo: &Repo, pr_number: i64) -> Result<PrCheckState, LumenError> {
    let checks = github::list_pr_checks(repo, pr_number)?;
    Ok(classify_pr_checks(&checks))
}

#[cfg(test)]
fn wait_for_pr_checks_with(
    log: &RunLog,
    repo: &Repo,
    pr_number: i64,
    poll_secs: u64,
    retry_sleep_secs: u64,
    deadline: i64,
) -> Result<PrCheckOutcome, LumenError> {
    loop {
        let checks = retry_github(log, "listing PR checks", retry_sleep_secs, || {
            github::list_pr_checks(repo, pr_number)
        })?;
        match classify_pr_checks(&checks) {
            PrCheckState::Failed { checks: failed } => {
                log.log(&format!(
                    "PR checks failed for PR #{pr_number}: {}",
                    failure_names(&failed)
                ));
                return Ok(PrCheckOutcome::Failed { checks: failed });
            }
            PrCheckState::Passed => {
                log.log(&format!("PR checks passed for PR #{pr_number}"));
                return Ok(PrCheckOutcome::Passed);
            }
            PrCheckState::Pending { pending } => {
                if unix_now() >= deadline {
                    log.log(&format!(
                        "PR checks timed out for PR #{pr_number}: {}",
                        failure_names(&pending)
                    ));
                    return Ok(PrCheckOutcome::TimedOut { pending });
                }
                let remaining = (deadline - unix_now()).max(0) as u64;
                let sleep_secs = poll_secs.min(remaining);
                if sleep_secs > 0 {
                    std::thread::sleep(Duration::from_secs(sleep_secs));
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergedTreeOutcome {
    Passed,
    Failed {
        command: String,
        exit_code: i32,
        output: String,
    },
}

pub fn merge_worktree_path(ctx: &Ctx, repo: &str, run_id: i64) -> Result<PathBuf, LumenError> {
    let (owner, name) = config::parse_repo_name(repo)?;
    Ok(ctx
        .worktrees_dir()
        .join(format!("{owner}__{name}-merge-{run_id}")))
}

pub fn run_merged_tree_checks(
    ctx: &Ctx,
    log: &RunLog,
    repo: &Repo,
    run_id: i64,
    branch: &str,
    timeout_secs: u64,
) -> Result<MergedTreeOutcome, LumenError> {
    let checks = parse_string_list(repo.base_push_checks.as_deref(), "base_push_checks")?;
    let path = merge_worktree_path(ctx, &repo.name, run_id)?;
    if path.exists() {
        let _ = git::remove_worktree(ctx, &repo.name, &path);
        if path.exists() {
            fs::remove_dir_all(&path).map_err(|e| {
                LumenError::Runtime(format!(
                    "could not remove stale merge worktree '{}': {e}",
                    path.display()
                ))
            })?;
        }
    }
    let result = (|| -> Result<MergedTreeOutcome, LumenError> {
        let base_ref = format!("origin/{}", repo.base_branch);
        git::worktree_add_detached(ctx, &repo.name, &path, &base_ref)?;
        log.log(&format!(
            "testing merged tree of '{branch}' on '{base_ref}'"
        ));
        if let Err(e) = git::merge_squash_no_commit(&path, branch) {
            return match e {
                LumenError::CommandFailed {
                    stdout,
                    stderr,
                    code,
                    ..
                } => Ok(MergedTreeOutcome::Failed {
                    command: format!("git merge --squash --no-commit {branch}"),
                    exit_code: code,
                    output: combine_output(&stdout, &stderr),
                }),
                other => Err(other),
            };
        }
        let mut commands = vec![repo.validate_command.clone()];
        commands.extend(checks);
        for command in commands {
            if command.trim().is_empty() {
                continue;
            }
            let result = run::run_shell(ctx, log, &path, &command, timeout_secs, None)?;
            if result.exit_code != 0 {
                return Ok(MergedTreeOutcome::Failed {
                    command,
                    exit_code: result.exit_code,
                    output: combine_output(&result.stdout, &result.stderr),
                });
            }
        }
        Ok(MergedTreeOutcome::Passed)
    })();
    let cleanup = git::remove_worktree(ctx, &repo.name, &path).and_then(|()| {
        if path.exists() {
            fs::remove_dir_all(&path).map_err(|e| {
                LumenError::Runtime(format!(
                    "could not remove temporary merge worktree '{}': {e}",
                    path.display()
                ))
            })?;
        }
        Ok(())
    });
    match result {
        Err(e) => {
            if let Err(cleanup_error) = cleanup {
                log.log(&format!(
                    "could not remove temporary merge worktree: {}",
                    cleanup_error.message()
                ));
            }
            Err(e)
        }
        Ok(outcome) => {
            cleanup?;
            Ok(outcome)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaseWatchOutcome {
    Passed,
    Failed {
        checks: Vec<CheckFailure>,
        timed_out: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaseCheckState {
    Passed,
    Pending,
    Failed,
}

fn commit_check_state(check: &github::CommitCheckRun) -> BaseCheckState {
    if !check.status.eq_ignore_ascii_case("completed") {
        return BaseCheckState::Pending;
    }
    let conclusion = check
        .conclusion
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    match conclusion.as_str() {
        "success" | "neutral" | "skipped" => BaseCheckState::Passed,
        _ => BaseCheckState::Failed,
    }
}

pub fn base_checks_passed(repo: &Repo, merge_commit: &str) -> Result<bool, LumenError> {
    let result = github::commit_check_runs(repo, merge_commit)?;
    Ok(result
        .check_runs
        .iter()
        .all(|check| matches!(commit_check_state(check), BaseCheckState::Passed)))
}

pub fn watch_base_checks(
    log: &RunLog,
    repo: &Repo,
    merge_commit: &str,
    deadline: i64,
) -> Result<BaseWatchOutcome, LumenError> {
    watch_base_checks_with(
        log,
        repo,
        merge_commit,
        config::CHECK_POLL_SECS,
        TRANSIENT_RETRY_SLEEP_SECS,
        deadline,
    )
}

fn watch_base_checks_with(
    log: &RunLog,
    repo: &Repo,
    merge_commit: &str,
    poll_secs: u64,
    retry_sleep_secs: u64,
    deadline: i64,
) -> Result<BaseWatchOutcome, LumenError> {
    loop {
        let result = retry_github(
            log,
            "reading base commit check runs",
            retry_sleep_secs,
            || github::commit_check_runs(repo, merge_commit),
        )?;
        if result.check_runs.is_empty() {
            log.log(&format!("no base checks for commit {merge_commit}"));
            return Ok(BaseWatchOutcome::Passed);
        }
        let mut failed = Vec::new();
        let mut pending = Vec::new();
        for check in &result.check_runs {
            let link = check.link.as_deref().unwrap_or("");
            match commit_check_state(check) {
                BaseCheckState::Failed => failed.push(check_failure(&check.name, link)),
                BaseCheckState::Pending => pending.push(check_failure(&check.name, link)),
                BaseCheckState::Passed => {}
            }
        }
        if !failed.is_empty() {
            log.log(&format!(
                "base branch checks failed for {merge_commit}: {}",
                failure_names(&failed)
            ));
            return Ok(BaseWatchOutcome::Failed {
                checks: failed,
                timed_out: false,
            });
        }
        if pending.is_empty() {
            log.log(&format!("base branch checks passed for {merge_commit}"));
            return Ok(BaseWatchOutcome::Passed);
        }
        if unix_now() >= deadline {
            log.log(&format!(
                "base branch checks timed out for {merge_commit}: {}",
                failure_names(&pending)
            ));
            return Ok(BaseWatchOutcome::Failed {
                checks: pending,
                timed_out: true,
            });
        }
        let remaining = (deadline - unix_now()).max(0) as u64;
        let sleep_secs = poll_secs.min(remaining);
        if sleep_secs > 0 {
            std::thread::sleep(Duration::from_secs(sleep_secs));
        }
    }
}

pub fn pause_queue(
    ctx: &Ctx,
    log: &RunLog,
    repo: &str,
    pr_number: i64,
    merge_commit: &str,
    checks: &[CheckFailure],
) -> Result<PathBuf, LumenError> {
    ctx.ensure_state_dir()?;
    let path = ctx.paused_path();
    let names = failure_names(checks);
    let names = if names.is_empty() {
        "unknown".to_string()
    } else {
        names
    };
    let content = format!(
        "timestamp: {}\nrepo: {}\npr: {}\nmerge_commit: {}\nfailing_checks: {}\n",
        unix_now(),
        repo,
        pr_number,
        merge_commit,
        names
    );
    match fs::read_to_string(&path) {
        Ok(existing) => {
            if existing != content {
                log.log(&format!(
                    "queue pause file '{}' already exists with different content; keeping it",
                    path.display()
                ));
            } else {
                log.log(&format!(
                    "queue pause file '{}' already records this failure",
                    path.display()
                ));
            }
            return Ok(path);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(LumenError::Runtime(format!(
                "could not read queue pause file '{}': {e}",
                path.display()
            )))
        }
    }
    match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => {
            file.write_all(content.as_bytes()).map_err(|e| {
                LumenError::Runtime(format!(
                    "could not write queue pause file '{}': {e}",
                    path.display()
                ))
            })?;
            log.log(&format!("paused queue with '{}'", path.display()));
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            log.log(&format!(
                "queue pause file '{}' appeared concurrently; keeping it",
                path.display()
            ));
        }
        Err(e) => {
            return Err(LumenError::Runtime(format!(
                "could not create queue pause file '{}': {e}",
                path.display()
            )))
        }
    }
    Ok(path)
}

#[derive(Debug, Deserialize)]
struct ExistingIssue {
    number: i64,
    #[serde(default)]
    body: String,
}

fn base_failure_issue_body(
    pr_number: i64,
    pr_url: &str,
    merge_commit: &str,
    checks: &[CheckFailure],
    timed_out: bool,
) -> String {
    let mut lines = vec![
        format!("Base branch CI failed after merging #{pr_number}."),
        String::new(),
        format!("Merge commit: {merge_commit}"),
        format!("Pull request: {pr_url}"),
    ];
    if timed_out {
        lines.push("Base checks did not complete before the timeout.".to_string());
    }
    lines.push("Failing or pending checks:".to_string());
    for check in checks {
        match &check.link {
            Some(link) => lines.push(format!("- {}: {link}", check.name)),
            None => lines.push(format!("- {}", check.name)),
        }
    }
    lines.push("Next steps:".to_string());
    lines.push("- Inspect the failing checks on the base branch.".to_string());
    lines.push("- Fix the failure in a new ready issue or revert the merge if needed.".to_string());
    lines.push("- Remove the queue pause file once the base branch is green.".to_string());
    lines.join("\n")
}

pub fn open_base_failure_issue(
    log: &RunLog,
    repo: &Repo,
    pr_number: i64,
    pr_url: &str,
    merge_commit: &str,
    checks: &[CheckFailure],
    timed_out: bool,
) -> Result<CreatedIssue, LumenError> {
    let out = github::gh(
        &[
            "issue",
            "list",
            "--state",
            "all",
            "--limit",
            "1000",
            "--json",
            "number,title,body",
        ],
        Some(repo),
    )?;
    if !out.success() {
        return Err(LumenError::CommandFailed {
            program: "gh".to_string(),
            args: vec![
                "issue".to_string(),
                "list".to_string(),
                "--state".to_string(),
                "all".to_string(),
                "--limit".to_string(),
                "1000".to_string(),
                "--json".to_string(),
                "number,title,body".to_string(),
                "--repo".to_string(),
                repo.name.clone(),
            ],
            stdout: out.stdout,
            stderr: out.stderr,
            code: out.code,
        });
    }
    let issues: Vec<ExistingIssue> = serde_json::from_str(&out.stdout)
        .map_err(|e| LumenError::Runtime(format!("could not parse gh issue list JSON: {e}")))?;
    if let Some(existing) = issues
        .into_iter()
        .find(|issue| issue.body.contains(merge_commit))
    {
        let found = CreatedIssue {
            number: existing.number,
            url: format!(
                "https://github.com/{}/issues/{}",
                repo.name, existing.number
            ),
        };
        log.log(&format!(
            "reusing follow-up issue #{} for merge commit {merge_commit}",
            found.number
        ));
        return Ok(found);
    }
    let title = format!("Base branch CI failed after merging #{pr_number}");
    let body = base_failure_issue_body(pr_number, pr_url, merge_commit, checks, timed_out);
    let created = github::create_issue(repo, &title, &body)?;
    log.log(&format!(
        "opened follow-up issue #{} at {}",
        created.number, created.url
    ));
    Ok(created)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostMergeOutcome {
    pub passed: bool,
    pub timed_out: bool,
    pub failing_checks: Vec<CheckFailure>,
    pub follow_up_issue: Option<CreatedIssue>,
}

pub fn post_merge_watch(
    ctx: &Ctx,
    log: &RunLog,
    repo: &Repo,
    pr_number: i64,
    pr_url: &str,
    merge_commit: &str,
    deadline: i64,
) -> Result<PostMergeOutcome, LumenError> {
    match watch_base_checks(log, repo, merge_commit, deadline)? {
        BaseWatchOutcome::Passed => Ok(PostMergeOutcome {
            passed: true,
            timed_out: false,
            failing_checks: Vec::new(),
            follow_up_issue: None,
        }),
        BaseWatchOutcome::Failed { checks, timed_out } => {
            log.log(&format!(
                "base branch CI failed after merging PR #{pr_number} ({merge_commit}); pausing queue"
            ));
            pause_queue(ctx, log, &repo.name, pr_number, merge_commit, &checks)?;
            let follow_up = open_base_failure_issue(
                log,
                repo,
                pr_number,
                pr_url,
                merge_commit,
                &checks,
                timed_out,
            )?;
            Ok(PostMergeOutcome {
                passed: false,
                timed_out,
                failing_checks: checks,
                follow_up_issue: Some(follow_up),
            })
        }
    }
}

pub fn squash_merge(log: &RunLog, repo: &Repo, pr_number: i64) -> Result<String, LumenError> {
    github::merge_pr_squash(repo, pr_number, true)?;
    log.log(&format!("squash merged PR #{pr_number}"));
    let pr = github::view_pr(repo, pr_number)?;
    let merge_commit = pr.merge_commit.ok_or_else(|| {
        LumenError::Runtime(format!(
            "PR #{pr_number} is merged but has no merge commit SHA"
        ))
    })?;
    log.log(&format!("PR #{pr_number} merged as commit {merge_commit}"));
    Ok(merge_commit)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskGateOutcome {
    pub decision: RiskDecision,
    pub blocked: bool,
}

pub(crate) fn label_removals_present(present: &[String], candidates: &[&str]) -> Vec<String> {
    let mut unique: Vec<String> = Vec::new();
    for candidate in candidates {
        if !unique.iter().any(|x| x.eq_ignore_ascii_case(candidate)) {
            unique.push((*candidate).to_string());
        }
    }
    unique
        .into_iter()
        .filter(|candidate| {
            present
                .iter()
                .any(|label| label.eq_ignore_ascii_case(candidate))
        })
        .collect()
}

fn with_risk_section(body: &str, reasons: &[String]) -> String {
    let mut lines: Vec<String> = body.lines().map(str::to_string).collect();
    if let Some(start) = lines
        .iter()
        .position(|line| line.trim() == "## Risk review required")
    {
        let mut end = start + 1;
        while end < lines.len()
            && !lines[end].trim_start().starts_with("## ")
            && !lines[end].contains("<!-- lumen:review")
        {
            end += 1;
        }
        lines.drain(start..end);
        while lines.get(start).is_some_and(|line| line.trim().is_empty())
            && start + 1 < lines.len()
            && lines[start + 1].trim().is_empty()
        {
            lines.remove(start);
        }
    }
    let mut section = vec!["## Risk review required".to_string()];
    for reason in reasons {
        section.push(format!("- {reason}"));
    }
    section.push(
        "What to check: confirm each risk above is authorized by the task contract before approving."
            .to_string(),
    );
    let marker_index = lines
        .iter()
        .position(|line| line.contains("<!-- lumen:review"));
    let insert_at = marker_index.unwrap_or(lines.len());
    let mut block = Vec::new();
    if insert_at > 0 && !lines[insert_at - 1].trim().is_empty() {
        block.push(String::new());
    }
    block.extend(section);
    if marker_index.is_some() {
        block.push(String::new());
    }
    lines.splice(insert_at..insert_at, block);
    lines.join("\n")
}

fn update_review_comment_with_risk(
    log: &RunLog,
    repo: &Repo,
    run: &Run,
    pr_number: i64,
    reasons: &[String],
) -> Result<(), LumenError> {
    let comments = github::list_comments(repo, pr_number)?;
    if let Some(existing) = comments
        .iter()
        .rev()
        .find(|comment| comment.body.contains("<!-- lumen:review"))
    {
        let body = with_risk_section(&existing.body, reasons);
        github::update_comment(repo, &existing.id, &body)?;
        log.log(&format!(
            "updated review summary comment {} with risk reasons",
            existing.id
        ));
        return Ok(());
    }
    let marker = format!(
        "<!-- lumen:review run={} head={} -->",
        run.id,
        run.head_sha.as_deref().unwrap_or("")
    );
    let body = with_risk_section(&marker, reasons);
    github::create_comment(repo, pr_number, &body)?;
    log.log("created a review summary comment with risk reasons");
    Ok(())
}

fn block_for_human_review(
    log: &RunLog,
    store: &Store,
    repo: &Repo,
    run: &Run,
    issue_labels: &[String],
    decision: &RiskDecision,
) -> Result<(), LumenError> {
    let reasons = decision.reasons.join("; ");
    let ready_candidates = [repo.ready_label.as_str(), config::LABEL_READY];
    let mut remove_candidates: Vec<&str> = ready_candidates.to_vec();
    remove_candidates.push(config::LABEL_WORKING);
    remove_candidates.push(config::LABEL_REVIEW);
    remove_candidates.push(config::LABEL_FIXING);
    remove_candidates.push(config::LABEL_CI_PENDING);
    let remove = label_removals_present(issue_labels, &remove_candidates);
    let remove_refs: Vec<&str> = remove.iter().map(String::as_str).collect();
    let add = [config::LABEL_HUMAN_REVIEW, config::LABEL_BLOCKED];
    github::edit_issue_labels(repo, run.issue, &add, &remove_refs)?;
    log.log(&format!(
        "set labels {} and removed {} on issue #{}",
        add.join(", "),
        remove.join(", "),
        run.issue
    ));
    if let Some(pr_number) = run.pr_number {
        update_review_comment_with_risk(log, repo, run, pr_number, &decision.reasons)?;
    }
    store.block_run(run.id, &reasons)?;
    log.log(&format!(
        "blocked run {} for human review: {reasons}",
        run.id
    ));
    Ok(())
}

pub fn risk_gate_for_run(
    ctx: &Ctx,
    log: &RunLog,
    store: &Store,
    run_id: i64,
) -> Result<RiskGateOutcome, LumenError> {
    let run = store
        .get_run(run_id)?
        .ok_or_else(|| LumenError::NotFound(format!("run {run_id} not found")))?;
    let repo = store
        .get_repo(&run.repo)?
        .ok_or_else(|| LumenError::NotFound(format!("repository '{}' not found", run.repo)))?;
    let base_sha = run.base_sha.clone().ok_or_else(|| {
        LumenError::Runtime(format!("run {run_id} has no base SHA for the risk gate"))
    })?;
    let head_sha = run.head_sha.clone().ok_or_else(|| {
        LumenError::Runtime(format!("run {run_id} has no head SHA for the risk gate"))
    })?;
    let max_lines = u32::try_from(repo.max_auto_diff_lines).map_err(|_| {
        LumenError::Runtime(format!(
            "repository '{}' has an invalid max_auto_diff_lines",
            repo.name
        ))
    })?;
    let high_risk_paths = parse_string_list(repo.high_risk_paths.as_deref(), "high_risk_paths")?;
    let details = github::issue_details(&repo, run.issue)?;
    let report = classify_diff(
        ctx,
        &repo.name,
        &base_sha,
        &head_sha,
        &details.body,
        &high_risk_paths,
        max_lines,
    )?;
    let decision = risk_gate(report, &details.labels, max_lines);
    if decision.requires_human {
        block_for_human_review(log, store, &repo, &run, &details.labels, &decision)?;
        return Ok(RiskGateOutcome {
            decision,
            blocked: true,
        });
    }
    log.log(&format!("risk gate passed for run {run_id}"));
    Ok(RiskGateOutcome {
        decision,
        blocked: false,
    })
}

fn final_comment_body(
    run_id: i64,
    pr_url: &str,
    merge_commit: &str,
    follow_up: Option<&CreatedIssue>,
) -> String {
    let mut body = format!("Merged {pr_url} in {merge_commit}.");
    if let Some(issue) = follow_up {
        body.push_str(&format!("\nBase CI follow-up: {}", issue.url));
    }
    body.push_str(&format!("\n<!-- lumen:run={run_id}:final -->"));
    body
}

fn has_final_marker(body: &str) -> bool {
    body.contains("<!-- lumen:final")
        || body
            .lines()
            .any(|line| line.contains("<!-- lumen:run=") && line.contains(":final -->"))
}

fn remove_worktree_and_branches(
    ctx: &Ctx,
    log: &RunLog,
    repo: &Repo,
    run: &Run,
) -> Result<(), LumenError> {
    let clone = ctx.repo_dir(&run.repo)?;
    if !clone.exists() {
        return Ok(());
    }
    let worktree = ctx.worktree_path(&run.repo, run.issue, run.id)?;
    git::remove_worktree(ctx, &run.repo, &worktree)?;
    if git::branch_exists(ctx, &run.repo, &run.branch)? {
        git::delete_local_branch(ctx, &run.repo, &run.branch)?;
        log.log(&format!("deleted local branch '{}'", run.branch));
    }
    git::delete_remote_branch(ctx, repo, &run.branch)?;
    log.log(&format!("deleted remote branch '{}'", run.branch));
    Ok(())
}

fn blocked_runs_for_repo(ctx: &Ctx, repo: &str) -> Result<Vec<(i64, i64, String)>, LumenError> {
    // shortcut: blocked runs are read directly from SQLite because store.rs has no list API; move into store.rs when one exists.
    let conn = rusqlite::Connection::open(ctx.db_path())
        .map_err(|e| LumenError::Runtime(format!("could not open state database: {e}")))?;
    conn.busy_timeout(Duration::from_millis(5000))
        .map_err(|e| LumenError::Runtime(format!("could not set SQLite busy timeout: {e}")))?;
    let mut stmt = conn
        .prepare("SELECT id, issue, branch FROM runs WHERE repo = ?1 AND phase = 'blocked'")
        .map_err(|e| LumenError::Runtime(format!("could not read blocked runs: {e}")))?;
    let rows = stmt
        .query_map(rusqlite::params![repo], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| LumenError::Runtime(format!("could not read blocked runs: {e}")))?;
    let mut runs = Vec::new();
    for row in rows {
        runs.push(
            row.map_err(|e| LumenError::Runtime(format!("could not read blocked run row: {e}")))?,
        );
    }
    Ok(runs)
}

fn run_keep_sets(
    ctx: &Ctx,
    store: &Store,
    repo: &str,
) -> Result<(Vec<PathBuf>, Vec<String>), LumenError> {
    let mut worktrees = Vec::new();
    let mut branches = Vec::new();
    let mut keep = |id: i64, issue: i64, branch: &str| -> Result<(), LumenError> {
        let worktree = ctx.worktree_path(repo, issue, id)?;
        if !worktrees.contains(&worktree) {
            worktrees.push(worktree);
        }
        let merge_worktree = merge_worktree_path(ctx, repo, id)?;
        if !worktrees.contains(&merge_worktree) {
            worktrees.push(merge_worktree);
        }
        if !branches.iter().any(|kept| kept == branch) {
            branches.push(branch.to_string());
        }
        Ok(())
    };
    for run in store.list_active_runs()? {
        if run.repo == repo {
            keep(run.id, run.issue, &run.branch)?;
        }
    }
    for (id, issue, branch) in blocked_runs_for_repo(ctx, repo)? {
        keep(id, issue, &branch)?;
    }
    Ok((worktrees, branches))
}

pub fn prune_repo(ctx: &Ctx, log: &RunLog, store: &Store, repo: &str) -> Result<(), LumenError> {
    let repo_cfg = store
        .get_repo(repo)?
        .ok_or_else(|| LumenError::NotFound(format!("repository '{repo}' not found")))?;
    let (keep_worktrees, keep_branches) = run_keep_sets(ctx, store, repo)?;
    git::prune_stale(ctx, &repo_cfg, &keep_worktrees, &keep_branches)?;
    log.log(&format!("pruned stale worktrees and branches for {repo}"));
    Ok(())
}

pub fn closeout(
    ctx: &Ctx,
    log: &RunLog,
    store: &Store,
    run_id: i64,
    pr_url: &str,
    merge_commit: &str,
    follow_up: Option<&CreatedIssue>,
) -> Result<(), LumenError> {
    let run = store
        .get_run(run_id)?
        .ok_or_else(|| LumenError::NotFound(format!("run {run_id} not found")))?;
    let repo = store
        .get_repo(&run.repo)?
        .ok_or_else(|| LumenError::NotFound(format!("repository '{}' not found", run.repo)))?;
    let details = github::issue_details(&repo, run.issue)?;
    let candidates = [
        repo.ready_label.as_str(),
        config::LABEL_READY,
        config::LABEL_WORKING,
        config::LABEL_REVIEW,
        config::LABEL_FIXING,
        config::LABEL_CI_PENDING,
        config::LABEL_BLOCKED,
    ];
    let remove = label_removals_present(&details.labels, &candidates);
    if !remove.is_empty() {
        let remove_refs: Vec<&str> = remove.iter().map(String::as_str).collect();
        github::edit_issue_labels(&repo, run.issue, &[], &remove_refs)?;
        log.log(&format!(
            "removed labels {} from issue #{}",
            remove.join(", "),
            run.issue
        ));
    }
    let comments = github::list_comments(&repo, run.issue)?;
    let body = final_comment_body(run.id, pr_url, merge_commit, follow_up);
    if let Some(existing) = comments.iter().rev().find(|c| has_final_marker(&c.body)) {
        github::update_comment(&repo, &existing.id, &body)?;
        log.log(&format!(
            "updated final comment {} on issue #{}",
            existing.id, run.issue
        ));
    } else {
        github::create_comment(&repo, run.issue, &body)?;
        log.log(&format!("posted final comment on issue #{}", run.issue));
    }
    let clone = ctx.repo_dir(&run.repo)?;
    if clone.exists() {
        remove_worktree_and_branches(ctx, log, &repo, &run)?;
    }
    prune_repo(ctx, log, store, &run.repo)?;
    let socket = ctx.socket_path(run.id);
    if socket.exists() {
        fs::remove_file(&socket).map_err(|e| {
            LumenError::Runtime(format!(
                "could not remove socket '{}': {e}",
                socket.display()
            ))
        })?;
    }
    let pid = ctx.pid_path(run.id);
    if pid.exists() {
        fs::remove_file(&pid).map_err(|e| {
            LumenError::Runtime(format!(
                "could not remove pid file '{}': {e}",
                pid.display()
            ))
        })?;
    }
    store.finish_run(run.id)?;
    log.log(&format!("closeout complete for run {run_id}"));
    Ok(())
}

#[cfg(test)]
pub fn cleanup_blocked_run(
    ctx: &Ctx,
    log: &RunLog,
    store: &Store,
    run: &Run,
) -> Result<(), LumenError> {
    let repo_cfg = store
        .get_repo(&run.repo)?
        .ok_or_else(|| LumenError::NotFound(format!("repository '{}' not found", run.repo)))?;
    if let Some(pr_number) = run.pr_number {
        log.log(&format!(
            "blocked run {} has PR #{pr_number}; keeping branch '{}' and worktree",
            run.id, run.branch
        ));
        prune_repo(ctx, log, store, &run.repo)?;
        return Ok(());
    }
    let clone = ctx.repo_dir(&run.repo)?;
    if clone.exists() {
        remove_worktree_and_branches(ctx, log, &repo_cfg, run)?;
    }
    prune_repo(ctx, log, store, &run.repo)?;
    log.log(&format!(
        "cleaned up blocked run {} without a pull request",
        run.id
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{NewRepo, Store};
    use crate::test_support::{test_repo, PATH_LOCK};
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::mpsc;

    struct FakeGh {
        _guard: crate::test_support::PathGuard,
        _dir: tempfile::TempDir,
        log_path: PathBuf,
        original_path: Option<OsString>,
    }

    impl FakeGh {
        fn new(body: &str) -> Self {
            let guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let original_path = std::env::var_os("PATH");
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            fs::create_dir_all(&bin).unwrap();
            let log_path = dir.path().join("gh.log");
            let script_path = bin.join("gh");
            let mut script = String::from("#!/bin/sh\n");
            script.push_str(&format!(
                "printf '%s\\0' \"$@\" >> '{}'\nprintf '[[END]]\\0' >> '{}'\n",
                log_path.display(),
                log_path.display()
            ));
            script.push_str(body);
            script.push('\n');
            fs::write(&script_path, script).unwrap();
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
            let mut paths = vec![bin];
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

        fn joined(&self) -> Vec<String> {
            self.calls().iter().map(|args| args.join(" ")).collect()
        }

        fn count(&self, needle: &str) -> usize {
            self.joined()
                .iter()
                .filter(|call| call.contains(needle))
                .count()
        }

        fn find(&self, needle: &str) -> Option<Vec<String>> {
            self.calls()
                .into_iter()
                .find(|args| args.join(" ").contains(needle))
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

    fn shell_quote(text: &str) -> String {
        format!("'{}'", text.replace('\'', "'\\''"))
    }

    fn json_out(value: &str) -> String {
        format!("printf '%s' {}\n", shell_quote(value))
    }

    fn gh_case(arms: &[(&str, String)]) -> String {
        let mut script = String::from("case \"$1 $2\" in\n");
        for (pattern, body) in arms {
            script.push_str(&format!("  \"{}\") {}\n    ;;\n", pattern, body.trim_end()));
        }
        script.push_str("  *) echo \"unexpected gh $*\" >&2; exit 9 ;;\nesac\n");
        script
    }

    fn sample_run(run_id: i64, head_sha: &str, pr_number: i64) -> Run {
        Run {
            id: run_id,
            repo: "o/r".to_string(),
            issue: 1,
            phase: config::PHASE_MERGE.to_string(),
            branch: "lumen/issue-1-x".to_string(),
            session_id: None,
            base_sha: None,
            head_sha: Some(head_sha.to_string()),
            pr_number: Some(pr_number),
            lease_until: 0,
            started_at: 0,
            updated_at: 0,
            blocked_reason: None,
        }
    }

    fn git_unlocked(cwd: &Path, args: &[&str]) -> std::process::Output {
        let _guard = crate::test_support::PATH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap()
    }

    fn git_ok_unlocked(cwd: &Path, args: &[&str]) {
        let out = git_unlocked(cwd, args);
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn rev_parse_unlocked(cwd: &Path, rev: &str) -> String {
        let out = git_unlocked(cwd, &["rev-parse", rev]);
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    struct RemoteRepo {
        _tmp: tempfile::TempDir,
        ctx: Ctx,
        store: Store,
        repo: Repo,
        remote: PathBuf,
        seed: PathBuf,
        clone: PathBuf,
        base_sha: String,
    }

    fn setup_remote_repo_with(
        validate: &str,
        base_push_checks: Option<&str>,
        high_risk_paths: Option<&str>,
    ) -> RemoteRepo {
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote.git");
        let seed = tmp.path().join("seed");
        let state = tmp.path().join("state");
        let clone = state.join("repos/o/r");
        git(
            tmp.path(),
            &[
                "init",
                "-q",
                "--bare",
                "--initial-branch=main",
                remote.to_str().unwrap(),
            ],
        );
        git(
            tmp.path(),
            &[
                "init",
                "-q",
                "--initial-branch=main",
                seed.to_str().unwrap(),
            ],
        );
        git(&seed, &["config", "user.email", "a@b.c"]);
        git(&seed, &["config", "user.name", "Test"]);
        fs::write(seed.join("base.txt"), "base\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-q", "-m", "initial"]);
        git(
            &seed,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&seed, &["push", "-q", "-u", "origin", "main"]);
        fs::create_dir_all(clone.parent().unwrap()).unwrap();
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        git(&clone, &["config", "user.email", "a@b.c"]);
        git(&clone, &["config", "user.name", "Test"]);
        let ctx = Ctx::with_state_dir(&state);
        let store = Store::open(&ctx).unwrap();
        let mut new_repo = NewRepo::new("o/r", "main", validate);
        new_repo.base_push_checks = base_push_checks.map(str::to_string);
        new_repo.high_risk_paths = high_risk_paths.map(str::to_string);
        let repo = store.insert_repo(&new_repo).unwrap();
        let base_sha = rev_parse_unlocked(&clone, "HEAD");
        RemoteRepo {
            _tmp: tmp,
            ctx,
            store,
            repo,
            remote,
            seed,
            clone,
            base_sha,
        }
    }

    fn setup_remote_repo() -> RemoteRepo {
        setup_remote_repo_with("true", None, None)
    }

    fn insert_run_in(store: &Store, repo: &str, issue: i64, branch: &str, phase: &str) -> i64 {
        let now = unix_now();
        let id = store
            .insert_run(repo, issue, branch, now + 300, now)
            .unwrap();
        if phase != config::PHASE_CLAIM {
            store.set_run_phase(id, phase).unwrap();
        }
        id
    }

    fn add_task_branch(
        ctx: &Ctx,
        clone: &Path,
        issue: i64,
        run_id: i64,
        branch: &str,
        files: &[(&str, &str)],
    ) -> (String, PathBuf) {
        git_ok_unlocked(clone, &["checkout", "-q", "-b", branch]);
        for (path, content) in files {
            let full = clone.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }
        git_ok_unlocked(clone, &["add", "."]);
        git_ok_unlocked(clone, &["commit", "-q", "-m", "task change"]);
        let sha = rev_parse_unlocked(clone, "HEAD");
        git_ok_unlocked(clone, &["push", "-q", "-u", "origin", branch]);
        git_ok_unlocked(clone, &["checkout", "-q", "main"]);
        let worktree = ctx.worktree_path("o/r", issue, run_id).unwrap();
        git_ok_unlocked(
            clone,
            &["worktree", "add", "-q", worktree.to_str().unwrap(), branch],
        );
        (sha, worktree)
    }

    fn advance_base(seed: &Path, file: &str, content: &str) -> String {
        fs::write(seed.join(file), content).unwrap();
        git_ok_unlocked(seed, &["add", "."]);
        git_ok_unlocked(seed, &["commit", "-q", "-m", "base advance"]);
        git_ok_unlocked(seed, &["push", "-q", "origin", "main"]);
        rev_parse_unlocked(seed, "HEAD")
    }

    fn pr_view_json(state: &str, head_sha: &str, merge_commit: Option<&str>) -> String {
        serde_json::json!({
            "state": state,
            "number": 42,
            "url": "https://github.com/o/r/pull/42",
            "body": "Fix issue",
            "headRefName": "lumen/issue-1-x",
            "headRefOid": head_sha,
            "baseRefName": "main",
            "mergeCommit": merge_commit.map(|sha| serde_json::json!({ "oid": sha })),
            "title": "Task"
        })
        .to_string()
    }

    fn review_comment_json(id: i64, body: &str) -> String {
        serde_json::json!([{ "id": id, "user": { "login": "lumen" }, "body": body, "created_at": "2024-01-01T00:00:00Z" }]).to_string()
    }

    fn review_marker(run_id: i64, head_sha: &str, verdict: &str, findings: &str) -> String {
        format!(
            "Review {verdict}.\n<!-- lumen:review run={run_id} head={head_sha} {{\"verdict\":\"{verdict}\",\"findings\":{findings},\"question\":null,\"evidence\":[\"true\"]}} -->"
        )
    }

    fn git(cwd: &Path, args: &[&str]) {
        let _guard = crate::test_support::PATH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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

    fn setup_repo() -> (tempfile::TempDir, Ctx, String) {
        let tmp = tempfile::tempdir().unwrap();
        let clone = tmp.path().join("repos/o/r");
        fs::create_dir_all(&clone).unwrap();
        let ctx = Ctx::with_state_dir(tmp.path());
        git(&clone, &["init", "-q"]);
        git(&clone, &["config", "user.email", "a@b.c"]);
        git(&clone, &["config", "user.name", "Test"]);
        fs::write(clone.join("README.md"), "hello\n").unwrap();
        fs::create_dir_all(clone.join("src")).unwrap();
        fs::write(clone.join("src/lib.rs"), "pub fn base() {}\n").unwrap();
        git(&clone, &["add", "."]);
        git(&clone, &["commit", "-q", "-m", "initial"]);
        let base = String::from_utf8({
            let _guard = crate::test_support::PATH_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&clone)
                .output()
                .unwrap()
                .stdout
        })
        .unwrap();
        (tmp, ctx, base.trim().to_string())
    }

    fn commit_change(clone: &Path, files: &[(&str, &str)]) {
        for (path, content) in files {
            let full = clone.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }
        git(clone, &["add", "."]);
        git(clone, &["commit", "-q", "-m", "change"]);
    }

    fn head(clone: &Path) -> String {
        let _guard = crate::test_support::PATH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(clone)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string()
    }

    #[test]
    fn high_risk_path_validation_rules() {
        assert!(validate_high_risk_paths(&["internal/auth/".into(), "Cargo.toml".into()]).is_ok());
        for bad in [
            "/abs", "a//b", "a/../b", "a/*.rs", "a/?", "a/[x]", "a/{x}", "",
        ] {
            assert!(
                matches!(
                    validate_high_risk_paths(&[bad.to_string()]),
                    Err(LumenError::Usage(_))
                ),
                "{bad} should be rejected"
            );
        }
    }

    #[test]
    fn scope_parsing_handles_aliases_and_symbols() {
        let body = "## Files or Areas\n- src/lib.rs\n- src/foo/\n## Allowed new files or symbols\n- src/new.rs\n- MyTrait\n";
        let scope = parse_task_scope(body);
        assert!(scope.has_files_or_areas);
        assert_eq!(scope.files_or_areas, vec!["src/lib.rs", "src/foo/"]);
        assert_eq!(scope.allowed_new_files, vec!["src/new.rs"]);
    }

    #[test]
    fn classify_changed_new_and_out_of_scope_files() {
        let (tmp, ctx, base) = setup_repo();
        let clone = tmp.path().join("repos/o/r");
        commit_change(
            &clone,
            &[
                (
                    "src/lib.rs",
                    "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
                ),
                ("src/new.rs", "fn helper() {}\n"),
            ],
        );
        let head = head(&clone);
        let body = "## Files or areas\n- src/\n";
        let report = classify_diff(&ctx, "o/r", &base, &head, body, &[], 400).unwrap();
        assert_eq!(report.changed_files.len(), 2);
        assert!(report.line_count >= 2);
        assert_eq!(report.new_files, vec!["src/new.rs"]);
        assert!(report.out_of_scope_new_files.is_empty());
        assert!(report
            .public_contract_changes
            .contains(&"src/lib.rs".to_string()));
        assert!(report.risk_reasons.is_empty());
    }

    #[test]
    fn classify_out_of_scope_new_file_without_files_section() {
        let (tmp, ctx, base) = setup_repo();
        let clone = tmp.path().join("repos/o/r");
        commit_change(&clone, &[("newdir/thing.rs", "fn x() {}\n")]);
        let head = head(&clone);
        let report = classify_diff(&ctx, "o/r", &base, &head, "## Problem\nx\n", &[], 400).unwrap();
        assert_eq!(report.out_of_scope_new_files, vec!["newdir/thing.rs"]);
        assert!(report.risk_reasons.is_empty());
    }

    #[test]
    fn risk_gate_does_not_block_on_scope_report_fields() {
        let report = ScopeReport {
            out_of_scope_new_files: vec!["newdir/thing.rs".into()],
            public_contract_changes: vec!["src/lib.rs".into()],
            unplanned_abstractions: vec!["src/plugin.rs".into()],
            ..ScopeReport::default()
        };
        let decision = risk_gate(report, &[], 400);
        assert!(!decision.requires_human);
        assert!(decision.reasons.is_empty());
    }

    #[test]
    fn classify_dependencies_authorized_and_unauthorized() {
        let (tmp, ctx, base) = setup_repo();
        let clone = tmp.path().join("repos/o/r");
        commit_change(
            &clone,
            &[(
                "Cargo.toml",
                "[dependencies]\nserde = \"1\"\nrand = \"0.8\"\n",
            )],
        );
        let head = head(&clone);
        let report = classify_diff(&ctx, "o/r", &base, &head, "Use serde.\n", &[], 400).unwrap();
        assert!(
            report.new_dependencies.iter().any(|d| d.contains("rand")),
            "{:?}",
            report.new_dependencies
        );
        assert!(!report.new_dependencies.iter().any(|d| d.contains("serde")));
    }

    #[test]
    fn classify_high_risk_schema_public_and_abstractions() {
        let (tmp, ctx, base) = setup_repo();
        let clone = tmp.path().join("repos/o/r");
        commit_change(
            &clone,
            &[
                ("src/auth/login.rs", "pub fn login() {}\n"),
                ("db/migrations/001.sql", "CREATE TABLE users (id INT);\n"),
                ("src/lib.rs", "pub fn base() {}\npub trait Runner {}\n"),
            ],
        );
        let head = head(&clone);
        let report = classify_diff(
            &ctx,
            "o/r",
            &base,
            &head,
            "## Files or areas\n- src/auth/\n- db/\n",
            &["src/auth/".into()],
            400,
        )
        .unwrap();
        assert!(report
            .high_risk_paths
            .contains(&"src/auth/login.rs".to_string()));
        assert!(report
            .schema_changes
            .contains(&"db/migrations/001.sql".to_string()));
        assert!(report
            .public_contract_changes
            .contains(&"src/lib.rs".to_string()));
        assert!(report
            .unplanned_abstractions
            .contains(&"src/lib.rs".to_string()));
    }

    #[test]
    fn risk_gate_collects_reasons_and_dedups() {
        let report = ScopeReport {
            changed_files: vec!["src/lib.rs".into()],
            line_count: 500,
            high_risk_paths: vec!["src/auth.rs".into()],
            new_dependencies: vec![],
            new_files: vec![],
            out_of_scope_new_files: vec![],
            schema_changes: vec![],
            public_contract_changes: vec![],
            unplanned_abstractions: vec![],
            risk_reasons: vec![],
        };
        let decision = risk_gate(report, &["security".into()], 400);
        assert!(decision.requires_human);
        assert!(decision.reasons.len() >= 3);
        assert!(decision.reasons.iter().any(|r| r.contains("high-risk")));
        assert!(decision.reasons.iter().any(|r| r.contains("limit")));
        assert!(decision.reasons.iter().any(|r| r.contains("security")));
    }

    #[test]
    fn report_serializes_all_fields() {
        let json = serde_json::to_value(ScopeReport::default()).unwrap();
        for field in [
            "changed_files",
            "line_count",
            "high_risk_paths",
            "new_dependencies",
            "new_files",
            "out_of_scope_new_files",
            "schema_changes",
            "public_contract_changes",
            "unplanned_abstractions",
            "risk_reasons",
        ] {
            assert!(json.get(field).is_some(), "missing {field}");
        }
    }

    #[test]
    fn merge_lock_serializes_waiting_run() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log1 = RunLog::open(tmp.path().join("run1.log")).unwrap();
        let log2 = RunLog::open(tmp.path().join("run2.log")).unwrap();
        let lock1 = MergeLock::acquire(&ctx, "o/r", &log1).unwrap();
        assert!(lock1.path().ends_with("merge-o__r.lock"));
        let ctx2 = ctx.clone();
        let log2_clone = log2.clone();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let lock = MergeLock::acquire(&ctx2, "o/r", &log2_clone).unwrap();
            tx.send("acquired").unwrap();
            lock
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            rx.try_recv().is_err(),
            "second run acquired the merge lock before the first released it"
        );
        drop(lock1);
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), "acquired");
        handle.join().unwrap();
        let first_log = fs::read_to_string(tmp.path().join("run1.log")).unwrap();
        let second_log = fs::read_to_string(tmp.path().join("run2.log")).unwrap();
        assert!(first_log.contains("acquired merge lock for o/r"));
        assert!(second_log.contains("waiting for merge lock for o/r"));
        assert!(second_log.contains("acquired merge lock for o/r"));
    }

    #[test]
    fn second_run_rechecks_new_base_and_reruns_checks_after_lock() {
        let remote_repo = setup_remote_repo_with(
            "test -f base.txt && test -f base2.txt && test -f branch.txt",
            None,
            None,
        );
        let RemoteRepo {
            _tmp,
            ctx,
            store,
            seed,
            clone,
            base_sha,
            ..
        } = remote_repo;
        let branch = "lumen/issue-1-x";
        let (old_head, _worktree) =
            add_task_branch(&ctx, &clone, 1, 1, branch, &[("branch.txt", "branch\n")]);
        let run_id = insert_run_in(&store, "o/r", 1, branch, config::PHASE_MERGE);
        store.set_run_base_sha(run_id, &base_sha).unwrap();
        store.set_run_head_sha(run_id, &old_head).unwrap();
        let log1 = RunLog::open(ctx.state_dir.join("run1.log")).unwrap();
        let log2 = RunLog::open(ctx.state_dir.join("run2.log")).unwrap();
        let lock1 = MergeLock::acquire(&ctx, "o/r", &log1).unwrap();
        let ctx2 = ctx.clone();
        let log2_clone = log2.clone();
        let seed2 = seed.clone();
        let old_head2 = old_head.clone();
        let handle = std::thread::spawn(move || {
            let _lock = MergeLock::acquire(&ctx2, "o/r", &log2_clone).unwrap();
            let store = Store::open(&ctx2).unwrap();
            let run = store.get_run(run_id).unwrap().unwrap();
            let repo = store.get_repo("o/r").unwrap().unwrap();
            let worktree = ctx2.worktree_path("o/r", 1, run_id).unwrap();
            let update = update_branch_from_base(
                &ctx2,
                &log2_clone,
                &store,
                &run,
                &repo,
                &worktree,
                &run.branch,
            )
            .unwrap();
            let checks =
                run_merged_tree_checks(&ctx2, &log2_clone, &repo, run_id, &run.branch, 30).unwrap();
            let head = store.get_run(run_id).unwrap().unwrap().head_sha.unwrap();
            (update, checks, head)
        });
        std::thread::sleep(Duration::from_millis(150));
        advance_base(&seed2, "base2.txt", "new base\n");
        drop(lock1);
        let (update, checks, head) = handle.join().unwrap();
        match update {
            BranchUpdateOutcome::Rebased { head_sha, .. } => {
                assert_ne!(head_sha, old_head2);
                assert_eq!(head, head_sha);
            }
            other => panic!("expected rebase, got {other:?}"),
        }
        assert_eq!(checks, MergedTreeOutcome::Passed);
    }

    #[test]
    fn branch_behind_base_is_rebased_force_pushed_and_updates_head() {
        let remote_repo = setup_remote_repo();
        let RemoteRepo {
            _tmp,
            ctx,
            store,
            repo,
            remote,
            seed,
            clone,
            base_sha,
        } = remote_repo;
        let branch = "lumen/issue-1-x";
        let (old_head, worktree) =
            add_task_branch(&ctx, &clone, 1, 1, branch, &[("branch.txt", "branch\n")]);
        let run_id = insert_run_in(&store, "o/r", 1, branch, config::PHASE_MERGE);
        store.set_run_base_sha(run_id, &base_sha).unwrap();
        store.set_run_head_sha(run_id, &old_head).unwrap();
        let run = store.get_run(run_id).unwrap().unwrap();
        let log = RunLog::open(ctx.state_dir.join("run.log")).unwrap();
        let new_base = advance_base(&seed, "base2.txt", "new base\n");
        let outcome =
            update_branch_from_base(&ctx, &log, &store, &run, &repo, &worktree, branch).unwrap();
        let BranchUpdateOutcome::Rebased {
            head_sha: new_head,
            base_sha: recorded_base,
        } = outcome
        else {
            panic!("expected rebase, got {outcome:?}");
        };
        assert_ne!(new_head, old_head);
        assert_eq!(recorded_base, new_base);
        assert_eq!(rev_parse_unlocked(&worktree, "HEAD"), new_head);
        assert!(worktree.join("base2.txt").exists());
        assert!(worktree.join("branch.txt").exists());
        let remote_branch = rev_parse_unlocked(&remote, &format!("refs/heads/{branch}"));
        assert_eq!(remote_branch, new_head);
        let merge_count = git_unlocked(&worktree, &["rev-list", "--merges", "--count", "HEAD"]);
        assert_eq!(String::from_utf8(merge_count.stdout).unwrap().trim(), "0");
        let updated_run = store.get_run(run_id).unwrap().unwrap();
        assert_eq!(updated_run.head_sha.as_deref(), Some(new_head.as_str()));
        assert_eq!(updated_run.base_sha.as_deref(), Some(new_base.as_str()));
        let remote_main = rev_parse_unlocked(&remote, "refs/heads/main");
        assert_eq!(remote_main, new_base);
        let mut body_refreshed = false;
        finish_base_update_for_review(&log, &store, run_id, &worktree, &mut |_| {
            body_refreshed = true;
            Ok(())
        })
        .unwrap();
        assert!(body_refreshed);
        let returned_run = store.get_run(run_id).unwrap().unwrap();
        assert_eq!(returned_run.phase, config::PHASE_REVIEW);
        let text = fs::read_to_string(ctx.state_dir.join("run.log")).unwrap();
        assert!(text.contains("rebasing"));
        assert!(text.contains("force-pushing"));
        assert!(text.contains("returned the run to review"));
    }

    #[test]
    fn rebase_conflict_returns_output_and_retries_after_resolution() {
        let remote_repo = setup_remote_repo();
        let RemoteRepo {
            _tmp,
            ctx,
            store,
            repo,
            seed,
            clone,
            base_sha,
            ..
        } = remote_repo;
        let branch = "lumen/issue-1-x";
        let (old_head, worktree) = add_task_branch(
            &ctx,
            &clone,
            1,
            1,
            branch,
            &[("base.txt", "branch version\n")],
        );
        let run_id = insert_run_in(&store, "o/r", 1, branch, config::PHASE_MERGE);
        store.set_run_base_sha(run_id, &base_sha).unwrap();
        store.set_run_head_sha(run_id, &old_head).unwrap();
        let run = store.get_run(run_id).unwrap().unwrap();
        let log = RunLog::open(ctx.state_dir.join("run.log")).unwrap();
        advance_base(&seed, "base.txt", "base version\n");
        let first =
            update_branch_from_base(&ctx, &log, &store, &run, &repo, &worktree, branch).unwrap();
        let BranchUpdateOutcome::Conflict { output } = first else {
            panic!("expected conflict, got {first:?}");
        };
        assert!(output.contains("CONFLICT") || output.contains("base.txt"));
        fs::write(worktree.join("base.txt"), "resolved version\n").unwrap();
        git_ok_unlocked(&worktree, &["add", "base.txt"]);
        let second =
            update_branch_from_base(&ctx, &log, &store, &run, &repo, &worktree, branch).unwrap();
        assert!(
            matches!(second, BranchUpdateOutcome::Rebased { .. }),
            "{second:?}"
        );
        let new_head = rev_parse_unlocked(&worktree, "HEAD");
        assert_ne!(new_head, old_head);
        assert_eq!(
            fs::read_to_string(worktree.join("base.txt")).unwrap(),
            "resolved version\n"
        );
    }

    #[test]
    fn review_marker_and_final_marker_parsing() {
        let marker = review_marker(7, "abc123", "pass", "[]");
        let summary = parse_review_marker(&marker).unwrap();
        assert_eq!(summary.run_id, Some(7));
        assert_eq!(summary.head_sha, "abc123");
        assert_eq!(summary.verdict, "pass");
        assert!(summary.findings.is_empty());
        assert_eq!(summary.evidence, vec!["true".to_string()]);
        assert!(parse_review_marker("no marker").is_none());
        assert!(parse_review_marker("<!-- lumen:review run=7 head=abc -->").is_none());
        assert!(has_final_marker("done\n<!-- lumen:run=7:final -->"));
        assert!(has_final_marker("old\n<!-- lumen:final -->"));
        assert!(!has_final_marker("done\n<!-- lumen:run=7:blocked -->"));
    }

    #[test]
    fn failure_tracker_detects_repeated_checks() {
        let mut tracker = FailureTracker::new();
        assert!(!tracker.record(&["test".to_string()]));
        assert!(!tracker.record(&["lint".to_string()]));
        assert!(tracker.record(&["test".to_string()]));
    }

    #[test]
    fn risk_section_update_is_idempotent_and_keeps_marker() {
        let marker = review_marker(7, "head1", "pass", "[]");
        let reasons = vec!["changed file 'src/auth/login.rs' touches a high-risk path".to_string()];
        let once = with_risk_section(&marker, &reasons);
        let twice = with_risk_section(&once, &reasons);
        assert_eq!(twice.matches("## Risk review required").count(), 1);
        assert!(twice.contains("<!-- lumen:review"));
        assert!(parse_review_marker(&twice).is_some());
        assert!(twice.contains("high-risk path"));
    }

    #[test]
    fn base_checks_retry_transient_failures_with_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let counter = tmp.path().join("base.count");
        let success = json_out(
            r#"{"check_runs":[{"name":"build","status":"completed","conclusion":"success"}]}"#,
        );
        let body = format!(
            "n=0; [ -f '{}' ] && n=$(cat '{}'); n=$((n+1)); echo $n > '{}'\nif [ $n -lt 3 ]; then echo network >&2; exit 1; fi\n{}exit 0\n",
            counter.display(),
            counter.display(),
            counter.display(),
            success
        );
        {
            let fake = FakeGh::new(&body);
            let outcome =
                watch_base_checks_with(&log, &test_repo("o/r"), "merge123", 0, 0, unix_now() + 5)
                    .unwrap();
            assert_eq!(outcome, BaseWatchOutcome::Passed);
            assert_eq!(fake.count("check-runs"), 3);
        }
        {
            let fake = FakeGh::new("echo network >&2\nexit 1\n");
            let err =
                watch_base_checks_with(&log, &test_repo("o/r"), "merge123", 0, 0, unix_now() + 5)
                    .unwrap_err();
            assert!(matches!(err, LumenError::CommandFailed { .. }));
            assert_eq!(
                fake.count("check-runs"),
                config::TRANSIENT_RETRIES as usize + 1
            );
        }
    }

    #[test]
    fn pr_checks_wait_pending_and_report_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let counter = tmp.path().join("checks.count");
        let pending = json_out(
            r#"[{"name":"test","state":"PENDING","bucket":"pending","link":"https://example.test/1"}]"#,
        );
        let passed = json_out(
            r#"[{"name":"test","state":"SUCCESS","bucket":"pass","link":"https://example.test/1"}]"#,
        );
        let body = format!(
            "n=0; [ -f '{}' ] && n=$(cat '{}'); n=$((n+1)); echo $n > '{}'\nif [ $n -eq 1 ]; then {}  exit 8\nelse\n{}  exit 0\nfi\n",
            counter.display(),
            counter.display(),
            counter.display(),
            pending,
            passed
        );
        {
            let fake = FakeGh::new(&body);
            let outcome =
                wait_for_pr_checks_with(&log, &test_repo("o/r"), 42, 0, 0, unix_now() + 5).unwrap();
            assert_eq!(outcome, PrCheckOutcome::Passed);
            assert_eq!(fake.count("pr checks 42"), 2);
        }
        let failure_body = format!(
            "{}\nexit 8\n",
            json_out(
                r#"[{"name":"test","state":"FAILURE","bucket":"fail","link":"https://example.test/2"}]"#
            )
        );
        {
            let fake = FakeGh::new(&failure_body);
            let outcome =
                wait_for_pr_checks_with(&log, &test_repo("o/r"), 42, 0, 0, unix_now() + 5).unwrap();
            assert_eq!(
                outcome,
                PrCheckOutcome::Failed {
                    checks: vec![CheckFailure {
                        name: "test".to_string(),
                        link: Some("https://example.test/2".to_string()),
                    }],
                }
            );
            assert_eq!(fake.count("pr checks 42"), 1);
        }
        let pending_body = format!("{}\nexit 8\n", pending);
        {
            let fake = FakeGh::new(&pending_body);
            let outcome =
                wait_for_pr_checks_with(&log, &test_repo("o/r"), 42, 0, 0, unix_now()).unwrap();
            assert_eq!(
                outcome,
                PrCheckOutcome::TimedOut {
                    pending: vec![CheckFailure {
                        name: "test".to_string(),
                        link: Some("https://example.test/1".to_string()),
                    }],
                }
            );
            assert_eq!(fake.count("pr checks 42"), 1);
        }
    }

    #[test]
    fn pr_checks_retry_transient_failures_with_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let counter = tmp.path().join("calls.count");
        let success = json_out(r#"[{"name":"test","state":"SUCCESS","bucket":"pass","link":""}]"#);
        let body = format!(
            "n=0; [ -f '{}' ] && n=$(cat '{}'); n=$((n+1)); echo $n > '{}'\nif [ $n -lt 3 ]; then echo network >&2; exit 1; fi\n{}exit 0\n",
            counter.display(),
            counter.display(),
            counter.display(),
            success
        );
        {
            let fake = FakeGh::new(&body);
            let outcome =
                wait_for_pr_checks_with(&log, &test_repo("o/r"), 42, 0, 0, unix_now() + 5).unwrap();
            assert_eq!(outcome, PrCheckOutcome::Passed);
            assert_eq!(fake.count("pr checks 42"), 3);
        }
        {
            let fake = FakeGh::new("echo network >&2\nexit 1\n");
            let err = wait_for_pr_checks_with(&log, &test_repo("o/r"), 42, 0, 0, unix_now() + 5)
                .unwrap_err();
            assert!(matches!(err, LumenError::CommandFailed { .. }));
            assert_eq!(
                fake.count("pr checks 42"),
                config::TRANSIENT_RETRIES as usize + 1
            );
        }
    }

    #[test]
    fn merged_tree_checks_run_validation_and_base_push_checks_then_cleanup() {
        let out_dir = tempfile::tempdir().unwrap();
        let check_log = out_dir.path().join("checks.log");
        let validate = format!(
            "test -f base.txt && test -f branch.txt && echo validate >> '{}'",
            check_log.display()
        );
        let push_commands = vec![
            format!("echo push1 >> '{}'", check_log.display()),
            format!(
                "test -f base.txt && test -f branch.txt && echo push2 >> '{}'",
                check_log.display()
            ),
        ];
        let push_json = serde_json::to_string(&push_commands).unwrap();
        let remote_repo = setup_remote_repo_with(&validate, Some(&push_json), None);
        let RemoteRepo {
            _tmp,
            ctx,
            store,
            repo,
            remote,
            clone,
            base_sha,
            ..
        } = remote_repo;
        let branch = "lumen/issue-1-x";
        add_task_branch(&ctx, &clone, 1, 7, branch, &[("branch.txt", "branch\n")]);
        let log = RunLog::open(ctx.state_dir.join("run.log")).unwrap();
        let outcome = run_merged_tree_checks(&ctx, &log, &repo, 7, branch, 30).unwrap();
        assert_eq!(outcome, MergedTreeOutcome::Passed);
        let checked = fs::read_to_string(&check_log).unwrap();
        assert_eq!(
            checked.lines().collect::<Vec<_>>(),
            vec!["validate", "push1", "push2"]
        );
        let merge_worktree = merge_worktree_path(&ctx, "o/r", 7).unwrap();
        assert!(!merge_worktree.exists());
        let worktrees = git::list_worktrees(&ctx, "o/r").unwrap();
        assert!(worktrees.iter().all(|wt| wt.path != merge_worktree));
        assert_eq!(rev_parse_unlocked(&remote, "refs/heads/main"), base_sha);
        let _ = store;
    }

    #[test]
    fn merged_tree_checks_report_failures_and_remove_worktree() {
        let out_dir = tempfile::tempdir().unwrap();
        let check_log = out_dir.path().join("checks.log");
        let validate = "echo validation failed >&2; exit 7";
        let push_commands = vec![format!("echo push-ran >> '{}'", check_log.display())];
        let push_json = serde_json::to_string(&push_commands).unwrap();
        let remote_repo = setup_remote_repo_with(validate, Some(&push_json), None);
        let RemoteRepo {
            _tmp,
            ctx,
            repo,
            clone,
            ..
        } = remote_repo;
        let branch = "lumen/issue-1-x";
        add_task_branch(&ctx, &clone, 1, 8, branch, &[("branch.txt", "branch\n")]);
        let log = RunLog::open(ctx.state_dir.join("run.log")).unwrap();
        let outcome = run_merged_tree_checks(&ctx, &log, &repo, 8, branch, 30).unwrap();
        match outcome {
            MergedTreeOutcome::Failed {
                command,
                exit_code,
                output,
            } => {
                assert!(command.contains("validation failed"));
                assert_eq!(exit_code, 7);
                assert!(output.contains("validation failed"));
            }
            other => panic!("expected failure, got {other:?}"),
        }
        assert!(!check_log.exists());
        assert!(!merge_worktree_path(&ctx, "o/r", 8).unwrap().exists());

        let out_dir2 = tempfile::tempdir().unwrap();
        let check_log2 = out_dir2.path().join("checks.log");
        let validate2 = format!("echo validate >> '{}'", check_log2.display());
        let push_commands2 = vec![
            "exit 5".to_string(),
            format!("echo push-after-failure >> '{}'", check_log2.display()),
        ];
        let push_json2 = serde_json::to_string(&push_commands2).unwrap();
        let remote_repo2 = setup_remote_repo_with(&validate2, Some(&push_json2), None);
        let RemoteRepo {
            _tmp: _tmp2,
            ctx: ctx2,
            repo: repo2,
            clone: clone2,
            ..
        } = remote_repo2;
        add_task_branch(&ctx2, &clone2, 1, 9, branch, &[("branch.txt", "branch\n")]);
        let log2 = RunLog::open(ctx2.state_dir.join("run.log")).unwrap();
        let outcome2 = run_merged_tree_checks(&ctx2, &log2, &repo2, 9, branch, 30).unwrap();
        match outcome2 {
            MergedTreeOutcome::Failed {
                command, exit_code, ..
            } => {
                assert_eq!(command, "exit 5");
                assert_eq!(exit_code, 5);
            }
            other => panic!("expected failure, got {other:?}"),
        }
        assert_eq!(fs::read_to_string(&check_log2).unwrap().trim(), "validate");
        assert!(!merge_worktree_path(&ctx2, "o/r", 9).unwrap().exists());
    }

    #[test]
    fn merge_gate_checks_pr_state_head_and_review_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let run = sample_run(7, "head1", 42);
        {
            let fake = FakeGh::new(&gh_case(&[
                ("pr view", json_out(&pr_view_json("OPEN", "head1", None))),
                (
                    "api repos/o/r/issues/42/comments?per_page=100",
                    json_out(&review_comment_json(
                        55,
                        &review_marker(7, "head1", "pass", "[]"),
                    )),
                ),
            ]));
            let decision = check_merge_gate(&test_repo("o/r"), &run, &log).unwrap();
            assert!(
                matches!(decision, GateDecision::Ready { .. }),
                "{decision:?}"
            );
            assert!(fake.count("pr view 42") == 1);
        }
        {
            let fake = FakeGh::new(&gh_case(&[(
                "pr view",
                json_out(&pr_view_json("OPEN", "other", None)),
            )]));
            let decision = check_merge_gate(&test_repo("o/r"), &run, &log).unwrap();
            match decision {
                GateDecision::Blocked { reason, question } => {
                    assert!(reason.contains("does not match"));
                    assert_eq!(
                        question.summary,
                        "PR head changed after review. Should I review the new head or take over?"
                    );
                    assert_eq!(
                        question.options,
                        vec!["Review new head", "Take over manually", "Cancel"]
                    );
                    assert_eq!(question.recommended, 0);
                }
                other => panic!("expected blocked, got {other:?}"),
            }
            assert_eq!(fake.count("issue"), 0);
        }
        {
            let _fake = FakeGh::new(&gh_case(&[
                ("pr view", json_out(&pr_view_json("OPEN", "head1", None))),
                (
                    "api repos/o/r/issues/42/comments?per_page=100",
                    json_out("[]"),
                ),
            ]));
            let decision = check_merge_gate(&test_repo("o/r"), &run, &log).unwrap();
            assert!(
                matches!(decision, GateDecision::ReviewRequired { ref reason } if reason.contains("no review summary")),
                "{decision:?}"
            );
        }
        {
            let findings =
                r#"[{"severity":"blocker","path":"src/lib.rs","line":1,"note":"bug","fix":"fix"}]"#;
            let _fake = FakeGh::new(&gh_case(&[
                ("pr view", json_out(&pr_view_json("OPEN", "head1", None))),
                (
                    "api repos/o/r/issues/42/comments?per_page=100",
                    json_out(&review_comment_json(
                        55,
                        &review_marker(7, "head1", "findings", findings),
                    )),
                ),
            ]));
            let decision = check_merge_gate(&test_repo("o/r"), &run, &log).unwrap();
            assert!(matches!(decision, GateDecision::ReviewRequired { .. }));
        }
        {
            let _fake = FakeGh::new(&gh_case(&[(
                "pr view",
                json_out(&pr_view_json("MERGED", "head1", Some("merge-sha"))),
            )]));
            let decision = check_merge_gate(&test_repo("o/r"), &run, &log).unwrap();
            match decision {
                GateDecision::AlreadyMerged { pr } => {
                    assert_eq!(pr.merge_commit.as_deref(), Some("merge-sha"));
                }
                other => panic!("expected merged, got {other:?}"),
            }
        }
    }

    fn risk_gate_fixture(
        issue_labels: &[&str],
        changed: &[(&str, &str)],
        high_risk_paths: Option<&str>,
    ) -> (tempfile::TempDir, Ctx, Store, i64, String) {
        let (tmp, ctx, base) = setup_repo();
        let clone = tmp.path().join("repos/o/r");
        commit_change(&clone, changed);
        let head = head(&clone);
        let store = Store::open(&ctx).unwrap();
        let mut new_repo = NewRepo::new("o/r", "main", "true");
        new_repo.high_risk_paths = high_risk_paths.map(str::to_string);
        store.insert_repo(&new_repo).unwrap();
        let run_id = insert_run_in(&store, "o/r", 1, "lumen/issue-1-x", config::PHASE_MERGE);
        store.set_run_base_sha(run_id, &base).unwrap();
        store.set_run_head_sha(run_id, &head).unwrap();
        store.set_run_pr_number(run_id, 42).unwrap();
        let issue_labels_json: Vec<serde_json::Value> = issue_labels
            .iter()
            .map(|label| serde_json::json!({ "name": label }))
            .collect();
        let script = gh_case(&[
            (
                "issue view",
                json_out(
                    &serde_json::json!({
                        "title": "Task",
                        "body": "## Files or areas\n- src/\n",
                        "state": "OPEN",
                        "labels": issue_labels_json,
                        "comments": []
                    })
                    .to_string(),
                ),
            ),
            ("issue edit", "exit 0".to_string()),
            (
                "api repos/o/r/issues/42/comments?per_page=100",
                json_out(&review_comment_json(
                    55,
                    &review_marker(7, &head, "pass", "[]"),
                )),
            ),
            ("api repos/o/r/issues/comments/55", "exit 0".to_string()),
        ]);
        (tmp, ctx, store, run_id, script)
    }

    #[test]
    fn risk_gate_blocks_high_risk_path_for_human_review() {
        let (tmp, ctx, store, run_id, script) = risk_gate_fixture(
            &["working"],
            &[("src/auth/login.rs", "fn login() {}\n")],
            Some("[\"src/auth/\"]"),
        );
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let head = store.get_run(run_id).unwrap().unwrap().head_sha.unwrap();
        assert!(!head.is_empty());
        let _fake = FakeGh::new(&script);
        let outcome = risk_gate_for_run(&ctx, &log, &store, run_id).unwrap();
        assert!(outcome.blocked);
        assert!(outcome.decision.requires_human);
        assert!(outcome
            .decision
            .reasons
            .iter()
            .any(|reason| reason.contains("high-risk path")));
        let run = store.get_run(run_id).unwrap().unwrap();
        assert_eq!(run.phase, config::PHASE_BLOCKED);
        assert!(run.blocked_reason.unwrap().contains("high-risk path"));
        assert_eq!(run.lease_until, 0);
        let fake = _fake;
        assert_eq!(
            fake.count("issue edit 1 --add-label human-review,blocked --remove-label working"),
            1
        );
        assert_eq!(fake.count("issue create"), 0);
        assert_eq!(fake.count("api repos/o/r/issues/1/comments"), 0);
        let patch = fake.find("api repos/o/r/issues/comments/55").unwrap();
        let body_arg = patch.iter().find(|arg| arg.starts_with("body=")).unwrap();
        assert!(body_arg.contains("## Risk review required"));
        assert!(body_arg.contains("high-risk path"));
        assert!(body_arg.contains("<!-- lumen:review"));
        assert_eq!(body_arg.matches("## Risk review required").count(), 1);
    }

    #[test]
    fn risk_gate_blocks_security_label_for_human_review() {
        let (tmp, ctx, store, run_id, script) = risk_gate_fixture(
            &["working", "review", "security"],
            &[("src/lib.rs", "pub fn base() {}\nfn helper() {}\n")],
            None,
        );
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let _fake = FakeGh::new(&script);
        let outcome = risk_gate_for_run(&ctx, &log, &store, run_id).unwrap();
        assert!(outcome.blocked);
        assert!(outcome
            .decision
            .reasons
            .iter()
            .any(|reason| reason.contains("security")));
        assert_eq!(
            _fake.count(
                "issue edit 1 --add-label human-review,blocked --remove-label working,review"
            ),
            1
        );
        assert_eq!(_fake.count("issue create"), 0);
    }

    #[test]
    fn risk_gate_allows_low_risk_change() {
        let (tmp, ctx, store, run_id, script) = risk_gate_fixture(
            &["working"],
            &[("src/lib.rs", "pub fn base() {}\nfn helper() {}\n")],
            Some("[\"src/auth/\"]"),
        );
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let _fake = FakeGh::new(&script);
        let outcome = risk_gate_for_run(&ctx, &log, &store, run_id).unwrap();
        assert!(!outcome.blocked);
        assert!(!outcome.decision.requires_human);
        assert_eq!(_fake.count("issue edit"), 0);
        assert_eq!(_fake.count("issues/comments/55"), 0);
        let run = store.get_run(run_id).unwrap().unwrap();
        assert_eq!(run.phase, config::PHASE_MERGE);
    }

    #[test]
    fn squash_merge_returns_merge_commit_without_touching_base() {
        let remote_repo = setup_remote_repo();
        let RemoteRepo {
            _tmp,
            ctx,
            remote,
            base_sha,
            ..
        } = remote_repo;
        let log = RunLog::open(ctx.state_dir.join("run.log")).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("merged");
        let script = format!(
            "case \"$1 $2\" in\n  \"pr merge\")\n    touch '{}'\n    exit 0\n    ;;\n  \"pr view\")\n    if [ -f '{}' ]; then\n      {}\n    else\n      {}\n    fi\n    ;;\n  *) echo \"unexpected gh $*\" >&2; exit 9 ;;\nesac\n",
            marker.display(),
            marker.display(),
            json_out(&pr_view_json("MERGED", "head1", Some("merge-sha"))),
            json_out(&pr_view_json("OPEN", "head1", None))
        );
        let fake = FakeGh::new(&script);
        let merge_sha = squash_merge(&log, &test_repo("o/r"), 42).unwrap();
        assert_eq!(merge_sha, "merge-sha");
        assert_eq!(
            fake.count("pr merge 42 --squash --delete-branch --repo o/r"),
            1
        );
        assert_eq!(rev_parse_unlocked(&remote, "refs/heads/main"), base_sha);
    }

    #[test]
    fn post_merge_base_ci_failure_pauses_queue_and_opens_one_issue() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let counter = tmp.path().join("list.count");
        let existing = serde_json::json!([{
            "number": 77,
            "title": "Base branch CI failed after merging #42",
            "body": "Merge commit: merge123"
        }])
        .to_string();
        let checks = json_out(
            r#"{"commit_url":"https://github.com/o/r/commit/merge123","check_runs":[{"name":"build","status":"completed","conclusion":"failure","details_url":"https://example.test/build"}]}"#,
        );
        let list_script = format!(
            "n=0; [ -f '{}' ] && n=$(cat '{}'); n=$((n+1)); echo $n > '{}'\nif [ $n -eq 1 ]; then printf '%s' '[]'; else {}fi\n",
            counter.display(),
            counter.display(),
            counter.display(),
            json_out(&existing)
        );
        let script = gh_case(&[
            (
                "api repos/o/r/commits/merge123/check-runs?per_page=100",
                checks,
            ),
            ("issue list", list_script),
            (
                "issue create",
                "echo 'https://github.com/o/r/issues/77'\n".to_string(),
            ),
        ]);
        let fake = FakeGh::new(&script);
        let outcome = post_merge_watch(
            &ctx,
            &log,
            &test_repo("o/r"),
            42,
            "https://github.com/o/r/pull/42",
            "merge123",
            unix_now() + 5,
        )
        .unwrap();
        assert!(!outcome.passed);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.follow_up_issue.as_ref().unwrap().number, 77);
        assert_eq!(
            outcome.failing_checks,
            vec![CheckFailure {
                name: "build".to_string(),
                link: Some("https://example.test/build".to_string()),
            }]
        );
        let pause = fs::read_to_string(ctx.paused_path()).unwrap();
        assert!(pause.contains("repo: o/r"));
        assert!(pause.contains("pr: 42"));
        assert!(pause.contains("merge_commit: merge123"));
        assert!(pause.contains("failing_checks: build"));
        assert_eq!(fake.count("issue create"), 1);
        let create = fake.find("issue create").unwrap();
        assert!(create
            .iter()
            .any(|arg| arg == "Base branch CI failed after merging #42"));
        let body_arg = create
            .iter()
            .find(|arg| arg.contains("Merge commit: merge123"))
            .unwrap();
        assert!(body_arg.contains("https://github.com/o/r/pull/42"));
        assert!(body_arg.contains("build"));
        assert!(body_arg.contains("https://example.test/build"));
        assert!(body_arg.contains("Next steps:"));
        assert!(!create.iter().any(|arg| arg == "--label"));
        assert_eq!(fake.count("issue edit"), 0);
        let again = open_base_failure_issue(
            &log,
            &test_repo("o/r"),
            42,
            "https://github.com/o/r/pull/42",
            "merge123",
            &outcome.failing_checks,
            false,
        )
        .unwrap();
        assert_eq!(again.number, 77);
        assert_eq!(fake.count("issue create"), 1);
        let pause_before = fs::read_to_string(ctx.paused_path()).unwrap();
        pause_queue(
            &ctx,
            &log,
            "o/r",
            99,
            "other-merge",
            &[CheckFailure {
                name: "other".to_string(),
                link: None,
            }],
        )
        .unwrap();
        assert_eq!(fs::read_to_string(ctx.paused_path()).unwrap(), pause_before);
        // A later run must stop merging while the pause file exists.
        let store = Store::open(&ctx).unwrap();
        store
            .insert_repo(&NewRepo::new("o/r", "main", "true"))
            .unwrap();
        let run_id = insert_run_in(&store, "o/r", 2, "lumen/issue-2-y", config::PHASE_MERGE);
        assert!(check_queue_pause(&ctx, &log, &store, run_id).unwrap());
        let run = store.get_run(run_id).unwrap().unwrap();
        assert_eq!(run.phase, config::PHASE_MERGE);
        assert!(run.lease_until <= unix_now());
        fs::remove_file(ctx.paused_path()).unwrap();
        assert!(!check_queue_pause(&ctx, &log, &store, run_id).unwrap());
    }

    #[test]
    fn post_merge_base_ci_timeout_pauses_and_no_checks_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let pending = json_out(
            r#"{"check_runs":[{"name":"build","status":"in_progress","conclusion":null,"details_url":"https://example.test/build"}]}"#,
        );
        let script = gh_case(&[
            (
                "api repos/o/r/commits/merge123/check-runs?per_page=100",
                pending,
            ),
            ("issue list", json_out("[]")),
            (
                "issue create",
                "echo 'https://github.com/o/r/issues/78'\n".to_string(),
            ),
        ]);
        {
            let _fake = FakeGh::new(&script);
            let outcome = post_merge_watch(
                &ctx,
                &log,
                &test_repo("o/r"),
                42,
                "https://github.com/o/r/pull/42",
                "merge123",
                unix_now(),
            )
            .unwrap();
            assert!(!outcome.passed);
            assert!(outcome.timed_out);
            assert_eq!(outcome.follow_up_issue.unwrap().number, 78);
            let pause = fs::read_to_string(ctx.paused_path()).unwrap();
            assert!(pause.contains("failing_checks: build"));
        }
        fs::remove_file(ctx.paused_path()).unwrap();
        let clean_ctx = Ctx::with_state_dir(tmp.path().join("state2"));
        let clean_script = gh_case(&[(
            "api repos/o/r/commits/merge456/check-runs?per_page=100",
            json_out(r#"{"check_runs":[]}"#),
        )]);
        let _fake = FakeGh::new(&clean_script);
        let outcome = post_merge_watch(
            &clean_ctx,
            &log,
            &test_repo("o/r"),
            43,
            "https://github.com/o/r/pull/43",
            "merge456",
            unix_now() + 5,
        )
        .unwrap();
        assert!(outcome.passed);
        assert!(outcome.follow_up_issue.is_none());
        assert!(!clean_ctx.paused_path().exists());
    }

    #[test]
    fn closeout_removes_labels_worktree_branches_socket_pid_and_is_idempotent() {
        let remote_repo = setup_remote_repo();
        let RemoteRepo {
            _tmp,
            ctx,
            store,
            remote,
            clone,
            base_sha,
            ..
        } = remote_repo;
        let branch = "lumen/issue-1-x";
        let run_id = insert_run_in(&store, "o/r", 1, branch, config::PHASE_MERGE);
        let (head_sha, worktree) = add_task_branch(
            &ctx,
            &clone,
            1,
            run_id,
            branch,
            &[("branch.txt", "branch\n")],
        );
        store.set_run_base_sha(run_id, &base_sha).unwrap();
        store.set_run_head_sha(run_id, &head_sha).unwrap();
        store.set_run_pr_number(run_id, 42).unwrap();
        ctx.ensure_run_dir(run_id).unwrap();
        fs::write(ctx.plan_path(run_id), "plan").unwrap();
        fs::write(ctx.run_dir(run_id).join("pr-body.md"), "body").unwrap();
        fs::create_dir_all(ctx.session_dir(run_id)).unwrap();
        fs::write(ctx.session_dir(run_id).join("session.jsonl"), "{}").unwrap();
        fs::write(ctx.socket_path(run_id), "").unwrap();
        fs::write(ctx.pid_path(run_id), "123").unwrap();
        let log = RunLog::open(ctx.log_path(run_id)).unwrap();
        let issue_json = serde_json::json!({
            "title": "Task",
            "body": "Body",
            "state": "OPEN",
            "labels": [
                { "name": "ready" },
                { "name": "working" },
                { "name": "review" },
                { "name": "fixing" },
                { "name": "ci-pending" },
                { "name": "blocked" },
                { "name": "human-review" }
            ],
            "comments": []
        })
        .to_string();
        let follow_up = CreatedIssue {
            number: 77,
            url: "https://github.com/o/r/issues/77".to_string(),
        };
        let final_body: String;
        {
            let fake = FakeGh::new(&gh_case(&[
                ("issue view", json_out(&issue_json)),
                ("issue edit", "exit 0".to_string()),
                (
                    "api repos/o/r/issues/1/comments?per_page=100",
                    json_out("[]"),
                ),
                ("api repos/o/r/issues/1/comments", "exit 0".to_string()),
            ]));
            closeout(
                &ctx,
                &log,
                &store,
                run_id,
                "https://github.com/o/r/pull/42",
                "merge-sha",
                Some(&follow_up),
            )
            .unwrap();
            let edit = fake.find("issue edit").unwrap();
            assert_eq!(
                edit,
                vec![
                    "issue",
                    "edit",
                    "1",
                    "--remove-label",
                    "ready,working,review,fixing,ci-pending,blocked",
                    "--repo",
                    "o/r"
                ]
            );
            assert_eq!(fake.count("issues/comments/"), 0);
            let post = fake
                .calls()
                .into_iter()
                .find(|args| args.iter().any(|arg| arg == "POST"))
                .unwrap();
            let raw = post.iter().find(|arg| arg.starts_with("body=")).unwrap();
            final_body = raw.strip_prefix("body=").unwrap().to_string();
            assert!(final_body.contains("https://github.com/o/r/pull/42"));
            assert!(final_body.contains("merge-sha"));
            assert!(final_body.contains("https://github.com/o/r/issues/77"));
            assert!(final_body.contains(&format!("<!-- lumen:run={run_id}:final -->")));
            assert_eq!(fake.count("issue create"), 0);
        }
        assert!(!worktree.exists());
        let local = git_unlocked(
            &clone,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        );
        assert!(!local.status.success());
        let remote_branch = git_unlocked(
            &remote,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        );
        assert!(!remote_branch.status.success());
        assert!(!ctx.socket_path(run_id).exists());
        assert!(!ctx.pid_path(run_id).exists());
        assert!(ctx.plan_path(run_id).exists());
        assert!(ctx.run_dir(run_id).join("run.log").exists());
        assert!(ctx.run_dir(run_id).join("pr-body.md").exists());
        assert!(ctx.session_dir(run_id).exists());
        let run = store.get_run(run_id).unwrap().unwrap();
        assert_eq!(run.phase, config::PHASE_DONE);
        assert_eq!(run.lease_until, 0);
        // Resume in phase done completes closeout without a second final comment.
        let empty_labels = serde_json::json!({
            "title": "Task",
            "body": "Body",
            "state": "CLOSED",
            "labels": [],
            "comments": []
        })
        .to_string();
        {
            let fake = FakeGh::new(&gh_case(&[
                ("issue view", json_out(&empty_labels)),
                (
                    "api repos/o/r/issues/1/comments?per_page=100",
                    json_out(&review_comment_json(99, &final_body)),
                ),
                ("api repos/o/r/issues/comments/99", "exit 0".to_string()),
            ]));
            closeout(
                &ctx,
                &log,
                &store,
                run_id,
                "https://github.com/o/r/pull/42",
                "merge-sha",
                Some(&follow_up),
            )
            .unwrap();
            assert_eq!(fake.count("--method PATCH"), 1);
            assert_eq!(fake.count("--method POST"), 0);
            assert_eq!(fake.count("issue edit"), 0);
            assert!(fake
                .find("--method PATCH")
                .unwrap()
                .iter()
                .any(|arg| arg.contains(&format!("<!-- lumen:run={run_id}:final -->"))));
        }
        // An older final marker with the legacy shape is also updated in place.
        {
            let legacy = review_comment_json(99, "Old final.\n<!-- lumen:final -->");
            let fake = FakeGh::new(&gh_case(&[
                ("issue view", json_out(&empty_labels)),
                (
                    "api repos/o/r/issues/1/comments?per_page=100",
                    json_out(&legacy),
                ),
                ("api repos/o/r/issues/comments/99", "exit 0".to_string()),
            ]));
            closeout(
                &ctx,
                &log,
                &store,
                run_id,
                "https://github.com/o/r/pull/42",
                "merge-sha",
                None,
            )
            .unwrap();
            assert_eq!(fake.count("--method PATCH"), 1);
            assert_eq!(fake.count("--method POST"), 0);
        }
    }

    #[test]
    fn ten_deliveries_leave_zero_lumen_worktrees_or_branches() {
        let remote_repo = setup_remote_repo();
        let RemoteRepo {
            _tmp,
            ctx,
            store,
            repo,
            remote,
            clone,
            base_sha,
            ..
        } = remote_repo;
        let log = RunLog::open(ctx.state_dir.join("run.log")).unwrap();
        let merged_pr = json_out(&pr_view_json("MERGED", "head1", Some("merge-sha")));
        let issue_json = serde_json::json!({
            "title": "Task",
            "body": "Body",
            "state": "OPEN",
            "labels": [{ "name": "ready" }, { "name": "working" }],
            "comments": []
        })
        .to_string();
        let script = format!(
            "case \"$1 $2\" in\n  \"issue view\") {}    ;;\n  \"issue edit\") exit 0 ;;\n  \"pr merge\") exit 0 ;;\n  \"pr view\") {}    ;;\n  api\\ repos/o/r/issues/*) printf '%s' '[]' ;;\n  *) echo \"unexpected gh $*\" >&2; exit 9 ;;\nesac\n",
            json_out(&issue_json),
            merged_pr
        );
        let fake = FakeGh::new(&script);
        for i in 1..=10i64 {
            let branch = format!("lumen/issue-{i}-task");
            let file = format!("file{i}.txt");
            let run_id = insert_run_in(&store, "o/r", i, &branch, config::PHASE_MERGE);
            let (head_sha, _wt) =
                add_task_branch(&ctx, &clone, i, run_id, &branch, &[(&file, "delivery\n")]);
            store.set_run_base_sha(run_id, &base_sha).unwrap();
            store.set_run_head_sha(run_id, &head_sha).unwrap();
            let pr_number = 100 + i;
            store.set_run_pr_number(run_id, pr_number).unwrap();
            let merged = run_merged_tree_checks(&ctx, &log, &repo, i, &branch, 30).unwrap();
            assert_eq!(merged, MergedTreeOutcome::Passed);
            let merge_sha = squash_merge(&log, &test_repo("o/r"), pr_number).unwrap();
            assert_eq!(merge_sha, "merge-sha");
            closeout(
                &ctx,
                &log,
                &store,
                run_id,
                &format!("https://github.com/o/r/pull/{pr_number}"),
                &merge_sha,
                None,
            )
            .unwrap();
        }
        let worktrees = git::list_worktrees(&ctx, "o/r").unwrap();
        assert_eq!(worktrees.len(), 1, "expected only the clone: {worktrees:?}");
        assert!(git::list_lumen_branches(&ctx, "o/r").unwrap().is_empty());
        assert!(git::list_remote_lumen_branches(&ctx, "o/r")
            .unwrap()
            .is_empty());
        assert_eq!(rev_parse_unlocked(&remote, "refs/heads/main"), base_sha);
        let merges = git_unlocked(
            &remote,
            &["rev-list", "--merges", "--count", "refs/heads/main"],
        );
        assert_eq!(String::from_utf8(merges.stdout).unwrap().trim(), "0");
        assert_eq!(fake.count("issue edit"), 10);
        assert_eq!(fake.count("pr merge"), 10);
        assert_eq!(fake.count("--method POST"), 10);
    }

    #[test]
    fn cleanup_keeps_active_and_blocked_pr_runs_and_cleans_stale() {
        let remote_repo = setup_remote_repo();
        let RemoteRepo {
            _tmp,
            ctx,
            store,
            clone,
            base_sha,
            ..
        } = remote_repo;
        let log = RunLog::open(ctx.state_dir.join("run.log")).unwrap();
        let active_branch = "lumen/issue-1-active";
        let (active_head, active_wt) = add_task_branch(
            &ctx,
            &clone,
            1,
            1,
            active_branch,
            &[("active.txt", "active\n")],
        );
        let active_id = insert_run_in(&store, "o/r", 1, active_branch, config::PHASE_MERGE);
        store.set_run_base_sha(active_id, &base_sha).unwrap();
        store.set_run_head_sha(active_id, &active_head).unwrap();
        let blocked_pr_branch = "lumen/issue-2-blocked";
        let (blocked_pr_head, blocked_pr_wt) = add_task_branch(
            &ctx,
            &clone,
            2,
            2,
            blocked_pr_branch,
            &[("blocked.txt", "blocked\n")],
        );
        let blocked_pr_id =
            insert_run_in(&store, "o/r", 2, blocked_pr_branch, config::PHASE_BLOCKED);
        store.set_run_base_sha(blocked_pr_id, &base_sha).unwrap();
        store
            .set_run_head_sha(blocked_pr_id, &blocked_pr_head)
            .unwrap();
        store.set_run_pr_number(blocked_pr_id, 42).unwrap();
        let blocked_clean_branch = "lumen/issue-3-clean";
        let (blocked_clean_head, blocked_clean_wt) = add_task_branch(
            &ctx,
            &clone,
            3,
            3,
            blocked_clean_branch,
            &[("clean.txt", "clean\n")],
        );
        let blocked_clean_id = insert_run_in(
            &store,
            "o/r",
            3,
            blocked_clean_branch,
            config::PHASE_BLOCKED,
        );
        store.set_run_base_sha(blocked_clean_id, &base_sha).unwrap();
        store
            .set_run_head_sha(blocked_clean_id, &blocked_clean_head)
            .unwrap();
        let stale_branch = "lumen/issue-4-stale";
        let (_stale_head, stale_wt) = add_task_branch(
            &ctx,
            &clone,
            4,
            4,
            stale_branch,
            &[("stale.txt", "stale\n")],
        );
        prune_repo(&ctx, &log, &store, "o/r").unwrap();
        assert!(!stale_wt.exists());
        assert!(!git::branch_exists(&ctx, "o/r", stale_branch).unwrap());
        assert!(!git::list_remote_lumen_branches(&ctx, "o/r")
            .unwrap()
            .contains(&stale_branch.to_string()));
        assert!(active_wt.exists());
        assert!(git::branch_exists(&ctx, "o/r", active_branch).unwrap());
        assert!(blocked_pr_wt.exists());
        assert!(git::branch_exists(&ctx, "o/r", blocked_pr_branch).unwrap());
        assert!(blocked_clean_wt.exists());
        let blocked_pr_run = store.get_run(blocked_pr_id).unwrap().unwrap();
        cleanup_blocked_run(&ctx, &log, &store, &blocked_pr_run).unwrap();
        assert!(blocked_pr_wt.exists());
        assert!(git::branch_exists(&ctx, "o/r", blocked_pr_branch).unwrap());
        let blocked_clean_run = store.get_run(blocked_clean_id).unwrap().unwrap();
        cleanup_blocked_run(&ctx, &log, &store, &blocked_clean_run).unwrap();
        assert!(!blocked_clean_wt.exists());
        assert!(!git::branch_exists(&ctx, "o/r", blocked_clean_branch).unwrap());
        assert!(!git::list_remote_lumen_branches(&ctx, "o/r")
            .unwrap()
            .contains(&blocked_clean_branch.to_string()));
        assert!(active_wt.exists());
        assert!(git::branch_exists(&ctx, "o/r", active_branch).unwrap());
        assert!(git::list_remote_lumen_branches(&ctx, "o/r")
            .unwrap()
            .contains(&active_branch.to_string()));
    }
}
