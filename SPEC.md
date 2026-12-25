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
   Short atomic decisions (claim, slot count, lease) use one SQLite transaction.
   Long external work (scheduler tick, per-repo merge) uses one `flock`. Never
   use both for the same decision. Live control uses a Unix domain socket in
   the run directory. stderr is the log transport; each run also writes one
   record file. `SIGTERM` and `SIGINT` stop cleanly.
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

The maintainer, optionally with a larger model, breaks work into digestible
GitHub issues before labeling them `ready`. GitHub issues are the task API.
Lumen has no separate planning mode, draft store, or task-creation command. It
only reads issues labeled `ready` and executes them. To stop an untrusted issue
from running agent prompts locally, the latest event for the `ready` label must
be a `labeled` event whose actor is the repository owner or the repository's
authenticated `gh` account. Issues with any other or no label event are ignored
and fail closed.

The maintainer can use any tool or workflow to shape the tasks. Lumen only
depends on the issue contract, not on how the issue was written. A repository
can add an issue template that matches the contract in section 3.3.

### 3.3 Task contract

A `ready` issue must give the worker these facts:

- **Problem:** what is wrong or missing, with the observed error or path.
- **Expected behavior:** the exact contract to implement.
- **Acceptance criteria:** observable checks that prove the behavior.
- **Decisions already made:** the design choices the maintainer accepted.
- **Out of scope:** what the worker must not change or add.
- **Verification:** commands or checks that prove the result.

Optional: files or areas to touch, and allowed new files or symbols.

These sections are guidance for the maintainer, not a gate. The worker never
blocks because a heading is missing, and it works a thin ticket such as "fix
papercuts" with whatever it has. It stops as `blocked` only when the work
needs a real human decision, such as a design choice the issue does not make.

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

It runs on one machine with per-repository GitHub credentials. It needs no hosted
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

Use seven labels by default. Only the `ready` label name is configurable per
repository.

| Label | Meaning |
|---|---|
| `ready` | Issue is eligible for work. This label name is configurable. |
| `working` | One run owns the issue. |
| `review` | The pull request is open and the run is in review. |
| `fixing` | A fix session is applying review findings. |
| `ci-pending` | PR checks are pending and the run is parked in `ci_wait`. |
| `blocked` | Human action is required. |

Add the fixed label `human-review` only when the risk gate requires a person.
Only one delivery state label is on an issue at a time: `ready`, `working`,
`review`, `fixing`, `ci-pending`, or `blocked`. Never write delivery labels to
a PR. Remove `ready`, `working`, `review`, `fixing`, `ci-pending`, and
`blocked` when the worker finishes. A closed issue is the final state; there
is no `done` label.

`lumen migrate` is the upgrade path for label changes. It is idempotent. It
creates missing default labels on managed repositories and updates labels on
parked `ci_wait` issues to `ci-pending` when needed. `update.sh` runs it after
installing the new binary.

### 5.2 Queue and concurrency

- Poll `gh issue list` every 60 seconds. No webhook server.
- The scheduler is `lumen run`. It claims eligible issues and spawns one child
  process per run: `lumen run-issue <run_id>`. Each child owns one worktree and
  one agent session and renews its lease with a heartbeat.
- An **active run** is one whose `phase` is not `done`, `blocked`, or
  `ci_wait`. The unique index still treats `ci_wait` as unfinished so one issue
  keeps one run. A parked `ci_wait` run releases its concurrency slot and merge
  lock while the pull request waits for CI. `lease_until` only says whether the
  worker process is alive; for `ci_wait` it records the CI wait deadline. A
  stale lease still occupies its issue slot and counts toward limits.
- Two limits:
  - `global_max_concurrent` is one setting for the whole worker. Default 1.
  - `repo.max_concurrent` is one column per repository. Default 1.
- Each tick runs in this order: resume stale active runs whose lease expired;
  resume parked `ci_wait` runs whose PR checks passed or failed (bounded by
  slots; pending checks stay parked and a timed-out wait blocks for a human);
  count active runs globally and for the target repository; claim ready issues
  whose repo and issue have no active run and whose latest `ready` label event
  was applied by the repository owner or authenticated `gh` account. Do the count and insert inside one
  `BEGIN IMMEDIATE` SQLite transaction so two ticks cannot exceed a limit. If a
  lowered limit leaves active runs above the limit, do not kill them; claim no
  new work until the count drops. A parked run that is ready to merge and
  cannot resume in the tick keeps its slot reserved, so a slot that frees during
  the tick goes to the parked merge before new work.
- Claim by swapping `ready` to `working` with `gh issue edit`. Before starting,
  check for an open PR linked to the issue and for an active run in SQLite.
  Mark older blocked runs for the same issue as done so status shows only the
  current run.
- Order: oldest `ready` issue first. Fill slots until both limits are reached.
- Dependencies use GitHub's native issue dependencies (`blockedBy`). A `ready`
  issue blocked by any issue that is not closed is skipped and stays `ready`.
  It becomes claimable once every blocking issue is closed, so dependencies are
  respected without a separate dependency store. If GitHub truncates the
  `blockedBy` node list (`totalCount` exceeds the returned nodes), treat the
  issue as blocked.
- Merges are serialized per repository even when `repo.max_concurrent` is above
  1. Take a per-repo merge lock with `flock` before the merge gate. A second run
  waits, then re-checks its branch against the new base and re-runs checks.
- `lumen run` exits after it spawns children. A systemd timer runs it every
  minute to refill freed slots. No long-lived scheduler daemon is required.

### 5.3 Runs, branches, and directories

- Branch name: `lumen/issue-<number>-<short-slug>`. Store it in `runs.branch`
  because the slug comes from the issue title at claim time.
- Worktree path, derived from the run: `<state_dir>/worktrees/<repo>-<issue>-<run_id>`.
- Run directory, derived from the run: `<state_dir>/runs/<run_id>/`. It holds
  `plan.md`, `run.log`, the Pi session directory, and the live socket. It lives
  outside the worktree, so no run artifact can dirty git.
- Base: the latest `origin/<base>` when the run starts. Record the base SHA in
  SQLite.
- Before merge, update the branch with a rebase or GitHub's update-branch. Do
  not merge `origin/<base>` into the task branch with a merge commit. Use a
  squash merge so `main` stays linear.
- If the rebase conflicts, a fresh agent session resolves the conflict markers
  and the worker continues the rebase and pushes the updated branch. A conflict
  that is still unresolved after bounded rounds blocks for a human.
- Delete the worktree and branch after merge, close, or cancel. Prune stale
  worktrees and branches at startup and after each run.

### 5.4 SQLite state

One file: `<state_dir>/lumen.db`. Enable WAL mode and `busy_timeout`.

```sql
CREATE TABLE settings (
  key TEXT PRIMARY KEY,           -- known keys only; unknown key is a usage error
  value TEXT NOT NULL
);

CREATE TABLE repos (
  name TEXT PRIMARY KEY,          -- owner/repo
  base_branch TEXT NOT NULL,
  ready_label TEXT NOT NULL DEFAULT 'ready',
  max_concurrent INTEGER NOT NULL DEFAULT 1,
  max_auto_diff_lines INTEGER NOT NULL DEFAULT 400,
  validate_command TEXT NOT NULL,
  pr_body_check TEXT,             -- shell text; empty means no check
  base_push_checks TEXT,          -- JSON array of shell commands run on merged tree
  high_risk_paths TEXT,           -- JSON array of path prefixes
  agent_command TEXT NOT NULL DEFAULT 'pi',
  gh_config_dir TEXT              -- optional per-repo gh CLI config directory
);

CREATE TABLE runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  repo TEXT NOT NULL,
  issue INTEGER NOT NULL,
  phase TEXT NOT NULL,            -- claim, prepare, implement, pr, review, merge, ci_wait, done, blocked
  branch TEXT NOT NULL,
  session_id TEXT,                -- current Pi session id
  base_sha TEXT,
  head_sha TEXT,
  pr_number INTEGER,
  lease_until INTEGER NOT NULL,   -- unix seconds
  started_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  blocked_reason TEXT
);

CREATE UNIQUE INDEX one_active_run
  ON runs (repo, issue)
  WHERE phase NOT IN ('done', 'blocked');
```

Use a transaction for claim, lease, and concurrency-count updates. GitHub
labels are the visible queue. SQLite holds run history and allows resume after
a crash. Do not write run JSON to GitHub comments. Worktree, run directory, and
log paths are derived from the run id, not stored.

### 5.5 Attach and nudge a live session

Pi is the only supported agent in the MVP. `agent_command` defaults to `pi`.
Every agent session runs through Pi RPC mode so the worker and a human can both
talk to it:

```text
pi --mode rpc --session-dir <run_dir>/session --name <repo>-<issue> ...
```

The worker speaks JSONL over the child's stdin and stdout. It records the
current Pi session id in `runs.session_id`. `runs.phase` shows the current role
(implement, review, or fix). The worker listens on one Unix domain socket at
`<run_dir>/agent.sock`. When a phase starts a new session, the worker rebinds
the same socket path to the new child. `agent.rs` owns the child and JSONL
framing. `session.rs` owns socket bind and rebind only.

The socket is a relay, not a new protocol. A client sends Pi RPC JSONL
commands. The worker forwards them to Pi's stdin. Pi events from stdout go to
the run log and to every connected client. This uses plain `UnixListener` from
Rust std and needs no extra crate or daemon.

Commands:

- `lumen attach <issue> [--repo <owner/repo>]`: connect to the live run socket.
  Print readable events (assistant text, tool calls). A line typed at the
  prompt is sent as a Pi `steer` command (`{"type":"steer","message":"..."}`),
  so it reaches the agent after the current tool batch and before the next
  model call. Press Ctrl-] to detach. Detaching never stops the run. If the
  run is not live, print the log tail and point to `lumen logs <issue>`.
- `lumen attach --read-only <issue>`: observe only. Do not accept stdin or send
  commands. Same local user only.
- `lumen nudge <issue> <text>`: one-shot steering message for scripts. Fails
  with a clear error when no live session is attached to that issue.

Rules:

- Only the worker owns Pi's stdin. Attach clients send commands through the
  worker socket. A disconnected client must not kill Pi.
- Nudge text is task direction, not trusted automation input. Log every nudge
  with its author (local Unix user), timestamp, and text in the run log.
- The socket lives under the run directory with mode `0700`. It is owner-only
  and removed on close out. Phase changes go to the run log and `lumen status`,
  not to the socket.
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
- Write `plan.md` under `<state_dir>/runs/<run_id>/`:
  - acceptance criteria copied from the issue;
  - decisions already made and out of scope copied from the issue;
  - allowed files or areas parsed from the issue's optional scope bullet;
  - files to change;
  - verification commands from the repository's own tooling;
  - risks and unknowns.
- If the task looks too large for one PR or needs a new module, dependency,
  schema, public contract, or cross-module refactor that the issue does not
  authorize, stop as `blocked` with `needs split` or one specific design
  question.

### Phase 2: Implement

- Run Pi in the worktree in RPC mode with a short, stable prompt. Serve the
  run's Unix socket for attach and nudge (section 5.5).
- Tell the agent that the issue is the full contract. It implements the stated
  behavior and reuses existing repository patterns. It must stop and report a
  design gap instead of choosing a new architecture.
- The agent follows repository instructions, uses TDD for new logic, and runs
  the repository's validation commands before committing.
- Every blocking shell command runs under `timeout`.
- The agent may commit locally. The worker owns git operations that touch the
  remote, PR creation, labels, and merge.
- The worker checks that the worktree is clean and has commits before opening a
  PR. The scope report from `merge.rs::classify_diff` (section 11) is reviewer
  evidence and does not block the run mechanically.

### Phase 3: PR Description and Open

The worker generates the PR title and body from structured facts, not from a
blank template. See section 7. Validate the body with the repository's PR lint
before opening the PR. Create the PR with `gh pr create --body-file`. The PR
body includes `Fixes #<number>` on its own line.

### Phase 4: Independent Review

- Start a new agent session with a reviewer prompt. The reviewer sees the
  issue, the exact diff from base to head, the scope report, and the
  verification output. It does not see the implementer's chat history. The
  worker rebinds the run socket to this session and sets `runs.phase = 'review'`
  so a human can attach to it.
- The reviewer checks correctness, edge cases, callers, security, scope, tests,
  and evidence. It also checks architectural conformance: no new dependency,
  abstraction, module layout, public contract, or schema beyond what the issue
  authorizes. A design gap is a finding, not a style note.
- A fix round applies findings in a new agent session. Set the issue label to
  `fixing` while it runs, then swap back to `review`. Bounded to 3 rounds. If
  the same finding repeats twice, stop and ask a human.
- Re-run repository validation after fixes and update the PR body so it
  matches the final head.
- Post one review summary comment with the verdict, a plain-language reviewer
  summary, and findings. Do not dump CI checks or raw commands in the visible
  comment; keep full evidence in the hidden marker and local logs. Do not post
  a comment for every internal step.

### Phase 5: Merge Gate

Merge only when all conditions hold:

- The PR is open and the head is the reviewed head.
- Every required check on the PR is green.
- The repository validation command passes locally on the merge result.
- Every command in `base_push_checks` passes on the merge result. Test the
  merged tree, not only the PR head.
- The branch is up to date with the base, or the merge queue updates it and
  re-runs checks.
- No unresolved findings remain.
- The risk gate allows automatic merge (section 8.3).
- No other delivery is merging in the same repository. Serialize merges so
  checks on the merged tree cannot race.

When the PR is reviewed and the required checks are still pending, set the
issue label to `ci-pending` and park the run in `ci_wait` instead of holding a
slot or the merge lock. A later tick resumes it when checks finish and swaps
the label back to `review`.

Use squash merge by default. Delete the branch after merge. Wait for post-merge
CI on the base branch. If it fails, pause the queue, open one fix issue or
revert run, and do not continue merging. A paused tick re-checks the recorded
merge commit: if all base checks now pass, it removes `queue.paused` and
continues; while checks are failed, pending, or unreadable, the queue stays
paused. A human can still remove the file manually.

### Phase 6: Close Out

- The merged PR closes the issue through `Fixes #<number>`. Remove `working`,
  `ready`, `review`, `fixing`, `ci-pending`, and `blocked` from the issue.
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
- Run `pr_body_check` before opening the PR. The contract: shell text run
  with `sh -c`, cwd is the worktree, candidate body on stdin; exit 0 accepts.
  Empty means no check. For example, a changelog check that reads the PR body
  runs on the file before creation.
- The PR title is specific and action-oriented. Use the repository's commit or
  title convention when one exists.
- The worker updates the PR body after every fix round. The body must match the
  current head. This prevents a body-driven check deadlock.
- No run ID in visible prose. If correlation is needed, use a hidden marker.
- No attribution footer unless the repository asks for one.

A deterministic `pr_body` module builds the body from the plan, diff stats,
changed files, `classify_diff` output, verification results, and agent notes.
The module rejects any body that still contains template placeholder patterns.

## 8. Review, Risk, and Failure Handling

### 8.1 Review protocol

- The reviewer is a fresh agent session with no implementer history.
- The reviewer prompt requires one JSON object on the final line:
  `{"verdict":"pass|findings|human_question","summary":"...","findings":[{"severity":"blocker|major|minor","path":"...","line":0,"note":"...","fix":"..."}],"question":{"summary":"...","options":["..."],"recommended":0}}`.
  `summary` is a short plain-language code review for a human: what the change
  does, what the reviewer checked, and any residual risk. `findings` may be
  empty and `question` is null unless the verdict is `human_question`. Any
  parse failure is a `blocked` failure, never a pass.
- Because one GitHub identity cannot formally approve its own PR, record the
  verdict in a structured PR comment with a hidden marker and a short visible
  summary. Do not repeat CI check results in the visible comment; CI already
  reports them. Optionally support a second review identity when configured.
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

`merge.rs::classify_diff(base, head, issue, scope)` returns one `ScopeReport`:
changed files, line count, high-risk path hits, new dependencies, new modules
or files, schema or migration changes, public contract changes, and unplanned
abstractions. Phase 2, section 7, the reviewer, and this gate all read that one
report; no other code re-derives scope or risk.

`high_risk_paths` holds path prefixes such as `internal/auth/` or exact file
paths. No glob syntax and no extra crate. An invalid entry is a usage error.
The task scope comes from the issue's optional files or areas bullet. If the
issue has none, any new module or file outside the directories touched by the
diff counts as out of scope.

Scope fields in the report (new files outside scope, public contract changes,
and unplanned abstractions) are evidence for the reviewer. Do not block a run
mechanically on them. The reviewer reports real scope or design gaps as
findings.

Require human approval before merge when the report shows any of these:

- authentication, authorization, sessions, secrets, crypto, or OIDC;
- database migrations or destructive data changes;
- CI workflows, release scripts, deployment config, or dependency lockfiles
  with new dependencies;
- any new dependency not explicitly authorized in the issue;
- a diff longer than `max_auto_diff_lines` (default 400);
- fixed labels `security` or `human-review` on the issue.

For these, open the PR, finish review, then set `human-review` on the issue.
Include the risk and what to check in the same review summary comment; do not
post a third comment. Do not merge.

### 8.4 Retries, resume, and crashes

- Retry transient failures (network, GitHub rate limit, CI infra) with a bound.
- Do not retry a deterministic failure unchanged. Report the real command and
  exit code in the local log and the blocked reason.
- Resume contract: a run always resumes at its recorded `phase`. Each phase is
  idempotent. Reuse the existing branch and worktree, reuse the existing PR,
  resume `session_id` only when its session file exists, and never re-post an
  existing comment for the same run and phase.
- `lumen retry <issue>` expires the lease now. The next tick resumes the same
  run through the normal resume path; there is no separate requeue path.
- Lease expiry resumes a crashed run through the same contract.

## 9. Repository Onboarding

`lumen repo add <owner>/<repo>` does this:

1. Verify `gh auth` and git access.
2. Detect the default branch.
3. Create missing labels: `ready` (or the configured name), `working`,
   `review`, `fixing`, `ci-pending`, `blocked`, `human-review`.
4. Read repository instructions and PR template.
5. Offer to check for an issue template that matches the task contract in
   section 3.3. Do not rewrite repository files automatically.
6. Take flags or prompts for `validate_command`, `pr_body_check` (optional),
   `base_push_checks` (optional), `high_risk_paths` (optional),
   `max_auto_diff_lines` (default 400), `agent_command` (default `pi`), and
   `gh_config_dir` (optional, default ambient `gh` auth).
   Prefer the repository's own validation command, for example
   `./scripts/validate --tier pr`.
7. Insert the repository row into SQLite. Keep config in the database, not in a
   new config language.

## 10. CLI and MCP: One Service, Two Clients

### 10.1 One service layer

`service.rs` exposes the operations the two clients call as plain Rust functions
over a `Ctx`: status, read log, claim and spawn, attach, nudge, retry, cancel,
repo add, config set, and doctor. Each function validates input and returns a
typed result or typed error. Pipeline work stays in its owning module (`queue`,
`run`, `merge`, `review`); `service.rs` only composes and delegates. The attach
relay is the one exception: it returns a stream handle instead of a result
struct.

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
- User-facing commands identify work by `<issue>` plus `--repo <owner/repo>`.
  Infer the repo when only one repo or one matching active run exists. If the
  choice is ambiguous, exit 2 and list the matching repos. A `run_id` is
  internal and never typed by a user.
- Errors are one plain sentence with the next step. Example:
  `issue 12 is already live; use 'lumen attach 12' or 'lumen cancel 12'`.
- Exit codes: `0` success, `1` runtime error, `2` usage error, `3` blocked or
  human action needed, `4` not found or no active run. Commands that display a
  blocked issue or failed check return 3. `attach`, `nudge`, `logs`, `retry`,
  and `cancel` return 4 when their target issue, run, or live session is absent.
- `NO_COLOR` and `--no-color` disable color. Color is the only decoration.
- Commands:
  - `lumen repo add <owner>/<repo> --validate './scripts/validate --tier pr'`
  - `lumen repo set <owner>/<repo> max_concurrent <n>`
  - `lumen config set global_max_concurrent <n>`
  - `lumen run`: claim issues up to both concurrency limits and spawn one child
    process per run. Exit after spawning.
  - `lumen run-issue <run_id>`: internal child entry point that runs one issue.
  - `lumen status [--repo <owner/repo>] [--issue <n>]`: show repos and limits,
    queue, active runs, phase, PR, age, lease state, and slot use.
  - `lumen attach <issue> [--repo <owner/repo>]`: attach to a live agent
    session. Observe and nudge.
  - `lumen attach --read-only <issue>`: observe only.
  - `lumen nudge <issue> <text>`: send one steering message to a live session.
  - `lumen logs <issue> [--follow]`: show the local run log tail, including
    recent agent events.
  - `lumen retry <issue>`: expire the lease now so the next tick resumes.
  - `lumen cancel <issue>`: stop a run, clean worktree, remove delivery labels.
  - `lumen doctor`: verify `gh`, `git`, agent binary, state dir, labels, locks.
  - `lumen migrate`: apply idempotent label migrations to managed repositories.
  - `lumen mcp`: run the MCP server on stdio.

### 10.3 MCP server

`lumen mcp` is a stdio MCP server. It uses JSON-RPC 2.0 newline-delimited
messages on stdin and stdout, with logs on stderr. No HTTP port, no daemon, no
extra auth layer. The MCP client spawns the process as the local user, so it
has exactly the same permissions and state as the CLI. It needs no MCP SDK;
write the small protocol subset in `mcp.rs` with `serde_json`.

Tools, one per shared CLI operation:

| Tool | Behavior | Mutation |
|---|---|---|
| `lumen_status` | Same data as `lumen status --json`, optional repo/issue filter | Read only |
| `lumen_read_log` | Tail N lines of a run log, including agent events | Read only |
| `lumen_nudge` | Send one steer message to a live run | Yes |
| `lumen_retry` | Expire the lease now so the next tick resumes | Yes |
| `lumen_cancel` | Stop a run and clean up | Yes |
| `lumen_doctor` | Health report | Read only |

Rules:

- Read tools never mutate state. Mutation tools require explicit arguments and
  return the same result shape as the CLI.
- Every mutation goes through the same service function as the CLI and writes
  the same audit line to the run log or state log, with client `cli` or `mcp`.
- MCP tools do not stream interactive attach. They read the run log with
  `lumen_read_log` and send direction with `lumen_nudge`. Live terminal attach
  stays a CLI feature over the same Unix socket.
- MCP errors use the protocol error response with a plain message and a
  code. Do not leak secrets, full agent prompts, or environment values.
- Tool input schemas are small and explicit. No free-form shell command tool.
  This keeps MCP clients inside the same bounded operations as the CLI.

The CLI and MCP test suite asserts parity: for each shared operation, a CLI
`--json` call and its MCP tool call on the same state produce equal JSON.

### 10.4 Operations

Ship a user systemd service and timer file in the repository and document
`systemctl --user enable --now`. The service runs `lumen run` under `timeout`,
writes logs to journald, and sets an explicit PATH that includes each
configured `agent_command`. Set `KillMode=process` so active `run-issue`
children survive a service restart. A tick that receives `SIGTERM` finishes or
rolls back its current claim before it exits. Use a `flock` around each
scheduler tick so a timer tick and a manual `lumen run` never overlap. The
scheduler lock does not block per-run child processes. Each child run has its
own timeout.

Defaults, kept as constants in `config.rs` unless noted: poll 60s, lease 300s,
heartbeat 30s, child timeout 3600s, review rounds 3. The only runtime setting is
`global_max_concurrent`; `config set` rejects any unknown key as a usage error.

Command rules:

- All external calls go through two helpers: `git(...)` and `gh(...)`. Both
  return stdout, stderr, and exit code and log the command on failure.
- Use `std::process::Command`, never a shell string, except when a configured
  validation or body check command is explicitly shell text run with `sh -c`.
- Exit non-zero on an unrecoverable tick error. Let systemd record the failure.

## 11. Code Layout

Target size: under 4,000 lines of application code, not counting tests.

```text
src/
  main.rs        entry point and top-level dispatch
  config.rs      constants and runtime setting defaults
  service.rs     adapter-facing operations shared by both clients
  cli.rs         argv parsing, terminal and JSON output
  mcp.rs         stdio JSON-RPC server over service.rs
  store.rs       SQLite schema, repo rows, queries, leases
  github.rs      gh wrappers: issues, labels, PRs, checks
  git.rs         git wrappers: fetch, worktree, branch, merge, cleanup
  queue.rs       poll, count slots, claim, resume, spawn children
  run.rs         the run_issue pipeline, top to bottom
  agent.rs       Pi RPC child, prompts, logs
  session.rs     Unix socket bind/rebind and relay
  pr_body.rs     build, validate, update the PR body
  review.rs      reviewer prompt, verdict parsing, fix rounds
  merge.rs       merge gate, classify_diff, risk gate, base push checks
```

Rules:

- One binary, one crate unless a module genuinely needs its own crate. Start
  with one crate.
- No `unsafe`. No global mutable state. Pass a `Ctx` struct with paths and
  config down the call stack.
- Prompts stay short and live in `agent.rs` or `review.rs`. Put repository
  rules in the repository, not in the tool.
- Every run writes one plain-text record at `<state_dir>/runs/<run_id>/run.log`
  with each command, exit code, phase transition, and nudge. stderr mirrors it
  for journald.
- `merge.rs::classify_diff` is the one owner of scope and risk classification.
  The PR body, the reviewer, and the risk gate consume its report.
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
8. Each issue gets at most 2 comments total: one review summary or blocked
   question, and one final result.
9. Restarting the worker mid-run resumes the same branch and PR. It does not
   create duplicate PRs or duplicate comments.
10. Blocked issues have one plain reason and one question, and resume cleanly
    when a human replies and adds `ready`.
11. A reader can follow one issue from `queue.rs::tick` through `run.rs` to
    `merge.rs` without jumping through more than two modules.
12. A vague issue ("fix papercuts", "clean up this area") is still worked with
    what it has; the worker does not block on missing contract headings.
13. A task that needs a new dependency not named in the issue stops as `blocked`
    or goes to `human-review`, not straight to merge. Scope and public contract
    concerns are reviewer findings.
14. With `global_max_concurrent = 2` and repo A at 2 and repo B at 1, three
    eligible issues start together and no fourth starts until a slot frees.
    Two ticks racing at the same moment never exceed either limit.
15. `lumen attach` shows live agent events and accepts a typed steer line.
    `lumen attach --read-only` shows events and rejects input. `lumen nudge
    <issue> "use the existing helper"` steers a live run. Detaching with Ctrl-]
    leaves the run alive.
16. `lumen mcp` lists the tools, and each read tool returns the same JSON as the
    matching CLI `--json` call on the same state. `lumen_nudge` steers a live
    run through the same socket as `lumen nudge`. No MCP tool runs an arbitrary
    shell command.

## 13. Open Questions

- Whether to support webhooks later, or stay on polling.
- Whether to support a second GitHub identity for formal review approvals.
- Whether `lumen attach` should provide a full TUI or stay a plain line view.
- Whether to add MCP notifications for live run progress later, or keep the
  server request/response only.
