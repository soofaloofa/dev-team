# dev-team

A local-first persistent agent workspace, ported to Rust from [dev-team](https://github.com/kirodotdev/KiroCrew).
One binary; sessions, memory, lessons, scheduled jobs and multi-step tasks live under `~/.dev-team`
(override with `DEV_TEAM_HOME`). v0.1 targets the single local developer: no dashboard, desktop app,
messaging channels or shared team memory.

## Backends

| backend   | how it works |
|-----------|--------------|
| `claude`  | Runs Claude Code headless (`claude -p --output-format stream-json`), resumes sessions with `--resume`, registers a PreToolUse hook (`dev-team hook pretooluse`) so the dev-team gate applies, and exposes crew tools through `dev-team mcp`. |
| `bedrock` | Calls the Bedrock Runtime Converse API directly (no AWS SDK) and runs the tool loop in-process. Auth: `AWS_BEARER_TOKEN_BEDROCK`, env access keys, or a profile (SSO works via `aws configure export-credentials`). |

Select with `--backend`, `backend` in `config.toml`, or `DEV_TEAM_BACKEND`.

## Install and first run

```sh
cargo install --path .
dev-team setup          # writes ~/.dev-team/config.toml and example agent
dev-team doctor         # checks claude binary, AWS credentials/region, Bedrock reachability
dev-team chat           # interactive REPL
dev-team run "summarize this repo" --json
```

## Commands

- `chat [--agent A] [--resume ID | --continue]` - REPL with `/new /sessions /agent /memory /learn /quit`
- `run <prompt|-> [--agent A] [--session ID] [--json] [--quiet]` - headless one-shot
- `sessions {list,show,rm,search}`
- `memory {add,list,search,rm,consolidate}`; `lessons {add,list,rm}`
- `agents {list,show}` - agents are JSON files in `~/.dev-team/agents` or `.dev-team/agents`; skills are `SKILL.md` folders
- `cron {add,list,rm,enable,disable,run-due,run}` and `gateway` (scheduler loop)
- `task {run,resume,status}` - spec file -> plan -> execute -> validate -> retry/replan, checkpointed and resumable
- `mcp` - MCP stdio server (remember, learn, spawn_run, cron_add, task_run)
- `hook pretooluse` - the gate as a Claude Code hook
- `doctor [--offline]`, `setup [--yes --region R --profile P --claude-bin PATH]`

Global flags: `--backend`, `--model`, `--approval ask|auto|readonly`, `--cwd`.

## Safety

Every tool call passes a gate: approval modes (`ask` default, `auto`, `readonly`), built-in denies (secrets such as
`~/.ssh`, `~/.aws`, `.env`; destructive commands like `rm -rf /` and `curl | sh`), and optional rules in
`~/.dev-team/gate.json`. Decisions are appended to `~/.dev-team/audit.jsonl`.

## Configuration

`~/.dev-team/config.toml`: `backend`, `model`, `region`, `profile`, `approval_mode`, `max_iterations`,
`compaction_threshold`, `claude_bin`. Environment overrides: `DEV_TEAM_BACKEND`, `DEV_TEAM_MODEL`, `AWS_REGION`,
`AWS_PROFILE`, `DEV_TEAM_APPROVAL_MODE`, `DEV_TEAM_MAX_ITERATIONS`, `DEV_TEAM_COMPACTION_THRESHOLD`, `DEV_TEAM_CLAUDE_BIN`.

## Development

`cargo build`, `cargo test` (unit tests plus `tests/e2e.rs`, which drives the binary against a fake `claude`
script - no network), `cargo clippy --all-targets -- -D warnings`, `cargo fmt`.
