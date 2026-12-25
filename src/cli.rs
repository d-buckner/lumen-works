use std::env;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use lexopt::prelude::*;
use lexopt::Arg;
use serde::Serialize;
use serde_json::Value;

use crate::config::{is_active_phase, Ctx, PHASE_BLOCKED};
use crate::error::LumenError;
use crate::mcp;
use crate::run;
use crate::service::{
    self, AttachError, AttachStream, Client, DoctorReport, LogResult, RepoAddRequest, StatusFilter,
    StatusReport, Target,
};

const FOLLOW_POLL: Duration = Duration::from_secs(1);
const EXIT_CODES: &str =
    "Exit codes: 0 success, 1 runtime error, 2 usage error, 3 blocked or human action needed, 4 target not found or no active run";

struct CommandSpec {
    name: &'static str,
    description: &'static str,
    example: &'static str,
}

const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "repo add",
        description: "Add and onboard a repository for issue delivery.",
        example: "lumen repo add owner/name --validate './scripts/validate --tier pr'",
    },
    CommandSpec {
        name: "repo set",
        description: "Update a repository setting.",
        example: "lumen repo set owner/name max_concurrent 2",
    },
    CommandSpec {
        name: "config set",
        description: "Update a global runtime setting.",
        example: "lumen config set global_max_concurrent 2",
    },
    CommandSpec {
        name: "run",
        description: "Claim ready issues up to the concurrency limits and spawn one child per run.",
        example: "lumen run",
    },
    CommandSpec {
        name: "run-issue",
        description: "Run one claimed issue in the current process (internal child entry point).",
        example: "lumen run-issue 1",
    },
    CommandSpec {
        name: "status",
        description: "Show limits, repositories, ready queue, and active runs.",
        example: "lumen status",
    },
    CommandSpec {
        name: "attach",
        description: "Attach to a live agent session to observe and steer it.",
        example: "lumen attach 12",
    },
    CommandSpec {
        name: "nudge",
        description: "Send one steering message to a live session.",
        example: "lumen nudge 12 'use the existing helper'",
    },
    CommandSpec {
        name: "logs",
        description: "Show the local run log tail, including recent agent events.",
        example: "lumen logs 12",
    },
    CommandSpec {
        name: "retry",
        description: "Expire the lease now so the next tick resumes the run.",
        example: "lumen retry 12",
    },
    CommandSpec {
        name: "cancel",
        description: "Stop a run, clean its worktree, and remove the working label.",
        example: "lumen cancel 12",
    },
    CommandSpec {
        name: "doctor",
        description: "Verify gh, git, the agent binary, state directory, labels, and locks.",
        example: "lumen doctor",
    },
    CommandSpec {
        name: "migrate",
        description: "Apply idempotent label migrations to managed repositories.",
        example: "lumen migrate",
    },
    CommandSpec {
        name: "mcp",
        description: "Run the MCP server on stdio.",
        example: "lumen mcp",
    },
];

pub fn run() -> i32 {
    let ctx = Ctx::from_env();
    let stdout_is_terminal = io::stdout().is_terminal();
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    match dispatch(&ctx, args, stdout_is_terminal) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{}", one_line(&err.message()));
            err.exit_code()
        }
    }
}

fn one_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn print_top_help() {
    println!("lumen: local worker that turns ready GitHub issues into reviewed, merged PRs");
    println!();
    println!("Usage:");
    println!("  lumen <command> [options]");
    println!();
    println!("Commands:");
    let width = COMMANDS
        .iter()
        .map(|spec| spec.name.len())
        .max()
        .unwrap_or(0);
    for spec in COMMANDS {
        println!("  {:<width$}  {}", spec.name, spec.example);
    }
    println!();
    println!("{EXIT_CODES}");
}

fn command_spec(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|spec| spec.name == name)
}

fn print_command_help(name: &str) {
    let Some(spec) = command_spec(name) else {
        print_top_help();
        return;
    };
    println!("lumen {}: {}", spec.name, spec.description);
    println!();
    println!("Example:");
    println!("  {}", spec.example);
    println!();
    println!("{EXIT_CODES}");
}

fn print_repo_help() {
    println!("lumen repo: manage repositories");
    println!();
    println!("Commands:");
    println!("  repo add  lumen repo add owner/name --validate './scripts/validate --tier pr'");
    println!("  repo set  lumen repo set owner/name max_concurrent 2");
    println!("            lumen repo set owner/name gh_config_dir /home/user/.config/gh-repo");
    println!();
    println!("Example:");
    println!("  lumen repo set owner/name max_concurrent 2");
    println!();
    println!("{EXIT_CODES}");
}

fn print_config_help() {
    println!("lumen config: manage global runtime settings");
    println!();
    println!("Commands:");
    println!("  config set  lumen config set global_max_concurrent 2");
    println!();
    println!("Example:");
    println!("  lumen config set global_max_concurrent 2");
    println!();
    println!("{EXIT_CODES}");
}

fn map_lexopt(err: lexopt::Error, cmd: &str) -> LumenError {
    let detail = match err {
        lexopt::Error::UnexpectedOption(option) => format!("unknown option '{option}'"),
        lexopt::Error::MissingValue {
            option: Some(option),
        } => format!("option '{option}' requires a value"),
        lexopt::Error::MissingValue { option: None } => "missing argument".to_string(),
        lexopt::Error::UnexpectedArgument(value) => {
            format!("unexpected argument '{}'", value.to_string_lossy())
        }
        lexopt::Error::UnexpectedValue { option, .. } => {
            format!("option '{option}' does not take a value")
        }
        lexopt::Error::NonUnicodeValue(_) => "argument is not valid UTF-8".to_string(),
        lexopt::Error::ParsingFailed { value, .. } => format!("invalid value '{value}'"),
        lexopt::Error::Custom(err) => err.to_string(),
    };
    LumenError::Usage(format!("{detail}; run 'lumen {cmd} --help'"))
}

fn next_arg<'a>(parser: &'a mut lexopt::Parser, cmd: &str) -> Result<Option<Arg<'a>>, LumenError> {
    parser.next().map_err(|err| map_lexopt(err, cmd))
}

fn option_value(
    parser: &mut lexopt::Parser,
    option: &str,
    cmd: &str,
) -> Result<String, LumenError> {
    let value = parser.value().map_err(|err| map_lexopt(err, cmd))?;
    value.string().map_err(|_| {
        LumenError::Usage(format!(
            "value for '--{option}' is not valid UTF-8; run 'lumen {cmd} --help'"
        ))
    })
}

fn positional_value(value: OsString, cmd: &str) -> Result<String, LumenError> {
    value.string().map_err(|_| {
        LumenError::Usage(format!(
            "argument is not valid UTF-8; run 'lumen {cmd} --help'"
        ))
    })
}

fn unexpected_arg(arg: Arg<'_>, cmd: &str) -> LumenError {
    map_lexopt(arg.unexpected(), cmd)
}

fn parse_positive(value: &str, name: &str, cmd: &str) -> Result<i64, LumenError> {
    match value.parse::<i64>() {
        Ok(number) if number > 0 => Ok(number),
        _ => Err(LumenError::Usage(format!(
            "{name} must be a positive integer; run 'lumen {cmd} --help'"
        ))),
    }
}

fn missing_arg(what: &str, cmd: &str) -> LumenError {
    LumenError::Usage(format!("missing {what}; run 'lumen {cmd} --help'"))
}

fn print_json<T: Serialize>(value: &T) -> Result<(), LumenError> {
    let line = serde_json::to_string(value)
        .map_err(|err| LumenError::Runtime(format!("could not encode output as JSON: {err}")))?;
    println!("{line}");
    Ok(())
}

fn dispatch(ctx: &Ctx, args: Vec<OsString>, stdout_is_terminal: bool) -> Result<i32, LumenError> {
    let mut parser = lexopt::Parser::from_args(args);
    let mut no_color = false;
    let command = loop {
        match next_arg(&mut parser, "help")? {
            Some(Long("no-color")) => no_color = true,
            Some(Long("help")) | Some(Short('h')) => {
                print_top_help();
                return Ok(0);
            }
            Some(Value(value)) => break positional_value(value, "help")?,
            Some(other) => return Err(unexpected_arg(other, "help")),
            None => {
                return Err(LumenError::Usage(
                    "no command given; run 'lumen --help'".to_string(),
                ))
            }
        }
    };
    match command.as_str() {
        "repo" => cmd_repo(ctx, &mut parser, no_color),
        "config" => cmd_config(ctx, &mut parser, no_color),
        "run" => cmd_run(ctx, &mut parser),
        "run-issue" => cmd_run_issue(ctx, &mut parser),
        "status" => cmd_status(ctx, &mut parser, no_color, stdout_is_terminal),
        "attach" => cmd_attach(ctx, &mut parser),
        "nudge" => cmd_nudge(ctx, &mut parser),
        "logs" => cmd_logs(ctx, &mut parser),
        "retry" => cmd_retry(ctx, &mut parser),
        "cancel" => cmd_cancel(ctx, &mut parser),
        "doctor" => cmd_doctor(ctx, &mut parser, no_color, stdout_is_terminal),
        "migrate" => cmd_migrate(ctx, &mut parser),
        "mcp" => cmd_mcp(ctx, &mut parser),
        other => Err(LumenError::Usage(format!(
            "unknown command '{other}'; run 'lumen --help'"
        ))),
    }
}

fn cmd_repo(ctx: &Ctx, parser: &mut lexopt::Parser, mut no_color: bool) -> Result<i32, LumenError> {
    let sub = loop {
        match next_arg(parser, "repo")? {
            Some(Long("no-color")) => no_color = true,
            Some(Long("help")) | Some(Short('h')) => {
                print_repo_help();
                return Ok(0);
            }
            Some(Value(value)) => break positional_value(value, "repo")?,
            Some(other) => return Err(unexpected_arg(other, "repo")),
            None => return Err(missing_arg("repo subcommand", "repo")),
        }
    };
    match sub.as_str() {
        "add" => cmd_repo_add(ctx, parser, no_color),
        "set" => cmd_repo_set(ctx, parser, no_color),
        other => Err(LumenError::Usage(format!(
            "unknown repo subcommand '{other}'; run 'lumen repo --help'"
        ))),
    }
}

fn cmd_config(
    ctx: &Ctx,
    parser: &mut lexopt::Parser,
    mut no_color: bool,
) -> Result<i32, LumenError> {
    let sub = loop {
        match next_arg(parser, "config")? {
            Some(Long("no-color")) => no_color = true,
            Some(Long("help")) | Some(Short('h')) => {
                print_config_help();
                return Ok(0);
            }
            Some(Value(value)) => break positional_value(value, "config")?,
            Some(other) => return Err(unexpected_arg(other, "config")),
            None => return Err(missing_arg("config subcommand", "config")),
        }
    };
    match sub.as_str() {
        "set" => cmd_config_set(ctx, parser, no_color),
        other => Err(LumenError::Usage(format!(
            "unknown config subcommand '{other}'; run 'lumen config --help'"
        ))),
    }
}

fn cmd_repo_add(
    ctx: &Ctx,
    parser: &mut lexopt::Parser,
    _no_color: bool,
) -> Result<i32, LumenError> {
    let cmd = "repo add";
    let mut json = false;
    let mut positionals = Vec::new();
    let mut validate_command = None;
    let mut base_branch = None;
    let mut ready_label = None;
    let mut max_concurrent = None;
    let mut max_auto_diff_lines = None;
    let mut pr_body_check = None;
    let mut base_push_checks = Vec::new();
    let mut high_risk_paths = Vec::new();
    let mut agent_command = None;
    let mut gh_config_dir = None;
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(Long("json")) => json = true,
            Some(Long("validate")) => {
                validate_command = Some(option_value(parser, "validate", cmd)?)
            }
            Some(Long("base")) => base_branch = Some(option_value(parser, "base", cmd)?),
            Some(Long("ready-label")) => {
                ready_label = Some(option_value(parser, "ready-label", cmd)?)
            }
            Some(Long("max-concurrent")) => {
                let value = option_value(parser, "max-concurrent", cmd)?;
                max_concurrent = Some(parse_positive(&value, "max_concurrent", cmd)?);
            }
            Some(Long("max-auto-diff-lines")) => {
                let value = option_value(parser, "max-auto-diff-lines", cmd)?;
                max_auto_diff_lines = Some(parse_positive(&value, "max_auto_diff_lines", cmd)?);
            }
            Some(Long("pr-body-check")) => {
                pr_body_check = Some(option_value(parser, "pr-body-check", cmd)?)
            }
            Some(Long("base-push-check")) => {
                base_push_checks.push(option_value(parser, "base-push-check", cmd)?)
            }
            Some(Long("high-risk-path")) => {
                high_risk_paths.push(option_value(parser, "high-risk-path", cmd)?)
            }
            Some(Long("agent-command")) => {
                agent_command = Some(option_value(parser, "agent-command", cmd)?)
            }
            Some(Long("gh-config-dir")) => {
                gh_config_dir = Some(option_value(parser, "gh-config-dir", cmd)?)
            }
            Some(Value(value)) => positionals.push(positional_value(value, cmd)?),
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    if positionals.is_empty() {
        return Err(missing_arg("repository argument", cmd));
    }
    if positionals.len() > 1 {
        return Err(LumenError::Usage(format!(
            "unexpected argument '{}'; run 'lumen {cmd} --help'",
            positionals[1]
        )));
    }
    let validate_command = validate_command.ok_or_else(|| {
        LumenError::Usage(format!(
            "missing required option '--validate'; run 'lumen {cmd} --help'"
        ))
    })?;
    let request = RepoAddRequest {
        name: positionals.remove(0),
        validate_command,
        base_branch,
        ready_label,
        max_concurrent,
        max_auto_diff_lines,
        pr_body_check,
        base_push_checks,
        high_risk_paths,
        agent_command,
        gh_config_dir,
    };
    let summary = service::repo_add(ctx, request)?;
    if json {
        print_json(&summary)?;
    } else {
        println!("repository {}", summary.name);
        println!("  base branch: {}", summary.base_branch);
        println!(
            "  labels created: {}",
            list_or_none(&summary.labels_created)
        );
        println!(
            "  labels present: {}",
            list_or_none(&summary.labels_present)
        );
        println!("  clone path: {}", summary.clone_path.display());
        if let Some(dir) = &summary.gh_config_dir {
            println!("  gh config dir: {dir}");
        }
        if let Some(note) = &summary.issue_template_note {
            println!("  issue template: {note}");
        }
    }
    Ok(0)
}

fn list_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "-".to_string()
    } else {
        items.join(", ")
    }
}

fn cmd_repo_set(
    ctx: &Ctx,
    parser: &mut lexopt::Parser,
    _no_color: bool,
) -> Result<i32, LumenError> {
    let cmd = "repo set";
    let mut json = false;
    let mut positionals = Vec::new();
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(Long("json")) => json = true,
            Some(Value(value)) => positionals.push(positional_value(value, cmd)?),
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    if positionals.len() < 3 {
        return Err(missing_arg("repo set arguments", cmd));
    }
    if positionals.len() > 3 {
        return Err(LumenError::Usage(format!(
            "unexpected argument '{}'; run 'lumen {cmd} --help'",
            positionals[3]
        )));
    }
    let repo = positionals.remove(0);
    let key = positionals.remove(0);
    let value = positionals.remove(0);
    let summary = match key.as_str() {
        "max_concurrent" => {
            let max_concurrent = parse_positive(&value, "max_concurrent", cmd)?;
            service::repo_set_max_concurrent(ctx, &repo, max_concurrent, Client::Cli)?
        }
        "gh_config_dir" => {
            service::repo_set_gh_config_dir(ctx, &repo, &value, Client::Cli)?
        }
        other => {
            return Err(LumenError::Usage(format!(
                "unknown repo setting '{other}'; supported settings are max_concurrent and gh_config_dir; run 'lumen {cmd} --help'"
            )))
        }
    };
    if json {
        print_json(&summary)?;
    } else if key == "gh_config_dir" {
        println!(
            "repository {} gh_config_dir set to {}",
            summary.name,
            summary.gh_config_dir.as_deref().unwrap_or("-")
        );
    } else {
        println!(
            "repository {} max_concurrent set to {}",
            summary.name, summary.max_concurrent
        );
    }
    Ok(0)
}

fn cmd_config_set(
    ctx: &Ctx,
    parser: &mut lexopt::Parser,
    _no_color: bool,
) -> Result<i32, LumenError> {
    let cmd = "config set";
    let mut json = false;
    let mut positionals = Vec::new();
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(Long("json")) => json = true,
            Some(Value(value)) => positionals.push(positional_value(value, cmd)?),
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    if positionals.len() < 2 {
        return Err(missing_arg("config set arguments", cmd));
    }
    if positionals.len() > 2 {
        return Err(LumenError::Usage(format!(
            "unexpected argument '{}'; run 'lumen {cmd} --help'",
            positionals[2]
        )));
    }
    let key = positionals.remove(0);
    let value = positionals.remove(0);
    let result = service::config_set(ctx, &key, &value, Client::Cli)?;
    if json {
        print_json(&result)?;
    } else {
        println!("config {} set to {}", result.key, result.value);
    }
    Ok(0)
}

fn cmd_run(ctx: &Ctx, parser: &mut lexopt::Parser) -> Result<i32, LumenError> {
    let cmd = "run";
    let mut json = false;
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(Long("json")) => json = true,
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    let report = service::claim_and_spawn(ctx)?;
    if json {
        print_json(&report)?;
    } else {
        print!("{}", format_tick_report(&report));
    }
    Ok(0)
}

fn format_tick_report(report: &crate::queue::TickReport) -> String {
    let mut lines = Vec::new();
    for run in &report.claimed {
        lines.push(format!(
            "claimed run {}: {} issue {} ({})",
            run.run_id, run.repo, run.issue, run.branch
        ));
    }
    for run in &report.resumed {
        lines.push(format!(
            "resumed run {}: {} issue {} ({})",
            run.run_id, run.repo, run.issue, run.branch
        ));
    }
    if lines.is_empty() {
        lines.push("no runs claimed or resumed".to_string());
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

fn cmd_run_issue(ctx: &Ctx, parser: &mut lexopt::Parser) -> Result<i32, LumenError> {
    let cmd = "run-issue";
    let mut json = false;
    let mut positionals = Vec::new();
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(Long("json")) => json = true,
            Some(Value(value)) => positionals.push(positional_value(value, cmd)?),
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    let _ = json;
    if positionals.is_empty() {
        return Err(missing_arg("run id argument", cmd));
    }
    if positionals.len() > 1 {
        return Err(LumenError::Usage(format!(
            "unexpected argument '{}'; run 'lumen {cmd} --help'",
            positionals[1]
        )));
    }
    let run_id = parse_positive(&positionals[0], "run id", cmd)?;
    run::run_issue(ctx, run_id)?;
    Ok(0)
}

fn cmd_status(
    ctx: &Ctx,
    parser: &mut lexopt::Parser,
    mut no_color: bool,
    stdout_is_terminal: bool,
) -> Result<i32, LumenError> {
    let cmd = "status";
    let mut json = false;
    let mut repo = None;
    let mut issue = None;
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => no_color = true,
            Some(Long("json")) => json = true,
            Some(Long("repo")) => repo = Some(option_value(parser, "repo", cmd)?),
            Some(Long("issue")) => {
                let value = option_value(parser, "issue", cmd)?;
                issue = Some(parse_positive(&value, "issue number", cmd)?);
            }
            Some(Value(value)) => {
                return Err(unexpected_arg(Value(value), cmd));
            }
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    let report = service::status(ctx, StatusFilter { repo, issue })?;
    if json {
        print_json(&report)?;
    } else {
        let color = Color::resolve(no_color, stdout_is_terminal);
        print!("{}", format_status(&report, color));
    }
    let blocked = report.runs.iter().any(|run| run.phase == PHASE_BLOCKED);
    Ok(if blocked { 3 } else { 0 })
}

#[derive(Clone, Copy)]
struct Color {
    enabled: bool,
}

fn color_enabled(
    no_color_flag: bool,
    no_color_env: Option<&str>,
    stdout_is_terminal: bool,
) -> bool {
    stdout_is_terminal
        && !no_color_flag
        && !matches!(no_color_env, Some(value) if !value.is_empty())
}

impl Color {
    fn resolve(no_color_flag: bool, stdout_is_terminal: bool) -> Self {
        let env_value = env::var("NO_COLOR").ok();
        Self {
            enabled: color_enabled(no_color_flag, env_value.as_deref(), stdout_is_terminal),
        }
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn bold(&self, text: &str) -> String {
        self.paint("1", text)
    }

    fn green(&self, text: &str) -> String {
        self.paint("32", text)
    }

    fn red(&self, text: &str) -> String {
        self.paint("31", text)
    }

    fn yellow(&self, text: &str) -> String {
        self.paint("33", text)
    }
}

fn width_of(header: &str, values: impl Iterator<Item = usize>) -> usize {
    values.fold(header.chars().count(), |widest, len| widest.max(len))
}

fn format_age(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86400 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}d", seconds / 86400)
    }
}

fn format_status(report: &StatusReport, color: Color) -> String {
    let mut out = String::new();
    if let Some(reason) = &report.paused {
        let banner = if reason.trim().is_empty() {
            "paused".to_string()
        } else {
            format!("paused: {reason}")
        };
        out.push_str(&color.yellow(&banner));
        out.push_str("\n\n");
    }

    out.push_str(&color.bold("Limits"));
    out.push('\n');
    out.push_str(&format!(
        "  global concurrency: {}/{} active, {} free\n\n",
        report.limits.global_active,
        report.limits.global_max_concurrent,
        report.limits.remaining_slots
    ));

    out.push_str(&color.bold("Repositories"));
    out.push('\n');
    if report.repos.is_empty() {
        out.push_str("  (none)\n");
    } else {
        let repo_width = width_of(
            "REPO",
            report.repos.iter().map(|repo| repo.name.chars().count()),
        );
        let base_width = width_of(
            "BASE",
            report
                .repos
                .iter()
                .map(|repo| repo.base_branch.chars().count()),
        );
        let ready_width = width_of(
            "READY",
            report
                .repos
                .iter()
                .map(|repo| repo.ready_label.chars().count()),
        );
        let slots: Vec<String> = report
            .repos
            .iter()
            .map(|repo| format!("{}/{}", repo.active_run_count, repo.max_concurrent))
            .collect();
        let slots_width = width_of("SLOTS", slots.iter().map(|slot| slot.chars().count()));
        out.push_str(&format!(
            "  {:<repo_width$}  {:<base_width$}  {:<ready_width$}  {:>slots_width$}\n",
            "REPO", "BASE", "READY", "SLOTS"
        ));
        for (repo, slot) in report.repos.iter().zip(slots.iter()) {
            out.push_str(&format!(
                "  {:<repo_width$}  {:<base_width$}  {:<ready_width$}  {:>slots_width$}\n",
                repo.name, repo.base_branch, repo.ready_label, slot
            ));
        }
    }
    out.push('\n');

    out.push_str(&color.bold("Queue"));
    out.push('\n');
    if report.queue.is_empty() {
        out.push_str("  (none)\n");
    } else {
        let repo_width = width_of(
            "REPO",
            report.queue.iter().map(|item| item.repo.chars().count()),
        );
        let issue_width = width_of(
            "ISSUE",
            report.queue.iter().map(|item| item.issue.to_string().len()),
        );
        let created_width = width_of(
            "CREATED",
            report
                .queue
                .iter()
                .map(|item| item.created_at.chars().count()),
        );
        out.push_str(&format!(
            "  {:<repo_width$}  {:>issue_width$}  {:<created_width$}  TITLE\n",
            "REPO", "ISSUE", "CREATED"
        ));
        for item in &report.queue {
            out.push_str(&format!(
                "  {:<repo_width$}  {:>issue_width$}  {:<created_width$}  {}\n",
                item.repo, item.issue, item.created_at, item.title
            ));
        }
    }
    out.push('\n');

    out.push_str(&color.bold("Runs"));
    out.push('\n');
    if report.runs.is_empty() {
        out.push_str("  (none)\n");
    } else {
        struct Row {
            repo: String,
            issue: String,
            phase: String,
            pr: String,
            age: String,
            lease: String,
            branch: String,
            reason: String,
        }
        let rows: Vec<Row> = report
            .runs
            .iter()
            .map(|run| {
                let pr = run
                    .pr_number
                    .map(|number| format!("#{number}"))
                    .unwrap_or_else(|| "-".to_string());
                let lease = if is_active_phase(&run.phase) {
                    if run.lease_expired {
                        "expired"
                    } else {
                        "live"
                    }
                } else {
                    "-"
                };
                Row {
                    repo: run.repo.clone(),
                    issue: run.issue.to_string(),
                    phase: run.phase.clone(),
                    pr,
                    age: format_age(run.age_seconds),
                    lease: lease.to_string(),
                    branch: run.branch.clone(),
                    reason: run
                        .blocked_reason
                        .clone()
                        .unwrap_or_else(|| "-".to_string()),
                }
            })
            .collect();
        let repo_width = width_of("REPO", rows.iter().map(|row| row.repo.chars().count()));
        let issue_width = width_of("ISSUE", rows.iter().map(|row| row.issue.len()));
        let phase_width = width_of("PHASE", rows.iter().map(|row| row.phase.chars().count()));
        let pr_width = width_of("PR", rows.iter().map(|row| row.pr.chars().count()));
        let age_width = width_of("AGE", rows.iter().map(|row| row.age.chars().count()));
        let lease_width = width_of("LEASE", rows.iter().map(|row| row.lease.chars().count()));
        let branch_width = width_of("BRANCH", rows.iter().map(|row| row.branch.chars().count()));
        out.push_str(&format!(
            "  {:<repo_width$}  {:>issue_width$}  {:<phase_width$}  {:>pr_width$}  {:>age_width$}  {:<lease_width$}  {:<branch_width$}  REASON\n",
            "REPO", "ISSUE", "PHASE", "PR", "AGE", "LEASE", "BRANCH"
        ));
        for row in &rows {
            out.push_str(&format!(
                "  {:<repo_width$}  {:>issue_width$}  {:<phase_width$}  {:>pr_width$}  {:>age_width$}  {:<lease_width$}  {:<branch_width$}  {}\n",
                row.repo, row.issue, row.phase, row.pr, row.age, row.lease, row.branch, row.reason
            ));
        }
    }
    out
}

fn cmd_attach(ctx: &Ctx, parser: &mut lexopt::Parser) -> Result<i32, LumenError> {
    let cmd = "attach";
    let mut positionals = Vec::new();
    let mut repo = None;
    let mut read_only = false;
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(Long("read-only")) => read_only = true,
            Some(Long("repo")) => repo = Some(option_value(parser, "repo", cmd)?),
            Some(Long("json")) => {
                return Err(LumenError::Usage(format!(
                    "attach is a stream and does not support --json; run 'lumen {cmd} --help'"
                )))
            }
            Some(Value(value)) => positionals.push(positional_value(value, cmd)?),
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    if positionals.is_empty() {
        return Err(missing_arg("issue argument", cmd));
    }
    if positionals.len() > 1 {
        return Err(LumenError::Usage(format!(
            "unexpected argument '{}'; run 'lumen {cmd} --help'",
            positionals[1]
        )));
    }
    let issue = parse_positive(&positionals[0], "issue number", cmd)?;
    let target = Target { issue, repo };
    let attached = match service::attach(ctx, &target, read_only) {
        Ok(attached) => attached,
        Err(AttachError::NotLive(info)) => {
            for line in &info.log_tail {
                println!("{line}");
            }
            eprintln!("run is not live; use 'lumen logs {issue}'");
            return Ok(4);
        }
        Err(AttachError::Service(err)) => return Err(err),
    };
    let mut out = io::stdout();
    let mut err = io::stderr();
    if read_only {
        run_attach(
            attached,
            true,
            false,
            Box::new(io::empty()),
            &mut out,
            &mut err,
        )
    } else {
        let terminal = io::stdin().is_terminal();
        run_attach(
            attached,
            false,
            terminal,
            Box::new(io::stdin()),
            &mut out,
            &mut err,
        )
    }
}

fn run_attach(
    attached: AttachStream,
    read_only: bool,
    terminal: bool,
    input: Box<dyn Read + Send>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, LumenError> {
    if read_only {
        let _ = writeln!(err, "read-only attach: input is disabled");
        let _ = err.flush();
        return stream_events(attached.stream, true, None, out, err);
    }
    let mut writer = attached
        .try_clone_stream()
        .map_err(|err| LumenError::Runtime(format!("could not clone attach socket: {err}")))?;
    let detached = Arc::new(AtomicBool::new(false));
    let detached_flag = Arc::clone(&detached);
    let guard = if terminal {
        Some(SttyGuard::enter()?)
    } else {
        None
    };
    let handle = thread::spawn(move || {
        if terminal {
            read_terminal_input(&mut writer, input);
        } else {
            read_line_input(&mut writer, input);
        }
        detached_flag.store(true, Ordering::SeqCst);
        let _ = writer.shutdown(Shutdown::Both);
    });
    let result = stream_events(attached.stream, false, Some(detached), out, err);
    drop(handle);
    drop(guard);
    result
}

fn stream_events(
    stream: UnixStream,
    read_only: bool,
    detached: Option<Arc<AtomicBool>>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, LumenError> {
    let mut reader = BufReader::new(stream);
    let mut renderer = AttachRenderer::default();
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let read = reader.read_until(b'\n', &mut raw);
        let finished = match &read {
            Ok(0) => true,
            Ok(_) => false,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                true
            }
            Err(_) => false,
        };
        if finished {
            if !read_only {
                let was_detached = detached
                    .as_ref()
                    .map(|flag| flag.load(Ordering::SeqCst))
                    .unwrap_or(false);
                if !was_detached {
                    let _ = writeln!(err, "session closed");
                    let _ = err.flush();
                }
            }
            let _ = out.flush();
            return Ok(0);
        }
        if let Err(err) = &read {
            return Err(LumenError::Runtime(format!(
                "could not read attach socket: {err}"
            )));
        }
        let text = String::from_utf8_lossy(&raw);
        let line = text.trim_end_matches(['\n', '\r']);
        if let Some(rendered) = renderer.handle(line) {
            let _ = writeln!(out, "{rendered}");
            let _ = out.flush();
        }
    }
}

fn read_line_input(writer: &mut UnixStream, input: Box<dyn Read + Send>) {
    let mut reader = BufReader::new(input);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let text = line.trim_end_matches(['\n', '\r']);
                if !text.trim().is_empty() && send_steer_record(writer, text).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn read_terminal_input(writer: &mut UnixStream, mut input: Box<dyn Read + Send>) {
    let mut buffer = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match input.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                let value = byte[0];
                if value == 0x1D {
                    break;
                }
                if value == b'\n' || value == b'\r' {
                    let text = String::from_utf8_lossy(&buffer).into_owned();
                    buffer.clear();
                    if !text.trim().is_empty() && send_steer_record(writer, &text).is_err() {
                        break;
                    }
                } else if value == 0x7F || value == 0x08 {
                    buffer.pop();
                } else if value >= 0x20 {
                    buffer.push(value);
                }
            }
            Err(_) => break,
        }
    }
}

#[derive(Serialize)]
struct SteerRecord<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    message: &'a str,
}

fn send_steer_record(writer: &mut UnixStream, text: &str) -> io::Result<()> {
    let line = serde_json::to_string(&SteerRecord {
        kind: "steer",
        message: text,
    })
    .map_err(io::Error::other)?;
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

struct SttyGuard {
    saved: Option<String>,
}

impl SttyGuard {
    fn enter() -> Result<Self, LumenError> {
        let saved = run_stty(&["-g"])?;
        let saved = saved.trim().to_string();
        if saved.is_empty() {
            return Err(LumenError::Runtime(
                "could not read terminal settings with 'stty -g'".to_string(),
            ));
        }
        if let Err(err) = run_stty(&["-icanon", "min", "1", "time", "0"]) {
            let _ = run_stty(&[saved.as_str()]);
            return Err(err);
        }
        Ok(Self { saved: Some(saved) })
    }

    fn restore(&mut self) {
        if let Some(saved) = self.saved.take() {
            let _ = run_stty(&[saved.as_str()]);
        }
    }
}

impl Drop for SttyGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

fn run_stty(args: &[&str]) -> Result<String, LumenError> {
    let output = Command::new("stty")
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| LumenError::Runtime(format!("could not run 'stty': {err}")))?;
    if !output.status.success() {
        let detail = one_line(&String::from_utf8_lossy(&output.stderr));
        let command = args.join(" ");
        return Err(LumenError::Runtime(format!(
            "could not configure terminal with 'stty {command}': {detail}"
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[derive(Default)]
struct AttachRenderer {
    assistant: String,
}

impl AttachRenderer {
    fn handle(&mut self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(_) => return Some(trimmed.to_string()),
        };
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "tool_execution_start" | "tool_start" => Some(render_tool_event(&value)),
            "message_update" => {
                if let Some(delta) = extract_delta(&value) {
                    self.assistant.push_str(&delta);
                }
                None
            }
            "message_end"
            | "message_complete"
            | "assistant_message"
            | "assistant_message_end"
            | "assistant"
            | "assistant_text" => {
                let final_text = extract_assistant_text(&value);
                let text = match final_text {
                    Some(text) if !text.trim().is_empty() => {
                        self.assistant.clear();
                        text
                    }
                    _ => {
                        let pending = std::mem::take(&mut self.assistant);
                        if pending.trim().is_empty() {
                            return None;
                        }
                        pending
                    }
                };
                let rendered = text
                    .lines()
                    .map(str::trim_end)
                    .filter(|line| !line.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                if rendered.is_empty() {
                    None
                } else {
                    Some(rendered)
                }
            }
            "agent_settled" | "agent_end" => {
                let pending = std::mem::take(&mut self.assistant);
                let trimmed = pending.trim_end();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            _ => None,
        }
    }
}

fn extract_delta(value: &Value) -> Option<String> {
    let candidates = [
        value.get("delta"),
        value.get("text"),
        value
            .get("assistantMessageEvent")
            .and_then(|event| event.get("delta")),
        value.get("data").and_then(|data| data.get("delta")),
        value
            .get("data")
            .and_then(|data| data.get("assistantMessageEvent"))
            .and_then(|event| event.get("delta")),
    ];
    candidates
        .into_iter()
        .flatten()
        .find_map(Value::as_str)
        .map(ToString::to_string)
}

fn extract_assistant_text(value: &Value) -> Option<String> {
    let message = value
        .get("message")
        .or_else(|| value.get("data").and_then(|data| data.get("message")))
        .unwrap_or(value);
    match message {
        Value::String(text) => Some(text.clone()),
        Value::Object(object) => {
            if let Some(role) = object.get("role").and_then(Value::as_str) {
                if role != "assistant" {
                    return None;
                }
            }
            match object.get("content") {
                Some(Value::String(text)) => Some(text.clone()),
                Some(Value::Array(items)) => {
                    let parts: Vec<String> = items
                        .iter()
                        .filter_map(|item| match item {
                            Value::String(text) => Some(text.clone()),
                            Value::Object(block) => {
                                let kind = block.get("type").and_then(Value::as_str);
                                if kind.is_none()
                                    || matches!(kind, Some("text") | Some("output_text"))
                                {
                                    block
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .map(ToString::to_string)
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        })
                        .collect();
                    if parts.is_empty() {
                        None
                    } else {
                        Some(parts.join(""))
                    }
                }
                _ => object
                    .get("text")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
            }
        }
        _ => None,
    }
}

fn render_tool_event(value: &Value) -> String {
    let payload = value
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(value);
    let tool = value
        .get("toolName")
        .or_else(|| value.get("tool"))
        .or_else(|| payload.get("toolName"))
        .or_else(|| payload.get("tool"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let args = value
        .get("args")
        .or_else(|| value.get("arguments"))
        .or_else(|| payload.get("args"))
        .or_else(|| payload.get("arguments"))
        .cloned()
        .unwrap_or(Value::Null);
    let detail = if tool == "bash" {
        args.get("command")
            .and_then(Value::as_str)
            .map(shorten_text)
            .unwrap_or_else(|| short_args(&args))
    } else {
        short_args(&args)
    };
    format!("tool {tool}: {detail}")
}

fn short_args(args: &Value) -> String {
    let text = match args {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    };
    shorten_text(&text)
}

fn shorten_text(text: &str) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= 120 {
        compact
    } else {
        let mut shortened: String = compact.chars().take(117).collect();
        shortened.push_str("...");
        shortened
    }
}

fn cmd_nudge(ctx: &Ctx, parser: &mut lexopt::Parser) -> Result<i32, LumenError> {
    let cmd = "nudge";
    let mut json = false;
    let mut repo = None;
    let mut positionals = Vec::new();
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(Long("json")) => json = true,
            Some(Long("repo")) => repo = Some(option_value(parser, "repo", cmd)?),
            Some(Value(value)) => positionals.push(positional_value(value, cmd)?),
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    if positionals.len() < 2 {
        return Err(missing_arg("issue and text arguments", cmd));
    }
    let issue = parse_positive(&positionals[0], "issue number", cmd)?;
    let text = positionals[1..].join(" ");
    if text.trim().is_empty() {
        return Err(LumenError::Usage(format!(
            "nudge text must not be empty; run 'lumen {cmd} --help'"
        )));
    }
    let result = service::nudge(ctx, &Target { issue, repo }, &text, Client::Cli)?;
    if json {
        print_json(&result)?;
    } else {
        println!(
            "nudged issue {} in {} (run {}, {}, delivered: {})",
            result.issue, result.repo, result.run_id, result.phase, result.delivered
        );
    }
    Ok(0)
}

fn cmd_logs(ctx: &Ctx, parser: &mut lexopt::Parser) -> Result<i32, LumenError> {
    let cmd = "logs";
    let mut json = false;
    let mut follow = false;
    let mut repo = None;
    let mut lines = service::DEFAULT_LOG_LINES;
    let mut positionals = Vec::new();
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(Long("json")) => json = true,
            Some(Long("follow")) => follow = true,
            Some(Long("repo")) => repo = Some(option_value(parser, "repo", cmd)?),
            Some(Long("lines")) => {
                let value = option_value(parser, "lines", cmd)?;
                let parsed = parse_positive(&value, "lines", cmd)?;
                lines = usize::try_from(parsed).unwrap_or(usize::MAX);
            }
            Some(Value(value)) => positionals.push(positional_value(value, cmd)?),
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    if positionals.is_empty() {
        return Err(missing_arg("issue argument", cmd));
    }
    if positionals.len() > 1 {
        return Err(LumenError::Usage(format!(
            "unexpected argument '{}'; run 'lumen {cmd} --help'",
            positionals[1]
        )));
    }
    let issue = parse_positive(&positionals[0], "issue number", cmd)?;
    let target = Target { issue, repo };
    if follow && json {
        return Err(LumenError::Usage(format!(
            "logs --follow streams output and does not support --json; run 'lumen {cmd} --help'"
        )));
    }
    if json {
        let result = service::read_log(ctx, &target, lines)?;
        print_json(&result)?;
        return Ok(0);
    }
    if follow {
        follow_logs(ctx, &target, lines)?;
        return Ok(0);
    }
    let result = service::read_log(ctx, &target, lines)?;
    for line in &result.lines {
        println!("{line}");
    }
    Ok(0)
}

fn follow_logs(ctx: &Ctx, target: &Target, lines: usize) -> Result<(), LumenError> {
    let mut out = io::stdout();
    follow_logs_with(ctx, target, lines, FOLLOW_POLL, &mut out)
}

fn follow_logs_with(
    ctx: &Ctx,
    target: &Target,
    lines: usize,
    poll: Duration,
    out: &mut dyn Write,
) -> Result<(), LumenError> {
    let initial = service::read_log(ctx, target, lines)?;
    write_log_lines(out, &initial.lines)?;
    let mut seen = initial.total_lines;
    if !is_active_phase(&initial.phase) {
        return Ok(());
    }
    loop {
        thread::sleep(poll);
        let result = read_log_since(ctx, target, lines, seen)?;
        let start = result.total_lines.saturating_sub(result.lines.len());
        let fresh: Vec<String> = result
            .lines
            .iter()
            .enumerate()
            .filter(|(offset, _)| start + offset >= seen)
            .map(|(_, line)| line.clone())
            .collect();
        write_log_lines(out, &fresh)?;
        seen = result.total_lines;
        if !is_active_phase(&result.phase) {
            return Ok(());
        }
    }
}

fn read_log_since(
    ctx: &Ctx,
    target: &Target,
    lines: usize,
    seen: usize,
) -> Result<LogResult, LumenError> {
    let mut request = if seen == 0 {
        lines.max(1)
    } else {
        seen.saturating_add(lines).max(1)
    };
    loop {
        let result = service::read_log(ctx, target, request)?;
        if result.total_lines > request {
            request = result.total_lines.saturating_sub(seen).max(1);
            continue;
        }
        return Ok(result);
    }
}

fn write_log_lines(out: &mut dyn Write, lines: &[String]) -> Result<(), LumenError> {
    for line in lines {
        writeln!(out, "{line}")
            .map_err(|err| LumenError::Runtime(format!("could not write log output: {err}")))?;
    }
    out.flush()
        .map_err(|err| LumenError::Runtime(format!("could not flush log output: {err}")))
}

fn cmd_retry(ctx: &Ctx, parser: &mut lexopt::Parser) -> Result<i32, LumenError> {
    let cmd = "retry";
    let mut json = false;
    let mut repo = None;
    let mut positionals = Vec::new();
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(Long("json")) => json = true,
            Some(Long("repo")) => repo = Some(option_value(parser, "repo", cmd)?),
            Some(Value(value)) => positionals.push(positional_value(value, cmd)?),
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    if positionals.is_empty() {
        return Err(missing_arg("issue argument", cmd));
    }
    if positionals.len() > 1 {
        return Err(LumenError::Usage(format!(
            "unexpected argument '{}'; run 'lumen {cmd} --help'",
            positionals[1]
        )));
    }
    let issue = parse_positive(&positionals[0], "issue number", cmd)?;
    let result = service::retry(ctx, &Target { issue, repo }, Client::Cli)?;
    if json {
        print_json(&result)?;
    } else {
        println!(
            "expired lease for issue {} in {} (run {}, lease_expired: {})",
            result.issue, result.repo, result.run_id, result.lease_expired
        );
    }
    Ok(0)
}

fn cmd_cancel(ctx: &Ctx, parser: &mut lexopt::Parser) -> Result<i32, LumenError> {
    let cmd = "cancel";
    let mut json = false;
    let mut repo = None;
    let mut positionals = Vec::new();
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(Long("json")) => json = true,
            Some(Long("repo")) => repo = Some(option_value(parser, "repo", cmd)?),
            Some(Value(value)) => positionals.push(positional_value(value, cmd)?),
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    if positionals.is_empty() {
        return Err(missing_arg("issue argument", cmd));
    }
    if positionals.len() > 1 {
        return Err(LumenError::Usage(format!(
            "unexpected argument '{}'; run 'lumen {cmd} --help'",
            positionals[1]
        )));
    }
    let issue = parse_positive(&positionals[0], "issue number", cmd)?;
    let result = service::cancel(ctx, &Target { issue, repo }, Client::Cli)?;
    if json {
        print_json(&result)?;
    } else {
        println!(
            "cancelled issue {} in {} (run {}, worktree cleaned: {}, branch deleted: {}, labels removed: {})",
            result.issue,
            result.repo,
            result.run_id,
            result.cleaned_worktree,
            result.deleted_branch,
            list_or_none(&result.labels_removed)
        );
    }
    Ok(0)
}

fn cmd_migrate(ctx: &Ctx, parser: &mut lexopt::Parser) -> Result<i32, LumenError> {
    let cmd = "migrate";
    let mut json = false;
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(Long("json")) => json = true,
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    let report = service::migrate(ctx)?;
    if json {
        print_json(&report)?;
    } else {
        println!("labels created: {}", list_or_none(&report.labels_created));
        println!("issues updated: {}", list_or_none(&report.issues_updated));
    }
    Ok(0)
}

fn cmd_doctor(
    ctx: &Ctx,
    parser: &mut lexopt::Parser,
    mut no_color: bool,
    stdout_is_terminal: bool,
) -> Result<i32, LumenError> {
    let cmd = "doctor";
    let mut json = false;
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => no_color = true,
            Some(Long("json")) => json = true,
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    let report = service::doctor(ctx)?;
    if json {
        print_json(&report)?;
    } else {
        let color = Color::resolve(no_color, stdout_is_terminal);
        print!("{}", format_doctor(&report, color));
    }
    Ok(if report.ok { 0 } else { 3 })
}

fn format_doctor(report: &DoctorReport, color: Color) -> String {
    let mut out = String::new();
    let name_width = width_of(
        "CHECK",
        report.checks.iter().map(|check| check.name.chars().count()),
    );
    for check in &report.checks {
        let padded = if check.ok {
            format!("{:<4}", "OK")
        } else {
            format!("{:<4}", "FAIL")
        };
        let label = if check.ok {
            color.green(&padded)
        } else {
            color.red(&padded)
        };
        out.push_str(&format!(
            "{label}  {:<name_width$}  {}\n",
            check.name, check.detail
        ));
    }
    out
}

fn cmd_mcp(ctx: &Ctx, parser: &mut lexopt::Parser) -> Result<i32, LumenError> {
    let cmd = "mcp";
    loop {
        match next_arg(parser, cmd)? {
            Some(Long("help")) | Some(Short('h')) => {
                print_command_help(cmd);
                return Ok(0);
            }
            Some(Long("no-color")) => {}
            Some(other) => return Err(unexpected_arg(other, cmd)),
            None => break,
        }
    }
    mcp::serve_stdio(ctx)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentSession, AgentSessionConfig, RunLog};
    use crate::config::{PHASE_BLOCKED, PHASE_IMPLEMENT, PHASE_REVIEW};
    use crate::queue::{RunSummary, TickReport};
    use crate::service::{attach, RunStatus, SlotLimits, StatusReport};
    use crate::session::SessionRelay;
    use crate::store::{NewRepo, Store};
    use crate::test_support::PATH_LOCK;
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    use tempfile::TempDir;

    fn insert_repo(store: &Store, name: &str) {
        store
            .insert_repo(&NewRepo::new(name, "main", "./validate"))
            .unwrap();
    }

    fn insert_run(
        store: &Store,
        repo: &str,
        issue: i64,
        phase: &str,
        lease_until: i64,
        started_at: i64,
    ) -> i64 {
        let run_id = store
            .insert_run(
                repo,
                issue,
                &format!("lumen/issue-{issue}-work"),
                lease_until,
                started_at,
            )
            .unwrap();
        store.set_run_phase(run_id, phase).unwrap();
        run_id
    }

    fn sample_status_report() -> StatusReport {
        StatusReport {
            paused: Some("main branch CI failed".to_string()),
            limits: SlotLimits {
                global_max_concurrent: 3,
                global_active: 2,
                remaining_slots: 1,
            },
            repos: vec![service::RepoStatus {
                name: "owner/name".to_string(),
                base_branch: "main".to_string(),
                ready_label: "ready".to_string(),
                max_concurrent: 2,
                active_run_count: 2,
            }],
            queue: vec![service::QueuedIssue {
                repo: "owner/name".to_string(),
                issue: 12,
                title: "Fix the thing".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                labels: vec!["ready".to_string()],
            }],
            runs: vec![
                RunStatus {
                    id: 1,
                    repo: "owner/name".to_string(),
                    issue: 4,
                    phase: PHASE_REVIEW.to_string(),
                    branch: "lumen/issue-4-work".to_string(),
                    session_id: Some("sess-1".to_string()),
                    base_sha: None,
                    head_sha: None,
                    pr_number: Some(5),
                    started_at: 100,
                    updated_at: 100,
                    lease_until: 200,
                    lease_expired: false,
                    blocked_reason: None,
                    age_seconds: 65,
                },
                RunStatus {
                    id: 2,
                    repo: "owner/name".to_string(),
                    issue: 2,
                    phase: PHASE_BLOCKED.to_string(),
                    branch: "lumen/issue-2-work".to_string(),
                    session_id: None,
                    base_sha: None,
                    head_sha: None,
                    pr_number: None,
                    started_at: 100,
                    updated_at: 100,
                    lease_until: 0,
                    lease_expired: false,
                    blocked_reason: Some("needs input".to_string()),
                    age_seconds: 7200,
                },
                RunStatus {
                    id: 3,
                    repo: "owner/name".to_string(),
                    issue: 6,
                    phase: PHASE_IMPLEMENT.to_string(),
                    branch: "lumen/issue-6-work".to_string(),
                    session_id: None,
                    base_sha: None,
                    head_sha: None,
                    pr_number: None,
                    started_at: 100,
                    updated_at: 100,
                    lease_until: 1,
                    lease_expired: true,
                    blocked_reason: None,
                    age_seconds: 10,
                },
            ],
        }
    }

    #[test]
    fn cli_help_metadata_covers_every_command_with_example_and_exit_codes() {
        let expected = [
            "repo add",
            "repo set",
            "config set",
            "run",
            "run-issue",
            "status",
            "attach",
            "nudge",
            "logs",
            "retry",
            "cancel",
            "doctor",
            "migrate",
            "mcp",
        ];
        let names: Vec<&str> = COMMANDS.iter().map(|spec| spec.name).collect();
        for command in expected {
            assert!(
                names.contains(&command),
                "missing command help for {command}"
            );
            let spec = command_spec(command).unwrap();
            assert!(!spec.description.trim().is_empty());
            assert!(
                spec.example.starts_with("lumen "),
                "example for {command}: {}",
                spec.example
            );
            assert!(
                spec.example.contains(command),
                "example for {command} does not show the command: {}",
                spec.example
            );
        }
        for code in ["0 ", "1 ", "2 ", "3 ", "4 "] {
            assert!(EXIT_CODES.contains(code), "exit codes: {EXIT_CODES}");
        }
    }

    #[test]
    fn cli_no_color_flag_env_and_non_terminal_disable_ansi() {
        assert!(color_enabled(false, None, true));
        assert!(color_enabled(false, Some(""), true));
        assert!(!color_enabled(true, None, true));
        assert!(!color_enabled(false, Some("1"), true));
        assert!(!color_enabled(false, None, false));
        assert!(!color_enabled(true, Some("1"), false));

        let report = sample_status_report();
        let colored = format_status(&report, Color { enabled: true });
        assert!(colored.contains("\x1b["), "expected ANSI in colored status");
        let plain = format_status(&report, Color { enabled: false });
        assert!(!plain.contains("\x1b["), "ANSI leaked into plain status");
        let doctor = DoctorReport {
            ok: false,
            checks: vec![service::DoctorCheck {
                name: "gh auth".to_string(),
                ok: false,
                detail: "gh is not authenticated".to_string(),
            }],
        };
        assert!(format_doctor(&doctor, Color { enabled: true }).contains("\x1b["));
        assert!(!format_doctor(&doctor, Color { enabled: false }).contains("\x1b["));

        let _guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = env::var_os("NO_COLOR");
        env::set_var("NO_COLOR", "1");
        assert!(!Color::resolve(false, true).enabled);
        env::remove_var("NO_COLOR");
        assert!(Color::resolve(false, true).enabled);
        assert!(!Color::resolve(true, true).enabled);
        match old {
            Some(value) => env::set_var("NO_COLOR", value),
            None => env::remove_var("NO_COLOR"),
        }
    }

    #[test]
    fn cli_format_status_shows_limits_repos_queue_runs_lease_and_pause() {
        let report = sample_status_report();
        let text = format_status(&report, Color { enabled: false });
        for needle in [
            "paused: main branch CI failed",
            "Limits",
            "global concurrency: 2/3 active, 1 free",
            "Repositories",
            "owner/name",
            "2/2",
            "Queue",
            "Fix the thing",
            "Runs",
            "review",
            "#5",
            "1m",
            "live",
            "expired",
            "blocked",
            "needs input",
            "lumen/issue-4-work",
        ] {
            assert!(text.contains(needle), "status missing {needle:?}:\n{text}");
        }
        assert_eq!(format_age(5), "5s");
        assert_eq!(format_age(65), "1m");
        assert_eq!(format_age(7200), "2h");
        assert_eq!(format_age(90000), "1d");
    }

    #[test]
    fn cli_format_tick_report_lists_claimed_and_resumed_runs() {
        let report = TickReport {
            claimed: vec![RunSummary {
                run_id: 1,
                repo: "owner/name".to_string(),
                issue: 4,
                branch: "lumen/issue-4-work".to_string(),
            }],
            resumed: vec![RunSummary {
                run_id: 2,
                repo: "owner/name".to_string(),
                issue: 5,
                branch: "lumen/issue-5-work".to_string(),
            }],
        };
        let text = format_tick_report(&report);
        assert!(text.contains("claimed run 1: owner/name issue 4 (lumen/issue-4-work)"));
        assert!(text.contains("resumed run 2: owner/name issue 5 (lumen/issue-5-work)"));
        assert_eq!(
            format_tick_report(&TickReport::default()),
            "no runs claimed or resumed\n"
        );
    }

    #[test]
    fn cli_format_doctor_aligns_ok_and_fail_lines() {
        let report = DoctorReport {
            ok: false,
            checks: vec![
                service::DoctorCheck {
                    name: "gh auth".to_string(),
                    ok: true,
                    detail: "gh is authenticated".to_string(),
                },
                service::DoctorCheck {
                    name: "git".to_string(),
                    ok: false,
                    detail: "git is not available".to_string(),
                },
            ],
        };
        let text = format_doctor(&report, Color { enabled: false });
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("OK    gh auth"));
        assert!(lines[1].starts_with("FAIL  git"));
        assert!(lines[1].contains("git is not available"));
    }

    struct SharedBuffer {
        inner: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.inner.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn cli_follow_logs_prints_tail_and_new_lines_without_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name");
        let run_id = insert_run(&store, "owner/name", 4, PHASE_IMPLEMENT, 900, 100);
        ctx.ensure_run_dir(run_id).unwrap();
        let initial: Vec<String> = (1..=60).map(|n| format!("line-{n}")).collect();
        fs::write(ctx.log_path(run_id), format!("{}\n", initial.join("\n"))).unwrap();

        let buffer = Arc::new(Mutex::new(Vec::new()));
        let mut writer = SharedBuffer {
            inner: Arc::clone(&buffer),
        };
        let thread_ctx = ctx.clone();
        let target = Target {
            issue: 4,
            repo: None,
        };
        let handle = thread::spawn(move || {
            follow_logs_with(
                &thread_ctx,
                &target,
                50,
                Duration::from_millis(10),
                &mut writer,
            )
        });
        thread::sleep(Duration::from_millis(60));
        {
            use std::io::Write as _;
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(ctx.log_path(run_id))
                .unwrap();
            writeln!(file, "line-61").unwrap();
            writeln!(file, "line-62").unwrap();
        }
        store.set_run_phase(run_id, PHASE_BLOCKED).unwrap();
        handle.join().unwrap().unwrap();

        let text = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.first(), Some(&"line-11"));
        assert_eq!(lines.last(), Some(&"line-62"));
        assert_eq!(lines.len(), 52, "lines: {lines:?}");
        let unique: HashSet<&str> = lines.iter().copied().collect();
        assert_eq!(unique.len(), lines.len(), "duplicate lines in {lines:?}");
    }

    #[test]
    fn cli_attach_renderer_prints_assistant_text_and_tools_and_skips_raw_noise() {
        let mut renderer = AttachRenderer::default();
        assert_eq!(
            renderer.handle(r#"{"type":"message_update","delta":"Hel"}"#),
            None
        );
        assert_eq!(
            renderer.handle(r#"{"type":"message_update","delta":"lo"}"#),
            None
        );
        assert_eq!(
            renderer.handle(
                r#"{"type":"tool_execution_start","toolName":"bash","args":{"command":"echo hi"}}"#
            ),
            Some("tool bash: echo hi".to_string())
        );
        assert_eq!(
            renderer.handle(
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Hello"}]}}"#
            ),
            Some("Hello".to_string())
        );
        assert_eq!(
            renderer
                .handle(r#"{"type":"tool_execution_start","toolName":"read","args":{"path":"a"}}"#),
            Some(r#"tool read: {"path":"a"}"#.to_string())
        );
        assert_eq!(
            renderer.handle(r#"{"type":"response","id":"1","success":true}"#),
            None
        );
        assert_eq!(renderer.handle(r#"{"type":"agent_settled"}"#), None);
    }

    struct TrackingReader {
        read_called: Arc<AtomicBool>,
    }

    impl Read for TrackingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            self.read_called.store(true, Ordering::SeqCst);
            Ok(0)
        }
    }

    #[test]
    fn cli_attach_read_only_prints_events_and_never_reads_stdin() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name");
        let run_id = insert_run(&store, "owner/name", 2, PHASE_IMPLEMENT, 500, 100);
        ctx.ensure_run_dir(run_id).unwrap();
        let listener = UnixListener::bind(ctx.socket_path(run_id)).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .write_all(
                    br#"{"type":"tool_execution_start","toolName":"bash","args":{"command":"echo hi"}}
{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"All done"}]}}
"#,
                )
                .unwrap();
            stream.flush().unwrap();
        });

        let attached = attach(
            &ctx,
            &Target {
                issue: 2,
                repo: None,
            },
            true,
        )
        .unwrap();
        let read_called = Arc::new(AtomicBool::new(false));
        let input = TrackingReader {
            read_called: Arc::clone(&read_called),
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_attach(attached, true, false, Box::new(input), &mut out, &mut err).unwrap();
        server.join().unwrap();
        assert_eq!(code, 0);
        assert!(
            !read_called.load(Ordering::SeqCst),
            "read-only attach read stdin"
        );
        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        assert!(stdout.contains("tool bash: echo hi"), "stdout: {stdout}");
        assert!(stdout.contains("All done"), "stdout: {stdout}");
        assert!(!stdout.contains(r#""type""#), "raw JSON leaked: {stdout}");
        assert!(stderr.contains("read-only attach: input is disabled"));
    }

    fn write_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    struct FakeSttyEnv {
        _guard: crate::test_support::PathGuard,
        _dir: TempDir,
        root: PathBuf,
        old_path: Option<OsString>,
    }

    impl FakeSttyEnv {
        fn new() -> Self {
            let guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let old_path = env::var_os("PATH");
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let log = root.join("stty.log");
            write_script(
                &bin.join("stty"),
                &format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = '-g' ]; then printf 'saved-settings\\n'; fi\nexit 0\n",
                    log.display()
                ),
            );
            let mut paths = vec![bin.as_os_str().to_os_string()];
            if let Some(old) = &old_path {
                paths.extend(env::split_paths(old).map(|p| p.into_os_string()));
            }
            env::set_var("PATH", env::join_paths(paths).unwrap());
            Self {
                _guard: guard,
                _dir: dir,
                root,
                old_path,
            }
        }

        fn log_text(&self) -> String {
            fs::read_to_string(self.root.join("stty.log")).unwrap_or_default()
        }
    }

    impl Drop for FakeSttyEnv {
        fn drop(&mut self) {
            match &self.old_path {
                Some(old) => env::set_var("PATH", old),
                None => env::remove_var("PATH"),
            }
        }
    }

    fn setup_live_run(ctx: &Ctx, issue: i64) -> (UnixListener, i64) {
        let store = Store::open(ctx).unwrap();
        insert_repo(&store, "owner/name");
        let run_id = insert_run(&store, "owner/name", issue, PHASE_IMPLEMENT, 500, 100);
        ctx.ensure_run_dir(run_id).unwrap();
        let listener = UnixListener::bind(ctx.socket_path(run_id)).unwrap();
        (listener, run_id)
    }

    #[test]
    fn cli_attach_terminal_uses_stty_restores_it_and_ctrl_bracket_detaches_without_steer() {
        let env = FakeSttyEnv::new();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let (listener, _run_id) = setup_live_run(&ctx, 4);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .write_all(
                    b"{\"type\":\"tool_execution_start\",\"toolName\":\"bash\",\"args\":{\"command\":\"echo hi\"}}\n",
                )
                .unwrap();
            stream.flush().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut received = Vec::new();
            let _ = stream.read_to_end(&mut received);
            received
        });
        let attached = attach(
            &ctx,
            &Target {
                issue: 4,
                repo: None,
            },
            false,
        )
        .unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let input = io::Cursor::new(b"typed but not sent\x1d".to_vec());
        let code = run_attach(attached, false, true, Box::new(input), &mut out, &mut err).unwrap();
        let received = server.join().unwrap();
        assert_eq!(code, 0);
        assert!(
            received.is_empty(),
            "Ctrl-] or buffered text sent a steer: {:?}",
            String::from_utf8_lossy(&received)
        );
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("tool bash: echo hi"));
        let stty_log = env.log_text();
        let calls: Vec<&str> = stty_log.lines().collect();
        assert_eq!(calls[0], "-g", "stty log: {stty_log}");
        assert_eq!(calls[1], "-icanon min 1 time 0", "stty log: {stty_log}");
        assert_eq!(
            calls.last(),
            Some(&"saved-settings"),
            "stty log: {stty_log}"
        );
        assert!(
            calls.len() >= 3 && calls.iter().filter(|c| **c == "saved-settings").count() >= 1,
            "stty settings were not restored: {stty_log}"
        );
    }

    #[test]
    fn cli_attach_terminal_newline_sends_steer_and_ctrl_bracket_detaches() {
        let env = FakeSttyEnv::new();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let (listener, _run_id) = setup_live_run(&ctx, 5);
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut lines = Vec::new();
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                lines.push(line.trim_end().to_string());
                line.clear();
            }
            lines
        });
        let attached = attach(
            &ctx,
            &Target {
                issue: 5,
                repo: None,
            },
            false,
        )
        .unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let input = io::Cursor::new(b"steer me\n\x1d".to_vec());
        let code = run_attach(attached, false, true, Box::new(input), &mut out, &mut err).unwrap();
        let lines = server.join().unwrap();
        assert_eq!(code, 0);
        assert_eq!(
            lines,
            vec![r#"{"type":"steer","message":"steer me"}"#.to_string()]
        );
        let stty_log = env.log_text();
        assert!(
            stty_log.lines().last() == Some("saved-settings"),
            "stty log: {stty_log}"
        );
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

    fn pid_alive(pid: u32) -> bool {
        Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    const FAKE_PI: &str = r#"#!/bin/sh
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

    #[test]
    fn cli_attach_piped_stdin_sends_steer_and_eof_detaches_without_stopping_child() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        insert_repo(&store, "owner/name");
        let run_id = insert_run(&store, "owner/name", 8, PHASE_IMPLEMENT, 500, 100);
        let stdin_log = tmp.path().join("pi-stdin.log");
        let script = tmp.path().join("fake-pi");
        write_script(
            &script,
            &FAKE_PI.replace("__LOG__", &stdin_log.display().to_string()),
        );
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let log = RunLog::open(ctx.log_path(run_id)).unwrap();
        let session = AgentSession::spawn(
            &ctx,
            &AgentSessionConfig {
                run_id,
                repo: "owner/name".to_string(),
                issue: 8,
                agent_command: script.display().to_string(),
                workdir,
                resume_session_id: None,
            },
            log.clone(),
            None,
        )
        .unwrap();
        let relay = SessionRelay::bind(&ctx, run_id, session.writer(), log).unwrap();
        let attached = attach(
            &ctx,
            &Target {
                issue: 8,
                repo: None,
            },
            false,
        )
        .unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let input = io::Cursor::new(b"use the existing helper\n".to_vec());
        let code = run_attach(attached, false, false, Box::new(input), &mut out, &mut err).unwrap();
        assert_eq!(code, 0);
        let stdin_text = wait_for_file_contains(
            &stdin_log,
            r#"{"type":"steer","message":"use the existing helper"}"#,
        );
        assert!(stdin_text.contains(r#"{"type":"steer","message":"use the existing helper"}"#));
        let pid = session.pid().expect("agent pid");
        assert!(pid_alive(pid), "agent child stopped after EOF detach");
        relay.close();
        session.shutdown().unwrap();
    }
}
