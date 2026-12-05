# dev-team (Rust) — design

Local-developer port of dev-team (github.com/kirodotdev/KiroCrew). Single binary, no daemon required for
interactive use. Out of scope for v0.1: dashboard, desktop app, messaging channels, apps platform, team/shared memory.

## Backends (select with `--backend`, agent config, or config.toml `backend`)
- `bedrock`: Bedrock Runtime **Converse** API via reqwest (no AWS SDK; toolchain pinned 1.90). Auth: `AWS_BEARER_TOKEN_BEDROCK`
  bearer token, else SigV4 (hmac/sha2, hand-rolled) with creds from env vars, else
  `aws configure export-credentials --format process [--profile P]` (handles SSO). Region from `AWS_REGION`/config.
  Agent loop in-process: model -> toolUse -> `ToolHost.execute` (gated) -> toolResult -> repeat, up to max_iterations.
  Streams via ConverseStream (event-stream binary framing) or falls back to non-streaming Converse.
- `claude`: shells out to `claude -p --output-format stream-json --verbose` (headless), `--resume <id>` for continuity,
  `--append-system-prompt`, `--model`, `--permission-mode`, and `--settings` JSON registering a PreToolUse hook that runs
  `dev-team hook pretooluse` (reads hook JSON on stdin, applies the same gate, prints decision JSON). Also
  `--mcp-config` pointing at `dev-team mcp` (stdio MCP server exposing crew tools: remember, learn, spawn_run, cron_add, task_run).

## Modules (src/)
- types.rs, paths.rs, backend/mod.rs, tools/mod.rs — shared contracts (DONE, do not change signatures without need).
- backend/bedrock.rs (+ backend/sigv4.rs, backend/creds.rs) — `pub struct BedrockBackend::new(region, default_model) ; impl Backend`.
- backend/claude.rs — `pub struct ClaudeBackend::new(claude_bin, extra) ; impl Backend`; `pub fn hook_settings(exe) -> Value`.
- tools/builtin.rs — tools: bash, read_file, write_file, edit_file, grep, glob, list_dir. `pub struct LocalTools` impl ToolHost
  with gate + Approver + audit logging; constructor `LocalTools::new(cwd, Arc<Gate>, Arc<dyn Approver>, extra: Vec<Arc<dyn ExtraTool>>)`.
- tools/gate.rs — `Gate`: approval modes (`ask` default | `auto` | `readonly`), deny rules (glob/regex on bash commands and paths;
  built-in sensitive paths: ~/.ssh, ~/.aws, .env, dev-team home; destructive cmds rm -rf /, curl|sh, etc.), allow rules,
  `Gate::check(tool,input)->Decision`, audit JSONL to paths::audit_log(). `pub fn hook_main()` for the claude hook.
- store/ — `sessions.rs` (JSONL transcript + meta: agent, backend, backend_session_id, cwd, title, timestamps; list/load/append/search),
  `memory.rs` (append-only JSONL facts with kind/tags/repo_scope/created; keyword+recency search; decay/consolidate),
  `lessons.rs` (lessons with repo_scope; add/list/remove/relevant(cwd, query)).
- context.rs — builds system prompt: agent prompt + date/cwd + relevant memory + lessons + skills index.
- agents.rs — agent configs `~/.dev-team/agents/<n>.json` + project `.dev-team/agents/`; built-in default `dev-team` agent;
  skills (`SKILL.md` frontmatter name/description) discovery. 
- engine.rs — `Engine`: owns backend factory, config; `run_turn(session, user_text, events)` loads history, builds context,
  runs backend, persists, extracts lessons on user correction (`/learn` and heuristic); `spawn_run` subagents (isolated session, parallel via tokio),
  context auto-compaction (summarize old messages when > threshold chars).
- taskrunner.rs — spec file -> plan (LLM decomposes to steps JSON) -> execute each step in own session -> validate (validation command or LLM judge)
  -> retry/replan up to N -> checkpoint to tasks_dir; resumable.
- cron.rs — jobs {id, schedule (every 30m | at ISO | cron expr), agent, prompt, command?, cwd, enabled, last_run}; file lock; `dev-team gateway`
  runs a scheduler loop + heartbeat; `cron run-due` for one-shot.
- mcp.rs — minimal MCP stdio JSON-RPC server (initialize, tools/list, tools/call) exposing crew tools.
- cli.rs/main.rs — clap: `chat` (REPL, slash cmds /new /sessions /agent /memory /learn /quit), `run <prompt>` (headless one-shot, --json),
  `sessions {list,show,rm}`, `memory {add,list,search,rm}`, `lessons {...}`, `agents {list,show}`, `cron {add,list,rm,run-due}`,
  `task {run,resume,status}`, `gateway`, `mcp`, `hook pretooluse`, `doctor`, `setup`.
- config.rs — `~/.dev-team/config.toml` (backend, model, region, profile, approval_mode, max_iterations, compaction_threshold); env overrides. (use serde+toml)

## Rules
Rust 1.90, edition 2021. Unit tests alongside code; no network in tests (mock via traits / local TCP). `cargo build`, `cargo test`,
`cargo clippy -- -D warnings` must pass. Don't edit files you don't own; add `mod` lines in main.rs only for your modules.
