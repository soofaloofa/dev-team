# dev-team

A local-first persistent agent workspace in Rust. dev-team runs its own tool
loop (model, tool call, gate, tool result, repeat) in-process against frontier
models on AWS Bedrock Converse; it does not depend on any supplied coding
agent. One binary. Sessions, memory, lessons, scheduled jobs, crews, a
gateway and a browser tool all live under `~/.dev-team` (override with
`DEV_TEAM_HOME`).

**Status:** the Bedrock backend has been tested against a local mock server
plus a live probe battery (profile `wk-dev`, us-east-1): Converse and
ConverseStream, aliases for the 5.x and Fable models, prompt caching,
cost and `--budget`, the context meter, MCP image results, the
piped-stdin chat queue, task validation, crew pause and knowledge
embedding errors were checked against the real Bedrock API. Everything
else on that path (other models, regions, embeddings with Cohere, long
soak runs) is still unproven live.

Lazy tool loading (Bedrock backend): every request advertises only the builtins (`bash`, `read_file`, `write_file`, `edit_file`, `grep`, `glob`, `list_dir`), `spawn_run` (trimmed) and a `tool_search` tool; every other tool (crew, memory, knowledge, workflow, cron, MCP and so on) is deferred by name. The model loads tools with `tool_search` (keywords, `select:name1,name2`, or `select:pack`; at most `agent.tool_search_max_results`, default 8, per search); calling a tool before loading it returns "call tool_search first". Loaded tools are sticky: they are saved in the session meta and advertised from the next turn on, so the tools array changes once per load and is then stable. The system prompt carries one static index of the deferred tools by pack (work, session, artifact, run, cron, monitor, workflow, memory, knowledge, notify, crew_log, mcp, other), so loading a tool never changes it. `agent.tools_extra = ["cron", "notify"]` (set with `dev-team config set agent.tools_extra '["cron","notify"]'`; packs or tool names; the packs are work, session, artifact, run, cron, monitor, workflow, memory, knowledge, notify, crew_log and mcp), or `tools_extra` on an agent definition, keeps those tools advertised, so crew and channel agents that need them behave as before. Blocked tools (channel members) are removed before deferral, so they are never advertised or loadable. Aliases of the same tool are advertised once. In member and channel sessions bash children carry `DEV_TEAM_BLOCKED_TOOLS`, and the `dev-team` binary exits with 126 when it sees it, so no copy, link, script or `cargo run` of it works as a CLI there; the gate also denies the direct call, copying the binary and `env -i`/`env -u`.

Turn limits (Bedrock backend): `agent.max_cost_usd` (default 0 = off) stops a turn at the start of the next model call once its spend reaches the cap, with stop reason `max_cost`; it is ignored, with one notice, for a model with no known price. A reply cut off by the output limit (`max_tokens`) is continued automatically, up to 3 times in a row, before the turn stops with `max_tokens`.

Cache-stable prompt (Bedrock backend): advertised tools are always sent in a fixed order (builtins first, then by name) and the system prompt is identical from turn to turn, so the prompt cache keeps hitting. Recalled memories, lessons, hook context and query-specific steering move into a `<context>` block at the start of that turn's user message (capped, saved with the message, and not repeated once already in the session), and the skills index lists names and descriptions with the skills directory given once.


Parallel reads: when a model response asks for several tools and every one is `read_file`, `grep`, `glob` or `list_dir`, they run concurrently (results keep call order; approval prompts are still shown one at a time). Any batch containing another tool runs in order.

Context management (Bedrock backend): each tool-result message ends with a one-line `[meter]` (iteration, context use and cached share, tokens, cost against `max_cost_usd` when set, elapsed time). The loop does not prune or summarize on its own: keeping the context small is the model's job, guided by the meter. The only automatic step is a safety net: when Bedrock rejects a request as over the context window, the conversation is summarized once and the turn retried (`/compact` does the same on demand); a run that is one long turn of tool rounds has no message to cut at, so its old tool results are elided to a marker (pairs kept) and the turn retried. `[meter]` and `[harness]` blocks (a separate block type the loop adds, never user or tool text) are hidden from session displays, summaries and lesson detection. The model also edits its own context: the loop writes the session's history to `<home>/scratch/ctx/<session>/context.json` (0600, secrets redacted as in the session store, deleted after a day without a write; tool results and text over 4000 chars are elided to a marker naming a side file, restored if the marker is left unchanged) after every iteration and reloads it when the model changed it with `edit_file`, `write_file` or `bash`. A valid edit (roles alternate, each `tool_use` keeps its `tool_result`, the last message is the user's) is adopted and saved to the session, with a `[harness] context file edited: N→M tokens` note; an invalid one is ignored with a note saying why; a Bedrock 400 after an edit (other than a context overflow) reverts to the last accepted context. The harness never follows symlinks in that directory. The directory is readable and writable through the file tools and bash under the normal approval rules (never in readonly mode); the system prompt names the file. Image parts are not supported in the file. The default agent prompt is a short description of the tools, the meter and how to finish.

Bash tool: stdout and stderr go to one 0600 file under `<home>/scratch/out/<session>/` (swept after a day); the result is the output's head and tail (`agent.tool_output_max_chars`, default 30000, marker `...[N chars truncated; full output: PATH]...`) ending in `[exit N, 1.2s]` or `[killed after Ns timeout]`, and `read_file`/`grep` can page through the file. The model sets `timeout_s` per call (default `agent.bash_timeout_s` = 120, at most `agent.bash_max_timeout_s` = 600; a value outside 1..max is refused and nothing runs). The whole process group is killed at the timeout, on cancel, or when the file passes 512 MB. The call returns when the shell exits, so `nohup CMD > LOG 2>&1 &` detaches a long job; interactive sessions keep it running, cron, heartbeat, task and workflow turns kill whatever a turn left behind when it ends. Member and channel sessions cannot run the `dev-team` binary or read `$DEV_TEAM_HOME` from bash (rule `self.member_cli`).

## The app

`dev-team gateway --listen 127.0.0.1:7878` serves a full web dashboard (chat with streaming and approval cards, crews with standing threads and a conductor timeline, channels, background runs/tasks/workflows, schedule, memory, knowledge, usage, settings with a config editor, MCP, skills and doctor). `dev-team token` prints the sign-in link. `desktop/` wraps the same dashboard in an Electron app that owns its own gateway (tray, native approval notifications); see `docs/GETTING_STARTED_DESKTOP.md` for a walkthrough and `docs/DESKTOP.md` for internals. The HTTP API is in `docs/DASHBOARD_API.md`.

### Quick start (desktop)

```sh
cargo build --release
cd desktop && npm install
DEV_TEAM_BIN=../target/release/dev-team npm start   # first run shows a setup window
```

## Install

```sh
cargo install --path .
dev-team setup          # writes ~/.dev-team/config.toml, an example agent and the builtin skills
dev-team doctor         # checks AWS credentials/region and Bedrock reachability
dev-team chat           # interactive REPL; or: dev-team run "summarize this repo" --json
```

## Bedrock backend and auth

Bedrock Converse is the only backend. The model abstraction lives in `src/backend/mod.rs` (the `Backend`
trait), so other model providers can be added later without touching the engine.

The backend calls the Bedrock Runtime ConverseStream API directly (no AWS SDK; hand-rolled event-stream decoder, live text deltas; falls back to plain Converse if a model/profile rejects streaming; disable with `bedrock_streaming = false` or `DEV_TEAM_BEDROCK_STREAMING=off`) and runs the tool loop in-process. Supports images in tool results (browser and computer-use screenshots).

Auth: `AWS_BEARER_TOKEN_BEDROCK`, `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`, or `AWS_PROFILE` (SSO via
`aws configure export-credentials`); region from `AWS_REGION` or config. The backend is `bedrock` by default
(`--backend`, `backend` in `config.toml`, `DEV_TEAM_BACKEND`). `backend = "claude"` is no longer accepted: it fails with
"the claude backend was removed; use backend = \"bedrock\"".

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
- `plugins` (list/import/convert Agent Plugins), `import` (settings, skills, agents, MCP servers from `~/.claude`), `connections` (OAuth sign-in for HTTP MCP servers; tokens in the OS keychain)
- `browser {status,start,stop,check,snapshot,screenshot}` - CDP browser control; the agent-facing `browser` tool (navigate, snapshot, read, click, hover, drag, fill, select_option, upload, dialog, console, wait variants, screenshot, tabs, back, gated cdp) is on when a browser is reachable; per-session isolation, opt-in credential cookies and user-Chrome attach are configurable
- `ops {...}` - ops mission control (signals, incident board, knowledge ledger, handover); `service print|install|uninstall` - launchd/systemd unit for the gateway; `worktree {list,new,prune,rebase,remove,sync,live}`
- `files`, `steering`, `secrets`, `audit`, `governance`, `hooks`, `decisions`, `fleet`, `spawn`, `snapshot`/`restore`, `restart`/`resume`, `token`/`logout` - added in round 2 (see `dev-team --help` for the grouped list)
- `config {list,get,set,unset,path}` - layered config (defaults < user < project < env < flags); `--origin` shows the source layer. A registry (`src/config_registry.rs`) covers every config section with types, bounds; `config set --local` writes `config.local.toml`
- `trace {show,list}`, `ledger-sweep`, `tmp reclaim`, `sandbox {check,profile,install}`, `manifest`, `open`, `agent {validate,pin,unpin}`; `run --timeout/--budget` exit with 3/4/5; global `-v/-vv`
- `models [ID]` - Bedrock model registry: aliases, context window, effort/cache support, pricing
- `usage [--by session|day|model|agent] [--session ID]` - token and cost accounting, including cache read/write tokens and the cached share of input (cost comes from the model registry price table)
- `status`, `logs [--session ID]`, `stop`
- `doctor [--offline]` (includes Bedrock reachability and STS identity checks), `setup [--yes --region R --profile P]`

Global flags: `--backend`, `--model`, `--approval ask|auto|readonly`, `--cwd`.

## Safety

Every tool call passes a gate: approval modes (`ask` default, `auto`, `readonly`), built-in denies (secrets such as
`~/.ssh`, `~/.aws`, `.env`; destructive commands like `rm -rf /` and `curl | sh`), and optional rules in
`~/.dev-team/gate.json`. Decisions are appended to `~/.dev-team/audit.jsonl`.

## Configuration

Layers, lowest to highest precedence: built-in defaults, `~/.dev-team/config.toml`, `./.dev-team/config.toml`,
environment, CLI flags. Keys include `backend`, `model`, `region`, `profile`, `approval_mode`, `max_iterations`,
plus effort, prompt caching, retry and model-fallback settings. Environment overrides:
`DEV_TEAM_BACKEND`, `DEV_TEAM_MODEL`, `AWS_REGION`, `AWS_PROFILE`, `DEV_TEAM_APPROVAL_MODE`, `DEV_TEAM_MAX_ITERATIONS`,
`DEV_TEAM_EFFORT`, `DEV_TEAM_PROMPT_CACHE=off`. Use
`dev-team config list --origin` to see where each value comes from.

## Browser and computer use

The `browser` tool drives Chrome over CDP (own websocket client, no extra deps). Every address and landing page passes a
URL gate: only http/https, no private or link-local targets unless listed in `[browser] local_origins`, the dev-team
gateway port is always refused. Settings live in the `[browser]` table (`enabled`, `cdp_url`, `chrome`, `headless`,
`local_origins`, `refuse_ports`, `max_tabs`, `max_ops`). Page text is marked as untrusted content.

Computer use (screenshot, mouse, keyboard on your own desktop; macOS via `screencapture`/`cliclick`/`osascript`, Linux X11
via `xdotool`) is **off** until you create `~/.dev-team/computer_use.json` with `{"enabled": true}`. The agent cannot
write that file (the home directory is a protected path), every call asks for approval in `ask` mode, and nothing is
offered in `readonly` mode.

## Skills

Builtin skills installed by `setup`: auto-improvement, best-of-n, browser-auth, browser-recording, explain-for,
find-sources, five-whys, goal-conductor, issue-radar, llm-council, ops-mission-control, pipeline-conductor,
session-summaries, web-browse. Agents add their own as `SKILL.md` folders.

## Limitations / Not implemented

- Dashboard, desktop app, themes, shared/multi-user crews, app-kit: no UI host; the gateway web UI is minimal.
- ACP harness layers and KAS identity: dev-team uses AWS credentials for Bedrock.
- Pooled MCP daemon, MCP apps, vendor connectors (Zoom, Microsoft Graph, Mochi): use MCP servers instead.
- Audio (speech-to-text, voice streaming) and telemetry beacons (phone-home deliberately omitted).
- Browser: live card and takeover, secrets-vault sign-in, turn replay recordings, decision model and fast loop.
- Ops mission control: dashboard/Slack mirroring, keystone secrets and git ledger sync, pods, automatic restart on cutover.
- Per-task models in `run_spawn`; channel approval cards; managed policy distribution is partial (`policy_dist`).
- Bedrock has been verified live only for the behaviours listed under Status; nothing has been verified live against Slack, Telegram, ssh/SSM hosts, real OAuth providers or Docker builds;
  all of that is covered only by offline tests and mocks.

## Recent additions: round 2

Added: agent specs and tools, MCP admin, memory layers/recall/backup, knowledge formats and watcher, secrets vault,
steering and file-search commands, task refinement, session work ledger, crew members, gateway refresh-cookie auth and
dashboard API, messaging driver/spool/send tool. Everything is covered by offline tests only; see `docs/ROADMAP.md` for
what remains deferred and `docs/SECURITY.md` for the security model.

## Recent additions: round 3

Added: config registry and `config set --local`, `trace`, `ledger-sweep`, `tmp reclaim`, `sandbox`, `agent validate|pin|unpin`,
`chat`/`run` flags, doctor rows and `--bundle`, a wider browser tool, forge (GitHub/GitLab) probes, and more messaging
chat commands. Offline tests only. Not done: `mcp reload`, `workspace`, `eval`/`bench`, plugin provenance,
codex/gemini importers, RFC 7009 token revocation, REPL tab completion.

## Development

`cargo build`, `cargo test` (unit tests plus `tests/e2e.rs`, which drives the binary against a fake local Bedrock
endpoint - no network), `cargo clippy --all-targets -- -D warnings`, `cargo fmt`.

Round 4 adds: chat `/help <query>` palette with did-you-mean, `/cron` and `/lessons` views, `plugins convert <src> <dest>`, MCP Apps `ui://` views saved as files (`DEV_TEAM_MCP_APPS=0` disables), and an ADD-only security overlay (`DEV_TEAM_OVERLAY`). Offline tests only.
