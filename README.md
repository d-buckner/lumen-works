# Lumen Works

Lumen Works is a simple single binary lights-on software factory. It watches GitHub issues with a `ready` label and turns each issue into a reviewed, merged pull request.

## What Lumen Works Does

Lumen Works runs one synchronous Rust binary on one machine with per-repository GitHub credentials. For each `ready` issue it claims the issue, cuts a fresh worktree from the base branch, runs a coding agent, writes the PR body from the real diff and verification result, opens the PR, runs an independent review, merges through a risk gate, and cleans up the worktree and branch. It posts at most one review summary or blocked question and one final result on the issue.

Design rules in plain language:

- Shell out to `git`, `gh`, and the coding agent. Use SQLite for state and files, locks, and Unix sockets for control.
- Spawn one child process per run. Use a systemd timer for scheduler ticks. Do not run a daemon, web server, or webhook listener.
- Keep the base branch linear with squash merges. Serialize merges per repository.
- Test the merged tree, including checks that run only on the base branch.
- Stop for a human when a task needs a design decision, touches high-risk paths, or exceeds the diff limit.
- Keep GitHub comments small. Keep details in local logs.

## Requirements

- Rust 1.89 or newer.
- `git`.
- An authenticated `gh` CLI. For HTTPS git credentials, run `gh auth setup-git`. Use a separate `GH_CONFIG_DIR` per repository when repositories need different credentials.
- Pi, or the configured `agent_command` binary.

## Build and Install

Build the release binary:

```sh
cargo build --release
install -Dm755 target/release/lumen "$HOME/.local/bin/lumen"
```

Change the install path if needed. Update `ExecStart` in the systemd service when you install the binary elsewhere.

## State Directory

Lumen Works resolves the state directory in this order:

1. `LUMEN_STATE_DIR`
2. `$XDG_STATE_HOME/lumen`
3. `$HOME/.local/state/lumen`

The default layout under `$STATE`:

```text
$STATE/
  lumen.db
  state.log
  queue.paused
  repos/<owner>/<name>/
  worktrees/<owner>__<name>-<issue>-<run_id>/
  runs/<run_id>/
    plan.md
    run.log
    session/
    agent.sock
    run.pid
  locks/scheduler.lock
  locks/merge-<owner>__<name>.lock
```

`queue.paused` exists only when the queue is paused. `lumen.db` holds repositories, settings, run history, and leases.

## Quick Start

Add a repository:

```sh
lumen repo add owner/name --validate './scripts/validate --tier pr'
```

To use a separate GitHub credential for this repository, pass `--gh-config-dir <dir>`. The directory is a standard `gh` CLI config directory with its own token. Lumen passes `GH_CONFIG_DIR=<dir>` to `gh` and `git` for this repository. Without it, Lumen uses the ambient `gh` auth.

`lumen repo add` creates the missing labels `ready`, `working`, `review`, `fixing`, `ci-pending`, `blocked`, and `human-review`. It reads repository instructions and the PR template. It does not write or copy files into the target repository. Copy `docs/issue-template.md` into your repository manually if you want to use it.

`lumen migrate` applies idempotent label migrations to managed repositories. `update.sh` runs it after installing the new binary. It creates missing labels and updates parked issue labels when needed.

Write an issue with the task contract, then add the `ready` label:

```sh
gh issue edit 12 --add-label ready
```

Run one scheduler tick or enable the systemd timer:

```sh
lumen run
```

Check state and logs:

```sh
lumen status
lumen logs 12
lumen doctor
```

## Labels

| Label | Meaning |
|---|---|
| `ready` | The issue is eligible for work. Only picked up when the repo owner or the repo's authenticated `gh` account applied the label. |
| `working` | One run owns the issue. |
| `review` | The pull request is open and the run is in review. |
| `fixing` | A fix session is applying review findings. |
| `ci-pending` | PR checks are pending and the run is parked in `ci_wait`. |
| `blocked` | A human must answer a question or fix a prerequisite. |
| `human-review` | A person must review the PR before merge. This fixed label is added only when the risk gate requires it. |

The worker removes `ready`, `working`, `review`, `fixing`, `ci-pending`, and `blocked` when it finishes. The closed issue is the final state. Do not add delivery labels to pull requests. `human-review` stays on the issue until a person acts.

## Issue Contract

A `ready` issue must give the worker these facts:

- Problem.
- Expected behavior.
- Acceptance criteria.
- Decisions already made.
- Out of scope.
- Verification.

Optional sections name allowed files or areas and allowed new files or symbols. These sections are guidance, not a gate: the worker does not block on missing headings and works the issue with what it has. It stops as `blocked` only when it needs a real human decision.

Example:

```markdown
## Problem

`lumen status` fails when two runs share an issue.

## Expected behavior

Show both rows and mark the active row.

## Acceptance criteria

- [ ] `lumen status --issue 12` shows two rows.
- [ ] The active row has phase `implement`.

## Decisions already made

Use the existing `status` table format.

## Out of scope

Do not change the database schema.

## Verification

Run `cargo test`.

## Files or areas (optional)

`src/service.rs`, `src/store.rs`

## Allowed new files or symbols (optional)

None.
```

## Commands

```sh
lumen repo add owner/name --validate './scripts/validate --tier pr'
lumen repo set owner/name max_concurrent 2
lumen repo set owner/name gh_config_dir /home/user/.config/gh-owner
lumen config set global_max_concurrent 2
lumen run
lumen status [--repo owner/name] [--issue 12]
lumen attach 12 [--repo owner/name]
lumen attach --read-only 12
lumen nudge 12 'use the existing helper'
lumen logs 12 [--follow]
lumen retry 12
lumen cancel 12
lumen doctor
lumen mcp
```

Use `lumen repo set <owner>/<name> gh_config_dir -` to return a repository to the ambient `gh` auth.

`lumen run` claims eligible issues up to the global and repository limits, spawns one child process per run, and exits. `lumen retry` expires the lease so the next tick resumes the same run. `lumen cancel` stops a run and removes its worktree and delivery labels. Add `--json` to read commands for machine-readable output. Exit codes: `0` success, `1` runtime error, `2` usage error, `3` blocked or human action needed, `4` not found or no active run.

## Attach and Nudge

`lumen attach 12` connects to the live run socket and shows agent events. Type a line to send it as a steer command. Press Ctrl-] to detach. Detaching never stops the run.

`lumen attach --read-only 12` shows events and disables input. `lumen nudge 12 'use the existing helper'` sends one steer line and exits. It fails with a clear error when no live session exists for that issue. Only the local Unix user can connect.

## MCP Setup

Start the MCP server over stdio:

```json
{
  "mcpServers": {
    "lumen": {
      "command": "/home/user/.local/bin/lumen",
      "args": ["mcp"]
    }
  }
}
```

Adjust the JSON to match your MCP client. The server uses newline-delimited JSON-RPC 2.0 on stdin and stdout, with logs on stderr. Tools:

- `lumen_status`: show repos, queue, active runs, phases, and slots. Read only.
- `lumen_read_log`: tail a run log. Read only.
- `lumen_nudge`: send one steer message to a live run.
- `lumen_retry`: expire a lease so the next tick resumes the run.
- `lumen_cancel`: stop a run and clean up.
- `lumen_doctor`: show a health report. Read only.

No MCP tool runs arbitrary shell commands. Each tool calls the same service function as the matching CLI command and returns the same JSON shape.

## systemd Installation

The unit files live in `contrib/systemd/`. Copy them to your user unit directory:

```sh
cp contrib/systemd/lumen.service contrib/systemd/lumen.timer "$HOME/.config/systemd/user/"
```

Edit `lumen.service` if needed:

- Change `ExecStart` when the binary is not at `%h/.local/bin/lumen`.
- Add the directory of each configured `agent_command` to `Environment=PATH`, for example the directory of `pi`. A user systemd service does not inherit the login shell `PATH`.

Then enable and check the timer:

```sh
systemctl --user daemon-reload
systemctl --user enable --now lumen.timer
lumen status
journalctl --user -u lumen.service
```

The timer runs `lumen run` every minute. The service is `Type=oneshot` and runs the tick under `/usr/bin/timeout 60`. `KillMode=process` lets `lumen run-issue` children keep running when the service restarts. The scheduler `flock` inside `lumen run` prevents overlap between timer ticks and manual runs. There is no long-lived daemon.

## Pause Sentinel

If base-branch CI fails after a merge, Lumen Works writes `$STATE/queue.paused` and opens one fix issue. The queue stays paused while the recorded base checks are failing or pending. Once those checks pass, the next tick removes the file and resumes automatically. You can still remove the file manually after fixing the base branch:

```sh
rm "$STATE/queue.paused"
```

`$STATE` is the resolved state directory.
