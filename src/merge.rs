use serde::{Deserialize, Serialize};

use crate::config::Ctx;
use crate::error::LumenError;
use crate::git;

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
    for path in &report.public_contract_changes {
        reasons.push(format!("public contract change in '{path}'"));
    }
    for path in &report.out_of_scope_new_files {
        reasons.push(format!("new file '{path}' is outside the task scope"));
    }
    for entry in &report.new_dependencies {
        reasons.push(format!("unauthorized dependency change: {entry}"));
    }
    for path in &report.unplanned_abstractions {
        reasons.push(format!("unplanned abstraction change in '{path}'"));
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
        if label.eq_ignore_ascii_case("security") || label.eq_ignore_ascii_case("human-review") {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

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
        assert!(!report.risk_reasons.is_empty());
    }

    #[test]
    fn classify_out_of_scope_new_file_without_files_section() {
        let (tmp, ctx, base) = setup_repo();
        let clone = tmp.path().join("repos/o/r");
        commit_change(&clone, &[("newdir/thing.rs", "fn x() {}\n")]);
        let head = head(&clone);
        let report = classify_diff(&ctx, "o/r", &base, &head, "## Problem\nx\n", &[], 400).unwrap();
        assert_eq!(report.out_of_scope_new_files, vec!["newdir/thing.rs"]);
        assert!(report.risk_reasons.iter().any(|r| r.contains("outside")));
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
}
