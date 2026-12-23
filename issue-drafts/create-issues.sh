#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

if [ -n "$(gh issue list --state all --limit 1)" ]; then
  echo "Repository already has issues. Refusing to create duplicates." >&2
  exit 1
fi

titles=(
"Bootstrap the lumen crate, Ctx, config constants, and typed errors"
"Implement SQLite store for settings, repos, runs, leases, and active-run uniqueness"
"Add github.rs wrappers for gh issues, labels, PRs, comments, and checks"
"Add git.rs wrappers for clone, fetch, worktrees, branches, diffs, and pruning"
"Implement agent.rs Pi RPC sessions, prompts, structured results, and run log"
"Implement session.rs Unix socket bind/rebind and Pi RPC relay"
"Implement queue.rs scheduler tick: flock, limits, claims, stale resume, and child spawn"
"Implement merge.rs classify_diff, ScopeReport, and risk classification"
"Implement run.rs start pipeline: prepare, task contract check, implement, lease, and signals"
"Implement pr_body.rs builder, placeholder checks, and PR open phase"
"Implement review.rs independent review, verdict parsing, bounded fix rounds, and summary comments"
"Implement merge.rs merge gate, serialization, cleanup, closeout, and post-merge base CI watch"
"Implement service.rs operations, repo onboarding, config, status, logs, nudge, retry, cancel, and doctor"
"Implement cli.rs commands, help, output, exit codes, repo inference, and attach client"
"Implement mcp.rs stdio JSON-RPC server and CLI/MCP parity tests"
"Add systemd user service/timer, README, and issue template docs"
"Add end-to-end acceptance suite and real-repository smoke checklist"
)

for i in $(seq 1 17); do
  n=$(printf '%02d' "$i")
  url=$(gh issue create --title "${titles[$((i-1))]}" --body-file "issue-drafts/${n}.md")
  num=${url##*/}
  echo "created #${num} ${url}"
  if [ "$num" != "$i" ]; then
    echo "Unexpected issue number ${num}, expected ${i}." >&2
    exit 1
  fi
done
