use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::agent::{AgentResult, AgentSession, AgentSessionConfig, Question, RunLog};
use crate::config::{Ctx, CHILD_TIMEOUT_SECS, REVIEW_ROUNDS};
use crate::error::LumenError;
use crate::merge::{self, ScopeReport};
use crate::run::{run_shell, CommandResult};

pub const REQUIRED_SECTIONS: [&str; 7] = [
    "Summary",
    "What Changed",
    "Why",
    "Architectural Fit",
    "Verification",
    "Changelog",
    "Risks and Limits",
];

pub const PR_TEMPLATE_PATHS: [&str; 5] = [
    ".github/pull_request_template.md",
    ".github/PULL_REQUEST_TEMPLATE.md",
    "docs/pull_request_template.md",
    "PULL_REQUEST_TEMPLATE.md",
    "pull_request_template.md",
];

const PLACEHOLDER_PATTERNS: [&str; 7] = [
    "describe the change",
    "state the problem",
    "name the command",
    "todo",
    "tbd",
    "[insert",
    "<!--",
];

pub const BODY_CHECK_TIMEOUT_SECS: u64 = 300;
const MAX_VERIFICATION_DETAIL_CHARS: usize = 140;
const MAX_REPAIR_OUTPUT_CHARS: usize = 2000;

const RESULT_PROTOCOL: &str = r#"{"status":"done","summary":"..."} with optional "screenshots":["relative/path.png"], {"status":"blocked","reason":"...","question":{"summary":"...","options":["..."],"recommended":0}}, or {"status":"needs_split","reason":"...","proposed_split":"..."}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueInput {
    pub number: i64,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiffFacts {
    pub added_lines: u64,
    pub deleted_lines: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VerificationFacts {
    pub commands: Vec<CommandResult>,
    pub ci_checks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentNotes {
    pub summary: String,
    pub screenshots: Vec<String>,
    pub browser: Option<String>,
    pub theme: Option<String>,
    pub viewport: Option<String>,
    pub changelog: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrBodyInput {
    pub issue: IssueInput,
    pub plan: String,
    pub diff_facts: DiffFacts,
    pub changed_files: Vec<String>,
    pub scope_report: ScopeReport,
    pub verification: VerificationFacts,
    pub agent_notes: AgentNotes,
    pub template: Option<String>,
    pub worktree: PathBuf,
}

pub struct BodyCheckConfig<'a> {
    pub ctx: &'a Ctx,
    pub log: &'a RunLog,
    pub repo: &'a str,
    pub run_id: i64,
    pub agent_command: &'a str,
    pub check_command: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyCheckOutcome {
    Accepted(String),
    Blocked { reason: String, question: Question },
}

fn heading_title(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('#') {
        return None;
    }
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let title = rest.trim();
    if title.is_empty() {
        None
    } else {
        Some(title.to_string())
    }
}

fn section_index(title: &str) -> Option<usize> {
    REQUIRED_SECTIONS
        .iter()
        .position(|section| section.eq_ignore_ascii_case(title))
}

fn template_headings(template: Option<&str>) -> [Option<String>; 7] {
    let mut out: [Option<String>; 7] = std::array::from_fn(|_| None);
    let Some(template) = template else {
        return out;
    };
    for line in template.lines() {
        let Some(title) = heading_title(line) else {
            continue;
        };
        let Some(index) = section_index(&title) else {
            continue;
        };
        if out[index].is_none() {
            out[index] = Some(line.trim().to_string());
        }
    }
    out
}

fn heading_for(headings: &[Option<String>; 7], index: usize) -> String {
    headings[index]
        .clone()
        .unwrap_or_else(|| format!("## {}", REQUIRED_SECTIONS[index]))
}

pub fn find_pr_template(worktree: &Path) -> Result<Option<String>, LumenError> {
    for relative in PR_TEMPLATE_PATHS {
        let path = worktree.join(relative);
        if path.is_file() {
            let text = fs::read_to_string(&path).map_err(|e| {
                LumenError::Runtime(format!(
                    "could not read PR template '{}': {e}",
                    path.display()
                ))
            })?;
            return Ok(Some(text));
        }
    }
    Ok(None)
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_ws(text: &str) -> String {
    collapse_ws(text)
}

fn issue_problem(body: &str) -> Option<String> {
    merge::parse_issue_section(body, &["Problem", "Problem statement"])
        .map(|section| section.trim().to_string())
        .filter(|section| !section.is_empty())
}

fn find_line_with_any(text: &str, terms: &[String]) -> Option<String> {
    let lowered_terms: Vec<String> = terms
        .iter()
        .map(|term| term.trim().to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    if lowered_terms.is_empty() {
        return None;
    }
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let candidate = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .unwrap_or(trimmed)
            .trim();
        if candidate.is_empty() {
            continue;
        }
        let lower = candidate.to_lowercase();
        if lowered_terms.iter().any(|term| lower.contains(term)) {
            return Some(candidate.to_string());
        }
    }
    None
}

fn decision_quote(issue_body: &str, plan: &str, terms: &[String]) -> Option<String> {
    let headings = ["Decisions already made", "Decisions"];
    for source in [issue_body, plan] {
        if let Some(section) = merge::parse_issue_section(source, &headings) {
            if let Some(line) = find_line_with_any(&section, terms) {
                return Some(line);
            }
        }
    }
    for source in [issue_body, plan] {
        if let Some(line) = find_line_with_any(source, terms) {
            return Some(line);
        }
    }
    None
}

fn path_terms(path: &str) -> Vec<String> {
    let mut terms = vec![path.to_string()];
    if let Some((_, name)) = path.rsplit_once('/') {
        if !name.is_empty() && name != path {
            terms.push(name.to_string());
        }
    }
    terms
}

fn dependency_token(entry: &str) -> &str {
    let rest = entry
        .split_once(": ")
        .map(|(_, value)| value)
        .unwrap_or(entry);
    rest.split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c| c == '"' || c == '\'')
}

fn contains_token(text: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    let wanted = token.to_lowercase();
    lower
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.'))
        .any(|word| word == wanted)
}

fn dependency_authorized(entry: &str, issue_body: &str, plan: &str) -> bool {
    if issue_body.to_lowercase().contains(&entry.to_lowercase())
        || plan.to_lowercase().contains(&entry.to_lowercase())
    {
        return true;
    }
    let token = dependency_token(entry);
    contains_token(issue_body, token) || contains_token(plan, token)
}

fn is_none_text(text: &str) -> bool {
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            line.trim()
                .strip_prefix("- ")
                .or_else(|| line.trim().strip_prefix("* "))
                .unwrap_or(line.trim())
                .trim()
                .to_string()
        })
        .filter(|line| !line.is_empty())
        .collect();
    lines.is_empty()
        || lines.iter().all(|line| {
            let trimmed = line.trim_end_matches('.').trim();
            trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("n/a")
        })
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str("...");
    out
}

fn first_non_empty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

fn screenshot_exists(worktree: &Path, path: &str) -> bool {
    let candidate = Path::new(path);
    let full = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        worktree.join(candidate)
    };
    full.is_file()
}

fn build_summary(issue: &IssueInput, notes: &AgentNotes) -> String {
    let summary = collapse_ws(&notes.summary);
    if !summary.is_empty() {
        return summary;
    }
    let title = collapse_ws(&issue.title);
    if title.is_empty() {
        "Implements the requested issue change.".to_string()
    } else {
        title
    }
}

fn build_what_changed(input: &PrBodyInput) -> String {
    let mut out = String::new();
    let mut seen: Vec<&str> = Vec::new();
    for path in &input.changed_files {
        let trimmed = path.trim();
        if trimmed.is_empty() || seen.contains(&trimmed) {
            continue;
        }
        seen.push(trimmed);
        out.push_str(&format!("- Updated `{trimmed}`.\n"));
    }
    if out.is_empty() {
        out.push_str("- Implemented the issue contract.\n");
    }
    out.push_str(&format!(
        "\n{} files changed, +{} -{} lines.\n",
        seen.len(),
        input.diff_facts.added_lines,
        input.diff_facts.deleted_lines
    ));
    out
}

fn build_why(issue: &IssueInput) -> String {
    let why = issue_problem(&issue.body)
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| issue.title.trim().to_string());
    if why.trim().is_empty() {
        "Implement the requested issue behavior.".to_string()
    } else {
        why
    }
}

fn build_architectural_fit(input: &PrBodyInput) -> Result<String, LumenError> {
    let report = &input.scope_report;
    let mut problems = Vec::new();
    for entry in &report.new_dependencies {
        if !dependency_authorized(entry, &input.issue.body, &input.plan) {
            problems.push(format!("unauthorized dependency change: {entry}"));
        }
    }
    if !problems.is_empty() {
        return Err(LumenError::Blocked(format!(
            "unplanned design change: {}",
            problems.join("; ")
        )));
    }

    let mut items: Vec<(String, Vec<String>)> = Vec::new();
    for path in &report.new_files {
        items.push((format!("New module or file `{path}`"), path_terms(path)));
    }
    for path in &report.public_contract_changes {
        items.push((
            format!("Public contract change in `{path}`"),
            path_terms(path),
        ));
    }
    for path in &report.schema_changes {
        items.push((format!("Schema change in `{path}`"), path_terms(path)));
    }
    for entry in &report.new_dependencies {
        let token = dependency_token(entry).to_string();
        let mut terms = vec![entry.clone()];
        if !token.is_empty() && !terms.contains(&token) {
            terms.push(token.clone());
        }
        items.push((format!("New dependency `{}`", entry.trim()), terms));
    }

    let mut out =
        String::from("The change follows the task contract and existing repository patterns.\n");
    if items.is_empty() {
        out.push_str("\nNone\n");
        return Ok(out);
    }
    out.push('\n');
    for (label, terms) in items {
        match decision_quote(&input.issue.body, &input.plan, &terms) {
            Some(quote) => {
                let quote = quote.trim();
                let period = if quote.ends_with('.') { "" } else { "." };
                out.push_str(&format!(
                    "- {label}: authorized by issue decision: \"{quote}\"{period}\n"
                ));
            }
            None => {
                out.push_str(&format!("- {label}: authorized by the issue contract.\n"));
            }
        }
    }
    Ok(out)
}

fn build_verification(input: &PrBodyInput) -> String {
    let mut out = String::new();
    for command in &input.verification.commands {
        let text = command.command.trim();
        let detail =
            first_non_empty_line(&command.stdout).or_else(|| first_non_empty_line(&command.stderr));
        let result = match (command.exit_code, detail) {
            (0, Some(detail)) => {
                format!(
                    "passed ({})",
                    truncate_chars(detail, MAX_VERIFICATION_DETAIL_CHARS)
                )
            }
            (0, None) => "passed".to_string(),
            (_, Some(detail)) => {
                format!(
                    "failed ({})",
                    truncate_chars(detail, MAX_VERIFICATION_DETAIL_CHARS)
                )
            }
            (_, None) => "failed".to_string(),
        };
        out.push_str(&format!(
            "- `{text}` -> exit code {}: {result}\n",
            command.exit_code
        ));
    }
    for check in &input.verification.ci_checks {
        let check = check.trim();
        if !check.is_empty() {
            out.push_str(&format!("- CI check: {check}\n"));
        }
    }

    let screenshots: Vec<&str> = input
        .agent_notes
        .screenshots
        .iter()
        .map(|path| path.trim())
        .filter(|path| !path.is_empty() && screenshot_exists(&input.worktree, path))
        .collect();
    if !screenshots.is_empty() {
        let mut notes = Vec::new();
        if let Some(browser) = input
            .agent_notes
            .browser
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            notes.push(format!("browser: {browser}"));
        }
        if let Some(theme) = input
            .agent_notes
            .theme
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            notes.push(format!("theme: {theme}"));
        }
        if let Some(viewport) = input
            .agent_notes
            .viewport
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            notes.push(format!("viewport: {viewport}"));
        }
        for path in screenshots {
            if notes.is_empty() {
                out.push_str(&format!("- Screenshot: `{path}`\n"));
            } else {
                out.push_str(&format!("- Screenshot: `{path}` ({})\n", notes.join(", ")));
            }
        }
    }

    if out.is_empty() {
        out.push_str("- No verification commands ran.\n");
    }
    out
}

fn build_changelog(notes: &AgentNotes) -> String {
    let mut entries = Vec::new();
    for raw in &notes.changelog {
        let trimmed = raw.trim();
        let entry = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .unwrap_or(trimmed)
            .trim();
        if !entry.is_empty() {
            entries.push(entry.to_string());
        }
    }
    if entries.is_empty() {
        "n/a".to_string()
    } else {
        entries
            .iter()
            .map(|entry| format!("- {entry}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn build_risks(plan: &str) -> String {
    match merge::parse_issue_section(plan, &["Risks and unknowns", "Risks and limits"]) {
        Some(section) if !is_none_text(&section) => section.trim().to_string(),
        _ => "None.".to_string(),
    }
}

pub fn build_body(input: &PrBodyInput) -> Result<String, LumenError> {
    let headings = template_headings(input.template.as_deref());
    let summary = build_summary(&input.issue, &input.agent_notes);
    let what_changed = build_what_changed(input);
    let why = build_why(&input.issue);
    let architectural_fit = build_architectural_fit(input)?;
    let verification = build_verification(input);
    let changelog = build_changelog(&input.agent_notes);
    let risks = build_risks(&input.plan);
    let contents = [
        summary,
        what_changed,
        why,
        architectural_fit,
        verification,
        changelog,
        risks,
    ];

    let mut out = format!("Fixes #{}\n", input.issue.number);
    for (index, content) in contents.iter().enumerate() {
        out.push('\n');
        out.push_str(&heading_for(&headings, index));
        out.push('\n');
        out.push_str(content.trim_end());
        out.push('\n');
    }
    Ok(out)
}

fn issue_sections(body: &str) -> Vec<(String, String)> {
    let mut sections = Vec::new();
    let mut current: Option<(String, Vec<String>)> = None;
    for line in body.lines() {
        if let Some(title) = heading_title(line) {
            if let Some((title, lines)) = current.take() {
                sections.push((title, lines.join("\n")));
            }
            current = Some((title, Vec::new()));
        } else if let Some((_, lines)) = current.as_mut() {
            lines.push(line.to_string());
        }
    }
    if let Some((title, lines)) = current.take() {
        sections.push((title, lines.join("\n")));
    }
    sections
}

fn reject_verbatim_issue_copy(body: &str, issue_body: &str) -> Result<(), LumenError> {
    let body_norm = normalize_ws(body);
    let issue_norm = normalize_ws(issue_body);
    if issue_norm.len() >= 80 && body_norm.contains(&issue_norm) {
        return Err(LumenError::Runtime(
            "PR body copies the issue body verbatim".to_string(),
        ));
    }
    for (title, content) in issue_sections(issue_body) {
        if title.eq_ignore_ascii_case("problem")
            || title.eq_ignore_ascii_case("problem statement")
            || title.eq_ignore_ascii_case("description")
        {
            continue;
        }
        let non_empty_lines = content
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();
        let normalized = normalize_ws(&content);
        if non_empty_lines >= 2 && normalized.len() >= 30 && body_norm.contains(&normalized) {
            return Err(LumenError::Runtime(format!(
                "PR body copies the issue section '{title}' verbatim"
            )));
        }
    }
    Ok(())
}

pub fn validate_body(body: &str, issue: &IssueInput) -> Result<(), LumenError> {
    let lower = body.to_lowercase();
    for pattern in PLACEHOLDER_PATTERNS {
        if lower.contains(pattern) {
            return Err(LumenError::Runtime(format!(
                "PR body contains placeholder text '{pattern}'"
            )));
        }
    }

    let expected_fixes = format!("Fixes #{}", issue.number);
    match body.lines().find(|line| !line.trim().is_empty()) {
        Some(line) if line.trim() == expected_fixes => {}
        Some(line) => {
            return Err(LumenError::Runtime(format!(
                "PR body must start with '{expected_fixes}', found '{}'",
                line.trim()
            )))
        }
        None => return Err(LumenError::Runtime("PR body is empty".to_string())),
    }

    let lines: Vec<&str> = body.lines().collect();
    let mut headings: Vec<(usize, usize)> = Vec::new();
    for (line_index, line) in lines.iter().enumerate() {
        let Some(title) = heading_title(line) else {
            continue;
        };
        let Some(index) = section_index(&title) else {
            return Err(LumenError::Runtime(format!(
                "PR body has unknown section heading '{title}'"
            )));
        };
        if headings.iter().any(|(existing, _)| *existing == index) {
            return Err(LumenError::Runtime(format!(
                "PR body repeats section '{}'",
                REQUIRED_SECTIONS[index]
            )));
        }
        headings.push((index, line_index));
    }

    let present: Vec<usize> = headings.iter().map(|(index, _)| *index).collect();
    for (index, title) in REQUIRED_SECTIONS.iter().enumerate() {
        if !present.contains(&index) {
            return Err(LumenError::Runtime(format!(
                "PR body is missing section '{title}'"
            )));
        }
    }
    let expected: Vec<usize> = (0..REQUIRED_SECTIONS.len()).collect();
    if present != expected {
        return Err(LumenError::Runtime(
            "PR body sections are out of order".to_string(),
        ));
    }

    for (position, (index, line_index)) in headings.iter().enumerate() {
        let next_line = headings
            .get(position + 1)
            .map(|(_, line)| *line)
            .unwrap_or(lines.len());
        let content = lines[line_index + 1..next_line].join("\n");
        if content.trim().is_empty() {
            return Err(LumenError::Runtime(format!(
                "PR body section '{}' is empty",
                REQUIRED_SECTIONS[*index]
            )));
        }
    }

    reject_verbatim_issue_copy(body, &issue.body)
}

pub fn run_body_check(
    ctx: &Ctx,
    log: &RunLog,
    worktree: &Path,
    check_command: Option<&str>,
    body: &str,
) -> Result<CommandResult, LumenError> {
    let Some(command) = check_command.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(CommandResult {
            command: String::new(),
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        });
    };
    run_shell(
        ctx,
        log,
        worktree,
        command,
        BODY_CHECK_TIMEOUT_SECS,
        Some(body),
    )
}

fn build_repair_prompt(
    repo: &str,
    issue: &IssueInput,
    worktree: &Path,
    check_command: &str,
    body: &str,
    result: &CommandResult,
) -> String {
    let mut output_parts = Vec::new();
    let stdout = result.stdout.trim();
    let stderr = result.stderr.trim();
    if !stdout.is_empty() {
        output_parts.push(stdout.to_string());
    }
    if !stderr.is_empty() {
        output_parts.push(stderr.to_string());
    }
    let output = truncate_chars(output_parts.join("\n").trim(), MAX_REPAIR_OUTPUT_CHARS);
    format!(
        "You are fixing the PR body check for {repo} issue #{number}.\n\
Work in {worktree}.\n\
The configured PR body check failed with exit code {code}.\n\
Check command:\n{check}\n\
Check output:\n{output}\n\
Candidate PR body:\n{body}\n\
Fix repository files, such as the changelog or body-related files, so the configured PR body check passes. Commit your changes locally. Do not push, open pull requests, or change labels. The worker rebuilds the PR body and reruns the check.\n\
Your final line must be the required JSON result line, one JSON object: {schema}",
        number = issue.number,
        worktree = worktree.display(),
        code = result.exit_code,
        check = check_command,
        output = output,
        body = body.trim(),
        schema = RESULT_PROTOCOL,
    )
}

pub fn check_and_repair_body<F>(
    config: &BodyCheckConfig<'_>,
    mut build_input: F,
) -> Result<BodyCheckOutcome, LumenError>
where
    F: FnMut() -> Result<PrBodyInput, LumenError>,
{
    let mut input = build_input()?;
    let mut body = build_body(&input)?;
    validate_body(&body, &input.issue)?;

    let Some(check) = config
        .check_command
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return Ok(BodyCheckOutcome::Accepted(body));
    };

    let mut result = run_body_check(config.ctx, config.log, &input.worktree, Some(check), &body)?;
    if result.exit_code == 0 {
        return Ok(BodyCheckOutcome::Accepted(body));
    }
    config.log.decision(&format!(
        "PR body check failed with exit code {}; starting repair",
        result.exit_code
    ));

    for round in 1..=REVIEW_ROUNDS {
        let prompt = build_repair_prompt(
            config.repo,
            &input.issue,
            &input.worktree,
            check,
            &body,
            &result,
        );
        let session_config = AgentSessionConfig {
            run_id: config.run_id,
            repo: config.repo.to_string(),
            issue: input.issue.number,
            agent_command: config.agent_command.to_string(),
            workdir: input.worktree.clone(),
            resume_session_id: None,
        };
        let session = AgentSession::spawn(config.ctx, &session_config, config.log.clone(), None)?;
        let turn = session.run_structured_turn(&prompt, Duration::from_secs(CHILD_TIMEOUT_SECS));
        let shutdown = session.shutdown();
        if let Err(err) = shutdown {
            if turn.is_ok() {
                return Err(err);
            }
        }
        match turn? {
            AgentResult::Done { summary, .. } => {
                config
                    .log
                    .decision(&format!("PR body repair round {round} finished: {summary}"));
            }
            AgentResult::Blocked { reason, question } => {
                return Ok(BodyCheckOutcome::Blocked { reason, question });
            }
            AgentResult::NeedsSplit {
                reason,
                proposed_split,
            } => {
                return Ok(BodyCheckOutcome::Blocked {
                    reason: format!("needs split: {reason}"),
                    question: Question {
                        summary: format!(
                            "The body repair session proposed this split: {proposed_split}. Should I split the task?"
                        ),
                        options: vec![
                            "Split as proposed".to_string(),
                            "Keep as one issue".to_string(),
                            "Cancel".to_string(),
                        ],
                        recommended: 0,
                    },
                });
            }
        }

        input = build_input()?;
        body = build_body(&input)?;
        validate_body(&body, &input.issue)?;
        result = run_body_check(config.ctx, config.log, &input.worktree, Some(check), &body)?;
        if result.exit_code == 0 {
            return Ok(BodyCheckOutcome::Accepted(body));
        }
        config.log.decision(&format!(
            "PR body check failed after repair round {round} with exit code {}",
            result.exit_code
        ));
    }

    let reason = format!(
        "The PR body check still fails after {REVIEW_ROUNDS} repair attempts: `{check}` exited with code {}.",
        result.exit_code
    );
    let question = Question {
        summary: "How should I proceed with the failing PR body check?".to_string(),
        options: vec![
            "I will fix the body check".to_string(),
            "Allow current body".to_string(),
            "Cancel".to_string(),
        ],
        recommended: 0,
    };
    Ok(BodyCheckOutcome::Blocked { reason, question })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sample_issue() -> IssueInput {
        IssueInput {
            number: 42,
            title: "Build complete PR bodies".to_string(),
            body: "## Problem\nThe PR body ships with blank template text.\n\n## Expected behavior\n- Build the body from facts.\n- Check the body before opening a pull request.\n- Keep the body current after fix rounds.\n\n## Decisions already made\n- Use the existing helper in src/pr_body.rs.\n\n## Out of scope\n- Review comments and merge gates.\n".to_string(),
        }
    }

    fn sample_input(worktree: &Path) -> PrBodyInput {
        PrBodyInput {
            issue: sample_issue(),
            plan: "## Risks and unknowns\nNone.\n".to_string(),
            diff_facts: DiffFacts {
                added_lines: 120,
                deleted_lines: 4,
            },
            changed_files: vec!["src/pr_body.rs".to_string(), "src/run.rs".to_string()],
            scope_report: ScopeReport::default(),
            verification: VerificationFacts {
                commands: vec![CommandResult {
                    command: "cargo test pr_body".to_string(),
                    exit_code: 0,
                    stdout: "test result: ok. 12 passed".to_string(),
                    stderr: String::new(),
                }],
                ci_checks: Vec::new(),
            },
            agent_notes: AgentNotes {
                summary: "PR bodies now include real verification and changelog data.".to_string(),
                ..AgentNotes::default()
            },
            template: None,
            worktree: worktree.to_path_buf(),
        }
    }

    fn section_content(body: &str, section: &str) -> String {
        let lines: Vec<&str> = body.lines().collect();
        let mut start = None;
        for (index, line) in lines.iter().enumerate() {
            if let Some(title) = heading_title(line) {
                if title.eq_ignore_ascii_case(section) {
                    start = Some(index + 1);
                    break;
                }
            }
        }
        let start = start.expect("section heading");
        let mut end = lines.len();
        for (index, line) in lines.iter().enumerate().skip(start) {
            if heading_title(line).is_some() {
                end = index;
                break;
            }
        }
        lines[start..end].join("\n").trim().to_string()
    }

    fn sample_body(tmp: &Path) -> String {
        build_body(&sample_input(tmp)).unwrap()
    }

    #[test]
    fn body_starts_with_fixes_and_has_sections_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let input = sample_input(tmp.path());
        let body = build_body(&input).unwrap();
        assert_eq!(body.lines().next(), Some("Fixes #42"));
        validate_body(&body, &input.issue).unwrap();
        let titles: Vec<String> = body
            .lines()
            .filter_map(heading_title)
            .map(|title| {
                REQUIRED_SECTIONS
                    .iter()
                    .find(|section| section.eq_ignore_ascii_case(&title))
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(titles, REQUIRED_SECTIONS.to_vec());
        assert_eq!(body.matches("Fixes #42").count(), 1);
        let why = section_content(&body, "Why");
        assert!(why.contains("PR body ships with blank template text."));
    }

    #[test]
    fn single_paragraph_issue_body_is_not_copied_verbatim_into_why() {
        let tmp = tempfile::tempdir().unwrap();
        let mut input = sample_input(tmp.path());
        input.issue.body = "This single paragraph describes a long problem statement that must not be copied verbatim into the pull request body.".to_string();
        let body = build_body(&input).unwrap();
        validate_body(&body, &input.issue).unwrap();
        let why = section_content(&body, "Why");
        assert!(why.contains("Build complete PR bodies"), "{why}");
        assert!(!why.contains("This single paragraph"), "{why}");
    }

    #[test]
    fn template_headings_replace_matching_headings_and_ignore_extras() {
        let tmp = tempfile::tempdir().unwrap();
        let template = "# Pull request template\n<!-- Describe the change here -->\n## SUMMARY\nDescribe the change\n## What changed\nState the problem\n## Why\nName the command\n## Architectural Fit\nTODO\n## Verification\nTBD\n## Changelog\n[Insert changelog]\n## Risks and Limits\nNone.\n## Extra section\nExtra instructions that must not appear.\n";
        let mut input = sample_input(tmp.path());
        input.template = Some(template.to_string());
        let body = build_body(&input).unwrap();
        validate_body(&body, &input.issue).unwrap();
        assert!(body.contains("## SUMMARY\n"));
        assert!(body.contains("## What changed\n"));
        assert!(body.contains("## Architectural Fit\n"));
        assert!(!body.contains("## Summary\n"));
        for forbidden in [
            "Describe the change",
            "State the problem",
            "Name the command",
            "TODO",
            "TBD",
            "[Insert",
            "<!--",
            "Extra section",
            "Extra instructions",
        ] {
            assert!(
                !body.to_lowercase().contains(&forbidden.to_lowercase()),
                "body contains template noise '{forbidden}':\n{body}"
            );
        }
    }

    #[test]
    fn find_pr_template_uses_first_existing_path_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(find_pr_template(tmp.path()).unwrap(), None);
        let root = tmp.path().join("PULL_REQUEST_TEMPLATE.md");
        let nested = tmp.path().join(".github/pull_request_template.md");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&root, "root template\n").unwrap();
        fs::write(&nested, "nested template\n").unwrap();
        assert_eq!(
            find_pr_template(tmp.path()).unwrap().as_deref(),
            Some("nested template\n")
        );
        fs::remove_file(&nested).unwrap();
        assert_eq!(
            find_pr_template(tmp.path()).unwrap().as_deref(),
            Some("root template\n")
        );
    }

    #[test]
    fn validate_body_rejects_each_placeholder_pattern() {
        let tmp = tempfile::tempdir().unwrap();
        let issue = sample_issue();
        let body = sample_body(tmp.path());
        for placeholder in [
            "Describe the change",
            "state the PROBLEM",
            "Name the command",
            "todo",
            "Todo",
            "tbd",
            "[insert screenshot]",
        ] {
            let bad = body.replacen(
                "PR bodies now include real verification and changelog data.",
                placeholder,
                1,
            );
            assert!(
                validate_body(&bad, &issue).is_err(),
                "placeholder '{placeholder}' should be rejected"
            );
        }
        let mut with_comment = body.clone();
        with_comment.push_str("\n<!-- lumen:review run=1 -->\n");
        assert!(validate_body(&with_comment, &issue).is_err());
    }

    #[test]
    fn validate_body_rejects_missing_empty_out_of_order_and_bad_fixes() {
        let tmp = tempfile::tempdir().unwrap();
        let issue = sample_issue();
        let body = sample_body(tmp.path());

        let missing_fixes = body.replacen("Fixes #42\n", "", 1);
        assert!(validate_body(&missing_fixes, &issue).is_err());
        let wrong_fixes = body.replacen("Fixes #42", "Fixes #7", 1);
        assert!(validate_body(&wrong_fixes, &issue).is_err());

        let missing_summary = body
            .lines()
            .filter(|line| !line.starts_with("PR bodies now include"))
            .collect::<Vec<_>>()
            .join("\n");
        // Drop the Summary body and heading together.
        let start = missing_summary.find("## Summary").unwrap();
        let end = missing_summary.find("## What Changed").unwrap();
        let mut no_summary = String::new();
        no_summary.push_str(&missing_summary[..start]);
        no_summary.push_str(&missing_summary[end..]);
        assert!(validate_body(&no_summary, &issue).is_err());

        let start = body.find("## Summary\n").unwrap();
        let end = body.find("\n## What Changed").unwrap();
        let mut empty_summary = String::new();
        empty_summary.push_str(&body[..start]);
        empty_summary.push_str("## Summary\n\n");
        empty_summary.push_str(&body[end..]);
        assert!(validate_body(&empty_summary, &issue).is_err());

        let swapped = body
            .replacen("## Summary", "## TEMP_SECTION", 1)
            .replacen("## What Changed", "## Summary", 1)
            .replacen("## TEMP_SECTION", "## What Changed", 1);
        assert!(validate_body(&swapped, &issue).is_err());
    }

    #[test]
    fn validate_body_rejects_copied_issue_sections() {
        let tmp = tempfile::tempdir().unwrap();
        let issue = sample_issue();
        let body = sample_body(tmp.path());
        let copied = "- Build the body from facts.\n- Check the body before opening a pull request.\n- Keep the body current after fix rounds.";
        let bad = body.replacen(
            "PR bodies now include real verification and changelog data.",
            copied,
            1,
        );
        let err = validate_body(&bad, &issue).unwrap_err();
        assert!(err.message().to_lowercase().contains("verbatim"), "{err}");
    }

    #[test]
    fn verification_uses_real_commands_and_exit_codes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut input = sample_input(tmp.path());
        input.verification = VerificationFacts {
            commands: vec![
                CommandResult {
                    command: "cargo test".to_string(),
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "1 failed\nsecond line".to_string(),
                },
                CommandResult {
                    command: "cargo fmt --all -- --check".to_string(),
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                },
            ],
            ci_checks: vec!["CI / test".to_string()],
        };
        input.agent_notes.summary = "I ran cargo test and it passed.".to_string();
        let body = build_body(&input).unwrap();
        let verification = section_content(&body, "Verification");
        assert!(verification.contains("- `cargo test` -> exit code 1: failed (1 failed)"));
        assert!(verification.contains("- `cargo fmt --all -- --check` -> exit code 0: passed"));
        assert!(verification.contains("- CI check: CI / test"));
        assert!(!verification.to_lowercase().contains("and it passed"));
    }

    #[test]
    fn screenshots_are_included_only_when_files_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let shots = tmp.path().join("shots");
        fs::create_dir_all(&shots).unwrap();
        fs::write(shots.join("ui.png"), "png").unwrap();
        let mut input = sample_input(tmp.path());
        input.agent_notes.screenshots =
            vec!["shots/ui.png".to_string(), "shots/missing.png".to_string()];
        input.agent_notes.browser = Some("Firefox".to_string());
        input.agent_notes.theme = Some("dark".to_string());
        input.agent_notes.viewport = Some("mobile".to_string());
        let body = build_body(&input).unwrap();
        let verification = section_content(&body, "Verification");
        assert!(verification.contains(
            "- Screenshot: `shots/ui.png` (browser: Firefox, theme: dark, viewport: mobile)"
        ));
        assert!(!verification.contains("missing.png"));

        input.agent_notes.screenshots = vec!["shots/missing.png".to_string()];
        let body = build_body(&input).unwrap();
        let verification = section_content(&body, "Verification");
        assert!(!verification.contains("Screenshot:"));
        assert!(!verification.contains("browser:"));
    }

    #[test]
    fn architectural_fit_lists_authorized_changes_or_none() {
        let tmp = tempfile::tempdir().unwrap();
        let mut input = sample_input(tmp.path());
        let body = build_body(&input).unwrap();
        let arch = section_content(&body, "Architectural Fit");
        assert!(
            arch.contains("The change follows the task contract and existing repository patterns.")
        );
        assert!(arch.trim_end().ends_with("None"));
        assert!(!arch.contains("- "));

        input.issue.body.push_str("\n## Decisions already made\n- Add src/new.rs for body building.\n- Change the public contract in src/lib.rs as requested.\n- Add db/migrations/001.sql for note storage.\n- Use rand for deterministic sampling.\n");
        input.scope_report = ScopeReport {
            new_files: vec!["src/new.rs".to_string()],
            public_contract_changes: vec!["src/lib.rs".to_string()],
            schema_changes: vec!["db/migrations/001.sql".to_string()],
            new_dependencies: vec!["Cargo.toml: rand = \"0.8\"".to_string()],
            ..ScopeReport::default()
        };
        let body = build_body(&input).unwrap();
        let arch = section_content(&body, "Architectural Fit");
        assert!(arch.contains("New module or file `src/new.rs`"));
        assert!(arch.contains("\"Add src/new.rs for body building.\""));
        assert!(arch.contains("Public contract change in `src/lib.rs`"));
        assert!(arch.contains("Schema change in `db/migrations/001.sql`"));
        assert!(arch.contains("New dependency `Cargo.toml: rand = \"0.8\"`"));
        assert!(arch.contains("\"Use rand for deterministic sampling.\""));
    }

    #[test]
    fn architectural_fit_leaves_scope_to_reviewer_and_blocks_unauthorized_dependencies() {
        let tmp = tempfile::tempdir().unwrap();
        let mut input = sample_input(tmp.path());
        input.scope_report = ScopeReport {
            out_of_scope_new_files: vec!["outside/new.rs".to_string()],
            ..ScopeReport::default()
        };
        assert!(build_body(&input).is_ok());

        input.scope_report = ScopeReport {
            unplanned_abstractions: vec!["src/plugin.rs".to_string()],
            ..ScopeReport::default()
        };
        assert!(build_body(&input).is_ok());

        input.scope_report = ScopeReport {
            new_dependencies: vec!["Cargo.toml: rand = \"0.8\"".to_string()],
            ..ScopeReport::default()
        };
        assert!(matches!(
            build_body(&input),
            Err(LumenError::Blocked(message)) if message.contains("unplanned")
        ));
    }

    #[test]
    fn changelog_is_na_or_uses_agent_notes_without_invention() {
        let tmp = tempfile::tempdir().unwrap();
        let mut input = sample_input(tmp.path());
        let body = build_body(&input).unwrap();
        assert_eq!(section_content(&body, "Changelog"), "n/a");

        input.agent_notes.changelog = vec![
            "Added deterministic PR body generation.".to_string(),
            "- Fixed template heading matching.".to_string(),
        ];
        let body = build_body(&input).unwrap();
        let changelog = section_content(&body, "Changelog");
        assert_eq!(
            changelog,
            "- Added deterministic PR body generation.\n- Fixed template heading matching."
        );
    }

    #[test]
    fn run_body_check_handles_empty_passing_and_failing_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log_path = tmp.path().join("run.log");
        let log = RunLog::open(&log_path).unwrap();

        let empty = run_body_check(&ctx, &log, tmp.path(), None, "body").unwrap();
        assert_eq!(empty.exit_code, 0);
        assert!(empty.command.is_empty());

        let passing = run_body_check(&ctx, &log, tmp.path(), Some("cat"), "hello\n").unwrap();
        assert_eq!(passing.exit_code, 0);
        assert_eq!(passing.stdout, "hello\n");
        let text = fs::read_to_string(&log_path).unwrap();
        assert!(text.contains("command: cat"));
        assert!(text.contains("command=cat exit_code=0"));
        assert!(text.contains("hello"));

        let failing = run_body_check(
            &ctx,
            &log,
            tmp.path(),
            Some("cat >/dev/null; echo broken >&2; exit 7"),
            "hello\n",
        )
        .unwrap();
        assert_eq!(failing.exit_code, 7);
        let text = fs::read_to_string(&log_path).unwrap();
        assert!(text.contains("exit_code=7"));
        assert!(text.contains("broken"));
    }

    fn script_header() -> &'static str {
        "id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n"
    }

    fn get_state_response() -> &'static str {
        r#"printf '{"type":"response","id":"%s","success":true,"data":{"sessionId":"sess-1","sessionFile":"/tmp/sess-1.jsonl"}}\n' "$id""#
    }

    fn fake_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn fake_pi_done(tmp: &Path, counter: &Path, prompts: &Path, marker: &Path) -> PathBuf {
        let body = format!(
            "count=0\n[ -f '{counter}' ] && count=$(cat '{counter}')\nwhile IFS= read -r line; do\n{header}  case \"$line\" in\n    *'\"type\":\"get_state\"'*) {state} ;;\n    *'\"type\":\"prompt\"'*)\n      count=$((count + 1))\n      printf '%s' \"$count\" > '{counter}'\n      printf '%s\\n' \"$line\" >> '{prompts}'\n      : > '{marker}'\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"disposition\":\"streamed\"}}}}\\n' \"$id\"\n      printf '{{\"type\":\"agent_settled\"}}\\n'\n      ;;\n    *'\"type\":\"get_last_assistant_text\"'*)\n      text='{{\\\"status\\\":\\\"done\\\",\\\"summary\\\":\\\"fixed\\\"}}'\n      printf '{{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{{\"text\":\"%s\"}}}}\\n' \"$id\" \"$text\"\n      ;;\n  esac\ndone\n",
            counter = counter.display(),
            prompts = prompts.display(),
            marker = marker.display(),
            header = script_header(),
            state = get_state_response(),
        );
        fake_script(tmp, "fake-pi", &body)
    }

    #[test]
    fn passing_body_check_accepts_without_repair_session() {
        let _lock = crate::test_support::PATH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp
            .path()
            .join(format!("case-{}", SEQ.fetch_add(1, Ordering::SeqCst)));
        fs::create_dir_all(&base).unwrap();
        let counter = base.join("counter");
        let prompts = base.join("prompts.log");
        let marker = base.join("marker");
        let pi = fake_pi_done(&base, &counter, &prompts, &marker);
        let pi_string = pi.display().to_string();
        let ctx = Ctx::with_state_dir(base.join("state"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let worktree = base.join("worktree");
        fs::create_dir_all(&worktree).unwrap();
        let config = BodyCheckConfig {
            ctx: &ctx,
            log: &log,
            repo: "owner/repo",
            run_id: 1,
            agent_command: &pi_string,
            check_command: Some("cat >/dev/null; exit 0"),
        };
        let outcome = check_and_repair_body(&config, || Ok(sample_input(&worktree))).unwrap();
        match outcome {
            BodyCheckOutcome::Accepted(body) => assert!(body.starts_with("Fixes #42")),
            other => panic!("expected accepted, got {other:?}"),
        }
        assert!(!marker.exists(), "repair session must not run");
        assert!(!prompts.exists());
    }

    #[test]
    fn failing_body_check_runs_repair_and_rebuilds_body() {
        let _lock = crate::test_support::PATH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp
            .path()
            .join(format!("case-{}", SEQ.fetch_add(1, Ordering::SeqCst)));
        fs::create_dir_all(&base).unwrap();
        let counter = base.join("counter");
        let prompts = base.join("prompts.log");
        let marker = base.join("marker");
        let pi = fake_pi_done(&base, &counter, &prompts, &marker);
        let pi_string = pi.display().to_string();
        let ctx = Ctx::with_state_dir(base.join("state"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let worktree = base.join("worktree");
        fs::create_dir_all(&worktree).unwrap();
        let check = "body=$(cat); case \"$body\" in *CHANGELOG_OK*) exit 0;; *) echo missing CHANGELOG_OK >&2; exit 2;; esac";
        let config = BodyCheckConfig {
            ctx: &ctx,
            log: &log,
            repo: "owner/repo",
            run_id: 1,
            agent_command: &pi_string,
            check_command: Some(check),
        };
        let marker_for_closure = marker.clone();
        let worktree_for_closure = worktree.clone();
        let outcome = check_and_repair_body(&config, || {
            let mut input = sample_input(&worktree_for_closure);
            if marker_for_closure.exists() {
                input.agent_notes.changelog = vec!["CHANGELOG_OK".to_string()];
            }
            Ok(input)
        })
        .unwrap();
        match outcome {
            BodyCheckOutcome::Accepted(body) => {
                assert!(body.contains("- CHANGELOG_OK"));
                validate_body(&body, &sample_issue()).unwrap();
            }
            other => panic!("expected accepted, got {other:?}"),
        }
        assert_eq!(fs::read_to_string(&counter).unwrap(), "1");
        let prompt_lines: Vec<serde_json::Value> = fs::read_to_string(&prompts)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(prompt_lines.len(), 1);
        let prompt = prompt_lines[0]["message"].as_str().unwrap();
        assert!(prompt.contains(check));
        assert!(prompt.contains("missing CHANGELOG_OK"));
        assert!(prompt.contains("Fixes #42"));
        assert!(prompt.contains("JSON result line"));
    }

    #[test]
    fn failing_body_check_blocks_after_bounded_repairs() {
        let _lock = crate::test_support::PATH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp
            .path()
            .join(format!("case-{}", SEQ.fetch_add(1, Ordering::SeqCst)));
        fs::create_dir_all(&base).unwrap();
        let counter = base.join("counter");
        let prompts = base.join("prompts.log");
        let marker = base.join("marker");
        let pi = fake_pi_done(&base, &counter, &prompts, &marker);
        let pi_string = pi.display().to_string();
        let ctx = Ctx::with_state_dir(base.join("state"));
        let log = RunLog::open(ctx.log_path(1)).unwrap();
        let worktree = base.join("worktree");
        fs::create_dir_all(&worktree).unwrap();
        let config = BodyCheckConfig {
            ctx: &ctx,
            log: &log,
            repo: "owner/repo",
            run_id: 1,
            agent_command: &pi_string,
            check_command: Some("cat >/dev/null; echo still broken >&2; exit 1"),
        };
        let outcome = check_and_repair_body(&config, || Ok(sample_input(&worktree))).unwrap();
        match outcome {
            BodyCheckOutcome::Blocked { reason, question } => {
                assert!(reason.contains("still fails"));
                assert!(reason.contains(&REVIEW_ROUNDS.to_string()));
                assert_eq!(
                    question.options,
                    vec![
                        "I will fix the body check".to_string(),
                        "Allow current body".to_string(),
                        "Cancel".to_string(),
                    ]
                );
                assert_eq!(question.recommended, 0);
            }
            other => panic!("expected blocked, got {other:?}"),
        }
        assert_eq!(
            fs::read_to_string(&counter).unwrap(),
            REVIEW_ROUNDS.to_string()
        );
        let prompts_count = fs::read_to_string(&prompts).unwrap().lines().count();
        assert_eq!(prompts_count, REVIEW_ROUNDS as usize);
    }
}
