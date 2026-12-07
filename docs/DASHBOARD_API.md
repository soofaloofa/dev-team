# Dashboard app API

The gateway (`dev-team gateway --listen 127.0.0.1:7878`) serves the web dashboard and the JSON/SSE API behind it. This page documents the "app experience" routes added for the Crews, Channels, Work and System views. Older routes (sessions, approvals, cron, memory, knowledge, notify, usage, status, config) are listed by `GET /api/routes`; their shapes are in `src/httpgw/dash_api.rs`.

Code: `src/httpgw/dash_app.rs` (crews, channels, shared helpers), `dash_work.rs` (tasks, workflows), `dash_sys.rs` (models, skills, MCP, doctor, logs, audit, config). Tests: `src/httpgw/tests.rs`.

## Conventions

* Auth: `Authorization: Bearer <token>` (master token in `<home>/gateway.token`) or the `dt_session` cookie from a sign-in link (`dev-team token`). Cookie-authenticated writes must carry a matching `Origin`. Every mutating route is audited under its label (`crews.upsert`, `config.write`, ...; see `GET /api/routes`).
* Bodies are JSON objects. Errors are `{"error": {"code", "message"}, "code"}`: 400 bad input (`invalid_*`, `missing_*`), 403 `owner_only`, 404 `not_found`, 409 conflict (`busy`, `already_finished`, `exists`, ...), 500 `internal`.
* Owner-only (master token): adding a command (stdio) MCP server, a task-run `validate` command, and changing `approval_mode`, `claude_bin`, `profile`, `mcp_servers.*`, `gateway.*`, `governance.*`, `hooks.*`, `sel.*`, `connections.*`, `sandbox.*`, `trust.*`, `secrets.*`.
* Background work (conductor, queued turns, task runs, workflows) announces completion on the `/api/events` SSE stream as `turn_done {session, ok}`, `task_done {id, state}`, `workflow_done {run_id, status}` and `channel_message {channel, message}`; approval cards arrive on the same stream (`approval`).
* Streaming a member turn: `POST /api/crews/{name}/message` with `"stream": true` (or `Accept: text/event-stream`) returns the same SSE as `POST /api/sessions/{id}/turns`: `session`, `text`, `tool_start`, `tool_end`, `notice`, `approval`, `error`, `done`.

## Sessions (extended)

`GET /api/sessions` rows now also carry `crew`, `model`, `running`, `cost_usd`, `turns`, `context_pct`.

`GET /api/sessions/{id}/stats` -> tokens, cost and context for one session (from the usage log):

```json
{"agent":"dev-team","backend":"bedrock","cache_read_tokens":0,"cache_write_tokens":20105,"context_pct":10.1,
 "cost_usd":0.02515925,"crew":"coder","duration_ms":2517,"input_tokens":3,"last_model":"us.anthropic.claude-haiku-4-5-20251001-v1:0",
 "last_turn_at":"2026-12-07T21:11:57.221780+00:00","last_turn_ms":2517,"messages":2,"model":"us.anthropic.claude-haiku-4-5-20251001-v1:0",
 "output_tokens":5,"recorded":true,"running":false,"session":"346953af589e","turns":1,"unpriced_turns":0,"window":200000}
```

`GET /api/usage?by=session|day|model|agent|channel&days=30[&session=ID]` (existing) already groups all of these. `GET /api/agents` rows gained `approval_mode`, `max_iterations`, `skills`, `tools`, `mcp_servers`, `welcome_message`, `memory_mode`.

## Crews

| Route | Purpose |
| --- | --- |
| `GET /api/crews` | roster |
| `GET /api/crews/{name}` | one crew: binding, rules, briefing, private memory, activity, workers. `{name}` may also be a conductor root session id (`{root, workers}`) |
| `POST /api/crews` | add (201) or update (200) by `name`; `""` clears a field |
| `DELETE /api/crews/{name}` | remove from `config.toml` (memory store and thread are kept) |
| `POST /api/crews/{name}/pause`, `/resume` | pause stops the member's turn and workers and queues messages; resume runs what queued |
| `POST /api/crews/{name}/message` | `{text, mode?: queue\|steer, stream?}` |
| `POST /api/crews/conduct` | `{goal}` -> 202 `{session, conductor}`; the conductor runs in the background |
| `GET /api/crews/{name}/timeline` | lanes and hand-offs of a crew's thread or a conductor root session |

Create/update fields: `name` (required), `description`, `triggers`, `agent` (template), `model`, `backend` (`bedrock`\|`claude`), `workspace`, `memory_store`, `display_name`, `session_color` (`#rrggbb`), `show_sessions_in_list`.

```
$ curl -s -H "Authorization: Bearer $T" localhost:7878/api/crews
{"conductor":"dev-team-conductor","crews":[{"agent":"dev-team","approval":"ask","backend":"bedrock","default":false,
  "description":"writes code","display_name":null,"last_activity":"2026-12-07T21:11:57.234965+00:00",
  "memory_store":"coder","model":"haiku","name":"coder","paused":false,"queue_depth":0,"running":false,
  "session_color":null,"thread_session":"346953af589e","triggers":"code,python,script","workspace":null}, ...],
 "default_agent":null,"warnings":[]}

$ curl -s -X POST -H "Authorization: Bearer $T" -d '{"text":"Reply with just the word pong."}' localhost:7878/api/crews/coder/message
{"session":"346953af589e","text":"pong","usage":{"cache_read_tokens":0,"cache_write_tokens":20105,"input_tokens":3,"output_tokens":5,...}}

$ curl -s -X POST ... -d '{"name":"writer","description":"writes docs","model":"haiku"}' localhost:7878/api/crews
{"changed":["created"],"created":true,"name":"writer","ok":true}

$ curl -s -X POST ... localhost:7878/api/crews/writer/pause
{"cancelled":0,"ok":true,"paused":true}
$ curl -s -X POST ... -d '{"text":"hello"}' localhost:7878/api/crews/writer/message          # 202
{"paused":true,"queued":true,"result":"member is paused: queued at position 0 until `crew resume writer`","session":"553747ab0425"}
$ curl -s -X POST ... localhost:7878/api/crews/writer/resume
{"ok":true,"paused":false,"started_queued":true,"was_paused":true}

$ curl -s -X POST ... -d '{"goal":"Just say done, nothing else."}' localhost:7878/api/crews/conduct   # 202
{"conductor":"dev-team-conductor","goal":"Just say done, nothing else.","ok":true,"session":"e5be31f4c7d5"}
$ curl -s ... localhost:7878/api/crews/e5be31f4c7d5/timeline
{"events":[],"goal":null,"items":[],"root":"e5be31f4c7d5","round":0,"workers":[]}
```

A busy member (running a turn, or paused) takes the message queued (`mode: queue`) or steered into the running turn (`mode: steer`) and the reply is `202 {session, queued, result}`; an idle member runs a turn and answers `200 {session, text, usage}`.

Timeline `events[]`: `{ts, kind: lane_open|lane_activity|handoff, text, session?, item?, action?, actor?, data?}`; `workers[]`: `{id, depth, agent, title, state: working|idle|closed, created, updated, messages, item}`.

## Channels

`GET /api/channels` -> `{channels:[summary], settings:{max_channels,max_channel_agents,max_exchanges}, presets:[{name,members,orchestrator,tasks}]}`; a summary is `{id, topic, cwd, created, orchestrator, max_exchanges, members:[{id,agent,role,task,orchestrator,listen,state,session_id}], message_count, last_message_at}`.

`POST /api/channels` `{topic, members:[{id, agent?, role?, task?, orchestrator?, listen?: all|mention|silent}] | preset, orchestrator?}` -> 201 `{id}` (409 `channel_limit_reached` when `channels.max_channels` is hit; raise it with `PUT /api/config`).

`GET /api/channels/{id}[?since=<message id>&limit=N]` -> summary plus `messages[]` (`{id, sender, kind: human|agent|system, text, mentions, reply_to, thread_id, ts}`), `busy` (members working) and `exchange_counts`. Poll it, or follow `channel_message` on `/api/events`.

`POST /api/channels/{id}/messages` `{text, reply_to?, sender?}` -> 202 `{message}`; members start on the first post and answer asynchronously. `DELETE /api/channels/{id}` closes it (members cancelled, record deleted).

```
$ curl -s -X POST ... -d '{"topic":"Plan the release","preset":"dev-review"}' localhost:7878/api/channels
{"id":"ch-d9d01f53","ok":true}
$ curl -s -X POST ... -d '{"text":"@lead just say hi"}' localhost:7878/api/channels/ch-d9d01f53/messages
{"message":{"id":"m-c2630f8a","kind":"human","mentions":["lead"],"reply_to":null,"sender":"human","text":"@lead just say hi","thread_id":null,"ts":"2026-12-07T21:18:18.141567Z"},"ok":true}
```

## Work

`GET /api/tasks[?state=&source=queue|run&limit=]` -> `{tasks:[...], counts:{state:n}}`, newest first, merging the durable task queue (`source: "queue"`, ids `tq-...`, run by the gateway worker) and multi-step task runs (`source: "run"`, ids `task-...`).

`GET /api/tasks/{id}` -> a queue row plus `record`, `events[]`, `result`; or a run row plus `state_detail` (spec, steps, git) and `pending_approvals[]`.

`POST /api/tasks`: queue `{prompt, agent?, cwd?, model?, run_at?, max_attempts?, idempotency_key?, idempotent?}` -> 201; run `{mode:"run", goal, agent?, title?, validate?}` -> 202 `{id}` (a step needing approval waits for `POST /api/tasks/{id}/approval {step, approve}`). `POST /api/tasks/{id}/cancel` cancels either (409 when already finished).

```
$ curl -s -X POST ... -d '{"prompt":"Reply with just OK","agent":"dev-team","model":"haiku"}' localhost:7878/api/tasks
{"id":"tq-3f65d9c036","ok":true,"source":"queue","task":{"agent":"dev-team","attempts":0,"id":"tq-3f65d9c036","kind":"agent","lane":"system","max_attempts":3,"source":"queue","state":"queued","title":"Reply with just OK",...}}
$ curl -s ... localhost:7878/api/tasks        # a few seconds later
{"counts":{"done":1},"tasks":[{"agent":"dev-team","attempts":1,"has_result":true,"id":"tq-3f65d9c036","source":"queue","state":"done","title":"Reply with just OK",...}]}
```

`GET /api/workflows` -> `{workflows:[{name, source: builtin|user|project, description, args:{name:{required,default,description}}, phases[], steps, valid}]}`. `POST /api/workflows/{name}/run` `{args?, budget?, timeout?}` -> 202 `{run_id}` (400 `invalid_args` for missing/unknown args). `GET /api/workflows/runs[?limit=]` -> `{runs:[{run_id,name,status: running|finished|failed|cancelled,started,finished,error,args}]}`; `GET /api/workflows/runs/{id}` adds `result`, `phases`, `calls[]` and the last 500 `events[]`; `POST /api/workflows/runs/{id}/cancel` stops a run this gateway started.

```
$ curl -s -X POST ... -d '{"args":{"who":"Ada"}}' localhost:7878/api/workflows/hello-haiku/run
{"name":"hello-haiku","ok":true,"run_id":"20261207211903-2aa196"}
$ curl -s ... localhost:7878/api/workflows/runs
{"runs":[{"args":{"who":"Ada"},"error":null,"finished":"2026-12-07T21:19:05Z","name":"hello-haiku","run_id":"20261207211903-2aa196","started":"2026-12-07T21:19:03Z","status":"finished"}]}
$ curl -s -X POST ... -d '{}' localhost:7878/api/workflows/ci-red-triage/run
{"code":"invalid_args","error":{"code":"invalid_args","message":"missing required argument `pr`"}}
```

## System

* `GET /api/models` -> `{default, configured, backend, region, models:[{key, display, base_id, aliases, window, max_output, effort, caching, pricing:{input,output,cache_read,cache_write}, default, window_1m, global_profile, resolved_id}]}` (USD per million tokens; `<home>/models.json` overlays the builtins).
* `GET /api/skills` -> `{skills:[{name, description, source: builtin|auto|user|project, editable, path}]}`; `GET /api/skills/{name}` adds `content`; `PUT /api/skills/{name}` `{content}` creates or replaces `<home>/skills/<name>/SKILL.md` (201/200, `overrides` names the source it shadows). Names are `[a-z0-9_-]{1,64}`; content is at most 128 KiB.
* `GET /api/mcp/servers` -> `{servers:[{name, origin, transport, target, disabled, approved, failures, quarantined, probed_at, last_status, tools, hint}], warnings}`. `POST /api/mcp/servers` `{name, url, headers?}` or `{name, command, args?, env?}` (command: master token only; `force` replaces) writes `<home>/mcp.json`; `DELETE /api/mcp/servers/{name}`; `POST /api/mcp/servers/{name}/enabled {enabled, tool?}`; `POST /api/mcp/servers/{name}/probe` -> `{name, status: ok|error|timeout|needs_auth|refused|disabled|unapproved, tools?, error?, hint?}`. Servers defined in `config.toml` change on disk but stay loaded until the gateway restarts.
* `GET /api/doctor[?online=1]` -> `{rows:[{level: ok|warn|fail, name, detail, fix}], summary:{ok,warn,fail}, backend, online}`; the default skips network reachability and STS checks.
* `GET /api/logs?lines=200&level=warn&source=gateway|audit` -> `{source, path, exists, lines[]}` (redacted tail of `gateway.log` or the tool audit log).
* `GET /api/audit?limit=100[&since=2h&until=&operation=&outcome=&source=&caller=][&verify=1]` -> `{enabled, events[] (newest first), scanned, capped, verify?:{integrity: ok|compromised|unverifiable, entries, segments, tampered, problems, dropped_events}}`.
* `GET /api/config/registry` -> `{keys:[{key, type: string|integer|float|boolean|list|object, default, value, origin: default|ambient-env|user|local|project|env|cli, bounds?:{min,max,zero_ok,range}, enum?, sensitive, owner_only}], warnings, files:{user,local,project}, restart_required}`; credential-looking keys show `"********"`; `mcp_servers.*`, `crews.*` and `connections.*` are hidden (they have their own routes). `PUT /api/config` `{key, value, local?: bool}` writes `config.toml` (or `config.local.toml`), validating type and numeric bounds exactly like `dev-team config set`; `value: null` removes the key. The response carries the effective `value` and `origin`; the running gateway reads its config at start (`restart_required`).

```
$ curl -s -X PUT ... -d '{"key":"max_iterations","value":99999}' localhost:7878/api/config
{"code":"invalid_value","error":{"code":"invalid_value","message":"refusing to set max_iterations = 99999: `max_iterations` = 99999 is out of range; allowed 1..=1000"}}
$ curl -s -X PUT ... -d '{"key":"max_iterations","value":55}' localhost:7878/api/config
{"key":"max_iterations","layer":"user","ok":true,"origin":"user","restart_required":true,"value":55}

$ curl -s -X PUT ... -d '{"content":"---\nname: demo-skill\ndescription: Demo skill from the API\n---\n# Demo"}' localhost:7878/api/skills/demo-skill
{"created":true,"name":"demo-skill","ok":true,"overrides":null}
$ curl -s -X POST ... -d '{"name":"echo-http","url":"http://127.0.0.1:9/mcp"}' localhost:7878/api/mcp/servers
{"added":["echo-http"],"ok":true}
$ curl -s ... "localhost:7878/api/doctor" | jq .summary
{"fail":0,"ok":17,"warn":2}
```
