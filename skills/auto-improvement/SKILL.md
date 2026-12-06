---
name: auto-improvement
description: Measurement-first self-improvement loop for a repository: calibrate a metric, propose one small change at a time, let `dev-team improve evaluate` keep or revert it, and queue kept wins as draft PRs.
---

# Auto-improvement

You PROPOSE; deterministic code DECIDES. Never grade your own work and never edit the ruler,
metric command, tests, CI files or credentials (the edit fence reverts those mechanically).

## Setup (once per clone)
1. Work in a disposable clone, never a human's checkout. Run `dev-team improve setup <repo>`;
   it disables push URLs and marks the clone as safe to revert.
2. Pick a metric command that prints `METRIC: <number>` and a gate command (tests/lint) that exits 0.
3. Prove the ruler: `dev-team improve calibrate --repo <repo> --metric "<cmd>" --canary "<cmd forcing a known win>" --direction lower|higher`.
   If it reports the canary NOT cleared the ruler is unproven: stop and tell the operator
   (only they may pass `--advisory`).

## One cycle
1. `dev-team improve findings --repo <repo>` to see what was already tried; do not repeat it.
2. Form ONE hypothesis for ONE target and make the smallest edit that tests it. Do not add or delete tests.
3. `dev-team improve evaluate --repo <repo> --target <file::symbol> --hypothesis "<why this is faster/better>" --kind perf --gate "<gate cmd>"`
4. Read the result. `queued`/`kept` means the change was committed on an `auto-improvement/...` branch;
   `reverted` or `refused` means the tree was restored. Do not retry the same idea.
5. Repeat until the budget the operator gave you is spent, then run `dev-team improve progress --repo <repo>`.

## Publishing
Show the operator `dev-team improve draft-pr --repo <repo> <fp> --push-url <url> --base <branch>`
(a plan; it only runs with `--execute`). PRs are always drafts. Never push to protected branches,
never merge, never mark ready.
