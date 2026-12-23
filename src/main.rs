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

fn main() {
    std::process::exit(cli::run());
}
