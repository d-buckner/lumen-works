# Lumen Works Specification

Status: draft for implementation
Language: Rust
Purpose: a small local worker that watches GitHub issues with a `ready` label
and turns each one into a complete, reviewed, merged PR. The selling points are
that it works every time and that a new developer can read the whole codebase
in an afternoon.

## 1. Why This Tool Exists

Unattended delivery agents fail in predictable ways. These problems come from
real use of existing alternatives. Lumen Works takes a clear position on each
one.

Observed in a two-day evaluation of one existing tool: 35 of 44 delivery PRs
shipped the repository template unchanged, 5 main-branch CI failures came from
push-only workflows after merge, 53 worktrees and 90 task branches were left
behind, the base branch gained 56 merge commits including 20 base-sync merges,
and issues received 6 to 11 machine comments each.

- **Blank PR bodies.** Copying a repository template leaves placeholder text in
  the body. The PR body is generated from the issue, the diff, and the real
  verification result, and it is checked before the PR opens.
- **Runner-owned deadlocks.** A worker that owns the PR body but denies edits
  can block on a check that reads the body. The worker owns the body and keeps
  it current after every change.
- **Main breaks after merge.** A workflow that runs only on push to the base
  branch can pass all PR checks and fail on main. The merge gate tests the
  merged tree, including push-only checks, and watches the base branch after
  merge.
- **Risky auto-merges.** Security, data, release, and architecture changes need
  a human. The risk gate stops them before merge.
- **Rubber-stamp review.** A reviewer with shared history or no evidence is not
  a review. In the evaluation, risky auth and ingress changes merged with one
  internal review round and no formal GitHub review. Lumen runs a fresh
  reviewer session, records a verdict with evidence, and bounds fix rounds.
- **Workspace and history pollution.** Base merges and leftover worktrees
  clutter the repository. Lumen keeps the base branch linear, serializes
  merges, and cleans up every worktree and branch.
- **Comment spam.** Progress dumps drown the one sentence a human needs.
  Lumen keeps GitHub comments to a small fixed budget and keeps details in
  local logs.
- **Vague tasks and design drift.** Thin tickets invite the agent to invent
  scope and architecture. In the evaluation, "fix papercuts" tasks produced
tiny PRs with no screenshots or evidence, and the agent was told to pick a
safe default and keep delivering. The maintainer breaks work into small decided
tasks. The worker stops when a task needs a design decision.
- **Overbuilt runners.** Queueing, leases, and retries do not need a large
  framework. The evaluated tool had about 61,000 lines across 200 modules and
  15 dispatch labels. A small Rust binary with SQLite, Unix tools, and simple
  processes is easier to trust and repair.

## 2. Design Rules

1. **Rust, one binary.** `lumen` is a single synchronous binary. No async
   runtime, no daemon framework, no web server, no plugin system.
2. **Small enough to read.** Target under 4,000 lines of application code.
   Each module has one job and does it with plain functions.
3. **Unix tools do the work.** Shell out to `git`, `gh`, and the coding agent.
   Do not use a GitHub SDK, a libgit2 wrapper, or custom HTTP code when `gh`
   and `git` already exist.
4. **One process per run.** The scheduler claims an issue, spawns
   `lumen run-issue <id>` as a child process, and exits. Concurrency is just
   more child processes. No threads, no async tasks, no in-memory queue.
5. **Files, SQLite, locks, sockets, signals.** State lives in one SQLite file.
   Locks use SQLite transactions or `flock`. Live control uses a Unix domain
   socket in the run directory. Logs go to stderr, so systemd/journald or a
   shell redirect owns them. `SIGTERM` and `SIGINT` stop cleanly.
6. **No hidden magic.** No generated state machines, no dynamic config
   layers, no internal RPC beyond the agent's own JSONL protocol. A function
   called `run_issue` reads from top to bottom and shows every step.
7. **No architecture by accident.** The maintainer owns design. The worker
   owns execution inside a decided task. When a task needs a design decision,
   the worker stops and asks. It does not pick a default and keep going.
8. **One service, two clients.** CLI and MCP are thin adapters over the same
   Rust service functions and the same SQLite state. A command and its MCP tool
   return the same data. Never reimplement behavior in the MCP layer.
9. **Boring dependencies.** `rusqlite`, `serde`, `serde_json`, `toml`, and a
   small CLI parser. Nothing else unless it removes more code than it adds.

## 3. Core Thesis and Product Definition

### 3.1 Architecture up front, implementation downstream

The maintainer, optionally with a larger planning model, breaks work into small
digestible tasks before any agent touches code. Each task states the design
that is already accepted and the exact behavior to deliver. The worker executes
one task per PR. The goal is that main receives no architectural surprises,
only low-level implementation gaps that are cheap and low risk to fix.

Rules for the worker:

- A `ready` issue is a contract. The worker implements the contract and does
  not expand it.
- The worker may fill low-level implementation gaps inside the accepted design:
  helper names, local control flow, test structure, exact messages, and file
  edits inside the named area.
- The worker must not make architectural decisions on its own. This includes new
  dependencies, new modules or files outside the task scope, new abstractions
  or frameworks, public API or CLI contract changes, schema or migration
  changes, cross-module refactors, and CI or release changes.
- If the task cannot be finished without one of those decisions, stop as
  `blocked` with one specific question and a recommended option. Do not guess.
- If the task is too large for one PR, or spans several architectural areas,
  stop as `blocked` with `needs split` and a short proposed split. Do not do a
  partial or sprawling delivery.
- Reuse the patterns already in the repository. Do not add a second way to do
  something that already exists.

### 3.2 Breaking work into tasks

`lumen shape <goal-or-issue>` is an optional planning helper for the maintainer.
It runs a read-only agent session with a configured larger model. It reads the
repository and writes ordered task drafts as markdown under
`<state_dir>/drafts/`. Each draft is a candidate GitHub issue in the task
contract format below. `lumen shape` never edits code, never creates issues,
and never labels anything `ready`. The maintainer edits the drafts, creates
issues, and applies `ready` when a task is ready to execute.

A maintainer can also do this shaping with any other tool or by hand. The
worker only depends on the issue contract, not on how the issue was written.

### 3.3 Task contract

A `ready` issue must give the worker these facts:

- **Problem:** what is wrong or missing, with the observed error or path.
- **Expected behavior:** the exact contract to implement.
- **Acceptance criteria:** observable checks that prove the behavior.
- **Decisions already made:** the design choices the maintainer accepted.
- **Out of scope:** what the worker must not change or add.
- **Verification:** commands or checks that prove the result.

Optional: files or areas to touch, and allowed new files or symbols.

If a task is missing the design, the expected behavior, or the acceptance
criteria, the worker stops as `blocked` and asks for the missing part. It does
not invent a design from a thin ticket such as "fix papercuts" or "clean up
this area".

### 3.4 Product definition

Lumen Works watches GitHub repositories for issues with a `ready` label and
processes them with per-repository and global concurrency limits.

For each issue it does this:

1. Claim the issue.
2. Cut a fresh worktree from the latest base branch.
3. Run a coding agent to implement and verify the change inside the task
   contract.
4. Write a complete, truthful PR body from the issue, diff, and verification.
5. Open the PR.
6. Run an independent review, including an architectural conformance check.
   Fix findings in bounded rounds.
7. Merge only when checks pass on the exact merge result and risk gates allow.
8. Delete the branch and worktree. Post one short result on the issue.

It runs on one machine with one shared GitHub identity. It needs no hosted
service, no webhook server, and no database server. A human can attach to any
live agent session to watch it or steer it in a new direction.

## 4. Non-Goals (MVP)

- No hosted service, multi-tenant API, or web UI.
- No epics, milestones, release automation, content-only tasks, or ops tasks.
- No plugin API, no trait-object abstractions, no async runtime.
- No rewrite of repository CI. Use the repository's own checks.
- No automatic merge of protected branches. The worker merges PRs, never pushes
  to `main` directly.
- No pull request labels for delivery state. State stays on the issue.
- No web UI for live sessions. The terminal and the Unix socket are the UI.

## 5. Core Model

### 5.1 Labels

Use four labels by default. Names are configurable per repository.

| Label | Meaning |
|---|---|
| `ready` | Issue is eligible for work |
| `working` | One run owns the issue |
| `blocked` | Human action is required |
| `done` | Delivery merged or issue closed by the worker |

Add `human-review` only when the risk gate requires a person. Never write
delivery labels to a PR. Remove `ready` and `working` when the worker finishes.

### 5.2 Queue and concurrency

- Poll `gh issue list` every 60 seconds. No webhook server.
- The scheduler is `lumen run`. It claims eligible issues and spawns one child
  process per run: `lumen run-issue <run_id>`. Each child owns one worktree and
  one agent session and renews its lease with a heartbeat.
- Two limits:
  - `global_max_concurrent` is one setting for the whole worker. Default 1.
  - `repo.max_concurrent` is one column per repository. Default 1.
- Before claiming, count active runs (`phase` not `done` or `blocked` and
  `lease_until > now`) globally and for that repository. Claim only when both
  counts are below their limits. Do the count and the insert inside one
  `BEGIN IMMEDIATE` SQLite transaction so two ticks cannot exceed a limit.
- Claim by swapping `ready` to `working` with `gh issue edit`. Before starting,
  check for an open PR linked to the issue and for an active run in SQLite.
- Order: oldest `ready` issue first. Fill slots until both limits are reached.
- Merges are serialized per repository even when `repo.max_concurrent` is above
  1. Take a per-repo merge lock with `flock` before the merge gate. A second run
  waits, then re-checks its branch against the new base and re-runs checks.
- On crash or restart, resume any `working` issue whose lease is stale. Reuse
  its existing branch and worktree. Never open a second PR for the same issue.
- `lumen run` exits after it spawns children. A systemd timer runs it every
  minute to refill freed slots. No long-lived scheduler daemon is required.

### 5.3 Runs and branches

- Branch name: `lumen/issue-<number>-<short-slug>`.
- Worktree path: `<state_dir>/worktrees/<repo>-<number>-<run_id>`.
- Base: the latest `origin/<base>` when the run starts. Record the base SHA in
  SQLite.
- Before merge, update the branch with a rebase or GitHub's update-branch. Do
  not merge `origin/<base>` into the task branch with a merge commit. Use a
  squash merge so `main` stays linear.
- Delete the worktree and branch after merge, close, or cancel. Prune stale
  worktrees and branches at startup and after each run.

### 5.4 SQLite state

One file: `<state_dir>/lumen.db`. Enable WAL mode and `busy_timeout`.

```sql
CREATE TABLE settings (
  key TEXT PRIMARY KEY,           -- 'global_max_concurrent'
  value TEXT NOT NULL
);

CREATE TABLE repos (
  name TEXT PRIMARY KEY,          -- owner/repo
  base_branch TEXT NOT NULL,
  dispatch_label TEXT NOT NULL,
  max_concurrent INTEGER NOT NULL DEFAULT 1,
  validate_command TEXT NOT NULL,
  pr_body_check TEXT,
  post_merge_commands TEXT,       -- JSON array of strings
  high_risk_paths TEXT,           -- JSON array of glob strings
  agent_command TEXT NOT NULL
);

CREATE TABLE runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  repo TEXT NOT NULL,
  issue INTEGER NOT NULL,
  phase TEXT NOT NULL,            -- claim, prepare, implement, pr, review, merge, done, blocked
  role TEXT,                      -- implement or review: the live session role
  branch TEXT,
  worktree TEXT,
  session_id TEXT,                -- Pi session id for attach and resume
  base_sha TEXT,
  head_sha TEXT,
  pr_number INTEGER,
  lease_until INTEGER NOT NULL,   -- unix seconds
  started_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  blocked_reason TEXT,
  log_path TEXT NOT NULL
);

CREATE UNIQUE INDEX one_active_run
  ON runs (repo, issue)
  WHERE phase NOT IN ('done', 'blocked');
```

Use a transaction for claim, lease, and concurrency-count updates. GitHub
labels are the visible queue. SQLite holds run history and allows resume after
a crash. Do not write run JSON to GitHub comments.

### 5.5 Attach and nudge a live session

Every agent session runs through Pi RPC mode so the worker and a human can both
talk to it:

```text
pi --mode rpc --session-dir <run_dir>/session --name <repo>-<issue> ...
```

The worker speaks JSONL over the child's stdin and stdout. It records the
current Pi session id in `runs.session_id` and its role in `runs.role`. The
worker listens on one Unix domain socket at `<run_dir>/agent.sock`. When a
phase starts a new session (review, or a fix round), the worker rebinds the
same socket path to the new child.

The socket is a relay, not a new protocol. A client sends Pi RPC JSONL
commands. The worker forwards them to Pi's stdin. Pi events from stdout go to
the run log and to every connected client. This uses plain `UnixListener` from
Rust std and needs no extra crate or daemon.

Commands:

- `lumen attach <issue>`: connect to the live run socket. Print readable events
  (assistant text, tool calls, phase changes). A line typed at the prompt is
  sent as a Pi `steer` command (`{"type":"steer","message":"..."}`), so it
  reaches the agent after the current tool batch and before the next model
  call. Press Ctrl-] to detach. Detaching never stops the run. If the run is
  not live, print the log tail and suggest `lumen session <issue>`.
- `lumen attach --read-only <issue>`: observe only. Do not accept stdin or send
  commands. This also works for any live run by other users on the same host.
- `lumen nudge <issue> <text>`: one-shot steering message for scripts. Fails
  with a clear error when no live session is attached to that issue.
- `lumen session <issue>`: open the persisted Pi session interactively in the
  worktree with `pi --session <session_id>`. This is for a stopped or blocked
  run. Refuse while the run is live and point to `lumen attach` instead, so two
  writers never share one session file.

Rules:

- Only the worker owns Pi's stdin. Attach clients send commands through the
  worker socket. A disconnected client must not kill Pi.
- Nudge text is task direction, not trusted automation input. Log every nudge
  with its author (local Unix user), timestamp, and text in the run log.
- The socket lives under the run directory with mode `0700`. It is removed on
  close out.
- The worker keeps reading Pi stdout even when no client is attached, so the
  run log is always complete.

## 6. Run Lifecycle

### Phase 1: Prepare and Task Contract Check

- Read the issue title, body, and human comments. Ignore bot comments from this
  tool when building task context.
- Check the task contract from section 3.3. If the issue lacks the expected
  behavior, decisions already made, acceptance criteria, or scope boundary,
  stop as `blocked` with one question. Do not invent a design or scope.
- Read repository rules: `AGENTS.md`, `CONTRIBUTING`, AI policy, PR template,
  validation config, and relevant workflows.
- Write a short plan file under the run worktree's excluded run directory:
  - acceptance criteria copied from the issue;
  - decisions already made and out of scope copied from the issue;
  - files to change;
  - verification commands from the repository's own tooling;
  - risks and unknowns.
- If the task looks too large for one PR or needs a new module, dependency,
  schema, public contract, or cross-module refactor that the issue does not
  authorize, stop as `blocked` with `needs split` or one specific design
  question.

### Phase 2: Implement

- Run the coding agent in the worktree in Pi RPC mode with a short, stable
  prompt. Serve the run's Unix socket for attach and nudge (section 5.5).
- Tell the agent that the issue is the full contract. It implements the stated
  behavior and reuses existing repository patterns. It must stop and report a
  design gap instead of choosing a new architecture.
- The agent follows repository instructions, uses TDD for new logic, and runs
  the repository's validation commands before committing.
- Every blocking shell command runs under `timeout`.
- The agent may commit locally. The worker owns git operations that touch the
  remote, PR creation, labels, and merge.
- The worker checks that the worktree is clean and has commits before opening a
  PR. It also checks that the diff stays inside the stated scope and has no
  new dependency, schema, or public contract change unless the issue allows
  it. A violation stops as `blocked` or goes to human review.

### Phase 3: PR Description and Open

The worker generates the PR title and body from structured facts, not from a
blank template. See section 7. Validate the body with the repository's PR lint
before opening the PR. Create the PR with `gh pr create --body-file`. The PR
body includes `Fixes #<number>` on its own line.

### Phase 4: Independent Review

- Start a new agent session with a reviewer prompt. The reviewer sees the
  issue, the exact diff from base to head, and the verification output. It does
  not see the implementer's chat history. The worker rebinds the run socket to
  this session and sets `runs.role = 'review'`, so a human can attach to it.
- The reviewer checks correctness, edge cases, callers, security, scope, tests,
  and evidence. It also checks architectural conformance: no new dependency,
  abstraction, module layout, public contract, or schema beyond what the issue
  authorizes. A design gap is a finding, not a style note. The reviewer returns
  a structured verdict: pass, findings with severity and file/line, or a human
  question.
- A fix round applies findings in a new agent session. Bounded to 3 rounds. If
  the same finding repeats twice, stop and ask a human.
- Re-run repository validation after fixes and update the PR body so it
  matches the final head.
- Post one review summary comment with the verdict and evidence. Keep findings
  short. Do not post a comment for every internal step.

### Phase 5: Merge Gate

Merge only when all conditions hold:

- The PR is open and the head is the reviewed head.
- Every required check on the PR is green.
- The repository validation command passes locally on the merge result.
- Every check that runs on `push` to the base branch also passes on the merge
  result, or the repository runs it on PRs too. Test the merged tree, not only
  the PR head.
- The branch is up to date with the base, or the merge queue updates it and
  re-runs checks.
- No unresolved findings remain.
- The risk gate allows automatic merge (section 8.3).
- No other delivery is merging in the same repository. Serialize merges so
  post-merge checks cannot race.

Use squash merge by default. Delete the branch after merge. Wait for post-merge
CI on the base branch. If it fails, pause the queue, open one fix issue or
revert run, and do not continue merging.

### Phase 6: Close Out

- Set the issue to `done`, remove `working` and `ready`.
- Post one short final comment with the PR link and merged commit.
- Remove the worktree, delete the local and remote branch, clear the lease.

## 7. PR Body Specification

The PR body is a product surface. It must let a busy maintainer understand the
change in one read and verify it without opening the diff.

Required sections, in this order. If the repository has a PR template, its
headings replace the matching headings here and no template placeholder text
may remain.

```markdown
Fixes #<issue>

## Summary
One to three sentences. State the user-visible result.

## What Changed
- One bullet per behavior. Name the main files or components.

## Why
State the problem this removes. Quote the exact error, issue text, or command
when available.

## Architectural Fit
State that the change follows the task contract and existing repository
patterns. Name any new dependency, module, public contract, or schema change,
and quote the issue decision that authorizes it. Use "None" when there are
none.

## Verification
- `command` -> exit code and short result.
- CI checks: names or links.
- For UI: screenshot paths or uploaded images, browser used, light/dark and
  mobile/desktop when relevant.

## Changelog
n/a
(or one bullet per changelog entry that matches the repository format)

## Risks and Limits
Known edge cases, follow-ups, or "None."
```

Rules for the PR writer:

- Never emit template instructions or placeholders: `Describe the change`,
  `State the problem`, `Name the command`, `TODO`, `TBD`, empty sections.
- Do not copy the issue body. Summarize the actual diff.
- Verification commands must be the commands that actually ran, with real exit
  codes. Do not list a suite that did not run.
- The Architectural Fit section must match the diff. If the diff contains an
  unplanned design change, the worker stops instead of opening a PR.
- Run the repository's PR body check locally before opening the PR. For
  example, a changelog check that reads the PR body must run on the file before
  creation. If a check reads the PR body, run the same logic locally.
- The PR title is specific and action-oriented. Use the repository's commit or
  title convention when one exists.
- The worker updates the PR body after every fix round. The body must match the
  current head. This prevents a body-driven check deadlock.
- No run ID in visible prose. If correlation is needed, use a hidden marker.
- No attribution footer unless the repository asks for one.

A deterministic `pr_body` module builds the body from the plan, diff stats,
changed files, verification results, and agent notes. The module rejects any
body that still contains template placeholder patterns.

## 8. Review, Risk, and Failure Handling

### 8.1 Review protocol

- The reviewer is a fresh agent session with no implementer history.
- Because one GitHub identity cannot formally approve its own PR, record the
  verdict in a structured PR comment with a hidden marker and a short visible
  summary. Optionally support a second review identity when configured.
- The reviewer must cite evidence for a pass: commands run and key checks.
- Review focuses on correctness, security, data loss, scope, and architectural
  conformance. Do not ask for style churn.

### 8.2 Blocked issues

Use `blocked` only for a real human decision or missing prerequisite:

- missing information or ambiguous acceptance criteria;
- permissions or external service failures the worker cannot fix;
- repeated same finding;
- risk gate requiring human approval.

The blocked comment has three parts: the plain reason in one sentence, one
question with at most four options, and a link to local logs or evidence. Put
command output in the local run log, not in the issue. Resume when a human
answers and adds `ready` again.

Never block on work the worker owns: PR body, branch name, labels, commit
message, worktree state, or merge conflicts it can repair.

### 8.3 Risk gate

Require human approval before merge when a diff touches any configured
high-risk path or condition. Defaults:

- authentication, authorization, sessions, secrets, crypto, or OIDC;
- database migrations or destructive data changes;
- CI workflows, release scripts, deployment config, or dependency lockfiles
  with new dependencies;
- public API, CLI, or config contract changes;
- any new dependency, new module or file outside the task scope, new
  abstraction or framework, schema or migration change, or cross-module
  refactor not explicitly authorized in the issue;
- large diffs above a configured threshold;
- labels such as `security` or `human-review`.

For these, open the PR, finish review, then set `human-review` on the issue and
post one comment with the risk and what to check. Do not merge. This would
have stopped security-sensitive and release changes before merge.

### 8.4 Retries and crashes

- Retry transient failures (network, GitHub rate limit, CI infra) with a bound.
- Do not retry a deterministic failure unchanged. Report the real command and
  exit code in the local log and the blocked reason.
- Keep the branch and worktree across retries. A resumed run reuses the
  existing PR when one exists.
- Lease expiry resumes a crashed run with its stored `session_id` when the
  session file still exists. It does not duplicate comments or PRs.

## 9. Repository Onboarding

`lumen repo add <owner>/<repo>` does this:

1. Verify `gh auth` and git access.
2. Detect the default branch.
3. Create missing dispatch labels.
4. Read repository instructions and PR template.
5. Offer to check for an issue template that matches the task contract in
   section 3.3. Do not rewrite repository files automatically.
6. Discover the validation command from repository config or take it from a
   flag. Prefer the repository's own command, for example
   `./scripts/validate --tier pr`.
7. Ask for commands that run only on `push` to the base branch, or record that
   none exist.
8. Insert the repository row into SQLite. Keep config in the database, not in a
   new config language.

## 10. CLI and MCP: One Service, Two Clients

### 10.1 One service layer

All behavior lives in `service.rs` as plain Rust functions over a `Ctx`:
list repos, list runs, get run, read log, claim and spawn, retry, cancel, nudge,
shape, repo add, config set, doctor, status, attach relay, and so on. Each
returns a typed result struct or a typed error.

The CLI and MCP server are thin adapters:

- `cli.rs` parses argv, calls one service function, and formats the result for
a terminal, JSON, or stream output.
- `mcp.rs` speaks JSON-RPC over stdio, maps each tool call to the same service
function, and returns JSON.

Neither adapter contains queue logic, SQLite queries, git commands, or GitHub
calls. A change to behavior changes one function, and both clients get it.

### 10.2 Fantastic CLI

Design goals: fast, predictable, scriptable, and helpful when it fails.

- Every command has `--help` with one example and states the exit codes.
- Human output is short and aligned. `--json` prints machine-readable JSON with
the same fields as the MCP tool result.
- `--repo <owner/repo>` narrows commands that can span repositories.
- Errors are one plain sentence with the next step. Example:
  `run 12 is already live; use 'lumen attach 12' or 'lumen cancel 12'`.
- Exit codes: `0` success, `1` runtime error, `2` usage error, `3` blocked or
  human action needed, `4` not found or no active run.
- `NO_COLOR` and `--no-color` disable color. Color is the only decoration.
- Commands:
  - `lumen shape <goal-or-issue>`: read-only planning session that writes task
    drafts under `<state_dir>/drafts/`. Never edits code, creates issues, or
    sets labels.
  - `lumen repo add <owner>/<repo> --validate './scripts/validate --tier pr'`
  - `lumen repo set <owner>/<repo> max_concurrent <n>`
  - `lumen config set global_max_concurrent <n>`
  - `lumen run`: claim issues up to both concurrency limits and spawn one child
    process per run. Exit after spawning.
  - `lumen run-issue <run_id>`: internal child entry point that runs one issue.
  - `lumen watch`: loop and run ticks every 60 seconds (for foreground use).
  - `lumen status`: show queue, active runs, phase, PR, age, global and
    per-repo slot use.
  - `lumen attach <issue>`: attach to a live agent session. Observe and nudge.
  - `lumen attach --read-only <issue>`: observe only.
  - `lumen nudge <issue> <text>`: send one steering message to a live session.
  - `lumen session <issue>`: open a stopped run's Pi session interactively.
  - `lumen logs <issue> [--follow]`: show the local run log tail.
  - `lumen retry <issue>`: clear a stuck lease and requeue.
  - `lumen cancel <issue>`: stop a run, clean worktree, remove `working`.
  - `lumen doctor`: verify `gh`, `git`, agent binary, state dir, labels, locks.
  - `lumen mcp`: run the MCP server on stdio.

### 10.3 MCP server

`lumen mcp` is a stdio MCP server. It uses JSON-RPC 2.0 newline-delimited
messages on stdin and stdout, with logs on stderr. No HTTP port, no daemon, no
extra auth layer. The MCP client spawns the process as the local user, so it
has exactly the same permissions and state as the CLI. It needs no MCP SDK;
write the small protocol subset in `mcp.rs` with `serde_json`.

Tools, matching the CLI service calls:

| Tool | Behavior | Mutation |
|---|---|---|
| `lumen_status` | Same data as `lumen status --json` | Read only |
| `lumen_list_repos` | Repos and limits | Read only |
| `lumen_list_runs` | Queue and runs, filter by repo or issue | Read only |
| `lumen_get_run` | One run with phase, branch, PR, lease | Read only |
| `lumen_read_log` | Tail N lines of a run log | Read only |
| `lumen_read_session` | Recent readable agent events | Read only |
| `lumen_nudge` | Send one steer message to a live run | Yes |
| `lumen_retry` | Clear a stuck lease and requeue | Yes |
| `lumen_cancel` | Stop a run and clean up | Yes |
| `lumen_shape` | Write task drafts for a goal | Yes, local files only |
| `lumen_repo_add` | Add a repository | Yes |
| `lumen_config_set` | Set global or per-repo limits | Yes |
| `lumen_doctor` | Health report | Read only |

Rules:

- Read tools never mutate state. Mutation tools require explicit arguments and
  return the same result shape as the CLI.
- Every mutation goes through the same service function as the CLI and writes
  the same audit line to the run log or state log, with client `cli` or `mcp`.
- MCP tools do not stream interactive attach. They read recent events with
  `lumen_read_session` and send direction with `lumen_nudge`. Live terminal
  attach stays a CLI feature over the same Unix socket.
- MCP errors use the protocol error response with a plain message and a
  code. Do not leak secrets, full agent prompts, or environment values.
- Tool input schemas are small and explicit. No free-form shell command tool.
  This keeps MCP clients inside the same bounded operations as the CLI.

The CLI and MCP test suite asserts parity: for each shared operation, a CLI
`--json` call and its MCP tool call on the same state produce equal JSON.

### 10.4 Operations

Install a user systemd service and timer with `lumen install-service`. The
service runs `lumen run` under `timeout`, writes logs to journald, and sets an
explicit PATH that includes the pinned agent binary. Use a file lock around
each scheduler tick so a timer tick and a manual `lumen run` never overlap.
The scheduler lock does not block the per-run child processes.

Command rules:

- All external calls go through two helpers: `git(...)` and `gh(...)`. Both
  return stdout, stderr, and exit code and log the command on failure.
- Use `std::process::Command`, never a shell string, except when a configured
  validation command is explicitly shell text run with `sh -c`.
- Exit non-zero on an unrecoverable tick error. Let systemd record the failure.

## 11. Code Layout

Target size: under 4,000 lines of application code, not counting tests.

```text
src/
  main.rs        CLI parsing and command dispatch
  config.rs      repo rows and defaults
  service.rs     all operations used by both clients
  cli.rs         argv parsing, terminal and JSON output
  mcp.rs         stdio JSON-RPC server over service.rs
  store.rs       SQLite schema, queries, leases
  github.rs      gh wrappers: issues, labels, PRs, checks
  git.rs         git wrappers: fetch, worktree, branch, merge, cleanup
  queue.rs       poll, count slots, claim, resume, spawn children
  run.rs         the run_issue pipeline, top to bottom
  agent.rs       Pi RPC child process, prompts, logs
  session.rs     Unix socket relay for attach and nudge
  shape.rs       read-only task-shaping session and draft writer
  pr_body.rs     build, validate, update the PR body
  review.rs      reviewer prompt, verdict parsing, fix rounds
  merge.rs       merge gate, risk gate, post-merge checks
  prompts.rs     short embedded prompt strings
```

Rules:

- One binary, one crate unless a module genuinely needs its own crate. Start
  with one crate.
- No `unsafe`. No global mutable state. Pass a `Ctx` struct with paths and
  config down the call stack.
- Prompts stay short. Put repository rules in the repository, not in the tool.
- Every run writes one plain-text log file. The log has each command, exit
  code, and phase transition.
- Tests use temporary directories and fake `git`/`gh` scripts on `PATH`. This
  tests the real process boundary without mocking Rust internals.

## 12. MVP Acceptance Criteria

The MVP is done when all of these pass on a real repository:

1. `lumen repo add` onboards a repository and `lumen doctor` passes.
2. Labeling an issue `ready` produces one PR with a complete body: no template
   placeholders, `Fixes #N`, real verification commands and results, and a
   valid changelog section.
3. A PR whose body would fail a repository body check is rejected before the PR
   opens, or the body is fixed and updated. A body-driven check deadlock cannot
   occur.
4. A change that breaks a workflow that runs only on main is caught before
   merge, or the queue pauses and opens one fix run after merge. Main stays
   green.
5. Changes that touch high-risk paths stop at `human-review` and do not merge.
6. An independent reviewer reviews the exact diff and posts one short verdict
   with evidence. Findings are fixed in bounded rounds.
7. After 10 deliveries there are zero leftover Lumen worktrees or remote
   branches, and `main` has no Lumen merge commits.
8. Each issue gets at most 3 comments total: optional start, review summary,
   and final result or one blocked question.
9. Restarting the worker mid-run resumes the same branch and PR. It does not
   create duplicate PRs or duplicate comments.
10. Blocked issues have one plain reason and one question, and resume cleanly
    when a human replies and adds `ready`.
11. A reader can follow one issue from `queue.rs::tick` through `run.rs` to
    `merge.rs` without jumping through more than two modules.
12. A vague issue ("fix papercuts", "clean up this area") stops as `blocked`
    with one question and does not open a PR.
13. A task that needs a new dependency or new module not named in the issue
    stops as `blocked` or goes to `human-review`, not straight to merge.
14. `lumen shape` writes task drafts that include the section 3.3 contract, and
    changes no repository file or GitHub label.
15. With `global_max_concurrent = 2` and repo A at 2 and repo B at 1, three
    eligible issues start together and no fourth starts until a slot frees.
    Two ticks racing at the same moment never exceed either limit.
16. `lumen attach` shows live agent events and accepts a typed steer line.
    `lumen attach --read-only` shows events and rejects input. `lumen nudge
    <issue> "use the existing helper"` steers a live run. Detaching with Ctrl-]
    leaves the run alive. A blocked run can be opened with `lumen session`.
17. `lumen mcp` lists the tools, and each read tool returns the same JSON as the
    matching CLI `--json` call on the same state. `lumen_nudge` steers a live
    run through the same socket as `lumen nudge`. No MCP tool runs an arbitrary
    shell command.

## 13. Open Questions

- Merge strategy per repository: squash by default, allow merge commit when a
  repository requires it.
- Whether to support webhooks later, or stay on polling.
- Whether `post_merge_commands` should be derived from workflow files
  automatically or always configured explicitly.
- Whether to support a second GitHub identity for formal review approvals.
- Whether `lumen attach` should provide a full TUI or stay a plain line view.
- Whether `lumen shape` should create draft GitHub issues on request or only
  write local markdown files.
- Whether to add MCP notifications for live run progress later, or keep the
  server request/response only.
- Whether nudges from other local users should require an allowlist.
