use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.code == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LumenError {
    Usage(String),
    Runtime(String),
    Blocked(String),
    NotFound(String),
    CommandFailed {
        program: String,
        args: Vec<String>,
        stdout: String,
        stderr: String,
        code: i32,
    },
}

impl LumenError {
    pub fn exit_code(&self) -> i32 {
        match self {
            LumenError::Usage(_) => 2,
            LumenError::Runtime(_) | LumenError::CommandFailed { .. } => 1,
            LumenError::Blocked(_) => 3,
            LumenError::NotFound(_) => 4,
        }
    }

    pub fn message(&self) -> String {
        match self {
            LumenError::Usage(m)
            | LumenError::Runtime(m)
            | LumenError::Blocked(m)
            | LumenError::NotFound(m) => m.clone(),
            LumenError::CommandFailed {
                program,
                args,
                stderr,
                code,
                ..
            } => {
                let cmd = if args.is_empty() {
                    program.clone()
                } else {
                    format!("{program} {}", args.join(" "))
                };
                let detail = stderr.trim();
                if detail.is_empty() {
                    format!("command '{cmd}' exited with code {code}")
                } else {
                    format!("command '{cmd}' exited with code {code}: {detail}")
                }
            }
        }
    }
}

impl fmt::Display for LumenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for LumenError {}
