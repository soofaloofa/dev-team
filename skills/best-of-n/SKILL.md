---
name: best-of-n
description: Use when the person asks to run one coding task on several models and compare the results. Each model works in its own git worktree, you show one comparison table, and only the attempt the person picks is applied. Costs tokens, so it waits for a typed yes.
triggers: best of n, run this on three models, run this on several models, try this on several models, same task on several models, compare models on one task, models side by side
---

# Best of n: one task, several models, compare, keep one

Run the same change on several models at once, each in its own git worktree, then
compare the attempts and keep only the one the person picks.

This is for comparing attempts at a change, on the person's explicit request. It is
not for debate or a second opinion on a question: use `llm-council` for that.

## When not to use

- One model is enough, or the person did not ask for several models.
- The work folder is not a git repository.
- The task is a question or a review, not a change to files.

Never start this on your own because a task looks hard.

## Step 0: check the ground

1. The work folder is in a git repository with a commit at HEAD (`git rev-parse HEAD`).
2. A worktree starts from the last commit. Uncommitted changes are not copied. Ask the
   person to commit first, and wait. Never commit, stash or reset for them.
3. Say that a worktree separates files only, not databases, ports or outside services,
   so tasks that touch those can still collide.

## Step 1: models, count and cost

The person's own list wins. When they name none, read `dev-team models` (the model
registry) and propose three spread across different vendors or tiers. Say why. Do not
reuse a model list from memory or from another skill: it goes stale.

Show the person, before anything runs:

- each model and its price class from `dev-team models`;
- the count, at most four. If they ask for more, say four is the limit;
- the total as "about N times the cost of one run".

Then wait for a typed yes. This skill is not a spending limit: it only asks before it
spends.

## Step 2: one worktree and one agent per model

For attempt `i` of `N`:

1. `dev-team worktree new bon-<slug>-<i>` creates `.worktrees/bon-<slug>-<i>` on its own
   branch from the resolved base branch. It prints the path.
2. Write a project agent `.dev-team/agents/bon-<slug>-<i>.json` with that model:
   `{"name": "bon-<slug>-<i>", "description": "best-of-n attempt", "model": "<model id>"}`.
   Agents without a `prompt` use the default prompt.

Then make one `run_spawn` call with one `tasks` entry per model:
`{"agent": "bon-<slug>-<i>", "prompt": <brief>}`. Every brief is the same except for the
folder. Each says: work ONLY inside `<absolute worktree path>` (run `cd` there for
every bash command and use absolute paths for file tools); make the change; run the
test command the person gave, if any; commit your work in that worktree as one or more
commits; never push and never open a pull request; end with five lines (what you did,
files touched, test result, risks, what you would do next).

## Step 3: wait for every worker

`run_wait` for every run id. Do not do the task yourself while you wait. Drop a worker
that failed and carry on with the rest. Stop only if none came back.

For each worktree, `git -C <path> log --oneline <base>..HEAD` shows its commits. Report
a worker with no commit as "no change" and do not compare it.

## Step 4: compare

For each worker, read the full diff and run `git -C <path> diff --stat <base>..HEAD`.
If the person gave a test command, run it in each worktree. Show one table: model,
files changed, lines added and removed, test result, and a two-line note on the
approach. Mark an attempt that touched files outside the task. Say in one sentence
which looks best and why, and say the person decides.

## Step 5: keep one

Only after the person names the winner, and after they agree to a branch name, create
that branch in the main checkout and apply the winner's commits to it with
`git cherry-pick <base>..<winner head>`. On a conflict, stop and report it. Never push.

The other worktrees stay where they are: give their paths so the person can open them.
Never remove a worktree or a folder yourself unless the person asks; when they do, use
`dev-team worktree remove <name>` (add `--force` only on their say-so), and delete the
`bon-*` agent files you wrote.

## Refusals to relay, not work around

- `run_spawn` is absent: say so and stop. (On the claude backend the same tool is named
  `spawn_run`.)
- Any refusal from `dev-team worktree new` (not a git repository, no commit at HEAD,
  name already exists, no base branch): quote it to the person as written.
- Governance refusing a model or a spawn: relay it; never widen a limit.
