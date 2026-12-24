use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::{
    build_fix_prompt, AgentResult, AgentSession, AgentSessionConfig, EventCallback, Question,
    RunLog,
};
use crate::config::{
    Ctx, CHILD_TIMEOUT_SECS, COMMENT_MARKER_PREFIX, PHASE_FIX, PHASE_REVIEW, REVIEW_ROUNDS,
};
use crate::error::LumenError;
use crate::github::{self, IssueComment, IssueDetails};
use crate::merge::ScopeReport;
use crate::store::Repo;
use crate::store::Store;

pub const INVALID_VERDICT_REASON: &str = "reviewer returned an invalid verdict";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Findings,
    HumanQuestion,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Findings => "findings",
            Verdict::HumanQuestion => "human_question",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Blocker,
    Major,
    Minor,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Blocker => "blocker",
            Severity::Major => "major",
            Severity::Minor => "minor",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub severity: Severity,
    pub path: String,
    pub line: u64,
    pub note: String,
    pub fix: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewQuestion {
    pub summary: String,
    pub options: Vec<String>,
    pub recommended: usize,
}

impl ReviewQuestion {
    pub fn to_agent_question(&self) -> Question {
        Question {
            summary: self.summary.clone(),
            options: self.options.clone(),
            recommended: self.recommended,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewVerdict {
    pub verdict: Verdict,
    pub summary: String,
    pub findings: Vec<Finding>,
    pub question: Option<ReviewQuestion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSummary {
    pub run_id: i64,
    pub head_sha: String,
    pub verdict: ReviewVerdict,
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTurnResult {
    pub session_id: String,
    pub verdict: ReviewVerdict,
    pub evidence: Vec<String>,
    pub final_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewBlock {
    pub reason: String,
    pub question: ReviewQuestion,
    pub repeated_finding: Option<Finding>,
}

impl ReviewBlock {
    pub fn to_agent_question(&self) -> Question {
        self.question.to_agent_question()
    }
}

pub fn review_marker_prefix() -> String {
    format!("{COMMENT_MARKER_PREFIX}review ")
}

pub fn build_review_prompt(
    issue: &IssueDetails,
    plan: &str,
    diff_text: &str,
    scope_report: &ScopeReport,
    verification: &str,
) -> String {
    let labels = if issue.labels.is_empty() {
        "None".to_string()
    } else {
        issue.labels.join(", ")
    };
    let human_comments: Vec<String> = issue
        .comments
        .iter()
        .filter(|comment| !comment.body.contains(COMMENT_MARKER_PREFIX))
        .map(format_issue_comment)
        .collect();
    let comments_text = if human_comments.is_empty() {
        "None.".to_string()
    } else {
        human_comments.join("\n")
    };
    let scope_json =
        serde_json::to_string_pretty(scope_report).unwrap_or_else(|_| "{}".to_string());
    let plan_text = non_empty_or(plan, "(empty)");
    let diff = non_empty_or(diff_text, "(empty)");
    let verification_text = non_empty_or(verification, "(empty)");
    let body = non_empty_or(&issue.body, "(empty)");

    format!(
        "You are an independent reviewer for a change. You have no implementer chat history. \
Review the issue contract, plan, exact diff, scope report, and verification yourself. Do not trust summaries over the diff.\n\
\n\
Review correctness, edge cases, callers, security, scope, tests, and evidence. \
Check architectural conformance: no new dependency, abstraction, module layout, public contract, or schema beyond what the issue authorizes. \
A design gap is a finding, not a style note. Do not request style churn.\n\
Run the checks you need to prove behavior. Run every blocking shell command under `timeout`. \
Your commands are collected as evidence. A pass requires evidence: at least one command or check.\n\
Return one final line that is one JSON object with this exact schema:\n\
{{\"verdict\":\"pass|findings|human_question\",\"summary\":\"...\",\"findings\":[{{\"severity\":\"blocker|major|minor\",\"path\":\"...\",\"line\":0,\"note\":\"...\",\"fix\":\"...\"}}],\"question\":{{\"summary\":\"...\",\"options\":[\"...\"],\"recommended\":0}}}}\n\
`summary` is the plain-language code review a human reads: what the change does, what you checked yourself, and any residual risk. Keep it 1 to 3 sentences; do not paste raw commands.\n\
`findings` may be empty. `question` must be null unless the verdict is `human_question`; when present, give 1 to 4 options and a zero-based `recommended` index.\n\
\n\
Issue title: {}\n\
Issue state: {}\n\
Issue labels: {}\n\
Issue body:\n{}\n\
\n\
Human comments:\n{}\n\
\n\
Plan:\n{}\n\
\n\
Exact diff:\n{}\n\
\n\
Scope report:\n{}\n\
\n\
Verification:\n{}",
        issue.title, issue.state, labels, body, comments_text, plan_text, diff, scope_json,
        verification_text
    )
}

fn non_empty_or<'a>(text: &'a str, fallback: &'a str) -> &'a str {
    if text.trim().is_empty() {
        fallback
    } else {
        text
    }
}

fn format_issue_comment(comment: &IssueComment) -> String {
    let author = comment.author.as_deref().unwrap_or("unknown");
    format!("- {author}: {}", comment.body.replace('\n', " "))
}

#[cfg(test)]
pub fn parse_verdict(final_text: &str) -> Result<ReviewVerdict, LumenError> {
    parse_verdict_detail(final_text).map_err(|_| invalid_verdict_error())
}

fn parse_verdict_detail(final_text: &str) -> Result<ReviewVerdict, String> {
    let line = final_text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| "final reviewer line is missing".to_string())?;
    let value: Value = serde_json::from_str(line)
        .or_else(|line_err| {
            for (idx, _) in final_text.match_indices('{').rev() {
                let mut values =
                    serde_json::Deserializer::from_str(&final_text[idx..]).into_iter::<Value>();
                if let Some(Ok(candidate)) = values.next() {
                    if candidate.get("verdict").and_then(Value::as_str).is_some() {
                        return Ok(candidate);
                    }
                }
            }
            Err(line_err)
        })
        .map_err(|e| format!("final reviewer line is not valid JSON: {e}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "reviewer verdict must be a JSON object".to_string())?;
    let verdict = match object.get("verdict").and_then(Value::as_str) {
        Some("pass") => Verdict::Pass,
        Some("findings") => Verdict::Findings,
        Some("human_question") => Verdict::HumanQuestion,
        Some(other) => return Err(format!("unknown reviewer verdict '{other}'")),
        None => return Err("verdict has no string verdict field".to_string()),
    };
    let summary = required_string_field(object, "summary")?.to_string();
    let finding_values = object
        .get("findings")
        .and_then(Value::as_array)
        .ok_or_else(|| "verdict has no findings array".to_string())?;
    let mut findings = Vec::with_capacity(finding_values.len());
    for item in finding_values {
        findings.push(parse_finding_detail(item)?);
    }
    if verdict == Verdict::Pass && !findings.is_empty() {
        return Err("pass verdict must not contain findings".to_string());
    }
    let question = match object.get("question") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_question_detail(value)?),
    };
    match (verdict, question.is_some()) {
        (Verdict::HumanQuestion, false) => {
            return Err("human_question verdict requires a question".to_string())
        }
        (Verdict::Pass | Verdict::Findings, true) => {
            return Err("question must be null unless verdict is human_question".to_string())
        }
        _ => {}
    }
    Ok(ReviewVerdict {
        verdict,
        summary,
        findings,
        question,
    })
}

fn parse_finding_detail(value: &Value) -> Result<Finding, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "finding must be a JSON object".to_string())?;
    let severity = match object.get("severity").and_then(Value::as_str) {
        Some("blocker") => Severity::Blocker,
        Some("major") => Severity::Major,
        Some("minor") => Severity::Minor,
        Some(other) => return Err(format!("unknown finding severity '{other}'")),
        None => return Err("finding has no string severity".to_string()),
    };
    let path = required_string_field(object, "path")?.to_string();
    let line = object
        .get("line")
        .and_then(Value::as_u64)
        .ok_or_else(|| "finding line must be a non-negative integer".to_string())?;
    let note = required_string_field(object, "note")?.to_string();
    let fix = required_string_field(object, "fix")?.to_string();
    Ok(Finding {
        severity,
        path,
        line,
        note,
        fix,
    })
}

fn parse_question_detail(value: &Value) -> Result<ReviewQuestion, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "question must be a JSON object".to_string())?;
    let summary = required_string_field(object, "summary")?.to_string();
    let option_values = object
        .get("options")
        .and_then(Value::as_array)
        .ok_or_else(|| "question has no options array".to_string())?;
    if option_values.is_empty() || option_values.len() > 4 {
        return Err("question must have 1 to 4 options".to_string());
    }
    let mut options = Vec::with_capacity(option_values.len());
    for option in option_values {
        let option = option
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| "question options must be non-empty strings".to_string())?;
        options.push(option.to_string());
    }
    let recommended = object
        .get("recommended")
        .and_then(Value::as_u64)
        .ok_or_else(|| "question recommended index must be a non-negative integer".to_string())?;
    if recommended >= options.len() as u64 {
        return Err("question recommended index is out of range".to_string());
    }
    Ok(ReviewQuestion {
        summary,
        options,
        recommended: recommended as usize,
    })
}

fn required_string_field<'a>(
    object: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<&'a str, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| format!("missing or empty string field '{key}'"))
}

fn invalid_verdict_error() -> LumenError {
    LumenError::Blocked(INVALID_VERDICT_REASON.to_string())
}

pub fn validate_verdict_evidence(
    verdict: &ReviewVerdict,
    evidence: &[String],
) -> Result<(), LumenError> {
    validate_pass_evidence_detail(verdict, evidence).map_err(|_| invalid_verdict_error())
}

fn validate_pass_evidence_detail(
    verdict: &ReviewVerdict,
    evidence: &[String],
) -> Result<(), String> {
    if verdict.verdict == Verdict::Pass && !evidence.iter().any(|item| is_valid_pass_evidence(item))
    {
        return Err("pass verdict requires at least one command or check as evidence".to_string());
    }
    Ok(())
}

fn is_valid_pass_evidence(item: &str) -> bool {
    let item = item.trim();
    if item.is_empty() {
        return false;
    }
    if let Some(exit_code) = worker_exit_code(item) {
        return exit_code == 0;
    }
    !is_pure_inspection_command(item)
}

pub fn extract_bash_command(event_line: &str) -> Option<String> {
    let record: Value = serde_json::from_str(event_line).ok()?;
    let kind = record.get("type").and_then(Value::as_str)?;
    if !matches!(kind, "tool_execution_start" | "tool_start") {
        return None;
    }
    let payload = record
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(&record);
    let tool = record
        .get("toolName")
        .or_else(|| record.get("tool"))
        .or_else(|| payload.get("toolName"))
        .or_else(|| payload.get("tool"))
        .and_then(Value::as_str)?;
    if !tool.eq_ignore_ascii_case("bash") {
        return None;
    }
    let args = record
        .get("args")
        .or_else(|| record.get("arguments"))
        .or_else(|| payload.get("args"))
        .or_else(|| payload.get("arguments"))?;
    let command = match args {
        Value::String(text) => text.trim(),
        _ => args
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or(""),
    };
    if command.is_empty() {
        None
    } else {
        Some(command.to_string())
    }
}

#[derive(Clone, Default)]
pub struct BashEvidenceCollector {
    commands: Arc<Mutex<Vec<String>>>,
}

impl BashEvidenceCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn callback(&self) -> EventCallback {
        let commands = Arc::clone(&self.commands);
        Arc::new(move |line: &str| {
            if let Some(command) = extract_bash_command(line) {
                if let Ok(mut guard) = commands.lock() {
                    if !guard.iter().any(|existing| existing == &command) {
                        guard.push(command);
                    }
                }
            }
        })
    }

    pub fn commands(&self) -> Vec<String> {
        self.commands
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

pub fn combine_evidence(reviewer_commands: &[String], worker_verification: &str) -> Vec<String> {
    let mut evidence: Vec<String> = Vec::new();
    let mut push = |item: &str| {
        let item = item.trim();
        if !item.is_empty() && !evidence.iter().any(|existing| existing == item) {
            evidence.push(item.to_string());
        }
    };
    for line in worker_verification.lines() {
        push(line);
    }
    for command in reviewer_commands {
        push(command);
    }
    evidence
}

pub fn run_review_turn(
    ctx: &Ctx,
    store: &Store,
    config: &AgentSessionConfig,
    log: &RunLog,
    prompt: &str,
    worker_verification: &str,
) -> Result<ReviewTurnResult, LumenError> {
    store.set_run_phase(config.run_id, PHASE_REVIEW)?;
    log.phase(PHASE_REVIEW);
    let collector = BashEvidenceCollector::new();
    let session = AgentSession::spawn(ctx, config, log.clone(), Some(collector.callback()))?;
    let session_id = session.session_id().to_string();
    store.set_run_session_id(config.run_id, &session_id)?;
    let turn = session.run_turn(prompt, Duration::from_secs(CHILD_TIMEOUT_SECS));
    let _ = session.shutdown();
    let final_text = turn?;
    let verdict = match parse_verdict_detail(&final_text) {
        Ok(verdict) => verdict,
        Err(detail) => {
            log.decision(&format!("invalid reviewer verdict: {detail}"));
            return Err(invalid_verdict_error());
        }
    };
    let evidence = combine_evidence(&collector.commands(), worker_verification);
    if let Err(detail) = validate_pass_evidence_detail(&verdict, &evidence) {
        log.decision(&format!("invalid reviewer verdict: {detail}"));
        return Err(invalid_verdict_error());
    }
    Ok(ReviewTurnResult {
        session_id,
        verdict,
        evidence,
        final_text,
    })
}

pub fn fix_round(
    ctx: &Ctx,
    store: &Store,
    config: &AgentSessionConfig,
    log: &RunLog,
    plan_path: &Path,
    findings: &[Finding],
    scope_report: &ScopeReport,
) -> Result<AgentResult, LumenError> {
    let findings_json = serde_json::to_string_pretty(findings)
        .map_err(|e| LumenError::Runtime(format!("could not serialize review findings: {e}")))?;
    let scope_json = serde_json::to_string_pretty(scope_report)
        .map_err(|e| LumenError::Runtime(format!("could not serialize scope report: {e}")))?;
    let prompt = build_fix_prompt(
        &config.repo,
        config.issue,
        plan_path,
        &config.workdir,
        &findings_json,
        &scope_json,
    );
    let mut fresh = config.clone();
    fresh.resume_session_id = None;
    store.set_run_phase(config.run_id, PHASE_FIX)?;
    log.phase(PHASE_FIX);
    let session = AgentSession::spawn(ctx, &fresh, log.clone(), None)?;
    store.set_run_session_id(config.run_id, session.session_id())?;
    let result = session.run_structured_turn(&prompt, Duration::from_secs(CHILD_TIMEOUT_SECS));
    let _ = session.shutdown();
    result
}

pub fn render_summary_comment(payload: &ReviewSummary) -> Result<String, LumenError> {
    if payload.run_id <= 0 {
        return Err(LumenError::Runtime(
            "review summary run id must be positive".to_string(),
        ));
    }
    if payload.head_sha.trim().is_empty()
        || payload
            .head_sha
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        || payload.head_sha.contains("-->")
    {
        return Err(LumenError::Runtime(
            "review summary head SHA must be one non-empty token".to_string(),
        ));
    }
    validate_verdict_evidence(&payload.verdict, &payload.evidence)?;

    let mut out = String::new();
    out.push_str(&format!(
        "Review verdict: {}\nAI Generated\n\n{}\n\n",
        payload.verdict.verdict.as_str(),
        single_line(&payload.verdict.summary)
    ));
    if payload.verdict.findings.is_empty() {
        out.push_str("Findings: None\n");
    } else {
        out.push_str("Findings:\n");
        for finding in &payload.verdict.findings {
            out.push_str(&format!(
                "- [{}] {}:{} - {}. Fix: {}\n",
                finding.severity.as_str(),
                finding.path,
                finding.line,
                single_line(&finding.note),
                single_line(&finding.fix)
            ));
        }
    }
    if let Some(question) = &payload.verdict.question {
        out.push_str(&format!("\nQuestion: {}\n", single_line(&question.summary)));
        for (index, option) in question.options.iter().enumerate() {
            let marker = if index == question.recommended {
                " (recommended)"
            } else {
                ""
            };
            out.push_str(&format!("- {}{marker}\n", single_line(option)));
        }
    }
    out.push('\n');
    out.push_str(&marker_line(payload)?);
    out.push('\n');
    Ok(out)
}

fn marker_line(payload: &ReviewSummary) -> Result<String, LumenError> {
    #[derive(Serialize)]
    struct MarkerPayload<'a> {
        verdict: &'a Verdict,
        summary: &'a str,
        findings: &'a [Finding],
        question: &'a Option<ReviewQuestion>,
        evidence: &'a [String],
    }
    let marker = MarkerPayload {
        verdict: &payload.verdict.verdict,
        summary: &payload.verdict.summary,
        findings: &payload.verdict.findings,
        question: &payload.verdict.question,
        evidence: &payload.evidence,
    };
    let json = serde_json::to_string(&marker)
        .map_err(|e| LumenError::Runtime(format!("could not serialize review marker: {e}")))?;
    let json = json.replace("-->", "--\\u003e");
    Ok(format!(
        "{}run={} head={} {} -->",
        review_marker_prefix(),
        payload.run_id,
        payload.head_sha,
        json
    ))
}

pub fn post_or_update_summary(
    _ctx: &Ctx,
    repo: &Repo,
    pr_number: i64,
    payload: &ReviewSummary,
) -> Result<(), LumenError> {
    let body = render_summary_comment(payload)?;
    let comments = github::list_comments(repo, pr_number)?;
    let prefix = review_marker_prefix();
    let exact_prefix = format!("{prefix}run={} ", payload.run_id);
    let existing = comments
        .iter()
        .find(|comment| comment.body.contains(&exact_prefix))
        .or_else(|| {
            comments
                .iter()
                .find(|comment| comment.body.contains(&prefix))
        });
    match existing {
        Some(comment) => github::update_comment(repo, &comment.id, &body),
        None => github::create_comment(repo, pr_number, &body),
    }
}

pub fn normalize_finding_identity(finding: &Finding) -> String {
    format!(
        "{}\n{}",
        normalize_identity_part(&finding.path),
        normalize_identity_part(&finding.note)
    )
}

fn normalize_identity_part(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn worker_exit_code(item: &str) -> Option<i32> {
    let (_, after_arrow) = item.rsplit_once("->")?;
    let rest = after_arrow.trim_start();
    let rest = rest
        .strip_prefix("exit code")
        .or_else(|| rest.strip_prefix("exit"))?
        .trim_start();
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    if digits.is_empty() || digits == "-" {
        return None;
    }
    digits.parse().ok()
}

fn is_pure_inspection_command(command: &str) -> bool {
    let segments = shell_segments(command);
    !segments.is_empty()
        && segments
            .iter()
            .all(|segment| is_inspection_segment(segment))
}

fn shell_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(active_quote) = quote {
            current.push(ch);
            if ch == active_quote {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                current.push(ch);
            }
            '\\' => {
                current.push(ch);
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            '\n' | ';' => segments.push(std::mem::take(&mut current)),
            '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                }
                segments.push(std::mem::take(&mut current));
            }
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                segments.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    segments.push(current);
    segments.retain(|segment| !segment.trim().is_empty());
    segments
}

fn is_inspection_segment(segment: &str) -> bool {
    let tokens: Vec<&str> = segment.split_whitespace().collect();
    let mut index = 0;
    loop {
        while let Some(token) = tokens.get(index) {
            if matches!(*token, "(" | "{" | "!") {
                index += 1;
            } else {
                break;
            }
        }
        let Some(token) = tokens.get(index) else {
            return false;
        };
        match *token {
            "timeout" => {
                index += 1;
                while let Some(option) = tokens.get(index) {
                    if !option.starts_with('-') {
                        break;
                    }
                    let flag = *option;
                    index += 1;
                    if matches!(flag, "-k" | "--kill-after" | "-s" | "--signal")
                        && index < tokens.len()
                    {
                        index += 1;
                    }
                }
                if index < tokens.len() {
                    index += 1;
                }
            }
            "env" => {
                index += 1;
                while let Some(token) = tokens.get(index) {
                    if token.starts_with('-') {
                        let flag = *token;
                        index += 1;
                        if matches!(flag, "-u" | "--unset" | "-C" | "--chdir")
                            && index < tokens.len()
                        {
                            index += 1;
                        }
                    } else if is_env_assignment(token) {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            token if is_env_assignment(token) => index += 1,
            _ => break,
        }
    }
    let Some(first) = tokens.get(index) else {
        return false;
    };
    let first = clean_command_token(first);
    if matches!(
        first,
        "cd" | "pwd"
            | "ls"
            | "cat"
            | "sed"
            | "grep"
            | "find"
            | "which"
            | "echo"
            | "head"
            | "tail"
            | "wc"
            | "sort"
            | "uniq"
            | "awk"
            | "rg"
            | "true"
    ) {
        return true;
    }
    if first == "git" {
        if let Some(second) = tokens.get(index + 1) {
            return matches!(
                clean_command_token(second),
                "status" | "diff" | "log" | "show"
            );
        }
    }
    false
}

fn clean_command_token(token: &str) -> &str {
    token.trim_matches(|c: char| {
        matches!(
            c,
            '(' | ')' | '{' | '}' | '!' | ';' | '&' | '|' | '`' | '\'' | '"'
        )
    })
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn finding_log_text(finding: &Finding) -> String {
    format!(
        "{}:{} [{}] {}",
        finding.path,
        finding.line,
        finding.severity.as_str(),
        single_line(&finding.note)
    )
}

pub struct ReviewRoundTracker {
    fix_rounds: u32,
    seen_findings: Vec<Finding>,
    log: RunLog,
}

impl ReviewRoundTracker {
    pub fn new(log: RunLog) -> Self {
        Self {
            fix_rounds: 0,
            seen_findings: Vec::new(),
            log,
        }
    }

    #[cfg(test)]
    pub fn fix_rounds(&self) -> u32 {
        self.fix_rounds
    }

    pub fn begin_fix_round(&mut self, findings: &[Finding]) -> Result<(), ReviewBlock> {
        for finding in findings {
            let identity = normalize_finding_identity(finding);
            if let Some(previous) = self
                .seen_findings
                .iter()
                .find(|old| normalize_finding_identity(old) == identity)
            {
                self.log.decision(&format!(
                    "repeated review finding: previous={} current={}",
                    finding_log_text(previous),
                    finding_log_text(finding)
                ));
                return Err(repeated_finding_block(finding));
            }
        }
        self.seen_findings.extend(findings.iter().cloned());
        if self.fix_rounds >= REVIEW_ROUNDS {
            self.log.decision(&format!(
                "review fix rounds exhausted after {REVIEW_ROUNDS} rounds"
            ));
            return Err(rounds_exhausted_block());
        }
        self.fix_rounds += 1;
        Ok(())
    }
}

pub fn invalid_verdict_block() -> ReviewBlock {
    ReviewBlock {
        reason: INVALID_VERDICT_REASON.to_string(),
        question: ReviewQuestion {
            summary:
                "The reviewer returned an invalid verdict. Should I retry with a new reviewer?"
                    .to_string(),
            options: vec![
                "Retry with a new reviewer".to_string(),
                "Cancel".to_string(),
            ],
            recommended: 0,
        },
        repeated_finding: None,
    }
}

pub fn repeated_finding_block(finding: &Finding) -> ReviewBlock {
    ReviewBlock {
        reason: format!(
            "review finding repeated in two rounds at {}:{}",
            finding.path, finding.line
        ),
        question: ReviewQuestion {
            summary: format!(
                "The same review finding repeated: {}:{} - {}. Should I fix it manually or retry?",
                finding.path,
                finding.line,
                single_line(&finding.note)
            ),
            options: vec![
                "I will clarify or fix manually".to_string(),
                "Retry fix".to_string(),
                "Cancel".to_string(),
            ],
            recommended: 0,
        },
        repeated_finding: Some(finding.clone()),
    }
}

pub fn rounds_exhausted_block() -> ReviewBlock {
    ReviewBlock {
        reason: format!("review findings remain after {REVIEW_ROUNDS} fix rounds"),
        question: ReviewQuestion {
            summary: format!(
                "Review still finds issues after {REVIEW_ROUNDS} fix rounds. Should I continue or take over?"
            ),
            options: vec![
                "Continue one more round".to_string(),
                "Take over manually".to_string(),
                "Cancel".to_string(),
            ],
            recommended: 1,
        },
        repeated_finding: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentResult, AgentSessionConfig, RunLog};
    use crate::config::Ctx;
    use crate::error::LumenError;
    use crate::github::{IssueComment, IssueDetails};
    use crate::merge::ScopeReport;
    use crate::store::Store;
    use crate::test_support::{test_repo, PATH_LOCK};
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use tempfile::TempDir;

    struct FakeGh {
        _guard: crate::test_support::PathGuard,
        _dir: TempDir,
        log_path: PathBuf,
        original_path: Option<OsString>,
    }

    impl FakeGh {
        fn new(comments_json: &str) -> Self {
            let guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let original_path = std::env::var_os("PATH");
            let dir = tempfile::tempdir().unwrap();
            let bin_dir = dir.path().join("bin");
            fs::create_dir(&bin_dir).unwrap();
            let log_path = dir.path().join("argv.log");
            let comments_path = dir.path().join("comments.json");
            fs::write(&comments_path, comments_json).unwrap();
            let script = format!(
                "#!/bin/sh\nprintf '%s\\0' \"$@\" >> '{}'\nprintf '[[END]]\\0' >> '{}'\ncase \"$*\" in\n  *\"comments?per_page=100\"*) cat '{}' ;;\n  *) printf '{{}}' ;;\nesac\n",
                log_path.display(),
                log_path.display(),
                comments_path.display(),
            );
            let script_path = bin_dir.join("gh");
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
    }

    impl Drop for FakeGh {
        fn drop(&mut self) {
            match &self.original_path {
                Some(path) => std::env::set_var("PATH", path),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    struct FakePi {
        _dir: TempDir,
        script: PathBuf,
        prompts_path: PathBuf,
        argv_path: PathBuf,
    }

    impl FakePi {
        fn new(response_text: &str, bash_commands: &[&str]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let prompts_path = dir.path().join("prompts.log");
            let argv_path = dir.path().join("argv.log");
            let text_json = serde_json::to_string(response_text).unwrap();
            let mut script = String::from("#!/bin/sh\n");
            script.push_str("{\n  printf 'CALL\\n'\n  for a in \"$@\"; do printf 'ARG\\t%s\\n' \"$a\"; done\n  printf 'END\\n'\n} >> '");
            script.push_str(&argv_path.display().to_string());
            script.push_str("'\n");
            script.push_str("while IFS= read -r line; do\n");
            script.push_str(
                "  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n",
            );
            script.push_str("  case \"$line\" in\n");
            script.push_str("    *'\"type\":\"get_state\"'*)\n");
            script.push_str("      printf '{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{\"sessionId\":\"sess-1\",\"sessionFile\":\"/tmp/sess-1.jsonl\"}}\\n' \"$id\"\n");
            script.push_str("      ;;\n");
            script.push_str("    *'\"type\":\"prompt\"'*)\n");
            script.push_str("      printf '%s\\n' \"$line\" >> '");
            script.push_str(&prompts_path.display().to_string());
            script.push_str("'\n");
            for command in bash_commands {
                script.push_str(&format!(
                    "      printf '%s\\n' '{{\"type\":\"tool_execution_start\",\"toolName\":\"bash\",\"args\":{{\"command\":\"{}\"}}}}'\n",
                    command
                ));
            }
            script.push_str("      printf '{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{\"disposition\":\"streamed\"}}\\n' \"$id\"\n");
            script.push_str("      printf '{\"type\":\"agent_settled\"}\\n'\n");
            script.push_str("      ;;\n");
            script.push_str("    *'\"type\":\"get_last_assistant_text\"'*)\n");
            script.push_str("      printf '{\"type\":\"response\",\"id\":\"%s\",\"success\":true,\"data\":{\"text\":%s}}\\n' \"$id\" '");
            script.push_str(&text_json);
            script.push_str("'\n");
            script.push_str("      ;;\n");
            script.push_str("  esac\ndone\n");
            let script_path = dir.path().join("fake-pi");
            fs::write(&script_path, script).unwrap();
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                _dir: dir,
                script: script_path,
                prompts_path,
                argv_path,
            }
        }

        fn prompts(&self) -> Vec<String> {
            fs::read_to_string(&self.prompts_path)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter_map(|value| {
                    value
                        .get("message")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                })
                .collect()
        }

        fn calls(&self) -> Vec<Vec<String>> {
            let text = fs::read_to_string(&self.argv_path).unwrap_or_default();
            let mut calls = Vec::new();
            let mut args = Vec::new();
            for line in text.lines() {
                if line == "CALL" {
                    args.clear();
                } else if let Some(arg) = line.strip_prefix("ARG\t") {
                    args.push(arg.to_string());
                } else if line == "END" {
                    calls.push(std::mem::take(&mut args));
                }
            }
            calls
        }
    }

    fn issue_fixture() -> IssueDetails {
        IssueDetails {
            title: "Fix the parser".to_string(),
            body: "## Expected behavior\nReturn an error.".to_string(),
            state: "OPEN".to_string(),
            labels: vec!["ready".to_string()],
            comments: vec![
                IssueComment {
                    id: "1".to_string(),
                    author: Some("alice".to_string()),
                    body: "Use the existing helper.".to_string(),
                    created_at: "2024-01-01T00:00:00Z".to_string(),
                },
                IssueComment {
                    id: "2".to_string(),
                    author: Some("bot".to_string()),
                    body: "BOT-COMMENT <!-- lumen:blocked run=1 -->".to_string(),
                    created_at: "2024-01-01T00:00:01Z".to_string(),
                },
            ],
        }
    }

    fn scope_fixture() -> ScopeReport {
        ScopeReport {
            changed_files: vec!["src/a.rs".to_string()],
            line_count: 12,
            high_risk_paths: vec![],
            new_dependencies: vec![],
            new_files: vec![],
            out_of_scope_new_files: vec![],
            schema_changes: vec![],
            public_contract_changes: vec![],
            unplanned_abstractions: vec![],
            risk_reasons: vec!["review me".to_string()],
        }
    }

    fn parser_finding(path: &str, line: u64, note: &str) -> Finding {
        Finding {
            severity: Severity::Major,
            path: path.to_string(),
            line,
            note: note.to_string(),
            fix: "Fix it.".to_string(),
        }
    }

    fn open_state() -> (TempDir, Ctx, Store, i64) {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        let run_id = store
            .insert_run("o/r", 12, "lumen/issue-12-fix", 0, 100)
            .unwrap();
        (tmp, ctx, store, run_id)
    }

    fn session_config(
        script: &Path,
        workdir: &Path,
        run_id: i64,
        resume: Option<&str>,
    ) -> AgentSessionConfig {
        AgentSessionConfig {
            run_id,
            repo: "o/r".to_string(),
            issue: 12,
            agent_command: script.display().to_string(),
            workdir: workdir.to_path_buf(),
            resume_session_id: resume.map(ToString::to_string),
        }
    }

    #[test]
    fn build_review_prompt_includes_required_context_and_not_implementer_history() {
        let issue = issue_fixture();
        let plan = "PLAN-CONTENT acceptance criteria and out of scope";
        let diff = "diff --git a/src/a.rs b/src/a.rs\n+pub fn changed() {}\n";
        let scope = scope_fixture();
        let verification = "`cargo test` -> exit 0";
        let prompt = build_review_prompt(&issue, plan, diff, &scope, verification);

        for needle in [
            "Fix the parser",
            "Return an error.",
            "Use the existing helper.",
            "PLAN-CONTENT",
            "diff --git a/src/a.rs b/src/a.rs",
            "+pub fn changed() {}",
            "\"changed_files\"",
            "src/a.rs",
            "review me",
            "`cargo test` -> exit 0",
            "no implementer chat history",
            "correctness",
            "edge cases",
            "callers",
            "security",
            "scope",
            "tests",
            "evidence",
            "architectural conformance",
            "no new dependency, abstraction, module layout, public contract, or schema",
            "A design gap is a finding, not a style note",
            "Do not request style churn",
            "{\"verdict\":\"pass|findings|human_question\",\"summary\":\"...\",\"findings\":[{\"severity\":\"blocker|major|minor\",\"path\":\"...\",\"line\":0,\"note\":\"...\",\"fix\":\"...\"}],\"question\":{\"summary\":\"...\",\"options\":[\"...\"],\"recommended\":0}}",
            "plain-language code review",
            "do not paste raw commands",
            "1 to 4 options",
            "question` must be null unless",
        ] {
            assert!(prompt.contains(needle), "review prompt missing {needle}");
        }
        assert!(!prompt.contains("BOT-COMMENT"));
        assert!(!prompt.contains("IMPLEMENTER-CHAT-SECRET"));
    }

    #[test]
    fn parse_verdict_accepts_all_verdict_forms() {
        let pass = parse_verdict(
            "Review done.\n{\"verdict\":\"pass\",\"summary\":\"Checked the change and tests pass.\",\"findings\":[],\"question\":null}\n",
        )
        .unwrap();
        assert_eq!(pass.verdict, Verdict::Pass);
        assert_eq!(pass.summary, "Checked the change and tests pass.");
        assert!(pass.findings.is_empty());
        assert!(pass.question.is_none());

        let findings = parse_verdict(
            r#"{"verdict":"findings","summary":"Found three issues.","findings":[{"severity":"blocker","path":"src/a.rs","line":0,"note":"bad","fix":"fix it"},{"severity":"major","path":"src/b.rs","line":12,"note":"n2","fix":"f2"},{"severity":"minor","path":"src/c.rs","line":3,"note":"n3","fix":"f3"}],"question":null}"#,
        )
        .unwrap();
        assert_eq!(findings.verdict, Verdict::Findings);
        assert_eq!(findings.findings.len(), 3);
        assert_eq!(findings.findings[0].severity, Severity::Blocker);
        assert_eq!(findings.findings[1].severity, Severity::Major);
        assert_eq!(findings.findings[2].severity, Severity::Minor);
        assert_eq!(findings.findings[1].line, 12);
        assert_eq!(findings.findings[0].note, "bad");
        assert_eq!(findings.findings[0].fix, "fix it");

        let empty_findings = parse_verdict(
            r#"{"verdict":"findings","summary":"Found an issue.","findings":[],"question":null}"#,
        )
        .unwrap();
        assert_eq!(empty_findings.verdict, Verdict::Findings);

        let human = parse_verdict(
            r#"{"verdict":"human_question","summary":"Need a human decision.","findings":[],"question":{"summary":"Which way?","options":["A","B"],"recommended":1}}"#,
        )
        .unwrap();
        assert_eq!(human.verdict, Verdict::HumanQuestion);
        let question = human.question.unwrap();
        assert_eq!(question.summary, "Which way?");
        assert_eq!(question.options, vec!["A".to_string(), "B".to_string()]);
        assert_eq!(question.recommended, 1);
        assert_eq!(question.to_agent_question().recommended, 1);
    }

    #[test]
    fn parse_verdict_extracts_json_after_prose_or_fence() {
        let findings = parse_verdict(
            "Reviewed the diff and tests. ```json {\"verdict\":\"findings\",\"summary\":\"Missing edge case.\",\"findings\":[{\"severity\":\"major\",\"path\":\"src/lib.rs\",\"line\":2,\"note\":\"gap\",\"fix\":\"close it\"}],\"question\":null}",
        )
        .unwrap();
        assert_eq!(findings.verdict, Verdict::Findings);
        assert_eq!(findings.findings.len(), 1);

        let pass = parse_verdict(
            "All checks pass.\n\n```json\n{\n  \"verdict\": \"pass\",\n  \"summary\": \"Checked the change and tests pass.\",\n  \"findings\": [],\n  \"question\": null\n}\n```",
        )
        .unwrap();
        assert_eq!(pass.verdict, Verdict::Pass);
    }

    #[test]
    fn parse_verdict_rejects_invalid_forms_strictly() {
        let bad_cases = [
            String::new(),
            "not json".to_string(),
            "[]".to_string(),
            r#"{"verdict":"maybe","summary":"s","findings":[],"question":null}"#.to_string(),
            r#"{"verdict":"pass","findings":[],"question":null}"#.to_string(),
            r#"{"verdict":"pass","summary":" ","findings":[],"question":null}"#.to_string(),
            r#"{"verdict":"pass","summary":"s","question":null}"#.to_string(),
            r#"{"verdict":"pass","findings":null,"question":null}"#.to_string(),
            r#"{"verdict":"pass","findings":[{"severity":"minor","path":"a","line":1,"note":"n","fix":"f"}],"question":null}"#.to_string(),
            r#"{"verdict":"findings","findings":[{"severity":"critical","path":"a","line":1,"note":"n","fix":"f"}],"question":null}"#.to_string(),
            r#"{"verdict":"findings","findings":[{"severity":"minor","path":"a","line":-1,"note":"n","fix":"f"}],"question":null}"#.to_string(),
            r#"{"verdict":"findings","findings":[{"severity":"minor","path":"a","line":1.5,"note":"n","fix":"f"}],"question":null}"#.to_string(),
            r#"{"verdict":"findings","findings":[{"severity":"minor","path":"a","line":"1","note":"n","fix":"f"}],"question":null}"#.to_string(),
            r#"{"verdict":"findings","findings":[{"severity":"minor","path":"","line":1,"note":"n","fix":"f"}],"question":null}"#.to_string(),
            r#"{"verdict":"findings","findings":[{"severity":"minor","path":"a","line":1,"note":" ","fix":"f"}],"question":null}"#.to_string(),
            r#"{"verdict":"findings","findings":[{"severity":"minor","path":"a","line":1,"note":"n","fix":""}],"question":null}"#.to_string(),
            r#"{"verdict":"findings","findings":["nope"],"question":null}"#.to_string(),
            r#"{"verdict":"human_question","findings":[],"question":null}"#.to_string(),
            r#"{"verdict":"human_question","findings":[]}"#.to_string(),
            r#"{"verdict":"human_question","findings":[],"question":{"summary":"s","options":[],"recommended":0}}"#.to_string(),
            r#"{"verdict":"human_question","findings":[],"question":{"summary":"s","options":["1","2","3","4","5"],"recommended":0}}"#.to_string(),
            r#"{"verdict":"human_question","findings":[],"question":{"summary":"s","options":["1"],"recommended":1}}"#.to_string(),
            r#"{"verdict":"human_question","findings":[],"question":{"summary":"s","options":["1"],"recommended":-1}}"#.to_string(),
            r#"{"verdict":"human_question","findings":[],"question":"which"}"#.to_string(),
            r#"{"verdict":"pass","findings":[],"question":{"summary":"s","options":["1"],"recommended":0}}"#.to_string(),
            r#"{"verdict":"findings","findings":[],"question":{"summary":"s","options":["1"],"recommended":0}}"#.to_string(),
        ];
        for bad in bad_cases {
            let err = parse_verdict(&bad).unwrap_err();
            assert!(
                matches!(err, LumenError::Blocked(ref message) if message == INVALID_VERDICT_REASON),
                "unexpected error for {bad}: {err:?}"
            );
        }
    }

    #[test]
    fn pass_requires_evidence_and_invalid_verdict_block_matches_spec() {
        let pass = parse_verdict(r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#).unwrap();
        assert!(validate_verdict_evidence(&pass, &[]).is_err());
        assert!(validate_verdict_evidence(&pass, &["  ".to_string()]).is_err());
        validate_verdict_evidence(&pass, &["cargo test".to_string()]).unwrap();
        let findings = parse_verdict(
            r#"{"verdict":"findings","summary":"Found an issue.","findings":[],"question":null}"#,
        )
        .unwrap();
        validate_verdict_evidence(&findings, &[]).unwrap();

        let block = invalid_verdict_block();
        assert_eq!(block.reason, INVALID_VERDICT_REASON);
        assert_eq!(
            block.question.options,
            vec![
                "Retry with a new reviewer".to_string(),
                "Cancel".to_string()
            ]
        );
        assert_eq!(block.question.recommended, 0);
        assert_eq!(block.to_agent_question().recommended, 0);
    }

    #[test]
    fn post_or_update_summary_posts_once_with_marker_and_evidence() {
        let fake = FakeGh::new("[]");
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path());
        let verdict = parse_verdict(r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#).unwrap();
        let payload = ReviewSummary {
            run_id: 7,
            head_sha: "abc123".to_string(),
            verdict,
            evidence: vec!["cargo test".to_string(), "reviewer: cargo test".to_string()],
        };
        post_or_update_summary(&ctx, &test_repo("o/r"), 42, &payload).unwrap();

        let calls = fake.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(
            calls[0],
            vec!["api", "repos/o/r/issues/42/comments?per_page=100"]
        );
        assert_eq!(calls[1][0], "api");
        assert_eq!(calls[1][1], "repos/o/r/issues/42/comments");
        assert_eq!(calls[1][2], "--method");
        assert_eq!(calls[1][3], "POST");
        assert_eq!(calls[1][4], "--raw-field");
        let body = calls[1][5].strip_prefix("body=").unwrap();
        let visible = body.split("<!-- lumen:review ").next().unwrap();
        assert!(visible.contains("Review verdict: pass"));
        assert!(visible.contains("Checked the change and tests pass."));
        assert!(!visible.contains("cargo test"));
        assert!(visible.contains("Findings: None"));
        assert!(!visible.contains("run=7"));

        let marker = body
            .lines()
            .find(|line| line.starts_with("<!-- lumen:review "))
            .expect("review marker line");
        assert!(marker.starts_with("<!-- lumen:review run=7 head=abc123 {"));
        assert!(marker.ends_with(" -->"));
        assert!(marker.contains("\"verdict\":\"pass\""));
        assert!(marker.contains("\"findings\":[]"));
        assert!(marker.contains("\"question\":null"));
        assert!(marker.contains("\"evidence\":[\"cargo test\",\"reviewer: cargo test\"]"));
        assert!(!marker.contains("\n"));
    }

    #[test]
    fn post_or_update_summary_rejects_pass_without_evidence_before_gh() {
        let fake = FakeGh::new("[]");
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path());
        let verdict = parse_verdict(r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#).unwrap();
        let payload = ReviewSummary {
            run_id: 7,
            head_sha: "abc123".to_string(),
            verdict,
            evidence: vec![],
        };
        let err = post_or_update_summary(&ctx, &test_repo("o/r"), 42, &payload).unwrap_err();
        assert!(
            matches!(err, LumenError::Blocked(ref message) if message == INVALID_VERDICT_REASON)
        );
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn post_or_update_summary_updates_existing_comment_and_never_posts_duplicate() {
        let tmp_state = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp_state.path());
        let old_payload = ReviewSummary {
            run_id: 7,
            head_sha: "oldsha".to_string(),
            verdict: parse_verdict(r#"{"verdict":"findings","summary":"Found an issue.","findings":[],"question":null}"#)
                .unwrap(),
            evidence: vec!["old check".to_string()],
        };
        let old_body = render_summary_comment(&old_payload).unwrap();
        let comments = serde_json::json!([{
            "id": 55,
            "user": {"login": "lumen"},
            "body": old_body,
            "created_at": "2024-01-01T00:00:00Z"
        }]);
        let fake = FakeGh::new(&comments.to_string());
        let new_payload = ReviewSummary {
            run_id: 7,
            head_sha: "newsha".to_string(),
            verdict: parse_verdict(r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#).unwrap(),
            evidence: vec!["cargo test".to_string()],
        };
        post_or_update_summary(&ctx, &test_repo("o/r"), 42, &new_payload).unwrap();
        post_or_update_summary(&ctx, &test_repo("o/r"), 42, &new_payload).unwrap();

        let calls = fake.calls();
        assert_eq!(calls.len(), 4, "{calls:?}");
        for call in &calls {
            if call.iter().any(|arg| arg == "--method") {
                assert!(call.iter().any(|arg| arg == "PATCH"));
                assert!(!call.iter().any(|arg| arg == "POST"));
            }
        }
        assert_eq!(calls[1][1], "repos/o/r/issues/comments/55");
        assert_eq!(calls[3][1], "repos/o/r/issues/comments/55");
        let body = calls[1][5].strip_prefix("body=").unwrap();
        assert!(body.contains("<!-- lumen:review run=7 head=newsha {"));

        drop(fake);
        let other_run_comment = serde_json::json!([{
            "id": 77,
            "user": {"login": "lumen"},
            "body": render_summary_comment(&old_payload).unwrap(),
            "created_at": "2024-01-01T00:00:00Z"
        }]);
        let fake = FakeGh::new(&other_run_comment.to_string());
        let resumed_payload = ReviewSummary {
            run_id: 8,
            head_sha: "resumed".to_string(),
            verdict: parse_verdict(r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#).unwrap(),
            evidence: vec!["cargo test".to_string()],
        };
        post_or_update_summary(&ctx, &test_repo("o/r"), 42, &resumed_payload).unwrap();
        let calls = fake.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[1][1], "repos/o/r/issues/comments/77");
        assert!(calls[1].iter().any(|arg| arg == "PATCH"));
    }

    #[test]
    fn human_question_summary_updates_existing_comment_without_extra_comment() {
        let tmp_state = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp_state.path());
        let old_payload = ReviewSummary {
            run_id: 7,
            head_sha: "oldsha".to_string(),
            verdict: parse_verdict(r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#).unwrap(),
            evidence: vec!["cargo test".to_string()],
        };
        let comments = serde_json::json!([{
            "id": 91,
            "user": {"login": "lumen"},
            "body": render_summary_comment(&old_payload).unwrap(),
            "created_at": "2024-01-01T00:00:00Z"
        }]);
        let fake = FakeGh::new(&comments.to_string());
        let payload = ReviewSummary {
            run_id: 7,
            head_sha: "newsha".to_string(),
            verdict: parse_verdict(r#"{"verdict":"human_question","summary":"Need a human decision.","findings":[],"question":{"summary":"Pick one","options":["A","B"],"recommended":0}}"#).unwrap(),
            evidence: vec![],
        };
        post_or_update_summary(&ctx, &test_repo("o/r"), 42, &payload).unwrap();
        let calls = fake.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[1][1], "repos/o/r/issues/comments/91");
        assert!(calls[1].iter().any(|arg| arg == "PATCH"));
        assert!(!calls[1].iter().any(|arg| arg == "POST"));
        let body = calls[1][5].strip_prefix("body=").unwrap();
        let visible = body.split("<!-- lumen:review ").next().unwrap();
        assert!(visible.contains("Review verdict: human_question"));
        assert!(visible.contains("Question: Pick one"));
        assert!(visible.contains("- A (recommended)"));
        assert!(visible.contains("- B\n"));
        let marker = body
            .lines()
            .find(|line| line.starts_with("<!-- lumen:review "))
            .unwrap();
        assert!(marker.contains("\"verdict\":\"human_question\""));
        assert!(marker.contains(
            "\"question\":{\"summary\":\"Pick one\",\"options\":[\"A\",\"B\"],\"recommended\":0}"
        ));
    }

    #[test]
    fn render_summary_comment_escapes_comment_end_in_hidden_marker() {
        let payload = ReviewSummary {
            run_id: 7,
            head_sha: "abc".to_string(),
            verdict: parse_verdict(
                r#"{"verdict":"findings","summary":"Found an issue.","findings":[{"severity":"minor","path":"a","line":1,"note":"bad --> comment","fix":"f"}],"question":null}"#,
            )
            .unwrap(),
            evidence: vec![],
        };
        let body = render_summary_comment(&payload).unwrap();
        let marker = body
            .lines()
            .find(|line| line.starts_with("<!-- lumen:review "))
            .unwrap();
        let visible = body.split("<!-- lumen:review ").next().unwrap();
        assert!(visible.contains("- [minor] a:1 - bad --> comment. Fix: f"));
        assert!(marker.contains("--\\u003e"));
        assert!(!marker.contains("--> comment"));
        assert!(marker.ends_with(" -->"));
    }

    #[test]
    fn render_summary_comment_omits_raw_evidence_and_keeps_marker_full() {
        let full_evidence = vec![
            "cargo test\n   --all   -- --nocapture".to_string(),
            "pwd && ls -la".to_string(),
            "cd /home/user/worktrees/repo && rg -n evidence src/review.rs".to_string(),
            "cd /home/user/worktrees/repo && git status --short".to_string(),
            "cd /home/user/worktrees/repo && sed -n '1,80p' src/review.rs".to_string(),
            "sed -n '1,80p' src/review.rs".to_string(),
            "grep -n evidence src/review.rs | head -20".to_string(),
            "git status --short".to_string(),
            "timeout 120 cargo test".to_string(),
            "cd /home/user/worktrees/repo && timeout 120 cargo test --all".to_string(),
            "env PATH=/usr/local/go/bin:$PATH ./scripts/validate --tier pr".to_string(),
            "- `cargo test` -> exit code 127".to_string(),
            "- `echo test -> ok && cargo test` -> exit code 127".to_string(),
        ];
        let payload = ReviewSummary {
            run_id: 7,
            head_sha: "abc123".to_string(),
            verdict: parse_verdict(r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#).unwrap(),
            evidence: full_evidence.clone(),
        };
        let body = render_summary_comment(&payload).unwrap();
        let visible = body.split("<!-- lumen:review ").next().unwrap();
        assert_eq!(
            visible
                .lines()
                .filter(|line| *line == "AI Generated")
                .count(),
            1
        );
        assert_eq!(
            visible,
            "Review verdict: pass\nAI Generated\n\nChecked the change and tests pass.\n\nFindings: None\n\n"
        );
        let marker = body
            .lines()
            .find(|line| line.starts_with("<!-- lumen:review "))
            .expect("review marker line");
        let expected_evidence = serde_json::to_string(&full_evidence).unwrap();
        assert!(marker.contains(&format!("\"evidence\":{expected_evidence}")));
    }

    #[test]
    fn pass_evidence_rejects_failed_worker_commands_and_inspection_commands() {
        let pass = parse_verdict(r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#).unwrap();
        let bad = vec![
            "- `cargo test` -> exit code 127".to_string(),
            "- `echo test -> ok && cargo test` -> exit code 127".to_string(),
            "pwd".to_string(),
            "ls -la".to_string(),
            "cat src/review.rs".to_string(),
            "sed -n '1,50p' src/review.rs".to_string(),
            "grep -n foo src/review.rs".to_string(),
            "find . -maxdepth 2".to_string(),
            "which cargo".to_string(),
            "echo done".to_string(),
            "git status --short".to_string(),
            "git diff --stat".to_string(),
            "git log --oneline -5".to_string(),
            "git show HEAD".to_string(),
            "pwd && ls -la".to_string(),
            "cd /home/user/worktrees/repo && rg -n foo src/review.rs".to_string(),
            "cd /home/user/worktrees/repo && git status --short".to_string(),
        ];
        assert!(validate_verdict_evidence(&pass, &bad).is_err());
        let payload = ReviewSummary {
            run_id: 7,
            head_sha: "abc123".to_string(),
            verdict: pass.clone(),
            evidence: bad,
        };
        assert!(render_summary_comment(&payload).is_err());
        for good in [
            "- `cargo test` -> exit code 0".to_string(),
            "timeout 120 cargo test".to_string(),
            "env PATH=/usr/local/go/bin:$PATH cargo clippy --all-targets".to_string(),
            "cd /home/user/worktrees/repo && cargo test".to_string(),
            "./scripts/validate --tier pr".to_string(),
        ] {
            validate_verdict_evidence(&pass, std::slice::from_ref(&good)).unwrap();
        }
    }

    #[test]
    fn run_review_turn_blocks_pass_with_only_failed_worker_and_inspection_evidence() {
        let (tmp, ctx, store, run_id) = open_state();
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let log = RunLog::open(ctx.log_path(run_id)).unwrap();
        let pi = FakePi::new(
            r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#,
            &["pwd", "ls -la", "cat src/review.rs"],
        );
        let config = session_config(&pi.script, &workdir, run_id, None);
        let err = run_review_turn(
            &ctx,
            &store,
            &config,
            &log,
            "Review.",
            "- `cargo test` -> exit code 127",
        )
        .unwrap_err();
        assert!(
            matches!(err, LumenError::Blocked(ref message) if message == INVALID_VERDICT_REASON),
            "{err:?}"
        );
        assert!(fs::read_to_string(ctx.log_path(run_id))
            .unwrap()
            .contains("pass verdict requires at least one command or check as evidence"));
    }

    #[test]
    fn run_review_turn_collects_bash_evidence_and_parses_pass() {
        let (tmp, ctx, store, run_id) = open_state();
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let log = RunLog::open(ctx.log_path(run_id)).unwrap();
        let pi = FakePi::new(
            r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#,
            &["cargo test"],
        );
        let config = session_config(&pi.script, &workdir, run_id, None);
        let prompt = "Review this exact diff.";
        let result = run_review_turn(
            &ctx,
            &store,
            &config,
            &log,
            prompt,
            "repo validation: cargo test -> exit 0",
        )
        .unwrap();

        assert_eq!(result.verdict.verdict, Verdict::Pass);
        assert_eq!(result.session_id, "sess-1");
        assert!(result.evidence.contains(&"cargo test".to_string()));
        assert!(result
            .evidence
            .contains(&"repo validation: cargo test -> exit 0".to_string()));
        assert_eq!(pi.prompts(), vec![prompt.to_string()]);
        let calls = pi.calls();
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].iter().any(|arg| arg == "--session"));
        let run = store.get_run(run_id).unwrap().unwrap();
        assert_eq!(run.phase, PHASE_REVIEW);
        assert_eq!(run.session_id.as_deref(), Some("sess-1"));
        assert!(fs::read_to_string(ctx.log_path(run_id))
            .unwrap()
            .contains("phase=review"));
    }

    #[test]
    fn run_review_turn_blocks_invalid_verdict_and_pass_without_evidence() {
        for (response, worker_verification, expected_log) in [
            ("not json", "", "invalid reviewer verdict"),
            (
                r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#,
                "",
                "pass verdict requires at least one command or check as evidence",
            ),
        ] {
            let (tmp, ctx, store, run_id) = open_state();
            let workdir = tmp.path().join("work");
            fs::create_dir_all(&workdir).unwrap();
            let log = RunLog::open(ctx.log_path(run_id)).unwrap();
            let pi = FakePi::new(response, &[]);
            let config = session_config(&pi.script, &workdir, run_id, None);
            let err = run_review_turn(&ctx, &store, &config, &log, "Review.", worker_verification)
                .unwrap_err();
            assert!(
                matches!(err, LumenError::Blocked(ref message) if message == INVALID_VERDICT_REASON),
                "{err:?}"
            );
            let run = store.get_run(run_id).unwrap().unwrap();
            assert_eq!(run.phase, PHASE_REVIEW);
            assert_eq!(run.session_id.as_deref(), Some("sess-1"));
            let log_text = fs::read_to_string(ctx.log_path(run_id)).unwrap();
            assert!(log_text.contains(expected_log), "{log_text}");
        }
    }

    #[test]
    fn fix_round_runs_fresh_structured_session_with_findings_and_scope() {
        let (tmp, ctx, store, run_id) = open_state();
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        ctx.ensure_run_dir(run_id).unwrap();
        let plan_path = ctx.plan_path(run_id);
        fs::write(&plan_path, "Plan content").unwrap();
        let log = RunLog::open(ctx.log_path(run_id)).unwrap();
        let pi = FakePi::new(r#"{"status":"done","summary":"fixed findings"}"#, &[]);
        let config = session_config(&pi.script, &workdir, run_id, Some("implementer-session"));
        let findings = vec![
            parser_finding("src/a.rs", 10, "missing check"),
            Finding {
                severity: Severity::Blocker,
                path: "src/b.rs".to_string(),
                line: 2,
                note: "unsafe flow".to_string(),
                fix: "Validate input.".to_string(),
            },
        ];
        let result = fix_round(
            &ctx,
            &store,
            &config,
            &log,
            &plan_path,
            &findings,
            &scope_fixture(),
        )
        .unwrap();

        assert_eq!(
            result,
            AgentResult::Done {
                summary: "fixed findings".to_string(),
                screenshots: Vec::new(),
            }
        );
        let run = store.get_run(run_id).unwrap().unwrap();
        assert_eq!(run.phase, PHASE_FIX);
        assert_eq!(run.session_id.as_deref(), Some("sess-1"));
        let calls = pi.calls();
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].iter().any(|arg| arg == "--session"));
        let prompts = pi.prompts();
        assert_eq!(prompts.len(), 1);
        let prompt = &prompts[0];
        for needle in [
            "src/a.rs",
            "missing check",
            "Fix it.",
            "src/b.rs",
            "unsafe flow",
            "Validate input.",
            "Scope report:",
            "\"changed_files\"",
            "\"src/a.rs\"",
            "\"severity\": \"blocker\"",
            "\"severity\": \"major\"",
            plan_path.display().to_string().as_str(),
            "{\"status\":\"blocked\"",
            "{\"status\":\"needs_split\"",
        ] {
            assert!(prompt.contains(needle), "fix prompt missing {needle}");
        }
        let log_text = fs::read_to_string(ctx.log_path(run_id)).unwrap();
        assert!(log_text.contains("phase=fix"));
    }

    #[test]
    fn finding_identity_normalizes_whitespace_and_case() {
        let first = parser_finding("  src/A.rs  ", 10, "  Bad   Thing\nHere\tNow ");
        let second = parser_finding("src/a.rs", 99, "bad thing here now");
        assert_eq!(
            normalize_finding_identity(&first),
            normalize_finding_identity(&second)
        );
        let different_path = parser_finding("src/other.rs", 10, "bad thing here now");
        assert_ne!(
            normalize_finding_identity(&first),
            normalize_finding_identity(&different_path)
        );
        let different_note = parser_finding("src/a.rs", 10, "different note");
        assert_ne!(
            normalize_finding_identity(&first),
            normalize_finding_identity(&different_note)
        );
    }

    #[test]
    fn repeated_finding_blocks_immediately_and_logs_both_occurrences() {
        let tmp = tempfile::tempdir().unwrap();
        let log_path = tmp.path().join("run.log");
        let log = RunLog::open(&log_path).unwrap();
        let mut tracker = ReviewRoundTracker::new(log.clone());
        let first = parser_finding(" src/A.rs ", 10, "  Bad   Thing\nHere ");
        tracker.begin_fix_round(&[first]).unwrap();
        assert_eq!(tracker.fix_rounds(), 1);

        let repeated = parser_finding("src/a.rs", 10, "bad thing here");
        let block = tracker.begin_fix_round(&[repeated]).unwrap_err();
        assert!(block.reason.contains("repeated"));
        assert_eq!(
            block.question.options,
            vec![
                "I will clarify or fix manually".to_string(),
                "Retry fix".to_string(),
                "Cancel".to_string()
            ]
        );
        assert_eq!(block.question.recommended, 0);
        assert!(block.repeated_finding.is_some());
        assert_eq!(tracker.fix_rounds(), 1);
        let log_text = fs::read_to_string(&log_path).unwrap();
        assert!(log_text.contains("repeated review finding"));
        assert!(log_text.contains("previous= src/A.rs :10"));
        assert!(log_text.contains("current=src/a.rs:10"));
    }

    #[test]
    fn three_fix_rounds_without_resolution_block_with_required_question() {
        let tmp = tempfile::tempdir().unwrap();
        let log_path = tmp.path().join("run.log");
        let log = RunLog::open(&log_path).unwrap();
        let mut tracker = ReviewRoundTracker::new(log);
        for round in 0..REVIEW_ROUNDS {
            let finding = parser_finding(
                &format!("src/f{round}.rs"),
                round as u64,
                &format!("finding {round}"),
            );
            tracker.begin_fix_round(&[finding]).unwrap();
            assert_eq!(tracker.fix_rounds(), round + 1);
        }
        let extra = parser_finding("src/final.rs", 1, "still broken");
        let block = tracker.begin_fix_round(&[extra]).unwrap_err();
        assert_eq!(block.reason, "review findings remain after 3 fix rounds");
        assert_eq!(
            block.question.summary,
            "Review still finds issues after 3 fix rounds. Should I continue or take over?"
        );
        assert_eq!(
            block.question.options,
            vec![
                "Continue one more round".to_string(),
                "Take over manually".to_string(),
                "Cancel".to_string()
            ]
        );
        assert_eq!(block.question.recommended, 1);
        assert_eq!(tracker.fix_rounds(), REVIEW_ROUNDS);
        assert!(fs::read_to_string(&log_path).unwrap().contains("exhausted"));
    }

    #[test]
    fn bash_event_extraction_reads_tool_start_and_ignores_other_events() {
        assert_eq!(
            extract_bash_command(
                r#"{"type":"tool_execution_start","toolName":"bash","args":{"command":"cargo test"}}"#
            ),
            Some("cargo test".to_string())
        );
        assert_eq!(
            extract_bash_command(
                r#"{"type":"tool_start","tool":"Bash","arguments":{"command":" cargo fmt "}}"#
            ),
            Some("cargo fmt".to_string())
        );
        assert_eq!(
            extract_bash_command(
                r#"{"type":"tool_execution_start","toolName":"read","args":{"path":"a"}}"#
            ),
            None
        );
        assert_eq!(
            extract_bash_command(r#"{"type":"message_update","delta":"hi"}"#),
            None
        );
        assert_eq!(extract_bash_command("not json"), None);

        let collector = BashEvidenceCollector::new();
        let callback = collector.callback();
        callback(
            r#"{"type":"tool_execution_start","toolName":"bash","args":{"command":"cargo test"}}"#,
        );
        callback(
            r#"{"type":"tool_execution_start","toolName":"bash","args":{"command":"cargo test"}}"#,
        );
        callback(
            r#"{"type":"tool_execution_start","toolName":"bash","args":{"command":"cargo fmt --check"}}"#,
        );
        assert_eq!(
            collector.commands(),
            vec!["cargo test".to_string(), "cargo fmt --check".to_string()]
        );
        assert_eq!(
            combine_evidence(
                &collector.commands(),
                "repo validation: cargo test -> exit 0\n\ncargo fmt --check"
            ),
            vec![
                "repo validation: cargo test -> exit 0".to_string(),
                "cargo fmt --check".to_string(),
                "cargo test".to_string()
            ]
        );
    }

    #[test]
    fn run_review_turn_uses_config_resume_session_only_when_file_exists() {
        let (tmp, ctx, store, run_id) = open_state();
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let log = RunLog::open(ctx.log_path(run_id)).unwrap();
        let pi = FakePi::new(
            r#"{"verdict":"pass","summary":"Checked the change and tests pass.","findings":[],"question":null}"#,
            &["cargo test"],
        );
        let config = session_config(&pi.script, &workdir, run_id, Some("resume-me"));
        run_review_turn(&ctx, &store, &config, &log, "Review.", "cargo test").unwrap();
        let calls = pi.calls();
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].iter().any(|arg| arg == "--session"));

        let session_dir = ctx.session_dir(run_id);
        fs::create_dir_all(&session_dir).unwrap();
        let session_file = session_dir.join("s.jsonl");
        fs::write(&session_file, "{\"id\":\"resume-me\"}\n").unwrap();
        run_review_turn(&ctx, &store, &config, &log, "Review again.", "cargo test").unwrap();
        let calls = pi.calls();
        assert_eq!(calls.len(), 2);
        let pos = calls[1]
            .iter()
            .position(|arg| arg == "--session")
            .expect("--session on resume");
        assert_eq!(calls[1][pos + 1], session_file.display().to_string());
    }
}
