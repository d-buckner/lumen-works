mod agent;
mod cli;
mod config;
mod error;
mod git;
mod github;
mod mcp;
mod merge;
mod pr_body;
mod queue;
mod review;
mod run;
mod service;
mod session;
mod store;

#[cfg(test)]
pub mod test_support {
    use std::sync::Mutex;

    pub static PATH_LOCK: Mutex<()> = Mutex::new(());
}

use lexopt::prelude::*;

const COMMANDS: &[(&str, &str)] = &[
    (
        "repo add",
        "lumen repo add owner/name --validate './scripts/validate'",
    ),
    ("repo set", "lumen repo set owner/name max_concurrent 2"),
    ("config set", "lumen config set global_max_concurrent 2"),
    ("run", "lumen run"),
    ("run-issue", "lumen run-issue 1"),
    ("status", "lumen status"),
    ("attach", "lumen attach 12"),
    ("nudge", "lumen nudge 12 'use the existing helper'"),
    ("logs", "lumen logs 12"),
    ("retry", "lumen retry 12"),
    ("cancel", "lumen cancel 12"),
    ("doctor", "lumen doctor"),
    ("mcp", "lumen mcp"),
];

fn print_help() {
    println!("lumen: local worker that turns ready GitHub issues into reviewed, merged PRs");
    println!();
    println!("Usage:");
    println!("  lumen <command> [options]");
    println!();
    println!("Commands:");
    for (name, example) in COMMANDS {
        println!("  {name:<12} {example}");
    }
    println!();
    println!("Exit codes: 0 success, 1 runtime error, 2 usage error, 3 blocked, 4 not found");
}

fn main() {
    std::process::exit(real_main());
}

fn real_main() -> i32 {
    let mut parser = lexopt::Parser::from_env();
    let first = match parser.next() {
        Ok(Some(Value(v))) => v,
        Ok(Some(Short('h'))) | Ok(Some(Long("help"))) => {
            print_help();
            return 0;
        }
        Ok(None) => {
            eprintln!("no command given; run 'lumen --help'");
            return 2;
        }
        Ok(Some(other)) => {
            eprintln!("expected a command name, got '{other:?}'");
            return 2;
        }
        Err(e) => {
            eprintln!("could not parse arguments: {e}");
            return 2;
        }
    };
    let command = first.to_string_lossy().to_string();
    match command.as_str() {
        "repo" | "config" | "run" | "run-issue" | "status" | "attach" | "nudge" | "logs"
        | "retry" | "cancel" | "doctor" | "mcp" => {
            eprintln!("command '{command}' is not implemented yet");
            1
        }
        _ => {
            eprintln!("unknown command '{command}'; run 'lumen --help'");
            2
        }
    }
}
