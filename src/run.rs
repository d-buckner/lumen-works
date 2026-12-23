use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::agent::RunLog;
use crate::config::Ctx;
use crate::error::LumenError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

const MAX_LOG_OUTPUT_BYTES: usize = 4000;

fn bounded(text: &str) -> String {
    if text.len() <= MAX_LOG_OUTPUT_BYTES {
        return text.to_string();
    }
    let mut end = MAX_LOG_OUTPUT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n...[truncated]", &text[..end])
}

pub fn run_shell(
    _ctx: &Ctx,
    log: &RunLog,
    cwd: &Path,
    command: &str,
    timeout_secs: u64,
    stdin: Option<&str>,
) -> Result<CommandResult, LumenError> {
    log.log(&format!("command: {command}"));
    let mut child = Command::new("timeout")
        .arg(timeout_secs.to_string())
        .arg("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| LumenError::Runtime(format!("could not run command '{command}': {e}")))?;
    if let Some(input) = stdin {
        if let Some(mut handle) = child.stdin.take() {
            handle.write_all(input.as_bytes()).map_err(|e| {
                LumenError::Runtime(format!(
                    "could not write stdin for command '{command}': {e}"
                ))
            })?;
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|e| LumenError::Runtime(format!("could not wait for command '{command}': {e}")))?;
    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    log.command(command, exit_code);
    if !stdout.trim().is_empty() {
        log.log(&format!("stdout: {}", bounded(stdout.trim())));
    }
    if !stderr.trim().is_empty() {
        log.log(&format!("stderr: {}", bounded(stderr.trim())));
    }
    Ok(CommandResult {
        command: command.to_string(),
        exit_code,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_shell_captures_output_stdin_and_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log_path = tmp.path().join("run.log");
        let log = RunLog::open(&log_path).unwrap();
        let result = run_shell(&ctx, &log, tmp.path(), "cat", 5, Some("hello\n")).unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "hello\n");
        let text = std::fs::read_to_string(&log_path).unwrap();
        assert!(text.contains("command: cat"));
        assert!(text.contains("hello"));
    }

    #[test]
    fn run_shell_reports_nonzero_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let log = RunLog::open(tmp.path().join("run.log")).unwrap();
        let result = run_shell(&ctx, &log, tmp.path(), "exit 7", 5, None).unwrap();
        assert_eq!(result.exit_code, 7);
    }
}
