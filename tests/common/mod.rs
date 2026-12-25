#![allow(dead_code)]

use std::env;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde_json::{json, Value};
use tempfile::TempDir;

const GH_SCRIPT: &str = r#"#!/usr/bin/python3
import fcntl
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = "__ROOT__"
STATE_PATH = os.path.join(ROOT, "gh_state.json")
LOCK_PATH = os.path.join(ROOT, "gh.lock")
LOG_PATH = os.path.join(ROOT, "gh.log")
GIT = "/usr/bin/git"

def log_call(args):
    with open(LOG_PATH, "a") as handle:
        handle.write(json.dumps(args) + "\n")

def default_state():
    return {"repos": {}, "next_pr": 100, "next_comment": 1000, "next_issue": 200}

def load_state():
    if os.path.exists(STATE_PATH):
        with open(STATE_PATH) as handle:
            return json.load(handle)
    return default_state()

def save_state(state):
    tmp = STATE_PATH + ".tmp"
    with open(tmp, "w") as handle:
        json.dump(state, handle, indent=2, sort_keys=True)
    os.replace(tmp, STATE_PATH)

def repo_state(state, repo):
    entry = state["repos"].setdefault(repo, {})
    entry.setdefault("default_branch", "main")
    entry.setdefault("labels", [])
    entry.setdefault("issues", {})
    entry.setdefault("prs", {})
    entry.setdefault("comments", {})
    entry.setdefault("pr_checks", [])
    entry.setdefault("base_checks", [])
    return entry

def remote_path(repo):
    owner, name = repo.split("/", 1)
    return os.path.join(ROOT, "remotes", owner, name + ".git")

def git_text(args, cwd=None, check=True):
    env = os.environ.copy()
    env["GIT_CONFIG_GLOBAL"] = "/dev/null"
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env.setdefault("GIT_AUTHOR_NAME", "Lumen Test")
    env.setdefault("GIT_AUTHOR_EMAIL", "lumen@example.test")
    env.setdefault("GIT_COMMITTER_NAME", "Lumen Test")
    env.setdefault("GIT_COMMITTER_EMAIL", "lumen@example.test")
    return subprocess.run([GIT] + args, cwd=cwd, env=env, text=True,
                          capture_output=True, check=check)

def remote_sha(repo, branch):
    result = git_text(["--git-dir", remote_path(repo), "rev-parse", "refs/heads/" + branch],
                      check=False)
    if result.returncode == 0:
        return result.stdout.strip()
    return ""

def option(args, name):
    if name in args:
        index = args.index(name)
        if index + 1 < len(args):
            return args[index + 1]
    return ""

def repo_from_args(args):
    repo = option(args, "--repo")
    if repo:
        return repo
    if args and args[0] == "api" and len(args) > 1:
        parts = args[1].split("?", 1)[0].split("/")
        if len(parts) >= 4 and parts[0] == "repos":
            return parts[1] + "/" + parts[2]
    if len(args) >= 3 and args[0] == "repo" and args[1] == "view":
        return args[2]
    return ""

def labels_json(labels):
    return [{"name": label} for label in labels]

def comments_for(repo, number):
    return repo_state_by_name.get(repo, {}).get("comments", {}).get(str(number), [])

repo_state_by_name = {}
state_ref = None

def get_repo(repo):
    return repo_state(state_ref, repo)

def handle(args):
    global state_ref, repo_state_by_name
    repo = repo_from_args(args)
    if args[:2] == ["auth", "status"]:
        if os.path.exists(os.path.join(ROOT, "gh_auth_fail")):
            return 1, "", "auth failed\n"
        return 0, "", ""
    if args[:2] == ["repo", "view"]:
        entry = get_repo(repo)
        branch = entry.get("default_branch", "main")
        return 0, json.dumps({"defaultBranchRef": {"name": branch}}) + "\n", ""
    if args[:2] == ["label", "list"]:
        entry = get_repo(repo)
        return 0, json.dumps(labels_json(entry.get("labels", []))) + "\n", ""
    if args[:2] == ["label", "create"]:
        entry = get_repo(repo)
        name = args[2]
        if not any(existing.lower() == name.lower() for existing in entry["labels"]):
            entry["labels"].append(name)
        return 0, "", ""
    if args[:2] == ["issue", "list"]:
        entry = get_repo(repo)
        want_state = option(args, "--state") or "open"
        want_label = option(args, "--label")
        items = []
        for key in sorted(entry["issues"].keys(), key=lambda value: int(value)):
            issue = entry["issues"][key]
            if want_state.lower() != "all" and issue.get("state", "OPEN").lower() != want_state.lower():
                continue
            if want_label and want_label not in issue.get("labels", []):
                continue
            items.append({
                "number": issue["number"],
                "title": issue["title"],
                "body": issue.get("body", ""),
                "state": issue.get("state", "OPEN"),
                "labels": labels_json(issue.get("labels", [])),
                "createdAt": issue.get("createdAt", "2026-01-01T00:00:00Z"),
            })
        return 0, json.dumps(items) + "\n", ""
    if args[:2] == ["issue", "view"]:
        entry = get_repo(repo)
        number = args[2]
        issue = entry["issues"].get(number)
        if issue is None:
            return 1, "", "issue not found\n"
        payload = {
            "title": issue["title"],
            "body": issue.get("body", ""),
            "state": issue.get("state", "OPEN"),
            "labels": labels_json(issue.get("labels", [])),
            "comments": entry["comments"].get(number, []),
        }
        return 0, json.dumps(payload) + "\n", ""
    if args[:2] == ["issue", "edit"]:
        entry = get_repo(repo)
        number = args[2]
        issue = entry["issues"].get(number)
        if issue is None:
            return 1, "", "issue not found\n"
        add = option(args, "--add-label")
        remove = option(args, "--remove-label")
        labels = issue.setdefault("labels", [])
        if add:
            for label in add.split(","):
                if label and label not in labels:
                    labels.append(label)
        if remove:
            for label in remove.split(","):
                labels[:] = [item for item in labels if item != label]
        return 0, "", ""
    if args[:2] == ["issue", "create"]:
        entry = get_repo(repo)
        number = state_ref["next_issue"]
        state_ref["next_issue"] += 1
        title = option(args, "--title")
        body = option(args, "--body")
        entry["issues"][str(number)] = {
            "number": number,
            "title": title,
            "body": body,
            "state": "OPEN",
            "labels": [],
            "createdAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        }
        url = "https://github.com/%s/issues/%d" % (repo, number)
        return 0, url + "\n", ""
    if args[:2] == ["pr", "list"]:
        entry = get_repo(repo)
        want_state = (option(args, "--state") or "open").lower()
        items = []
        for key in sorted(entry["prs"].keys(), key=lambda value: int(value)):
            pr = entry["prs"][key]
            if pr.get("state", "OPEN").lower() != want_state:
                continue
            items.append({
                "number": pr["number"],
                "body": pr.get("body", ""),
                "headRefName": pr["head"],
                "state": pr.get("state", "OPEN"),
            })
        return 0, json.dumps(items) + "\n", ""
    if args[:2] == ["pr", "create"]:
        entry = get_repo(repo)
        number = state_ref["next_pr"]
        state_ref["next_pr"] += 1
        base = option(args, "--base")
        head = option(args, "--head")
        title = option(args, "--title")
        body_file = option(args, "--body-file")
        body = open(body_file).read() if body_file else ""
        pr = {
            "number": number,
            "base": base,
            "head": head,
            "title": title,
            "body": body,
            "state": "OPEN",
            "url": "https://github.com/%s/pull/%d" % (repo, number),
            "head_sha": remote_sha(repo, head),
            "merge_commit": None,
        }
        entry["prs"][str(number)] = pr
        return 0, pr["url"] + "\n", ""
    if args[:2] == ["pr", "edit"]:
        entry = get_repo(repo)
        number = args[2]
        pr = entry["prs"].get(number)
        if pr is None:
            return 1, "", "pr not found\n"
        body_file = option(args, "--body-file")
        if body_file:
            pr["body"] = open(body_file).read()
        return 0, "", ""
    if args[:2] == ["pr", "view"]:
        entry = get_repo(repo)
        number = args[2]
        pr = entry["prs"].get(number)
        if pr is None:
            return 1, "", "pr not found\n"
        head_sha = remote_sha(repo, pr["head"]) or pr.get("head_sha", "")
        payload = {
            "state": pr.get("state", "OPEN"),
            "number": pr["number"],
            "url": pr["url"],
            "body": pr.get("body", ""),
            "headRefName": pr["head"],
            "headRefOid": head_sha,
            "baseRefName": pr["base"],
            "mergeCommit": {"oid": pr["merge_commit"]} if pr.get("merge_commit") else None,
            "title": pr.get("title", ""),
        }
        return 0, json.dumps(payload) + "\n", ""
    if args[:2] == ["pr", "checks"]:
        entry = get_repo(repo)
        return 0, json.dumps(entry.get("pr_checks", [])) + "\n", ""
    if args[:2] == ["pr", "merge"]:
        entry = get_repo(repo)
        number = args[2]
        pr = entry["prs"].get(number)
        if pr is None:
            return 1, "", "pr not found\n"
        if pr.get("state") != "MERGED":
            bare = remote_path(repo)
            tmp = tempfile.mkdtemp(prefix="squash-", dir=ROOT)
            try:
                git_text(["clone", "-q", "-b", pr["base"], bare, tmp])
                git_text(["-C", tmp, "fetch", "-q", "origin", pr["head"]])
                git_text(["-C", tmp, "merge", "--squash", "-q", "FETCH_HEAD"])
                git_text(["-C", tmp, "commit", "-q", "-m", "Squash merge PR #%s" % number])
                git_text(["-C", tmp, "push", "-q", "origin", pr["base"]])
                pr["merge_commit"] = git_text(["-C", tmp, "rev-parse", "HEAD"]).stdout.strip()
            finally:
                shutil.rmtree(tmp, ignore_errors=True)
            pr["state"] = "MERGED"
            match = re.search(r"Fixes #(\d+)", pr.get("body", ""))
            if match:
                issue = entry["issues"].get(match.group(1))
                if issue is not None:
                    issue["state"] = "CLOSED"
        return 0, "", ""
    if args and args[0] == "api":
        endpoint = args[1].split("?", 1)[0]
        parts = endpoint.split("/")
        method = option(args, "--method") or "GET"
        raw_field = option(args, "--raw-field")
        body = raw_field[5:] if raw_field.startswith("body=") else raw_field
        named = option(args, "--field")
        if endpoint == "user":
            owner = repo.split("/", 1)[0] if repo else "unknown"
            return 0, json.dumps({"login": owner}) + "\n", ""
        if len(parts) >= 6 and parts[3] == "issues" and parts[5] == "events":
            number = parts[4]
            entry = get_repo(repo)
            issue = entry["issues"].get(number)
            if issue is None:
                return 1, "", "issue not found\n"
            actor = issue.get("label_actor") or repo.split("/", 1)[0]
            events = [
                {"event": "labeled", "label": {"name": label}, "actor": {"login": actor}}
                for label in issue.get("labels", [])
            ]
            return 0, json.dumps([events]) + "\n", ""
        if "check-runs" in endpoint:
            sha = parts[5] if len(parts) > 5 else "unknown"
            entry = get_repo(repo)
            payload = {
                "commit_url": "https://github.com/%s/commit/%s" % (repo, sha),
                "html_url": "https://github.com/%s/commit/%s" % (repo, sha),
                "check_runs": entry.get("base_checks", []),
            }
            return 0, json.dumps(payload) + "\n", ""
        if len(parts) >= 6 and parts[3] == "issues" and parts[4] == "comments":
            comment_id = parts[5]
            entry = get_repo(repo)
            for items in entry["comments"].values():
                for item in items:
                    if str(item.get("id")) == comment_id:
                        if named:
                            body = named[6:] if named.startswith("body=") else named
                        item["body"] = body
                        return 0, json.dumps(item) + "\n", ""
            return 1, "", "comment not found\n"
        if len(parts) >= 6 and parts[3] == "issues" and parts[5] == "comments":
            number = parts[4]
            entry = get_repo(repo)
            if method.upper() == "POST":
                comment_id = state_ref["next_comment"]
                state_ref["next_comment"] += 1
                item = {
                    "id": str(comment_id),
                    "user": {"login": "lumen"},
                    "body": body,
                    "createdAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                    "url": "https://github.com/%s/issues/%s#issuecomment-%d" % (repo, number, comment_id),
                }
                entry["comments"].setdefault(number, []).append(item)
                return 0, json.dumps(item) + "\n", ""
            return 0, json.dumps(entry["comments"].get(number, [])) + "\n", ""
    return 0, "", ""

args = sys.argv[1:]
log_call(args)
lock = open(LOCK_PATH, "a+")
fcntl.flock(lock, fcntl.LOCK_EX)
try:
    state_ref = load_state()
    for repo_name, repo_value in state_ref.get("repos", {}).items():
        repo_state_by_name[repo_name] = repo_value
    code, stdout, stderr = handle(args)
    save_state(state_ref)
finally:
    fcntl.flock(lock, fcntl.LOCK_UN)
    lock.close()
if stdout:
    sys.stdout.write(stdout)
if stderr:
    sys.stderr.write(stderr)
sys.exit(code)
"#;

const GIT_SCRIPT: &str = r#"#!/usr/bin/python3
import json
import os
import subprocess
import sys

ROOT = "__ROOT__"
REAL_GIT = "/usr/bin/git"
args = sys.argv[1:]
with open(os.path.join(ROOT, "git.log"), "a") as handle:
    handle.write(json.dumps(args) + "\n")
mapped = []
for arg in args:
    if arg.startswith("https://github.com/"):
        rest = arg[len("https://github.com/"):]
        if rest.endswith(".git"):
            rest = rest[:-4]
        owner, name = rest.split("/", 1)
        arg = os.path.join(ROOT, "remotes", owner, name + ".git")
    mapped.append(arg)
env = os.environ.copy()
env["GIT_CONFIG_GLOBAL"] = "/dev/null"
env["GIT_CONFIG_NOSYSTEM"] = "1"
env.setdefault("GIT_AUTHOR_NAME", "Lumen Test")
env.setdefault("GIT_AUTHOR_EMAIL", "lumen@example.test")
env.setdefault("GIT_COMMITTER_NAME", "Lumen Test")
env.setdefault("GIT_COMMITTER_EMAIL", "lumen@example.test")
sys.exit(subprocess.call([REAL_GIT] + mapped, env=env))
"#;

const PI_SCRIPT: &str = r#"#!/usr/bin/python3
import json
import os
import re
import select
import subprocess
import sys
import time

ROOT = "__ROOT__"
GIT = "/usr/bin/git"
PASS = json.dumps({"verdict": "pass", "summary": "Checked the change and tests pass.", "findings": [], "question": None})

def log_json(name, payload):
    with open(os.path.join(ROOT, name), "a") as handle:
        handle.write(json.dumps(payload) + "\n")

def emit(payload):
    sys.stdout.write(json.dumps(payload) + "\n")
    sys.stdout.flush()

def option(args, name):
    if name in args:
        index = args.index(name)
        if index + 1 < len(args):
            return args[index + 1]
    return ""

def load_config():
    path = os.path.join(ROOT, "pi_config.json")
    if not os.path.exists(path):
        return {}
    try:
        with open(path) as handle:
            return json.load(handle)
    except Exception:
        return {}

def run_git(args, cwd):
    env = os.environ.copy()
    env["GIT_CONFIG_GLOBAL"] = "/dev/null"
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env.setdefault("GIT_AUTHOR_NAME", "Lumen Test")
    env.setdefault("GIT_AUTHOR_EMAIL", "lumen@example.test")
    env.setdefault("GIT_COMMITTER_NAME", "Lumen Test")
    env.setdefault("GIT_COMMITTER_EMAIL", "lumen@example.test")
    return subprocess.run([GIT] + args, cwd=cwd, env=env, text=True,
                          capture_output=True, check=False)

def commit_worktree(cwd, message):
    run_git(["add", "-A"], cwd)
    run_git(["commit", "-q", "-m", message], cwd)

def apply_action(cwd, action, issue):
    if not isinstance(action, dict):
        return
    content = action.get("content", "change for issue %s\n" % issue)
    if "append_path" in action:
        path = os.path.join(cwd, action["append_path"])
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "a") as handle:
            handle.write(content)
    elif "path" in action:
        path = os.path.join(cwd, action["path"])
        os.makedirs(os.path.dirname(path) or cwd, exist_ok=True)
        with open(path, "w") as handle:
            handle.write(content)
    commit_worktree(cwd, action.get("message", "Issue #%s change" % issue))

def log_steer(line):
    try:
        record = json.loads(line)
    except Exception:
        record = {"type": "raw", "message": line}
    log_json("pi_steers.log", {"pid": os.getpid(), "record": record})

class StdinLines:
    def __init__(self):
        self.fd = sys.stdin.fileno()
        self.buffer = b""
        self.eof = False

    def _read(self):
        data = os.read(self.fd, 4096)
        if not data:
            self.eof = True
            return False
        self.buffer += data
        return True

    def _pop_line(self):
        index = self.buffer.find(b"\n")
        if index == -1:
            return None
        line = self.buffer[:index + 1]
        self.buffer = self.buffer[index + 1:]
        return line.decode("utf-8", errors="replace")

    def readline(self):
        while True:
            line = self._pop_line()
            if line is not None:
                return line
            if self.eof:
                if self.buffer:
                    line = self.buffer.decode("utf-8", errors="replace")
                    self.buffer = b""
                    return line
                return ""
            self._read()

    def wait_lines(self, timeout):
        lines = []
        if not self.eof and (not self.buffer or b"\n" not in self.buffer):
            ready, _, _ = select.select([self.fd], [], [], timeout)
            if not ready:
                return lines
            self._read()
        while True:
            line = self._pop_line()
            if line is None:
                break
            lines.append(line)
        if self.eof and self.buffer:
            lines.append(self.buffer.decode("utf-8", errors="replace"))
            self.buffer = b""
        return lines

reader = StdinLines()

def wait_hold(issue, role):
    release = os.path.join(ROOT, "pi_release")
    next_event = 0.0
    while not os.path.exists(release):
        lines = reader.wait_lines(0.03)
        if reader.eof and not lines and not reader.buffer:
            sys.exit(0)
        for line in lines:
            if line.strip():
                log_steer(line)
        now = time.time()
        if now >= next_event:
            emit({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "%s issue %s" % (role, issue)}],
                },
            })
            next_event = now + 0.1

def issue_number(message, cwd):
    match = re.search(r"issue #(\d+)", message)
    if match:
        return match.group(1)
    match = re.search(r"-(\d+)-\d+$", cwd)
    if match:
        return match.group(1)
    return "1"

args = sys.argv[1:]
cwd = os.getcwd()
log_json("pi_invocations.log", {"args": args, "cwd": cwd, "pid": os.getpid()})
session_dir = option(args, "--session-dir") or os.path.join(cwd, ".pi-session")
os.makedirs(session_dir, exist_ok=True)
resume_file = option(args, "--session")
session_id = None
session_file = None
if resume_file and os.path.exists(resume_file):
    try:
        with open(resume_file) as handle:
            first = handle.readline()
        session_id = json.loads(first).get("id")
        session_file = resume_file
    except Exception:
        session_id = None
if not session_id:
    session_id = "sess-%s-%s" % (os.getpid(), time.time_ns())
    session_file = os.path.join(session_dir, session_id + ".jsonl")
    with open(session_file, "w") as handle:
        handle.write(json.dumps({"id": session_id}) + "\n")
with open(os.path.join(ROOT, "pi_pid"), "w") as handle:
    handle.write(str(os.getpid()) + "\n")

last_text = ""

while True:
    raw_line = reader.readline()
    if raw_line == "":
        break
    line = raw_line.strip()
    if not line:
        continue
    try:
        record = json.loads(line)
    except Exception:
        continue
    kind = record.get("type")
    request_id = record.get("id")
    if kind == "get_state":
        emit({
            "type": "response",
            "id": request_id,
            "success": True,
            "data": {"sessionId": session_id, "sessionFile": session_file},
        })
        continue
    if kind == "get_last_assistant_text":
        emit({
            "type": "response",
            "id": request_id,
            "success": True,
            "data": {"text": last_text},
        })
        continue
    if kind == "steer":
        log_steer(line)
        continue
    if kind == "abort":
        sys.exit(0)
    if kind != "prompt":
        continue
    message = record.get("message", "")
    issue = issue_number(message, cwd)
    config = load_config()
    if "You are an independent reviewer" in message:
        role = "review"
    elif "resolving a rebase conflict" in message:
        role = "conflict"
    elif "fixing review findings" in message:
        role = "fix"
    elif "fixing the PR body check" in message:
        role = "body_repair"
    elif "You are the implementer for" in message or "Continue the same task" in message:
        role = "implement"
    else:
        role = "other"
    log_json("pi_prompts.log", {
        "pid": os.getpid(),
        "role": role,
        "issue": issue,
        "cwd": cwd,
        "message": message,
    })
    if role == "implement":
        hold = bool(config.get("hold_implement")) or issue in [str(x) for x in config.get("hold_issues", [])]
        if hold:
            wait_hold(issue, "working on")
        results = config.get("implement_results", {})
        if issue in results:
            value = results[issue]
            last_text = value if isinstance(value, str) else json.dumps(value)
        else:
            action = config.get("implement_actions", {}).get(issue)
            if action is None:
                action = {"path": "change.txt", "content": "issue %s\n" % issue}
            apply_action(cwd, action, issue)
            last_text = json.dumps({"status": "done", "summary": "Implemented issue %s" % issue})
    elif role == "fix":
        action = config.get("fix_actions", {}).get(issue)
        if action is None:
            name = "fix-%s-%s.txt" % (os.getpid(), time.time_ns())
            action = {"path": name, "content": "review fix for issue %s\n" % issue}
        apply_action(cwd, action, issue)
        last_text = json.dumps({"status": "done", "summary": "Fixed review findings"})
    elif role == "conflict":
        resolution = config.get("conflict_resolutions", {}).get(
            issue, "resolved conflict for issue %s\n" % issue
        )
        status = run_git(["diff", "--name-only", "--diff-filter=U"], cwd)
        for name in status.stdout.splitlines():
            name = name.strip()
            if not name:
                continue
            target = os.path.join(cwd, name)
            os.makedirs(os.path.dirname(target) or cwd, exist_ok=True)
            with open(target, "w") as handle:
                handle.write(resolution)
        last_text = json.dumps({"status": "done", "summary": "Resolved rebase conflicts"})
    elif role == "body_repair":
        action = config.get("body_repair_actions", {}).get(issue)
        if action is not None:
            apply_action(cwd, action, issue)
        results = config.get("body_repair_results", {})
        if issue in results:
            value = results[issue]
            last_text = value if isinstance(value, str) else json.dumps(value)
        else:
            last_text = json.dumps({"status": "done", "summary": "Checked PR body check"})
    elif role == "review":
        hold = bool(config.get("hold_review")) or issue in [str(x) for x in config.get("hold_review_issues", [])]
        if hold:
            wait_hold(issue, "reviewing")
        emit({"type": "tool_execution_start", "toolName": "bash", "args": {"command": "git diff --stat"}})
        plan = config.get("review_plan", {}).get(issue)
        if isinstance(plan, list) and plan:
            counter_path = os.path.join(ROOT, "pi_review_count_%s" % issue)
            count = 0
            if os.path.exists(counter_path):
                try:
                    count = int(open(counter_path).read().strip() or "0")
                except Exception:
                    count = 0
            if count < len(plan):
                last_text = plan[count]
                with open(counter_path, "w") as handle:
                    handle.write(str(count + 1))
            else:
                last_text = config.get("review_default", PASS)
        elif isinstance(plan, str):
            last_text = plan
        else:
            last_text = config.get("review_default", PASS)
        emit({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": "Review complete"}]}})
    else:
        last_text = json.dumps({"status": "done", "summary": "Done"})

    emit({"type": "response", "id": request_id, "success": True, "data": {}})
    emit({"type": "agent_settled"})
"#;

pub struct AcceptanceEnv {
    _dir: TempDir,
    pub root: PathBuf,
    pub state: PathBuf,
    pub bin: PathBuf,
}

impl AcceptanceEnv {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = root.join("state");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(root.join("remotes")).unwrap();
        let root_text = root.display().to_string();
        write_script(&bin.join("gh"), &GH_SCRIPT.replace("__ROOT__", &root_text));
        write_script(
            &bin.join("git"),
            &GIT_SCRIPT.replace("__ROOT__", &root_text),
        );
        write_script(&bin.join("pi"), &PI_SCRIPT.replace("__ROOT__", &root_text));
        fs::write(
            root.join("gh_state.json"),
            serde_json::to_string_pretty(&json!({
                "repos": {},
                "next_pr": 100,
                "next_comment": 1000,
                "next_issue": 200
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(root.join("pi_config.json"), "{}").unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        Self {
            _dir: dir,
            root,
            state,
            bin,
        }
    }

    pub fn path_env(&self) -> OsString {
        let mut paths = vec![self.bin.as_os_str().to_os_string()];
        if let Some(old) = env::var_os("PATH") {
            paths.extend(env::split_paths(&old).map(|path| path.into_os_string()));
        }
        env::join_paths(paths).unwrap()
    }

    pub fn configure_command(&self, command: &mut Command) {
        command
            .env("LUMEN_STATE_DIR", &self.state)
            .env("PATH", self.path_env())
            .env("HOME", self.root.join("home"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Lumen Test")
            .env("GIT_AUTHOR_EMAIL", "lumen@example.test")
            .env("GIT_COMMITTER_NAME", "Lumen Test")
            .env("GIT_COMMITTER_EMAIL", "lumen@example.test")
            .env_remove("NO_COLOR");
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lumen"));
        command.args(args);
        self.configure_command(&mut command);
        command
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    pub fn run_json(&self, args: &[&str]) -> (i32, Value) {
        let out = self.run(args);
        let code = out.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            panic!(
                "command {args:?} exited {code} with empty stdout; stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let value = serde_json::from_str(trimmed).unwrap_or_else(|err| {
            panic!("command {args:?} did not print JSON: {err}: {trimmed:?}")
        });
        (code, value)
    }

    pub fn spawn_tick(&self) -> Child {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("tick.log"))
            .unwrap();
        let err = log.try_clone().unwrap();
        let mut command = self.command(&["run"]);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(err));
        command.spawn().unwrap()
    }

    pub fn run_tick(&self) -> ExitStatus {
        let mut child = self.spawn_tick();
        child.wait().unwrap()
    }

    pub fn setup_remote(&self, repo: &str, extra_files: &[(&str, &str)], template: bool) {
        let owner_name: Vec<&str> = repo.split('/').collect();
        let bare = self
            .root
            .join("remotes")
            .join(owner_name[0])
            .join(format!("{}.git", owner_name[1]));
        fs::create_dir_all(bare.parent().unwrap()).unwrap();
        let seed = self
            .root
            .join("seeds")
            .join(format!("{}_{}", owner_name[0], owner_name[1]));
        fs::create_dir_all(&seed).unwrap();
        self.git(
            &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
            &self.root,
        );
        self.git(&["init", "-q", "-b", "main"], &seed);
        self.git(&["config", "user.name", "Lumen Test"], &seed);
        self.git(&["config", "user.email", "lumen@example.test"], &seed);
        fs::write(seed.join("README.md"), "# Lumen test repository\n").unwrap();
        fs::write(
            seed.join("Cargo.toml"),
            "[package]\nname = \"sample\"\nversion = \"0.1.0\"\n\n[dependencies]\n",
        )
        .unwrap();
        let validate = seed.join("validate.sh");
        fs::write(&validate, "#!/bin/sh\necho validation ok\n").unwrap();
        fs::set_permissions(&validate, fs::Permissions::from_mode(0o755)).unwrap();
        if template {
            let template_dir = seed.join(".github/ISSUE_TEMPLATE");
            fs::create_dir_all(&template_dir).unwrap();
            fs::write(
                template_dir.join("lumen-task.md"),
                include_str!("../../docs/issue-template.md"),
            )
            .unwrap();
        }
        for (path, content) in extra_files {
            let target = seed.join(path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(target, content).unwrap();
        }
        self.git(&["add", "-A"], &seed);
        self.git(&["commit", "-q", "-m", "Initial commit"], &seed);
        self.git(&["remote", "add", "origin", bare.to_str().unwrap()], &seed);
        self.git(&["push", "-q", "origin", "main"], &seed);
        self.update_gh_state(|state| {
            let entry = state["repos"]
                .as_object_mut()
                .unwrap()
                .entry(repo.to_string())
                .or_insert_with(|| {
                    json!({
                        "default_branch": "main",
                        "labels": [],
                        "issues": {},
                        "prs": {},
                        "comments": {},
                        "pr_checks": [],
                        "base_checks": []
                    })
                });
            entry["default_branch"] = json!("main");
        });
    }

    pub fn onboard(&self, repo: &str, extra_args: &[&str]) -> Output {
        let mut args = vec!["repo", "add", repo, "--validate", "./validate.sh"];
        args.extend_from_slice(extra_args);
        args.push("--json");
        self.run(&args)
    }

    pub fn setup_repo(&self, repo: &str, extra_args: &[&str]) {
        self.setup_remote(repo, &[], true);
        let out = self.onboard(repo, extra_args);
        assert!(
            out.status.success(),
            "repo add failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub fn remote_path(&self, repo: &str) -> PathBuf {
        let mut parts = repo.split('/');
        self.root
            .join("remotes")
            .join(parts.next().unwrap())
            .join(format!("{}.git", parts.next().unwrap()))
    }

    pub fn clone_path(&self, repo: &str) -> PathBuf {
        let mut parts = repo.split('/');
        self.state
            .join("repos")
            .join(parts.next().unwrap())
            .join(parts.next().unwrap())
    }

    pub fn git(&self, args: &[&str], cwd: &Path) -> Output {
        let mut command = Command::new("/usr/bin/git");
        command
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Lumen Test")
            .env("GIT_AUTHOR_EMAIL", "lumen@example.test")
            .env("GIT_COMMITTER_NAME", "Lumen Test")
            .env("GIT_COMMITTER_EMAIL", "lumen@example.test");
        command.output().unwrap()
    }

    pub fn git_ok(&self, args: &[&str], cwd: &Path) -> String {
        let out = self.git(args, cwd);
        assert!(
            out.status.success(),
            "git {args:?} failed in {}: {}",
            cwd.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    pub fn gh_state(&self) -> Value {
        let path = self.root.join("gh_state.json");
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    pub fn update_gh_state<F: FnOnce(&mut Value)>(&self, change: F) {
        let mut state = self.gh_state();
        change(&mut state);
        let path = self.root.join("gh_state.json");
        let tmp = self.root.join("gh_state.json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(&state).unwrap()).unwrap();
        fs::rename(tmp, path).unwrap();
    }

    pub fn add_issue(&self, repo: &str, number: i64, title: &str, body: &str, labels: &[&str]) {
        self.update_gh_state(|state| {
            let entry = state["repos"]
                .as_object_mut()
                .unwrap()
                .entry(repo.to_string())
                .or_insert_with(|| {
                    json!({
                        "default_branch": "main",
                        "labels": [],
                        "issues": {},
                        "prs": {},
                        "comments": {},
                        "pr_checks": [],
                        "base_checks": []
                    })
                });
            let created = format!("2026-01-01T00:00:{:02}Z", number);
            let labels: Vec<String> = labels.iter().map(|label| label.to_string()).collect();
            entry["issues"].as_object_mut().unwrap().insert(
                number.to_string(),
                json!({
                    "number": number,
                    "title": title,
                    "body": body,
                    "state": "OPEN",
                    "labels": labels,
                    "createdAt": created
                }),
            );
        });
    }

    pub fn add_issue_comment(&self, repo: &str, number: i64, author: &str, body: &str) {
        self.update_gh_state(|state| {
            let entry = state["repos"][repo].as_object_mut().unwrap();
            let id = entry["comments"]
                .as_object()
                .map(|map| map.len() as i64)
                .unwrap_or(0)
                + 5000
                + number;
            let item = json!({
                "id": id.to_string(),
                "user": {"login": author},
                "body": body,
                "createdAt": "2026-01-02T00:00:00Z",
                "url": format!("https://github.com/{repo}/issues/{number}#issuecomment-{id}")
            });
            entry["comments"]
                .as_object_mut()
                .unwrap()
                .entry(number.to_string())
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .unwrap()
                .push(item);
        });
    }

    pub fn set_issue_labels(&self, repo: &str, number: i64, labels: &[&str]) {
        self.update_gh_state(|state| {
            let issue = &mut state["repos"][repo]["issues"][number.to_string()];
            issue["labels"] = json!(labels
                .iter()
                .map(|label| label.to_string())
                .collect::<Vec<_>>());
        });
    }

    pub fn add_issue_label(&self, repo: &str, number: i64, label: &str) {
        self.update_gh_state(|state| {
            let labels = state["repos"][repo]["issues"][number.to_string()]["labels"]
                .as_array_mut()
                .unwrap();
            if !labels.iter().any(|item| item.as_str() == Some(label)) {
                labels.push(json!(label));
            }
        });
    }

    pub fn set_issue_label_actor(&self, repo: &str, number: i64, actor: &str) {
        self.update_gh_state(|state| {
            state["repos"][repo]["issues"][number.to_string()]["label_actor"] = json!(actor);
        });
    }

    pub fn set_issue_body(&self, repo: &str, number: i64, body: &str) {
        self.update_gh_state(|state| {
            state["repos"][repo]["issues"][number.to_string()]["body"] = json!(body);
        });
    }

    pub fn set_base_checks(&self, repo: &str, checks: Value) {
        self.update_gh_state(|state| {
            state["repos"][repo]["base_checks"] = checks;
        });
    }

    pub fn set_pr_checks(&self, repo: &str, checks: Value) {
        self.update_gh_state(|state| {
            state["repos"][repo]["pr_checks"] = checks;
        });
    }

    pub fn pi_config(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.root.join("pi_config.json")).unwrap())
            .unwrap_or_else(|_| json!({}))
    }

    pub fn set_pi_config<F: FnOnce(&mut Value)>(&self, change: F) {
        let mut config = self.pi_config();
        if !config.is_object() {
            config = json!({});
        }
        change(&mut config);
        fs::write(
            self.root.join("pi_config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
    }

    pub fn release_pi(&self) {
        fs::write(self.root.join("pi_release"), "go\n").unwrap();
    }

    pub fn json_lines(&self, name: &str) -> Vec<Value> {
        fs::read_to_string(self.root.join(name))
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap_or(Value::Null))
            .collect()
    }

    pub fn gh_calls(&self) -> Vec<Vec<String>> {
        self.json_lines("gh.log")
            .into_iter()
            .map(|value| {
                value
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| item.as_str().unwrap().to_string())
                    .collect()
            })
            .collect()
    }

    pub fn gh_call_texts(&self) -> Vec<String> {
        self.gh_calls()
            .into_iter()
            .map(|args| args.join(" "))
            .collect()
    }

    pub fn count_gh_calls(&self, needle: &str) -> usize {
        self.gh_call_texts()
            .iter()
            .filter(|call| call.contains(needle))
            .count()
    }

    pub fn gh_calls_with_all(&self, needles: &[&str]) -> usize {
        self.gh_call_texts()
            .iter()
            .filter(|call| needles.iter().all(|needle| call.contains(needle)))
            .count()
    }

    pub fn git_calls(&self) -> Vec<Vec<String>> {
        self.json_lines("git.log")
            .into_iter()
            .map(|value| {
                value
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| item.as_str().unwrap().to_string())
                    .collect()
            })
            .collect()
    }

    pub fn count_git_calls(&self, needles: &[&str]) -> usize {
        self.git_calls()
            .iter()
            .filter(|args| {
                needles
                    .iter()
                    .all(|needle| args.iter().any(|arg| arg == needle))
            })
            .count()
    }

    pub fn pi_prompts(&self) -> Vec<Value> {
        self.json_lines("pi_prompts.log")
    }

    pub fn pi_prompts_for_role(&self, role: &str) -> Vec<Value> {
        self.pi_prompts()
            .into_iter()
            .filter(|value| value["role"] == role)
            .collect()
    }

    pub fn pi_invocations(&self) -> Vec<Value> {
        self.json_lines("pi_invocations.log")
    }

    pub fn pi_steers(&self) -> Vec<Value> {
        self.json_lines("pi_steers.log")
    }

    pub fn status(&self) -> Value {
        let out = self.run(&["status", "--json"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let trimmed = stdout.trim();
        assert!(
            !trimmed.is_empty(),
            "status failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_str(trimmed)
            .unwrap_or_else(|err| panic!("bad status JSON: {err}: {trimmed:?}"))
    }

    pub fn runs(&self) -> Vec<Value> {
        let db_path = self.state.join("lumen.db");
        if !db_path.exists() {
            return Vec::new();
        }
        let conn = Connection::open(db_path).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, repo, issue, phase, branch, session_id, base_sha, head_sha, pr_number, started_at, updated_at, lease_until, blocked_reason FROM runs ORDER BY id",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |row| {
                Ok(json!({
                    "id": row.get::<_, i64>(0)?,
                    "repo": row.get::<_, String>(1)?,
                    "issue": row.get::<_, i64>(2)?,
                    "phase": row.get::<_, String>(3)?,
                    "branch": row.get::<_, String>(4)?,
                    "session_id": row.get::<_, Option<String>>(5)?,
                    "base_sha": row.get::<_, Option<String>>(6)?,
                    "head_sha": row.get::<_, Option<String>>(7)?,
                    "pr_number": row.get::<_, Option<i64>>(8)?,
                    "started_at": row.get::<_, i64>(9)?,
                    "updated_at": row.get::<_, i64>(10)?,
                    "lease_until": row.get::<_, i64>(11)?,
                    "blocked_reason": row.get::<_, Option<String>>(12)?,
                }))
            })
            .unwrap();
        rows.flatten().collect()
    }

    pub fn latest_run_for_issue(&self, issue: i64) -> Option<Value> {
        self.runs()
            .into_iter()
            .filter(|run| run["issue"] == issue)
            .max_by_key(|run| run["id"].as_i64().unwrap_or(0))
    }

    pub fn wait_until<F: FnMut(&AcceptanceEnv) -> bool>(
        &self,
        what: &str,
        timeout: Duration,
        mut check: F,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            if check(self) {
                return;
            }
            if Instant::now() >= deadline {
                let status = self.run(&["status", "--json"]);
                let tick = fs::read_to_string(self.root.join("tick.log")).unwrap_or_default();
                let mut logs = String::new();
                if let Ok(entries) = fs::read_dir(self.state.join("runs")) {
                    for entry in entries.flatten() {
                        let log = entry.path().join("run.log");
                        if let Ok(text) = fs::read_to_string(&log) {
                            logs.push_str(&format!("--- {} ---\n{}\n", log.display(), text));
                        }
                    }
                }
                panic!(
                    "timed out waiting for {what}; status={}; tick={}; logs={}",
                    String::from_utf8_lossy(&status.stdout),
                    tick,
                    logs
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn wait_for_issue_phase(&self, issue: i64, phase: &str, timeout: Duration) -> Value {
        self.wait_until(&format!("issue {issue} phase {phase}"), timeout, |env| {
            let Some(run) = env.latest_run_for_issue(issue) else {
                return false;
            };
            if run["phase"] != phase {
                return false;
            }
            if matches!(phase, "done" | "blocked") {
                let run_id = run["id"].as_i64().unwrap();
                let pid_path = env
                    .state
                    .join("runs")
                    .join(run_id.to_string())
                    .join("run.pid");
                return !pid_path.exists();
            }
            true
        });
        self.latest_run_for_issue(issue).unwrap()
    }

    pub fn wait_for_idle(&self, timeout: Duration) {
        self.wait_until("all runs idle", timeout, |env| {
            env.runs()
                .iter()
                .all(|run| matches!(run["phase"].as_str(), Some("done") | Some("blocked")))
        });
    }

    pub fn wait_for_file_contains(&self, path: &Path, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(text) = fs::read_to_string(path) {
                if text.contains(needle) {
                    return;
                }
            }
            if Instant::now() >= deadline {
                panic!("timed out waiting for {needle:?} in {}", path.display());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn kill_process(pid: u32, signal: &str) {
        let _ = Command::new("kill")
            .arg(signal)
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    pub fn process_alive(pid: u32) -> bool {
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

    pub fn read_pid(&self, path: &Path) -> Option<u32> {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
    }

    pub fn kill_active_runs(&self) {
        for run in self.runs() {
            let phase = run["phase"].as_str().unwrap_or("");
            if matches!(phase, "done" | "blocked") {
                continue;
            }
            let run_id = run["id"].as_i64().unwrap();
            let pid_path = self
                .state
                .join("runs")
                .join(run_id.to_string())
                .join("run.pid");
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(pid) = self.read_pid(&pid_path) {
                    Self::kill_process(pid, "-KILL");
                    let wait_until = Instant::now() + Duration::from_secs(2);
                    while Self::process_alive(pid) && Instant::now() < wait_until {
                        thread::sleep(Duration::from_millis(20));
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    pub fn mcp_requests(&self, requests: &[Value]) -> Vec<Value> {
        let mut child = self
            .command(&["mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            for request in requests {
                writeln!(stdin, "{}", serde_json::to_string(request).unwrap()).unwrap();
            }
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "mcp failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    pub fn mcp_tool_result(&self, name: &str, arguments: Value) -> Value {
        let responses = self.mcp_requests(&[json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        })]);
        let response = &responses[0];
        if let Some(error) = response.get("error") {
            return error.clone();
        }
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap_or_else(|_| json!(text))
    }

    pub fn mcp_tool_error(&self, name: &str, arguments: Value) -> Value {
        self.mcp_tool_result(name, arguments)
    }

    pub fn list_leftover_lumen_state(&self, repo: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
        let clone = self.clone_path(repo);
        let remote = self.remote_path(repo);
        let local_branches = self
            .git_ok(
                &[
                    "for-each-ref",
                    "--format=%(refname:short)",
                    "refs/heads/lumen/",
                ],
                &clone,
            )
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToString::to_string)
            .collect();
        let remote_branches = self
            .git_ok(
                &[
                    "--git-dir",
                    remote.to_str().unwrap(),
                    "for-each-ref",
                    "--format=%(refname:short)",
                    "refs/heads/lumen/",
                ],
                &self.root,
            )
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToString::to_string)
            .collect();
        let worktrees = fs::read_dir(self.state.join("worktrees"))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path().display().to_string())
                    .collect()
            })
            .unwrap_or_default();
        (worktrees, local_branches, remote_branches)
    }
}

pub fn write_script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

pub fn contract_body() -> String {
    "## Problem\nThe widget is missing.\n\n## Expected behavior\nAdd the widget so the user can use it.\n\n## Acceptance criteria\n- The widget works.\n\n## Decisions already made\nUse the existing helper.\n\n## Out of scope\nNothing else.\n\n## Verification\n- ./validate.sh\n".to_string()
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

pub fn write_stdin_and_wait(mut command: Command, input: &str) -> Output {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    child.wait_with_output().unwrap()
}

pub fn file_open_append(path: &Path) -> File {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
}
