# dev-team Roadmap: KiroCrew parity over Bedrock

Goal: near 1-to-1 functionality with KiroCrew, using a Bedrock-style API (Converse) with an in-process agent loop instead of an ACP harness. Source: gap analysis of 93 spec entries (92 distinct spec files; memory-skills-hooks.md is analysed twice). Raw data: `docs/gap-analysis.json` (per-spec rows with `rust_plan_summary`; the full per-spec plans from the analysis are condensed there).

Legend: portable = yes/partial/no; effort S/M/L/XL; state = current state in the Rust crate. Milestones are ordered by dependency; each is shippable alone and split into 3-5 streams that parallel agents can own (streams in one milestone touch mostly disjoint files).

## Milestones

### M1 Foundations: config, models, resilience, usage
Status: partial (core landed). Done: layered config with `config get/set/unset/list/path`; model registry, effort/thinking, prompt caching, overload handling; typed errors, model fallback, idle timeout; usage/cost accounting and per-turn stats; `models`, `usage`, `status`, `logs`, `stop`; doctor Bedrock and STS checks; conformance tests. Added later: claude backend cost from the CLI's `total_cost_usd`; `dev-team service print|install|uninstall` (launchd/systemd user units). Deferred: no live Bedrock verification (no credentials in CI); service install and acp-client/kas-auth residual hardening; some agent-spec field compatibility items beyond those tested.
Everything else reads config and picks models, so it goes first.
- Streams: (a) config layering and `config get/set` (19, 15); (b) model registry, effort/thinking, prompt caching, overload handling (14); (c) model fallback, typed `ErrKind`, throttle error, cancel/idle timeout (model-fallback, acp-client residual); (d) usage/cost accounting, turn stats, Event parity, context meter, backend capability flags, agent-spec field compatibility (providers, turn-stats-footer, agent-host-contract); (e) small CLI items: status/logs/stop/usage/service/help grouping, doctor Bedrock and STS checks (15, aws-control, kas-auth, cloud, harness-parity conformance tests).
- Exit: `dev-team config`, `models`, `usage` work; throttle falls back; token and cost visible per turn.

### M2 MCP client and extension ecosystem
Status: partial (core landed). Done: stdio MCP client with `mcp__server__tool` routed through the Gate, `mcp list/probe/approve/quarantine-clear`, probe quarantine, project `.mcp.json` approval, configured servers merged into the claude backend's `--mcp-config`; plugins (`plugins`, plugin import); `import` from Claude Code/kiro-cli (settings, skills, agents, MCP servers); steering semantics in context and file search with `@path` mentions; `connections` (OAuth sign-in, OS keychain tokens). All covered by offline tests (mock servers, fake subprocess scripts); smoke-tested with a stdio MCP script and a fake claude binary. Streamable HTTP transport (POST/SSE, session id) is implemented and mock-tested. Deferred: no live verification against real remote MCP servers or OAuth providers; MCP apps, gateway daemon lifecycle/backend replacement and harness-plugin mapping are only as far as the code goes (treat as partial, P3 items not done); mcp-apps not implemented.
Largest functional gap: bedrock agents cannot use any MCP tool today.
- Streams: (a) `mcp_client.rs` stdio + streamable HTTP, `mcp__server__tool` through Gate, `mcp serve` alias, respawn/backoff, surface compatibility, quarantine (MCP discovery, #47-#50); (b) plugins, plugin-import, skills import, onboarding-import; (c) steering semantics in context.rs, file-search and `@path` mentions; (d) connections (OAuth PKCE, keychain-backed secrets) once (a) lands.
- Depends on M1 config. Exit: configured MCP servers usable on both backends.

### M3 Sessions and subagents
Status: partial (core landed). Added: session lifecycle (per-session lock, cancel, steer/queue), background runs and run_* tools, session-control tools, storage trash/restore, work ledger, session summary and consolidation, adaptive concurrency, /side, session search, chime. Covered by offline unit tests, the fake-claude e2e and the mock-Bedrock conformance suite; smoke-tested with the real claude backend. Deferred: no live Bedrock verification; items not implemented as specced remain open in docs/gap-analysis.json (treat command-bar and runtime-ownership as minimal).
- Streams: (a) session lifecycle: per-session mutex, cancellation with toolResult repair, steer/queue, overflow recovery, circuit breaker (session.md); (b) subagent background runs, run_* tools, cascade cancel (subagent.md); (c) session-control tools, storage trash/restore, runtime process groups; (d) work ledger, session summary, history consolidation; (e) adaptive concurrency gate; (f) /side, search, chime.
- Depends on M1 throttle error and cancel plumbing. Exit: conductor-style parent/child sessions with stop, steer and resume.

### M4 Security and governance
Status: partial (core landed). Added: redaction and untrusted-content markers, SEL chained audit with `audit verify/tail`, governance ceiling/profiles and `governance show/check`, argv-aware gate rules, file modes, optional OS sandbox. Offline tests only; sandbox not verified on non-macOS; managed policy distribution and platform-context are not done. Redaction on every output path is not audited exhaustively.
Can run in parallel with M3; sequenced here so unattended work (M6) lands behind it.
- Streams: redact.rs and untrusted-content markers; SEL chained audit; governance ceiling/profile; argv-aware gate rules, file modes, optional OS sandbox; managed policy.
- Exit: non-overridable deny rules, tamper-evident audit, redaction on all outputs.

### M5 Memory, knowledge, context
Status: partial (core landed). Added: essential context and pinned facts, pluggable embeddings (deterministic local-hash fallback plus Bedrock Titan/Cohere provider, mock-server tested), `memory reindex/semantic/essential/pin`, failure lessons, auto-skill candidates, knowledge library (SQLite FTS5 + RRF) with `knowledge add/list/sync/search/rm/stats/reindex`, artifacts, decisions seam, prompt optimizer, crew-log core/emitter/projection, member event log, metrics. Offline tests only; smoke-tested with the real claude backend. Deferred: no live Bedrock embedding verification; items not implemented as specced remain open in docs/gap-analysis.json.
- Streams: memory-skills-hooks stages (essential context, embeddings, hooks, failure lessons, auto skills); knowledge graph (SQLite FTS5 + RRF); artifacts; decisions seam and prompt-optimizer; crew-log core/emitter/projection, member event log, metrics.
- Depends on M1 (config, usage) and M3 (consolidation hook).

### M6 Unattended operation
Status: partial (core landed). Added: heartbeat, cron hardening and lesson sweep, irq, gh-pr probe, notify inbox, monitor substrate (`monitor`), taskrunner git coordination, minimal taskq (leases, reconcile), auto-improvement (`improve`) and issue radar (`radar`). Offline tests only; no live GitHub or gateway-daemon soak verification. Deferred: full learn-cron dashboard and the long tail of improvement/radar skills beyond what the code covers.
- Streams: heartbeat; cron hardening and lesson sweep (learn-cron-dashboard); irq + gh-pr probe + notify; monitor substrate and babysit-pr-watch; taskrunner git coordination; minimal taskq; auto-improvement and issue-radar skills.
- Depends on M3 (background runs, cancel) and M4 (gate for unattended runs). Exit: `monitor watch <PR>` wakes the model only on real change.

### M7 Orchestration
Status: partial (core landed). Also added: declarative workflows (`src/workflows/`, `workflows/` examples), fleet/pipeline-conductor support (`src/fleet/`, `skills/pipeline-conductor`), worktree helpers. Crew-mode and channels: `src/crews.rs` (crews in config.toml, `select_crew`, `spawn_run/run_spawn crew=`, private member memory stores, Crew Member threads via session-send, conductor agent, `dev-team crew ...`) and `src/channel.rs` (routing, exchange budget, per-member tasks, persistence, `dev-team channel ...`). Offline tests only. Crew tools over the claude backend's MCP server landed (`dev-team mcp serve` serves the same ExtraTool set as a Bedrock turn, session-bound via `DEV_TEAM_SESSION`). Deferred: channel approval cards/trust grants, channel HTTP/gateway surface (M8), spec-hook gating for members.
- Streams: crew-mode (crews, select_crew, conductor); declarative workflows and the three translated examples; pipeline-conductor and fleet subcommands; persistent channels; worktree helpers.
- Depends on M3, M6.

### M8 Gateway HTTP, messaging, remote
Status: partial (core landed). Added: HTTP/SSE gateway with token auth, route-access labels, approvals broker and minimal dashboard (`src/httpgw/`, `gateway --listen`); messaging webhook/Slack/Telegram transports and channel history (`src/messaging/`); remote CLI over ssh (`src/remote.rs`); connector-github parsing (`src/connectors/`); deny rules; Dockerfile and systemd unit. Verified by offline tests plus a local smoke run (gateway with a fake claude backend driven by curl). Not verified against live Slack, Telegram, ssh/SSM hosts or Docker builds.
Gateway/messaging parity pass: refresh-cookie auth (`dt_refresh`, rotation with chain-head grace, reuse revocation, per-IP bounded rate limit, credential families, peer pinning, `me`, mobile links, `no_refresh`, live/ready probes, `dev-team token`/`logout [--link]`); dashboard API (crons CRUD/run/history, lessons with pagination, knowledge, heartbeat tasks, file search/complete/grep, session search and transcript pages, steer/queue, side questions, runs spawn/steer, notify, usage, status, config) and a tabbed dashboard; messaging `queue_mode` steer|queue with one collapsing receipt and combined drain, `/queue` `/steer` overrides, `/model` `/title` `/link` `/unlink` `/yolo` `/side` `/temporary` `/incognito`, `spawn`/`bg` background runs from chat, turn ceiling, auto-titling, durable inbound spool (notice-only), fence-safe splitting and per-target table rendering, `send_message` tool. Not done: outbound file extraction/uploads, status reactions, QR codes for mobile links, Telegram per-topic dashboard resume, tailnet identity pinning.
- Streams: HTTP/SSE gateway and token auth, route-access labels; messaging transport (webhook, Slack, Telegram); remote CLI over ssh; connector-github parsing; channel-history; Dockerfile and deny rules.
- Depends on M3, M4. Exit: any chat frontend can drive sessions with approvals.

### M9 Deferred long tail
Status: partial (core landed). Added: browser over CDP (`src/browser/`: own websocket client, URL gate, `browser` tool, `dev-team browser`, image tool-result blocks for Bedrock; tested against a fake CDP websocket server only, never a real Chrome in CI); computer use (`src/computer_use.rs`, opt-in via `computer_use.json`, macOS and Linux X11, tested with fake helper binaries); ops mission control (`src/opsmc/`, `dev-team ops`, `ops_mission_control_api` tool); dev-fleet remainder (`src/devfleet.rs`: `worktree sync`, `worktree live`); builtin skills catalog (best-of-n, llm-council, five-whys, explain-for, find-sources, goal-conductor, session-summaries, web-browse, browser-auth, browser-recording, ops-mission-control), installed by `setup`; `service` units; README rewritten. Browser ops added later: hover, drag, fill, select_option, upload, dialog, console, gated cdp, wait variants, screenshot options, `browser.report_changes`, per-session isolation, opt-in credential cookies, user-Chrome attach. Deferred: browser live card/takeover, secrets-vault sign-in, replay recordings, decision model and fast loop; ops dashboard/Slack mirroring, keystone secrets and git ledger sync, pods, automatic restart on cutover; per-task models in `run_spawn`. Computer use has not been exercised on a real desktop in CI.

### Parity round 2 (integration summary)
Eight parallel streams added roughly 130 gaps across M2-M9: agent specs and tools (`agent_spec`, `agent_tools`), MCP admin and connections catalog, memory layers/recall/backup/maintenance, knowledge formats/ignore/watcher, secrets vault and trust, steering and files commands, task refine/command, work ledger, workflow chat, crew members and catalog, delivery and cron probes, gateway auth routes and dashboard API, messaging driver/spool/render/send tool. Integration: clippy and fmt clean, all unit, e2e and conformance tests pass three runs in a row, `dev-team --help` lists every command and its group, private atomic writes consolidated into `filemode::write_private_atomic`, `cron add` keeps a bare id on stdout (next-run time on stderr). Still deferred: everything in the per-milestone "Deferred"/"Not done" lists above; nothing was verified live (Bedrock, Slack, Telegram, ssh/SSM, OAuth providers, real Chrome or desktop). Gap areas that look thin: mcp-apps, harness-plugin-mapping, platform-context, runtime-ownership, command-bar, learn-cron-dashboard, managed policy distribution.

### Parity round 3: mcp-config-cli
Config registry (`src/config_registry.rs`): every section modules read straight from `config.toml` (browser, knowledge, decisions, skills, telemetry, summary, sel, web_search, hooks, crew/crews, channels, gateway, monitoring, messaging, governance, metrics, memory.stores, connections.oauth_clients) is listed/gettable/settable with types and defaults; open maps by dotted key or whole-section JSON (dropped keys named on stderr); KiroCrew aliases (`agent.fallback_model`, `agent.chat_turn_timeout_secs`, `agent.mcp_quarantine_after_failures`, ...); numeric bounds refuse at `config set` and clamp (with a security event) at load; `config set --local` writes `config.local.toml` (origin `local`). New commands: `trace show|list` (engine tap writes `<home>/trace/<session>.jsonl`), `ledger-sweep`, `tmp reclaim`, `sandbox check|profile|install`, `resource-subs`, `manifest`, `open`, `agent validate|pin|unpin`; `chat -m/--message-file/--list/--or-new`, `run --timeout/--budget` with exit codes 3/4/5, global `-v/-vv`, `logs -n`, `doctor` rows + `--bundle`, `connections client set|show`, agent-spec `toolAliases`/`managedToolPolicy`/`permissions.rules`/`availableAgents`. Not done: `mcp reload`, `workspace`, `eval`/`bench`, plugin convert/provenance, importers for codex/gemini, connector alias renames, RFC 7009 revocation, quarantine report-only mode, `spawn run`, `usage` zero-fill default, REPL tab completion.

### Parity round 3 integration
Integrated: clippy and fmt clean, unit (1580), conformance (7) and e2e (13) tests pass three runs in a row, plus a smoke run with the real `claude` backend (`run`, `sessions list`, `memory add/list`, `config list`, `doctor`) against a temp `DEV_TEAM_HOME`. Fixes at integration: the process-wide spawn stagger is now testable without polluting other tests; `spawn_run`/`task_run` are background-start tools so tests assert the started notice and poll the run registry; the consolidation oversized-span test accounts for the 4000-char per-message transcript cap. `docs/gap-analysis.json` `state_in_rust` moved from none to partial for browser, computer-use, connections, connector-github and channel-history because code now exists; none were verified live.

### Round 4: thin areas
Added headless halves: `src/cmdbar.rs` (ranked command palette, `/help <query>`, did-you-mean, `/cron` `/lessons` views, gateway `GET /api/summary`), `src/mcp_apps.rs` (`ui://` views saved to `<home>/mcp-apps/`, app-only tools hidden from the model, `DEV_TEAM_MCP_APPS=0` opt-out), `src/platform.rs` (ADD-only security overlay seam, `DEV_TEAM_OVERLAY`, fail-closed), `src/plugin_convert.rs` (`plugins convert` for Claude Code, Codex and Cursor packages). `gap-analysis.json` state_in_rust for mcp-apps, harness-plugin-mapping, platform-context and command-bar moved none/minimal to partial. Integrated: clippy and fmt clean, unit (1605), conformance (7) and e2e (13) tests pass three runs in a row. Not done: any rendered MCP Apps view or GUI command bar, plugin provenance, managed policy distribution, runtime-ownership. Nothing verified live.

### Verification caveat (all milestones)
Update: a live battery against Bedrock (us-east-1, haiku/sonnet/opus 5.5, fable 5.1, opus 4.6) found and fixed: unsuffixed 5.5 aliases, the opus-4.6 `-v1` id, missing cost/budget for fable and aliases (pricing and context window now come from the model registry), the context meter (real prompt tokens, registry window), duplicate alias tools in the request, MCP image results (now image blocks), piped-stdin chat messages lost to a start-of-turn race, task `--validate` replaced by the planner's step validate, completion events for runs already waited on, silent fallback to local hash vectors for a bad embed model, paused crew members answering, stale approvals after a turn cancel, and webhook admissions missing from the SEL. Lazy tool loading landed afterwards (`src/tool_search.rs`, bedrock backend): with `agent.tool_search = true` and more tools than `agent.tool_search_threshold` (default 30), MCP tools are deferred behind a `tool_search` tool (keywords or `select:a,b`, capped by `agent.tool_search_max_results`, default 8); verified live on Bedrock. Earlier text, kept for history: Bedrock had never been verified against the live API. ConverseStream (binary event-stream decoding with CRC checks, exception frames, per-chunk idle timeout, automatic non-streaming fallback, `bedrock_streaming` config key) is implemented and mock-tested with real framed bytes and botocore-validated event shapes, but likewise unverified live; a stream that fails mid-response is retried from scratch and partial output is discarded. The Converse client, tool loop, embeddings and image blocks are tested only against local mocks. The `claude` backend is smoke-tested with the real CLI. Slack, Telegram, ssh/SSM, OAuth providers and Docker are likewise unverified live.

## Explicitly out of scope
- Dashboard/GUI/Electron: app-kit-platform, dashboard-instances, dashboard-templates, themes, workflow-chat-cards (no UI host; gateway web UI is M8 and minimal).
- ACP/harness layers: harness-onboarding, acp-client machinery, kas-auth identity (Bedrock-direct uses AWS creds; a few residual hardening items kept in M1).
- Pooled MCP daemon: mcp-gateway-daemon-lifecycle daemon, mcp-shareability (backends are private per run).
- Multi-user/shared host: shared-crew, platform-context composition seam (only ADD-only policy kept).
- Vendor connectors and apps: connector-capability-manifest, connector-zoom, microsoft-graph-runtime (use MCP servers), md-notebook, mochi.
- Audio: stt-streaming, voice-streaming (optional one-shot commands only).
- Telemetry beacons and install receipts from metrics.md (phone-home deliberately omitted).

## Specs that look missing from the list
Referenced by analysed specs but not analysed: secrets vault/keystone (needed by cli, browser, connections); OS sandbox spec; mcp-gateway main spec (only #47-#50 sub-specs present); model registry/models spec; autonudge / nudge loops; work-ledger loops and memory-guard (`resource_status`); docs/agent-spec-fields.md; KAS engine spec; slots/side_prompts; kb-retrieval bench; browser harness/relay; apps/capability drafts. Also, the analysis lists memory-skills-hooks.md twice (memory/context and MCP Discovery), and filename prefixes 12-23 suggest numbered files 01-11 may exist unlisted. Confirm before finalizing M2 (secrets) and M5.

## All specs

| Spec | Portable | Priority | Effort | State in Rust | Milestone |
|---|---|---|---|---|---|
| acp-client.md | no | P3 | S | partial | M1 |
| adaptive-concurrency.md | partial | P1 | M | partial | M3 |
| agent-host-contract.md | partial | P1 | L | partial | M1 |
| agent-interrupt-controller.md | yes | P2 | M | none | M6 |
| agent-plugins.md | yes | P2 | M | partial | M2 |
| app-kit-platform.md | no | P3 | XL | none | OOS |
| app-notifications.md | partial | P2 | S | none | M6 |
| artifacts.md | partial | P2 | M | none | M5 |
| auto-improvement.md | partial | P2 | XL | partial | M6 |
| aws-control.md | partial | P3 | S | partial | M1 |
| babysit-pr-watch.md | yes | P1 | L | none | M6 |
| 12 browser.md | partial | P2 | XL | none | M9 |
| 13 channel-history.md | partial | P3 | S | none | M8 |
| 14 claude-code-provider.md | partial | P1 | L | partial | M1 |
| 15 cli.md | yes | P0 | XL | partial | M1 |
| 16 cloud.md | no | P3 | S | none | M8 |
| 17 command-bar.md | no | P3 | S | none | M3 |
| 18 computer-use.md | partial | P3 | XL | none | M9 |
| 19 config.md | partial | P1 | L | partial | M1 |
| 20 connections.md | partial | P1 | XL | none | M2 |
| 21 connector-capability-manifest.md | no | P3 | S | none | OOS |
| 22 connector-github.md | yes | P2 | M | none | M8 |
| 23 connector-zoom.md | yes | P3 | S | none | OOS |
| crew-log-core.md | yes | P2 | M | partial | M5 |
| crew-log-emitter.md | partial | P2 | M | partial | M5 |
| crew-log-projection.md | partial | P3 | M | none | M5 |
| crew-mode.md | partial | P1 | L | partial | M7 |
| dashboard-instances.md | no | P3 | XL | none | OOS |
| dashboard-templates.md | no | P3 | L | none | OOS |
| dashboard-token-auth.md | partial | P2 | L | none | M8 |
| decisions.md | partial | P2 | L | none | M5 |
| dev-fleet.md | partial | P3 | M | none | M7 |
| examples (workflows/) | partial | P2 | M | partial | M7 |
| file-search.md | partial | P1 | M | partial | M2 |
| governance.md | partial | P1 | L | partial | M4 |
| harness-onboarding.md | no | P3 | S | none | OOS |
| harness-parity.md | no | P3 | S | partial | M1 |
| harness-plugin-mapping.md | no | P3 | M | none | M2 |
| heartbeat.md | yes | P1 | M | partial | M6 |
| history.md | partial | P1 | L | partial | M3 |
| instances.md | partial | P3 | L | none | M8 |
| issue-radar.md | partial | P3 | M | none | M6 |
| kas-auth.md | no | P3 | S | partial | M1 |
| knowledge.md | yes | P1 | XL | none | M5 |
| learn-cron-dashboard.md | partial | P0 | XL | partial | M6 |
| mcp-apps.md | partial | P3 | L | none | M2 |
| mcp-gateway-backend-replacement.md | partial | P3 | S | none | M2 |
| mcp-gateway-daemon-lifecycle.md | no | P3 | S | none | M2 |
| mcp-probe-quarantine.md | yes | P2 | S | none | M2 |
| mcp-shareability.md | no | P3 | S | none | OOS |
| md-notebook.md | no | P3 | S | none | OOS |
| member-event-log.md | partial | P2 | M | partial | M5 |
| memory-skills-hooks.md (memory, lessons, context) | yes | P0 | XL | partial | M5 |
| memory-skills-hooks.md (MCP Discovery) | yes | P1 | L | partial | M2 |
| messaging.md | partial | P2 | XL | none | M8 |
| metrics.md | partial | P2 | M | partial | M5 |
| microsoft-graph-runtime.md | partial | P3 | L | none | OOS |
| mochi.md | no | P3 | S | none | OOS |
| model-fallback.md | yes | P1 | M | partial | M1 |
| monitor-architecture.md | partial | P1 | XL | partial | M6 |
| onboarding-import.md | partial | P2 | L | none | M2 |
| ops-mission-control.md | partial | P3 | XL | none | M9 |
| persistent-agent-channels.md | partial | P2 | L | none | M7 |
| pipeline-conductor.md | partial | P2 | XL | partial | M7 |
| platform-context.md | no | P3 | S | none | M4 |
| plugin-import.md | yes | P2 | M | partial | M2 |
| prompt-optimizer.md | yes | P2 | S | none | M5 |
| providers.md | partial | P1 | L | partial | M1 |
| README.md | yes | P3 | S | partial | M9 |
| route-access.md | partial | P3 | S | none | M8 |
| runtime-ownership.md | partial | P3 | S | none | M3 |
| security.md | partial | P1 | L | partial | M4 |
| sel.md | yes | P1 | M | partial | M4 |
| session-control.md | partial | P1 | L | partial | M3 |
| session-storage.md | partial | P2 | M | partial | M3 |
| session-summary.md | yes | P2 | M | none | M3 |
| session-work-ledger.md | yes | P1 | M | none | M3 |
| session.md | partial | P0 | XL | partial | M3 |
| shared-crew.md | no | P3 | XL | none | OOS |
| side.md | yes | P2 | S | none | M3 |
| slack-gateway.md | partial | P3 | XL | partial | M8 |
| steering-viewer.md | partial | P2 | M | none | M2 |
| stt-streaming.md | no | P3 | L | none | OOS |
| subagent.md | partial | P0 | L | partial | M3 |
| task.md | partial | P3 | S | none | M3 |
| taskq.md | partial | P2 | L | none | M6 |
| taskrunner.md | yes | P1 | XL | partial | M6 |
| themes.md | no | P3 | S | none | OOS |
| turn-complete-chime.md | partial | P3 | S | none | M3 |
| turn-stats-footer.md | yes | P2 | M | partial | M1 |
| voice-streaming.md | partial | P3 | S | none | OOS |
| workflow-chat-cards.md | no | P3 | S | none | OOS |
| workflows.md | partial | P1 | XL | none | M7 |
OOS = out of scope.

### App experience: dashboard API
The gateway now carries the REST/SSE surface a KiroCrew-style desktop/web app needs, documented in `docs/DASHBOARD_API.md` (code in `src/httpgw/dash_app.rs`, `dash_work.rs`, `dash_sys.rs`). Crews: roster, detail (binding, rules, briefing, private memory, workers), add/update/remove, pause/resume, messages to a member's standing thread (blocking, SSE, or queued/steered when busy), a background `conduct` run and lane/hand-off timelines. Channels: list/create (presets or explicit members)/read/post/close over the persistent `Hub`. Work: unified task queue plus multi-step task runs (create, show, cancel, approval gates) and workflows (list, run, runs, cancel). System: model registry, skills (read, edit user skills), MCP servers (list, add, remove, enable, probe), doctor, log tail, SEL audit tail with verify, the config registry with `PUT /api/config` (same validation and bounds as `config set`; security-sensitive keys and command servers are master-token only), per-session stats, and sessions/agents rows enriched with crew, model, cost and spec details. Background work announces completion on `/api/events` (`turn_done`, `task_done`, `workflow_done`, `channel_message`). Verified by route-group tests (auth, happy path, 400/404/409 shapes) and a live run against Bedrock (crew message, channel exchange, queue task, workflow). Not done: channel member ops (wake/dismiss/listen), channel approval cards, task-queue `resolve`, MCP OAuth sign-in, project-config writes from `PUT /api/config`.
