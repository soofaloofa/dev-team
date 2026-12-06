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
- `memory {add,list,search,rm,consolidate,reindex,semantic,essential,pin}`; `lessons {add,list,rm}` - semantic search uses a pluggable embedding provider (deterministic local fallback, or Bedrock Titan/Cohere)
- `knowledge {add,list,sync,search,rm,stats,reindex}` (FTS5 + vector, RRF); `artifact`, `decisions`, `optimize`, `skills` (auto-skill candidates), `log`, `metrics`
- `agents {list,show}` - agents are JSON files in `~/.dev-team/agents` or `.dev-team/agents`; skills are `SKILL.md` folders
- `cron {add,list,rm,enable,disable,run-due,run}` and `gateway` (scheduler loop)
- `heartbeat {list,add,run}` (HEARTBEAT.md tasks), `taskq {add,list,show,cancel,stats,reconcile,run}`, `monitor` (wake only on real PR change), `notify`, `improve`, `radar`
- `crew {list,select,...}` (crews, `select_crew` routing, standing members, conductor), `channel` (persistent @mention-routed agent channels), `workflow {list,validate,run,resume,...}` (declarative JSON workflow graphs; examples in `workflows/`), `fleet` (pipeline-conductor support: spec check, claim preflight, probe, credit, patrol), `worktree` (git worktree helpers)
- `gateway --listen ADDR` - also serves the HTTP/SSE API and web dashboard (`/api/health`, `/api/sessions`, `/api/sessions/{id}/turns`, `/api/approvals`, `/api/events`, ...); bearer auth with the master token in `~/.dev-team/gateway.token` or signed link/session tokens; per-route access labels at `/api/routes`
- `messaging {serve,...}` - Slack, Telegram and inbound agent webhook frontends driving sessions with approvals; `remote` - run/exec/tunnel/push/pull sessions on other hosts over ssh/SSM; `Dockerfile` and `deploy/dev-team.service` for running the gateway
- `task {run,resume,status}` - spec file -> plan -> execute -> validate -> retry/replan, checkpointed and resumable
- `mcp` - MCP stdio server (remember, learn, spawn_run, cron_add, task_run)
- `mcp {list,probe,approve,quarantine-clear}` - manage MCP client servers (from `[mcp_servers]` config, project `.mcp.json` after `approve`, and agents); tools appear as `mcp__server__tool` and pass the gate; failing servers are quarantined
- `plugins` (list/import Agent Plugins), `import` (settings, skills, agents, MCP servers from `~/.claude` and `~/.kiro`), `connections` (OAuth sign-in for HTTP MCP servers; tokens in the OS keychain)
- `hook pretooluse` - the gate as a Claude Code hook
- `config {list,get,set,unset,path}` - layered config (defaults < user < project < env < flags); `--origin` shows the source layer
- `models [ID]` - Bedrock model registry: aliases, context window, effort/cache support, pricing
- `usage [--by session|day|model|agent] [--session ID]` - token and cost accounting (claude backend reports tokens; cost is unpriced)
- `status`, `logs [--session ID]`, `stop`
- `doctor [--offline]` (includes Bedrock reachability and STS identity checks), `setup [--yes --region R --profile P --claude-bin PATH]`

Global flags: `--backend`, `--model`, `--approval ask|auto|readonly`, `--cwd`.

## Safety

Every tool call passes a gate: approval modes (`ask` default, `auto`, `readonly`), built-in denies (secrets such as
`~/.ssh`, `~/.aws`, `.env`; destructive commands like `rm -rf /` and `curl | sh`), and optional rules in
`~/.dev-team/gate.json`. Decisions are appended to `~/.dev-team/audit.jsonl`.

## Configuration

Layers, lowest to highest precedence: built-in defaults, `~/.dev-team/config.toml`, `./.dev-team/config.toml`,
environment, CLI flags. Keys include `backend`, `model`, `region`, `profile`, `approval_mode`, `max_iterations`,
`compaction_threshold`, `claude_bin`, plus effort, prompt caching, retry and model-fallback settings. Environment overrides:
`DEV_TEAM_BACKEND`, `DEV_TEAM_MODEL`, `AWS_REGION`, `AWS_PROFILE`, `DEV_TEAM_APPROVAL_MODE`, `DEV_TEAM_MAX_ITERATIONS`,
`DEV_TEAM_COMPACTION_THRESHOLD`, `DEV_TEAM_CLAUDE_BIN`, `DEV_TEAM_EFFORT`, `DEV_TEAM_PROMPT_CACHE=off`. Use
`dev-team config list --origin` to see where each value comes from.

## Development

`cargo build`, `cargo test` (unit tests plus `tests/e2e.rs`, which drives the binary against a fake `claude`
script - no network), `cargo clippy --all-targets -- -D warnings`, `cargo fmt`.
