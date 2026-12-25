# Manual Acceptance Smoke Procedure

This checklist verifies the end-to-end behavior on a real GitHub repository.
Use a disposable test repository. Do not run this procedure against a
production repository.

Automated acceptance tests stay offline. Run this command to execute them:

```sh
timeout 300 cargo test --test acceptance
```

## 1. Prepare the Test Repository

1. Create a disposable GitHub repository. You must have admin access.
2. Create a local branch or file in that repository so the base branch has at
   least one commit.
3. Copy `docs/issue-template.md` to `.github/ISSUE_TEMPLATE/lumen-task.md` if
   you want to verify the template status message.
4. Add a small validation command to the repository, for example
   `./validate.sh`, and commit it.

## 2. Install the Binary and Configure the Agent

Build and install the local binary:

```sh
timeout 300 cargo build --release
install -Dm755 target/release/lumen "$HOME/.local/bin/lumen"
```

Make sure the agent command works. The default is `pi`. The onboarding
command below sets `--agent-command pi`. Replace `pi` with another executable
if your agent command differs.

```sh
timeout 30 pi --help
```

Use a separate state directory for the smoke run:

```sh
export LUMEN_STATE_DIR="$HOME/.local/state/lumen-acceptance"
```

## 3. Onboard the Repository

```sh
timeout 120 lumen repo add OWNER/REPO --validate './validate.sh' --agent-command pi --high-risk-path auth/ --json
timeout 30 lumen doctor --json
```

Confirm these results:

- `labels_created` lists `ready`, `working`, `review`, `fixing`, `ci-pending`,
  `blocked`, and `human-review`, or the labels already exist in the repository.
- `agent_command` is `pi`, or the agent command you configured.
- The clone path exists under `$LUMEN_STATE_DIR/repos/OWNER/REPO`.
- `issue_template_note` reports whether a matching issue template exists.
- `doctor` returns exit code 0 and `ok: true`.

## 4. Run One Happy Delivery

Create one issue from the task contract. Add the `ready` label:

```sh
timeout 30 gh issue edit ISSUE --add-label ready --repo OWNER/REPO
```

Run one tick or start the timer:

```sh
timeout 30 lumen run
```

If you use the systemd timer, enable and start it:

```sh
systemctl --user enable --now lumen.timer
```

Wait for the run to finish, then inspect the state:

```sh
timeout 30 lumen status --json
timeout 30 lumen logs ISSUE
```

Verify these results:

- The pull request has a complete body. It contains `Fixes #ISSUE`, all required
  sections, real verification commands with exit codes, and a valid changelog.
- The PR body has no template placeholder text.
- Required checks pass on the PR.
- The PR has one review summary comment with a pass verdict and evidence.
- The PR is squash merged into the base branch.
- The issue has one final result comment with the PR link and merge commit.
- The issue has no `ready`, `working`, `review`, `fixing`, `ci-pending`, or `blocked` labels after closeout.
- The PR body matches the final head after any fix round.

Check the base branch history and cleanup:

```sh
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" fetch --prune origin
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" log --oneline origin/main
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" rev-list --merges origin/main
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" worktree list --porcelain
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" for-each-ref refs/heads/lumen/
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" for-each-ref refs/remotes/origin/lumen/
```

Confirm these results:

- `rev-list --merges origin/main` prints no commits.
- `worktree list --porcelain` shows only the main clone path. It shows no path
  under `$LUMEN_STATE_DIR/worktrees`.
- Both `for-each-ref` commands print no Lumen branches.

## 5. Test a Thin Issue

Create an issue with only a vague description and no contract headings, for
example:

```text
fix papercuts
```

Add the `ready` label and run one tick:

```sh
timeout 30 gh issue edit ISSUE --add-label ready --repo OWNER/REPO
timeout 30 lumen run
```

Confirm that the worker does not block for missing contract sections. The run
either opens one PR and completes, or stops with one blocked question that
names a real design decision. If the run blocked, add a human comment, add
the `ready` label again, and run one tick:

```sh
timeout 30 gh issue edit ISSUE --add-label ready --repo OWNER/REPO
timeout 30 lumen run
```

Confirm that the new run resumes and finishes, and that the issue keeps only
one blocked question comment and one final result comment.

## 6. Test Human Review and High Risk

Create one issue that touches the `auth/` high-risk path configured in step 3,
or add the `security` label to a ready issue.

Run one tick and wait for the run to stop. Confirm these results:

- The issue has the `human-review` and `blocked` labels.
- The issue has no extra issue comment.
- The PR review summary includes the risk reason.
- The PR is open and not merged.

A blocked run with an open PR keeps its worktree and branches. Close the test PR
and remove the retained worktree and local branch before you continue:

```sh
timeout 30 gh pr close PR --repo OWNER/REPO --delete-branch
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" worktree list --porcelain
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" for-each-ref refs/heads/lumen/
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" worktree remove --force PATH
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" worktree prune
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" branch -D BRANCH
```

Use the path and branch printed by `worktree list --porcelain` and
`for-each-ref refs/heads/lumen/`. Remove the `human-review` and `blocked`
labels when you finish this check.

## 7. Test Attach and Nudge

Start a run on a ready issue. While the run is live, open a second terminal:

```sh
timeout 60 lumen attach ISSUE
```

Type one direction line and press Enter. The line must reach the agent. Press
Ctrl-] to detach. Confirm that the run continues after detach.

Run the read-only view:

```sh
timeout 30 lumen attach --read-only ISSUE
```

Confirm that it prints live events and does not read stdin.

Run one nudge from a script:

```sh
timeout 30 lumen nudge ISSUE "use the existing helper" --json
```

Confirm that `lumen nudge` returns `delivered: true` and that the run log
contains a nudge record with the local user, timestamp, and text.

Wait for the attach and nudge run to finish before you run the final cleanup
check.

## 8. Test Post-Merge Base CI Failure

Create one issue and configure a repository check that fails after merge, or use
a test repository whose base branch check fails. Merge one delivery. Confirm
these results:

- The queue pause file exists at `$LUMEN_STATE_DIR/queue.paused` and records the
  repository, PR, merge commit, and failing check.
- The worker opens one fix issue for the base branch failure.
- Further ticks do not claim ready issues while the recorded base checks are
  failing or pending. Once those checks pass, the next tick removes the pause
  file and resumes; a human can also remove the pause file after the base
  branch is green.

## 9. Cleanup Check

After all smoke checks, confirm that the state has no leftover Lumen worktrees
or branches:

```sh
timeout 30 find "$LUMEN_STATE_DIR/worktrees" -mindepth 1 -maxdepth 1 -print
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" worktree list --porcelain
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" for-each-ref refs/heads/lumen/
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" for-each-ref refs/remotes/origin/lumen/
timeout 30 git -C "$LUMEN_STATE_DIR/repos/OWNER/REPO" rev-list --merges origin/main
```

All four branch and worktree commands must show only the main clone and print no
Lumen worktrees or branches. `rev-list --merges origin/main` must print no
commits.

Delete the disposable repository and the smoke state directory when finished.
