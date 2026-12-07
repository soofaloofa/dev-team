# Security and governance reference

## Governance surfaces

`governance::surface_for` picks the surface of a turn. Depth > 0 is always `subagent`. Otherwise
the innermost `governance::with_surface(name, fut)` wins, falling back to `$DEV_TEAM_SURFACE`
and then `cli`. Unattended entry points set it: `cron`, `heartbeat`, `taskq`, `monitor`,
`workflow`, `task` (task runner), `http` (gateway), `slack` / `telegram` / `webhook` (each also
consults a `messaging` binding). Bind a profile in `policy.toml`:

```toml
[bindings]
cron = "unattended"
messaging = "chat-readonly"
"task:reviewer" = "readonly-reviewer"
```

`dev-team governance show` lists the known surfaces (`surfaces`).

## Policy keys added

All compose by narrowing only (deny = union, allow = intersection, ordinal = strictest).

| Key | Meaning |
| --- | --- |
| `[network] allow_hosts / deny_hosts` | host globs; deny wins; enforced at the browser URL gate, knowledge URL ingest, MCP HTTP transport and connection discovery |
| `[filesystem.read]`, `[filesystem.write]` | `allow` / `deny` path rulesets per direction |
| `[cron] enabled`, `[cron.commands] allow/deny` | who may create scheduled work and which shell commands it may carry (cron add, task queue accept, heartbeat add) |
| `[browser] enabled`, `[computer_use] enabled` | disable those tool families |
| `[approval] allowed = [...]`, `auto_grant_max_secs` | permitted modes; ceiling on an auto-approve window |

Verbs: `governance explain <scope> <item> [--json] [--batch FILE|-]`, `governance validate`,
`governance rules [--json]`, `governance check ... --json`, `governance yolo 6h|off`.

## Deny rules

`governance rules` lists the named built-in deny rules. A refusal reads
`[rule:<id>] reason (instead: sanctioned path)` and the SEL row carries `metadata.rule_id`.
`[deny_rules] disabled = ["id", ...]` (or `"all"`) in config.toml turns off waivable rules; the
`self.*`, `ssh.loopback` and `exfil.env_pipe` rules cannot be disabled or waived. In an
interactive session a refusal by a waivable rule offers a card: waive once, waive for the
session, or keep the refusal. A waiver writes a `deny_override` SEL row first and fails closed
if that write fails.

## Credentials

Agent-spawned children (bash, MCP stdio servers, cron and task commands) never inherit
`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_SECURITY_TOKEN`,
`AWS_BEARER_TOKEN_BEDROCK` or `AWS_SECRET*` / `AWS_SESSION*`, whatever the sandbox tier. Opt a
variable back in with `pass_env = ["NAME"]` in config.toml or `DEV_TEAM_PASS_ENV=NAME`. Names
(never values) are noted once on stderr. The default sandbox tier is `standard` when the host
has `sandbox-exec` or `bwrap`.

`dev-team secrets set|list|rm|import|authorize` manages a vault (OS keychain, 0600 file
fallback). `secret://NAME` in MCP server `env` / `headers` is resolved at spawn. The
`call_api_with_secret` tool sends a secret only to the https origin bound with
`secrets authorize NAME ORIGIN`; the binding file is HMAC-signed.

## Approvals

Prompt answers for bash: `y` once, `e` exact command, `p` command pattern (program + first
subcommand), `r` read-only commands, `s` everything for the session; MCP tools also offer `a`
(persisted in `approvals.json`). Grants are keyed by the real argv and never override a deny.
`governance yolo 6h` opens an auto-approve window persisted across restarts (capped by
`approval.auto_grant_max_secs`). Tool inputs are validated against the tool's schema (unknown
fields, types, ranges, lengths) and cleaned of zero-width/bidi/control characters; tool output is
capped at 1 MiB.

## `[hooks]` in config.toml

`auto_approve_tools`, `auto_deny_tools`, `confirm_tools` (patterns `exact`, `prefix*`, `*suffix`,
`*contains*`, case-insensitive; deny > confirm > approve, a gate deny is never softened) and the
message tables `auto_replies` (direct reply, no model call) > `transforms` (prefix) >
`context_rules` (keywords `a|b` to injected context). `hooks.json` hooks also fire
`SessionStart`, `SessionEnd`, `FileCreated` and `FileDeleted`.

## Security event log

`dev-team audit tail|events` (`-n`, `--since/--until` as `30m`, `2h`, `7d` or ISO,
`--operation --outcome --source --caller`, `--format text|jsonl|csv`, `--out FILE` writing a new
0600 file plus `FILE.manifest.json`); `audit verify [--json]` reports `integrity`
`ok|compromised|unverifiable`, `tampered` and this process's `dropped_events`.

Outcome vocabulary: `invoked`, `approved`, `rejected`, `denied`, `completed`, `failed`. Older
rows use `allow` / `deny`; filters accept either spelling (`--outcome denied` matches `deny`).

Event types: `tool_invocation` (gate decision), `tool_completion` (completed/failed, with
`metadata.code`), `deny_event` (named rule), `deny_override`, `governance_decision`,
`mcp_auto_approve_withheld`, `workflow` (`workflow.run_started`, `workflow.agent_call`,
`workflow.run_finished`; argument key names only, 16-hex hashes), `sel_rotation`, `sel_prune`.
Rows carry `caller_identity` (session), `agent`, `request_id` and `downstream_service` where known.

Retention: closed segments are pruned by count (`[sel] keep`, raise-only, 7..64) and age; the
daily maintenance task also drops live-log records older than 365 days, re-signing the chain,
and removes stale `.sel_prune_*.tmp` files.
