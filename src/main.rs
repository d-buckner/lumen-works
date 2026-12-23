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
    use std::cell::Cell;
    use std::sync::{Mutex, MutexGuard};

    static PATH_MUTEX: Mutex<()> = Mutex::new(());
    thread_local! {
        static PATH_DEPTH: Cell<usize> = const { Cell::new(0) };
    }

    pub struct PathGuard {
        _guard: Option<MutexGuard<'static, ()>>,
    }

    impl PathGuard {
        pub fn into_inner(self) -> Self {
            self
        }
    }

    impl std::fmt::Debug for PathGuard {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("PathGuard")
        }
    }

    impl Drop for PathGuard {
        fn drop(&mut self) {
            PATH_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
        }
    }

    pub struct PathLock;

    impl PathLock {
        pub fn lock(&self) -> Result<PathGuard, PathGuard> {
            let root = PATH_DEPTH.with(|depth| {
                let current = depth.get();
                depth.set(current + 1);
                current == 0
            });
            let guard = if root {
                Some(PATH_MUTEX.lock().unwrap_or_else(|e| e.into_inner()))
            } else {
                None
            };
            Ok(PathGuard { _guard: guard })
        }
    }

    pub static PATH_LOCK: PathLock = PathLock;

    pub fn test_repo(name: &str) -> crate::store::Repo {
        crate::store::Repo {
            name: name.to_string(),
            base_branch: "main".to_string(),
            ready_label: "ready".to_string(),
            max_concurrent: 1,
            max_auto_diff_lines: 400,
            validate_command: "true".to_string(),
            pr_body_check: None,
            base_push_checks: None,
            high_risk_paths: None,
            agent_command: "pi".to_string(),
            gh_config_dir: None,
        }
    }
}

fn main() {
    std::process::exit(cli::run());
}
