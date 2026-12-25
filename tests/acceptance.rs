mod common;

use std::fs;
use std::process::Command;
use std::time::Duration;

use common::{contract_body, write_stdin_and_wait, AcceptanceEnv};
use serde_json::{json, Value};

const TIMEOUT: Duration = Duration::from_secs(30);

fn issue_comments(env: &AcceptanceEnv, repo: &str, number: i64) -> Vec<Value> {
    let state = env.gh_state();
    state["repos"][repo]["comments"][number.to_string()]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn pr_comments(env: &AcceptanceEnv, repo: &str, number: i64) -> Vec<Value> {
    issue_comments(env, repo, number)
}

fn merged_prs(env: &AcceptanceEnv, repo: &str) -> Vec<Value> {
    let state = env.gh_state();
    state["repos"][repo]["prs"]
        .as_object()
        .map(|prs| {
            prs.values()
                .filter(|pr| pr["state"] == "MERGED")
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn all_prs(env: &AcceptanceEnv, repo: &str) -> Vec<Value> {
    let state = env.gh_state();
    state["repos"][repo]["prs"]
        .as_object()
        .map(|prs| prs.values().cloned().collect())
        .unwrap_or_default()
}

#[test]
fn acceptance_01_repo_onboarding_and_doctor() {
    let env = AcceptanceEnv::new();
    env.setup_remote("o/r", &[], true);
    let out = env.onboard("o/r", &[]);
    assert!(
        out.status.success(),
        "repo add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let summary: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(summary["name"], "o/r");
    assert_eq!(summary["base_branch"], "main");
    assert_eq!(
        summary["labels_created"],
        json!([
            "ready",
            "working",
            "review",
            "fixing",
            "ci-pending",
            "blocked",
            "human-review"
        ])
    );
    assert!(summary["issue_template_note"]
        .as_str()
        .unwrap()
        .contains("issue template matches the task contract"));
    let clone = env.clone_path("o/r");
    assert!(clone.is_dir(), "clone missing at {}", clone.display());
    assert_eq!(env.count_gh_calls("label create"), 7);

    let (status_code, status) = env.run_json(&["status", "--json"]);
    assert_eq!(status_code, 0, "status failed: {status}");
    assert_eq!(status["repos"][0]["name"], "o/r");

    let (code, doctor) = env.run_json(&["doctor", "--json"]);
    assert_eq!(code, 0, "doctor report: {doctor}");
    assert_eq!(doctor["ok"], true);
    let checks = doctor["checks"].as_array().unwrap();
    for check in checks {
        assert_eq!(check["ok"], true, "doctor check failed: {check}");
    }
    for name in ["repo o/r clone", "repo o/r labels"] {
        assert!(
            checks.iter().any(|check| check["name"] == name),
            "doctor missing {name}: {checks:?}"
        );
    }
}

#[test]
fn acceptance_02_happy_delivery_complete_pr_body_and_command_counts() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &["--pr-body-check", "grep -q '^## Changelog$'"]);
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    env.wait_for_issue_phase(1, "done", TIMEOUT);

    let prs = all_prs(&env, "o/r");
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0]["state"], "MERGED");
    let body = prs[0]["body"].as_str().unwrap();
    assert!(body.starts_with("Fixes #1\n"), "body: {body}");
    for heading in [
        "## Summary",
        "## What Changed",
        "## Why",
        "## Architectural Fit",
        "## Verification",
        "## Changelog",
        "## Risks and Limits",
    ] {
        assert!(body.contains(heading), "missing {heading} in body:\n{body}");
    }
    for placeholder in [
        "Describe the change",
        "State the problem",
        "Name the command",
        "TODO",
        "TBD",
    ] {
        assert!(
            !body.contains(placeholder),
            "placeholder {placeholder} in {body}"
        );
    }
    assert!(
        body.contains("`./validate.sh` -> exit code 0: passed (validation ok)"),
        "verification missing in body:\n{body}"
    );
    assert!(
        body.contains("## Changelog\nn/a"),
        "changelog missing:\n{body}"
    );

    let issue_comment_list = issue_comments(&env, "o/r", 1);
    assert_eq!(issue_comment_list.len(), 1);
    let final_comment = issue_comment_list[0]["body"].as_str().unwrap();
    assert!(final_comment.contains("Merged https://github.com/o/r/pull/100"));
    assert!(final_comment.contains(":final -->"));

    let review_comments = pr_comments(&env, "o/r", 100);
    assert_eq!(review_comments.len(), 1);
    let review_body = review_comments[0]["body"].as_str().unwrap();
    assert!(review_body.contains("Review verdict: pass"));
    assert!(review_body.contains("AI Generated"));
    assert!(review_body.contains("Checked the change and tests pass."));
    assert!(!review_body.contains("Evidence:"));

    assert_eq!(env.count_gh_calls("pr create"), 1);
    assert_eq!(env.gh_calls_with_all(&["pr", "merge", "--squash"]), 1);
    assert_eq!(env.count_gh_calls("--method POST"), 2);
    assert!(env.count_git_calls(&["worktree", "remove"]) >= 1);
    assert!(env.count_git_calls(&["branch", "-D"]) >= 1);
    assert!(env.count_git_calls(&["push", "origin", "--delete"]) >= 1);

    let (worktrees, local, remote) = env.list_leftover_lumen_state("o/r");
    assert!(worktrees.is_empty(), "worktrees left: {worktrees:?}");
    assert!(local.is_empty(), "local branches left: {local:?}");
    assert!(remote.is_empty(), "remote branches left: {remote:?}");
}

#[test]
fn acceptance_03_body_check_rejects_before_pr_open() {
    let env = AcceptanceEnv::new();
    env.setup_repo(
        "o/r",
        &["--pr-body-check", "echo body-check-failed >&2; exit 1"],
    );
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    let run = env.wait_for_issue_phase(1, "blocked", TIMEOUT);

    assert!(all_prs(&env, "o/r").is_empty());
    assert_eq!(env.count_gh_calls("pr create"), 0);
    assert!(run["blocked_reason"]
        .as_str()
        .unwrap()
        .contains("PR body check still fails after 3"));
    assert_eq!(env.pi_prompts_for_role("body_repair").len(), 3);

    let state = env.gh_state();
    let labels: Vec<String> = state["repos"]["o/r"]["issues"]["1"]["labels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    assert!(labels.contains(&"blocked".to_string()));
    assert!(!labels.contains(&"ready".to_string()));
    assert!(!labels.contains(&"working".to_string()));
    let comments = issue_comments(&env, "o/r", 1);
    assert_eq!(comments.len(), 1);
    let body = comments[0]["body"].as_str().unwrap();
    assert!(body.contains(":blocked -->"));
    assert!(body.contains("Options:"));
}

#[test]
fn acceptance_04a_base_push_check_stops_merge_before_merge() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &["--base-push-check", "test ! -f break_base"]);
    env.set_pi_config(|config| {
        config["implement_actions"] = json!({
            "1": {"path": "break_base", "content": "break the merged tree\n"}
        });
    });
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    let run = env.wait_for_issue_phase(1, "blocked", TIMEOUT);

    assert_eq!(env.gh_calls_with_all(&["pr", "merge", "--squash"]), 0);
    assert_eq!(all_prs(&env, "o/r")[0]["state"], "OPEN");
    assert!(run["blocked_reason"]
        .as_str()
        .unwrap()
        .contains("merged-tree check failed twice"));
    let log = fs::read_to_string(
        env.state
            .join("runs")
            .join(run["id"].as_i64().unwrap().to_string())
            .join("run.log"),
    )
    .unwrap();
    assert!(log.contains("test ! -f break_base"));
    assert!(!env.pi_prompts_for_role("fix").is_empty());
    let comments = issue_comments(&env, "o/r", 1);
    assert_eq!(
        comments.len(),
        1,
        "comments={comments:?} state={} calls={:?}",
        env.gh_state(),
        env.gh_call_texts()
    );
}

#[test]
fn acceptance_04b_post_merge_ci_failure_pauses_queue_and_opens_one_fix_issue() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    env.set_base_checks(
        "o/r",
        json!([{
            "name": "ci",
            "status": "completed",
            "conclusion": "failure",
            "details_url": "https://example.test/ci"
        }]),
    );
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    env.wait_for_issue_phase(1, "done", TIMEOUT);

    let paused = fs::read_to_string(env.state.join("queue.paused")).unwrap();
    assert!(paused.contains("failing_checks: ci"));
    assert!(paused.contains("repo: o/r"));
    assert_eq!(env.count_gh_calls("issue create"), 1);

    let state = env.gh_state();
    let issues = state["repos"]["o/r"]["issues"].as_object().unwrap();
    assert_eq!(issues.len(), 2);
    let created = issues
        .values()
        .find(|issue| issue["number"] == 200)
        .expect("follow-up issue");
    assert!(created["title"]
        .as_str()
        .unwrap()
        .contains("Base branch CI failed after merging #100"));
    assert_eq!(all_prs(&env, "o/r")[0]["state"], "MERGED");
    let comments = issue_comments(&env, "o/r", 1);
    assert_eq!(comments.len(), 1);
    assert!(comments[0]["body"]
        .as_str()
        .unwrap()
        .contains("Base CI follow-up: https://github.com/o/r/issues/200"));

    env.add_issue("o/r", 2, "Another widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(env.runs().len(), 1);
    let state = env.gh_state();
    let labels = state["repos"]["o/r"]["issues"]["2"]["labels"]
        .as_array()
        .unwrap();
    assert!(labels.iter().any(|label| label == "ready"));
}

#[test]
fn acceptance_05_high_risk_path_and_security_label_stop_at_human_review() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &["--high-risk-path", "auth/"]);
    env.set_pi_config(|config| {
        config["implement_actions"] = json!({
            "1": {"path": "auth/login.txt", "content": "login logic\n"}
        });
    });
    env.add_issue("o/r", 1, "Change login", &contract_body(), &["ready"]);
    env.add_issue(
        "o/r",
        2,
        "Security sensitive task",
        &contract_body(),
        &["ready", "security"],
    );

    assert!(env.run_tick().success());
    env.wait_for_issue_phase(1, "blocked", TIMEOUT);
    assert!(env.run_tick().success());
    env.wait_for_issue_phase(2, "blocked", TIMEOUT);

    assert_eq!(env.gh_calls_with_all(&["pr", "merge", "--squash"]), 0);
    let prs = all_prs(&env, "o/r");
    assert_eq!(prs.len(), 2);
    for pr_value in &prs {
        assert_eq!(pr_value["state"], "OPEN");
    }

    let state = env.gh_state();
    for issue in ["1", "2"] {
        let labels: Vec<String> = state["repos"]["o/r"]["issues"][issue]["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect();
        assert!(
            labels.contains(&"human-review".to_string()),
            "issue {issue} labels: {labels:?}"
        );
        assert!(labels.contains(&"blocked".to_string()));
        assert!(!labels.contains(&"working".to_string()));
        assert!(!labels.contains(&"ready".to_string()));
        assert!(issue_comments(&env, "o/r", issue.parse().unwrap()).is_empty());
    }
    let run1 = env.latest_run_for_issue(1).unwrap();
    assert!(run1["blocked_reason"]
        .as_str()
        .unwrap()
        .contains("high-risk path"));
    let run2 = env.latest_run_for_issue(2).unwrap();
    assert!(run2["blocked_reason"]
        .as_str()
        .unwrap()
        .contains("security"));
    assert!(env.count_gh_calls("issue edit 1 --add-label human-review,blocked") >= 1);
    assert!(env.count_gh_calls("issue edit 2 --add-label human-review,blocked") >= 1);

    for pr_number in [100, 101] {
        let comments = pr_comments(&env, "o/r", pr_number);
        assert_eq!(comments.len(), 1, "PR {pr_number} comments: {comments:?}");
        assert!(comments[0]["body"]
            .as_str()
            .unwrap()
            .contains("## Risk review required"));
    }
}

#[test]
fn acceptance_06_independent_review_sees_diff_and_scope_and_posts_one_comment() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    env.wait_for_issue_phase(1, "done", TIMEOUT);

    let reviews = env.pi_prompts_for_role("review");
    assert_eq!(reviews.len(), 1);
    let prompt = reviews[0]["message"].as_str().unwrap();
    assert!(
        prompt.contains("Scope report:"),
        "review prompt missing scope"
    );
    assert!(prompt.contains("\"changed_files\""));
    assert!(prompt.contains("change.txt"));
    assert!(
        prompt.contains("+issue 1"),
        "prompt missing exact diff:\n{prompt}"
    );
    assert!(prompt.contains("Verification:"));
    let review_pid = reviews[0]["pid"].as_u64().unwrap();
    let invocation = env
        .pi_invocations()
        .into_iter()
        .find(|value| value["pid"].as_u64() == Some(review_pid))
        .unwrap();
    let args: Vec<&str> = invocation["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert!(
        !args.contains(&"--session"),
        "reviewer reused implementer session: {args:?}"
    );
    assert_eq!(pr_comments(&env, "o/r", 100).len(), 1);
    let body = pr_comments(&env, "o/r", 100)[0]["body"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(body.contains("Review verdict: pass"));
    assert!(body.contains("Checked the change and tests pass."));
    assert!(!body.contains("Evidence:"));
}

#[test]
fn acceptance_06_findings_trigger_fix_round_then_pass_posts_one_comment() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    let finding = json!({
        "verdict": "findings",
        "summary": "Found an issue.",
        "findings": [{
            "severity": "major",
            "path": "change.txt",
            "line": 1,
            "note": "needs a better value",
            "fix": "update change.txt"
        }],
        "question": null
    });
    let pass = json!({"verdict": "pass", "summary": "Checked the change and tests pass.", "findings": [], "question": null});
    env.set_pi_config(|config| {
        config["review_plan"] = json!({"1": [finding.to_string(), pass.to_string()]});
    });
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    env.wait_for_issue_phase(1, "done", TIMEOUT);

    let fixes = env.pi_prompts_for_role("fix");
    assert_eq!(fixes.len(), 1);
    assert!(fixes[0]["message"]
        .as_str()
        .unwrap()
        .contains("needs a better value"));
    assert!(env.count_gh_calls("pr edit") >= 1);
    assert_eq!(merged_prs(&env, "o/r").len(), 1);
    assert_eq!(pr_comments(&env, "o/r", 100).len(), 1);
    assert!(pr_comments(&env, "o/r", 100)[0]["body"]
        .as_str()
        .unwrap()
        .contains("Review verdict: pass"));
    assert_eq!(issue_comments(&env, "o/r", 1).len(), 1);
    assert_eq!(env.count_gh_calls("pr create"), 1);
}

#[test]
fn acceptance_06_repeated_finding_blocks_without_merge() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    let finding = json!({
        "verdict": "findings",
        "summary": "Found an issue.",
        "findings": [{
            "severity": "major",
            "path": "change.txt",
            "line": 1,
            "note": "the same problem",
            "fix": "fix it again"
        }],
        "question": null
    });
    env.set_pi_config(|config| {
        config["review_plan"] = json!({"1": [finding.to_string(), finding.to_string()]});
    });
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    let run = env.wait_for_issue_phase(1, "blocked", TIMEOUT);

    assert_eq!(env.gh_calls_with_all(&["pr", "merge", "--squash"]), 0);
    assert!(run["blocked_reason"]
        .as_str()
        .unwrap()
        .contains("review finding repeated"));
    assert_eq!(env.pi_prompts_for_role("fix").len(), 1);
    assert_eq!(env.count_gh_calls("pr create"), 1);
    let comments = issue_comments(&env, "o/r", 1);
    assert_eq!(comments.len(), 1);
    assert!(comments[0]["body"]
        .as_str()
        .unwrap()
        .contains(":blocked -->"));
}

#[test]
fn acceptance_06_invalid_reviewer_json_blocks_without_merge() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    env.set_pi_config(|config| {
        config["review_plan"] = json!({"1": ["this is not a JSON verdict"]});
    });
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    let run = env.wait_for_issue_phase(1, "blocked", TIMEOUT);

    assert_eq!(env.gh_calls_with_all(&["pr", "merge", "--squash"]), 0);
    assert!(run["blocked_reason"]
        .as_str()
        .unwrap()
        .contains("invalid verdict"));
    assert_eq!(env.count_gh_calls("pr create"), 1);
    assert_eq!(issue_comments(&env, "o/r", 1).len(), 1);
    assert_eq!(all_prs(&env, "o/r")[0]["state"], "OPEN");
}

#[test]
fn acceptance_07_08_ten_deliveries_cleanup_and_comment_budget() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    for number in 1..=10 {
        env.add_issue(
            "o/r",
            number,
            &format!("Task {number}"),
            &contract_body(),
            &["ready"],
        );
    }
    for number in 1..=10 {
        assert!(env.run_tick().success());
        env.wait_until(&format!("issue {number} done"), TIMEOUT, |env| {
            env.latest_run_for_issue(number)
                .map(|run| run["phase"] == "done")
                .unwrap_or(false)
        });
    }

    assert_eq!(env.runs().len(), 10);
    assert_eq!(merged_prs(&env, "o/r").len(), 10);
    assert_eq!(env.count_gh_calls("pr create"), 10);
    assert_eq!(env.gh_calls_with_all(&["pr", "merge", "--squash"]), 10);
    assert_eq!(env.count_gh_calls("--method POST"), 20);
    assert!(env.count_git_calls(&["worktree", "remove"]) >= 10);
    assert!(env.count_git_calls(&["branch", "-D"]) >= 10);
    assert!(env.count_git_calls(&["push", "origin", "--delete"]) >= 10);

    for number in 1..=10 {
        let comments = issue_comments(&env, "o/r", number);
        assert_eq!(comments.len(), 1, "issue {number} comments: {comments:?}");
        let body = comments[0]["body"].as_str().unwrap();
        assert!(body.contains(":final -->"));
        assert!(!body.contains(":blocked -->"));
    }
    for pr_number in 100..110 {
        let comments = pr_comments(&env, "o/r", pr_number);
        assert_eq!(comments.len(), 1, "PR {pr_number} comments: {comments:?}");
        assert!(comments[0]["body"]
            .as_str()
            .unwrap()
            .contains("Review verdict: pass"));
    }

    let (worktrees, local, remote) = env.list_leftover_lumen_state("o/r");
    assert!(worktrees.is_empty(), "worktrees left: {worktrees:?}");
    assert!(local.is_empty(), "local branches left: {local:?}");
    assert!(remote.is_empty(), "remote branches left: {remote:?}");

    let remote_path = env.remote_path("o/r");
    let merges = env.git_ok(
        &[
            "--git-dir",
            remote_path.to_str().unwrap(),
            "rev-list",
            "--merges",
            "main",
        ],
        &env.root,
    );
    assert!(
        merges.trim().is_empty(),
        "base branch has merge commits: {merges}"
    );
    let count = env.git_ok(
        &[
            "--git-dir",
            remote_path.to_str().unwrap(),
            "rev-list",
            "--count",
            "main",
        ],
        &env.root,
    );
    assert_eq!(count.trim(), "11", "expected linear base with 11 commits");
}

#[test]
fn acceptance_09_crash_resume_reuses_branch_and_pr_without_duplicates() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    env.set_pi_config(|config| config["hold_review"] = json!(true));
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    env.wait_for_issue_phase(1, "review", TIMEOUT);
    env.wait_until("review prompt started", TIMEOUT, |env| {
        !env.pi_prompts_for_role("review").is_empty()
    });
    let run = env.latest_run_for_issue(1).unwrap();
    let run_id = run["id"].as_i64().unwrap();
    let branch = run["branch"].as_str().unwrap().to_string();
    assert_eq!(all_prs(&env, "o/r").len(), 1);
    assert_eq!(pr_comments(&env, "o/r", 100).len(), 0);

    let pid_path = env
        .state
        .join("runs")
        .join(run_id.to_string())
        .join("run.pid");
    let pid = env.read_pid(&pid_path).expect("run pid file");
    AcceptanceEnv::kill_process(pid, "-KILL");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while AcceptanceEnv::process_alive(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    env.set_pi_config(|config| config["hold_review"] = json!(false));

    let (code, retry) = env.run_json(&["retry", "1", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(retry["lease_expired"], true);
    assert!(env.run_tick().success());
    let resumed = env.wait_for_issue_phase(1, "done", TIMEOUT);

    assert_eq!(resumed["id"].as_i64().unwrap(), run_id);
    assert_eq!(resumed["branch"].as_str().unwrap(), branch);
    let runs = env.runs();
    assert_eq!(runs.len(), 1, "resume created another run: {runs:?}");
    assert_eq!(env.count_gh_calls("pr create"), 1);
    assert_eq!(env.gh_calls_with_all(&["pr", "merge", "--squash"]), 1);
    assert_eq!(pr_comments(&env, "o/r", 100).len(), 1);
    assert_eq!(issue_comments(&env, "o/r", 1).len(), 1);
    assert_eq!(env.pi_prompts_for_role("review").len(), 2);
    let resumed_review = env.pi_prompts_for_role("review")[1]["pid"]
        .as_u64()
        .unwrap();
    let invocation = env
        .pi_invocations()
        .into_iter()
        .find(|value| value["pid"].as_u64() == Some(resumed_review))
        .unwrap();
    let args: Vec<&str> = invocation["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert!(
        args.contains(&"--session"),
        "resume did not reuse session: {args:?}"
    );

    let (worktrees, local, remote) = env.list_leftover_lumen_state("o/r");
    assert!(worktrees.is_empty(), "worktrees left: {worktrees:?}");
    assert!(local.is_empty(), "local branches left: {local:?}");
    assert!(remote.is_empty(), "remote branches left: {remote:?}");
}

#[test]
fn acceptance_10_thin_issue_is_worked_without_contract_block() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    env.add_issue(
        "o/r",
        1,
        "Fix papercuts",
        "## Problem\nfix papercuts\n",
        &["ready"],
    );
    assert!(env.run_tick().success());
    env.wait_for_issue_phase(1, "done", TIMEOUT);

    assert_eq!(env.runs().len(), 1);
    assert_eq!(env.count_gh_calls("pr create"), 1);
    assert_eq!(env.gh_calls_with_all(&["pr", "merge", "--squash"]), 1);
    let comments = issue_comments(&env, "o/r", 1);
    assert!(!comments
        .iter()
        .any(|comment| comment["body"].as_str().unwrap().contains(":blocked -->")));
    let final_count = comments
        .iter()
        .filter(|comment| comment["body"].as_str().unwrap().contains(":final -->"))
        .count();
    assert_eq!(final_count, 1);

    let (worktrees, local, remote) = env.list_leftover_lumen_state("o/r");
    assert!(worktrees.is_empty(), "worktrees left: {worktrees:?}");
    assert!(local.is_empty(), "local branches left: {local:?}");
    assert!(remote.is_empty(), "remote branches left: {remote:?}");
}

#[test]
fn acceptance_11_unauthorized_new_dependency_blocks_not_merge() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    env.set_pi_config(|config| {
        config["implement_actions"] = json!({
            "1": {"append_path": "Cargo.toml", "content": "newdep = \"1\"\n"}
        });
    });
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    let run = env.wait_for_issue_phase(1, "blocked", TIMEOUT);

    assert_eq!(env.count_gh_calls("pr create"), 0);
    assert_eq!(env.gh_calls_with_all(&["pr", "merge", "--squash"]), 0);
    assert!(all_prs(&env, "o/r").is_empty());
    assert!(run["blocked_reason"]
        .as_str()
        .unwrap()
        .contains("unplanned design change"));
    let comments = issue_comments(&env, "o/r", 1);
    assert_eq!(comments.len(), 1);
    assert!(comments[0]["body"].as_str().unwrap().contains("newdep"));
    let (worktrees, local, remote) = env.list_leftover_lumen_state("o/r");
    assert!(worktrees.is_empty(), "worktrees left: {worktrees:?}");
    assert!(local.is_empty(), "local branches left: {local:?}");
    assert!(remote.is_empty(), "remote branches left: {remote:?}");
}

#[test]
fn acceptance_11_out_of_scope_new_file_reported_to_reviewer_and_blocks_merge() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    env.set_pi_config(|config| {
        config["implement_actions"] = json!({
            "1": {"path": "outside/new.txt", "content": "outside scope\n"}
        });
        let finding = json!({
            "verdict": "findings",
            "summary": "Found an issue.",
            "findings": [{
                "severity": "major",
                "path": "outside/new.txt",
                "line": 1,
                "note": "new file is outside the allowed scope",
                "fix": "remove outside/new.txt"
            }],
            "question": null
        });
        config["review_plan"] = json!({"1": [finding.to_string(), finding.to_string()]});
    });
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    let run = env.wait_for_issue_phase(1, "blocked", TIMEOUT);

    let reviews = env.pi_prompts_for_role("review");
    assert_eq!(reviews.len(), 2);
    let prompt = reviews[0]["message"].as_str().unwrap();
    assert!(
        prompt.contains("Scope report:"),
        "review prompt missing scope report"
    );
    assert!(
        prompt.contains("\"out_of_scope_new_files\""),
        "prompt missing out_of_scope_new_files:\n{prompt}"
    );
    assert!(
        prompt.contains("outside/new.txt"),
        "prompt missing out-of-scope path:\n{prompt}"
    );
    assert_eq!(env.gh_calls_with_all(&["pr", "merge", "--squash"]), 0);
    assert_eq!(all_prs(&env, "o/r").len(), 1);
    assert_eq!(all_prs(&env, "o/r")[0]["state"], "OPEN");
    assert!(run["blocked_reason"]
        .as_str()
        .unwrap()
        .contains("review finding repeated"));
}

#[test]
fn acceptance_12_repo_and_global_limits_under_racing_ticks() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/a", &["--max-concurrent", "2"]);
    env.setup_repo("o/b", &["--max-concurrent", "1"]);
    let (code, _) = env.run_json(&["config", "set", "global_max_concurrent", "4", "--json"]);
    assert_eq!(code, 0);
    env.set_pi_config(|config| config["hold_implement"] = json!(true));
    for number in 1..=3 {
        env.add_issue(
            "o/a",
            number,
            &format!("A task {number}"),
            &contract_body(),
            &["ready"],
        );
    }
    for number in 1..=2 {
        env.add_issue(
            "o/b",
            number,
            &format!("B task {number}"),
            &contract_body(),
            &["ready"],
        );
    }

    let mut first = env.spawn_tick();
    let mut second = env.spawn_tick();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());

    let runs = env.runs();
    assert_eq!(runs.len(), 3, "expected A2+B1 claims, got {runs:?}");
    let active_a = runs.iter().filter(|run| run["repo"] == "o/a").count();
    let active_b = runs.iter().filter(|run| run["repo"] == "o/b").count();
    assert_eq!(active_a, 2);
    assert_eq!(active_b, 1);
    assert_eq!(env.count_gh_calls("add-label working"), 3);

    let state = env.gh_state();
    assert_eq!(
        state["repos"]["o/a"]["issues"]["3"]["labels"],
        json!(["ready"])
    );
    assert_eq!(
        state["repos"]["o/b"]["issues"]["2"]["labels"],
        json!(["ready"])
    );
    env.kill_active_runs();
}

#[test]
fn acceptance_12_global_limit_under_racing_ticks() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/a", &["--max-concurrent", "3"]);
    let (code, _) = env.run_json(&["config", "set", "global_max_concurrent", "2", "--json"]);
    assert_eq!(code, 0);
    env.set_pi_config(|config| config["hold_implement"] = json!(true));
    for number in 1..=3 {
        env.add_issue(
            "o/a",
            number,
            &format!("Task {number}"),
            &contract_body(),
            &["ready"],
        );
    }
    let mut first = env.spawn_tick();
    let mut second = env.spawn_tick();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());

    let runs = env.runs();
    assert_eq!(runs.len(), 2, "global limit exceeded: {runs:?}");
    assert_eq!(env.count_gh_calls("add-label working"), 2);
    let state = env.gh_state();
    assert_eq!(
        state["repos"]["o/a"]["issues"]["3"]["labels"],
        json!(["ready"])
    );
    env.kill_active_runs();
}

#[test]
fn acceptance_13_attach_read_only_nudge_and_detach() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    env.set_pi_config(|config| config["hold_implement"] = json!(true));
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    env.wait_for_issue_phase(1, "implement", TIMEOUT);
    let run = env.latest_run_for_issue(1).unwrap();
    let run_id = run["id"].as_i64().unwrap();
    let socket = env
        .state
        .join("runs")
        .join(run_id.to_string())
        .join("agent.sock");
    env.wait_until("implement prompt and socket", TIMEOUT, |env| {
        socket.exists()
            && !env.pi_prompts_for_role("implement").is_empty()
            && env.root.join("pi_pid").exists()
    });
    let pi_pid = env.read_pid(&env.root.join("pi_pid")).unwrap();
    assert!(AcceptanceEnv::process_alive(pi_pid));

    let mut read_only = Command::new("/usr/bin/timeout");
    read_only.args([
        "1",
        env!("CARGO_BIN_EXE_lumen"),
        "attach",
        "--read-only",
        "1",
    ]);
    env.configure_command(&mut read_only);
    let out = write_stdin_and_wait(read_only, "readonly steer should be ignored\n");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("working on issue 1"),
        "read-only attach output: {stdout:?} stderr: {stderr:?}"
    );
    assert!(stderr.contains("read-only attach: input is disabled"));
    assert!(!fs::read_to_string(env.root.join("pi_steers.log"))
        .unwrap_or_default()
        .contains("readonly steer"));

    let attach_out = write_stdin_and_wait(env.command(&["attach", "1"]), "attach steer\n");
    assert!(
        attach_out.status.success(),
        "attach failed: {}",
        String::from_utf8_lossy(&attach_out.stderr)
    );
    env.wait_for_file_contains(&env.root.join("pi_steers.log"), "attach steer", TIMEOUT);
    assert!(
        AcceptanceEnv::process_alive(pi_pid),
        "detach stopped the fake agent"
    );

    let (code, nudge) = env.run_json(&["nudge", "1", "use the existing helper", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(nudge["delivered"], true);
    env.wait_for_file_contains(
        &env.root.join("pi_steers.log"),
        "use the existing helper",
        TIMEOUT,
    );
    assert!(AcceptanceEnv::process_alive(pi_pid));
    let log = fs::read_to_string(
        env.state
            .join("runs")
            .join(run_id.to_string())
            .join("run.log"),
    )
    .unwrap();
    assert!(log.contains("nudge author="));
    assert!(log.contains("use the existing helper"));

    env.release_pi();
    env.wait_for_issue_phase(1, "done", TIMEOUT);
    assert_eq!(env.gh_calls_with_all(&["pr", "merge", "--squash"]), 1);
}

#[test]
fn acceptance_14_mcp_tools_parity_nudge_and_no_shell() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    env.wait_for_issue_phase(1, "done", TIMEOUT);

    let list = env.mcp_requests(&[json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list"
    })]);
    let tools = list[0]["result"]["tools"].as_array().unwrap();
    let mut names: Vec<String> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "lumen_cancel",
            "lumen_doctor",
            "lumen_nudge",
            "lumen_read_log",
            "lumen_retry",
            "lumen_status"
        ]
    );
    for tool in tools {
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    }

    let (status_code, cli_status) = env.run_json(&["status", "--json"]);
    assert_eq!(status_code, 0);
    let mcp_status = env.mcp_tool_result("lumen_status", json!({}));
    assert_eq!(mcp_status, cli_status);

    let (logs_code, cli_logs) = env.run_json(&["logs", "1", "--lines", "5", "--json"]);
    assert_eq!(logs_code, 0);
    let mcp_logs = env.mcp_tool_result("lumen_read_log", json!({"issue": 1, "lines": 5}));
    assert_eq!(mcp_logs, cli_logs);

    let (doctor_code, cli_doctor) = env.run_json(&["doctor", "--json"]);
    assert_eq!(doctor_code, 0);
    let mcp_doctor = env.mcp_tool_result("lumen_doctor", json!({}));
    assert_eq!(mcp_doctor, cli_doctor);

    let error = env.mcp_tool_result("run_shell", json!({"command": "echo hi"}));
    assert!(error["message"]
        .as_str()
        .unwrap_or("")
        .contains("unknown tool"));
    let error = env.mcp_tool_result("lumen_status", json!({"command": "echo hi"}));
    assert!(error["message"]
        .as_str()
        .unwrap_or("")
        .contains("unknown argument"));

    env.set_pi_config(|config| config["hold_implement"] = json!(true));
    env.add_issue(
        "o/r",
        2,
        "Add the second widget",
        &contract_body(),
        &["ready"],
    );
    assert!(env.run_tick().success());
    let run2 = env.wait_for_issue_phase(2, "implement", TIMEOUT);
    let run2_id = run2["id"].as_i64().unwrap();
    let socket2 = env
        .state
        .join("runs")
        .join(run2_id.to_string())
        .join("agent.sock");
    env.wait_until("nudge socket ready", TIMEOUT, |env| {
        socket2.exists()
            && env
                .pi_prompts_for_role("implement")
                .iter()
                .any(|prompt| prompt["issue"] == "2")
    });
    let (code, cli_nudge) = env.run_json(&["nudge", "2", "cli nudge", "--json"]);
    assert_eq!(code, 0);
    let mcp_nudge = env.mcp_tool_result("lumen_nudge", json!({"issue": 2, "text": "mcp nudge"}));
    assert_eq!(mcp_nudge, cli_nudge);
    env.wait_for_file_contains(&env.root.join("pi_steers.log"), "cli nudge", TIMEOUT);
    env.wait_for_file_contains(&env.root.join("pi_steers.log"), "mcp nudge", TIMEOUT);

    let (code, cli_retry) = env.run_json(&["retry", "2", "--json"]);
    assert_eq!(code, 0);
    let mcp_retry = env.mcp_tool_result("lumen_retry", json!({"issue": 2}));
    assert_eq!(mcp_retry, cli_retry);
    let state_log = fs::read_to_string(env.state.join("state.log")).unwrap_or_default();
    assert!(state_log.contains("client=cli") && state_log.contains("action=nudge"));
    assert!(state_log.contains("client=mcp") && state_log.contains("action=nudge"));

    env.release_pi();
    env.wait_for_issue_phase(2, "done", TIMEOUT);
}

#[test]
fn acceptance_15_ignores_ready_issue_labeled_by_non_owner() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    env.add_issue("o/r", 1, "Untrusted task", &contract_body(), &["ready"]);
    env.set_issue_label_actor("o/r", 1, "attacker");
    assert!(env.run_tick().success());
    assert!(env.latest_run_for_issue(1).is_none());
    let (code, status) = env.run_json(&["status", "--json"]);
    assert_eq!(code, 0);
    assert!(
        status["queue"].as_array().unwrap().is_empty(),
        "untrusted issue shown in queue: {status}"
    );
    assert!(issue_comments(&env, "o/r", 1).is_empty());
}

#[test]
fn acceptance_16_auto_resolves_rebase_conflict_and_merges() {
    let env = AcceptanceEnv::new();
    env.setup_repo("o/r", &[]);
    env.set_pi_config(|config| {
        config["implement_actions"] = json!({
            "1": {"path": "conflict.txt", "content": "branch change\n"}
        });
        config["hold_review"] = json!(true);
        config["conflict_resolutions"] = json!({"1": "resolved change\n"});
    });
    env.add_issue("o/r", 1, "Add the widget", &contract_body(), &["ready"]);
    assert!(env.run_tick().success());
    env.wait_until("review session to start", TIMEOUT, |env| {
        !env.pi_prompts_for_role("review").is_empty()
    });

    let seed = env.root.join("seeds/o_r");
    fs::write(seed.join("conflict.txt"), "base change\n").unwrap();
    fs::write(seed.join("base_new.txt"), "base only\n").unwrap();
    env.git_ok(&["add", "-A"], &seed);
    env.git_ok(&["commit", "-q", "-m", "Advance base"], &seed);
    env.git_ok(&["push", "-q", "origin", "main"], &seed);

    env.release_pi();
    env.wait_for_issue_phase(1, "done", TIMEOUT);

    let conflicts = env.pi_prompts_for_role("conflict");
    assert_eq!(conflicts.len(), 1, "conflict prompts: {conflicts:?}");
    let prompt = conflicts[0]["message"].as_str().unwrap_or("");
    assert!(prompt.contains("conflict.txt"), "prompt: {prompt}");
    assert!(env.count_git_calls(&["rebase", "--continue"]) >= 1);

    let prs = all_prs(&env, "o/r");
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0]["state"], "MERGED", "pr state: {}", prs[0]);
    let body = prs[0]["body"].as_str().unwrap();
    assert!(
        !body.contains("base_new.txt"),
        "PR body picked up the new base commit:\n{body}"
    );
    assert_eq!(issue_comments(&env, "o/r", 1).len(), 1);
    assert_eq!(merged_prs(&env, "o/r").len(), 1);
}
