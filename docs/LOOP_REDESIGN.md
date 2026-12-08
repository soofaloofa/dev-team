# Judgment and synthesized design: Freehand ideas in dev-team's loop

> **Status: shipped as one loop, no switches.** The user waived the benchmark gating and asked
> for a single simple Freehand-like loop. What is in the code: the static system prompt with a
> per-turn `<context>` block, the lean tool set behind `tool_search` (`tools_extra` packs for
> crew and channel agents), parallel read-only tools, the `[meter]` line, bash v2 and
> `max_cost_usd`. The flags `static_system`, `tools`, `tool_search`, `tool_search_threshold`,
> `parallel_tools`, `meter`, `prune_at_pct`, `compact_at_pct`, `keep_recent_results`,
> `reserve_tokens` and `compaction_threshold`, and `src/prune.rs`, are gone. Context management
> is the model's job; the only automatic step is a reactive fallback (on a context-overflow error
> the engine compacts once and retries). The model-editable context file (phase 8, `src/ctxfile.rs`) is
> always on: no flag, edits need only the normal file-tool gate (denied in readonly mode). The tables below are the original plan, kept for history.


## 1. Scores (1 to 5, higher is better)

| Criterion | minimal-mode | replace-simplify | hybrid-measured |
|---|---|---|---|
| Performance win | 4 | 5 | 4 |
| Simplicity / maintainability | 2 | 4 (end state), 2 (path) | 2 |
| Safety (gate, readonly, unattended) | 4 | 3 | 4 |
| Regression risk | 4 | 2 | 5 |
| Effort (5 = cheap) | 3 | 1 | 3 |

**minimal-mode**
- It gets most of the wins (small tool set, stable prefix, meter, budget checks).
- It adds a second loop (`freehand.rs`) beside the classic one, so there are two loops and two profiles to keep in sync. That works against "keep it simple".
- `one_round` / `run_tool_calls` extraction is good and is kept.
- Its measurement plan (A/B on cost, cache share and pass rate) is good and is kept.

**replace-simplify**
- It has the best end state and the best idea of one loop.
- It does too much at once and the risk concentrates in a single flip:
  - It removes the 117 crew tools from the advertised set and routes them through the `dev-team` CLI via bash. That moves them from `ToolHost`/Gate to the weaker bash classifier.
  - It deletes per-query memory injection and the compaction trigger in the same step.
  - It adds a shell-env scrub, which is a separate security change.
- Keep: the stable prompt, in-loop token-based management, and `max_cost` as a stop reason.
- Reject: the CLI-instead-of-tools route, the big-bang flip, and the env scrub in this work.

**hybrid-measured**
- It has the best safety posture and rollout discipline.
- Five independent flags create a combinatorial test matrix and a config surface that will not get cleaned up.
- Detached-job management (`detach`, reaping, `keep`) adds a new leak and attack surface. Freehand's `nohup CMD > LOG 2>&1 &` pattern covers the need with no manager.
- Its sticky-load tool-order stability, its caution about Bedrock's cache minimum, and its rule of deleting each legacy path after the flip are all kept.

**Rejected outright**
- A bash-only tool set. It breaks path gating and the readonly fast path.
- `bash -lc`. A login shell adds startup latency and profile output for no gain, so keep `-c`.
- A second loop.
- Making the model-editable transcript foundational. Its payoff needs model-driven pruning and it adds a model-writable history channel. It is deferred to an optional last phase (see decision 3).

## 2. Principles of the synthesis

1. **One loop.** Refactor the existing `BedrockBackend::run_turn` into `one_round` and `run_tool_calls`. Add per-iteration checks. There is no second profile.
2. **Every tool call still goes through `ToolHost::execute`.** Gate, Approver, audit and `sanitize_output` are untouched. `Gate::check` and `check_bash` are not modified beyond two narrow deny and allow rules.
3. **Order by win divided by risk, and measure first.**
   - Cache-stable prefix and tool order come first, then bash, then lean tools, then in-loop context management.
   - Verify the premise that the cache is being missed today before building on it.
4. **Few flags, each with a removal date.** Temporary flags are deleted in the final phase. Permanent knobs are budgets and thresholds only.
5. **Freehand's ideas adopted:**
   - a stable descriptive prompt
   - a small tool set
   - a model-visible one-line meter
   - loop-top budget checks
   - a bash tool with a model-set timeout, killpg, file-spilled output, head and tail truncation, and an exit trailer
   - the max_tokens continuation
   - treating every failure as a result string
6. **Ideas deliberately not adopted now:** the editable `transcript.json`, a job manager, login shell, env scrub, and replacing structured tools with bash.

## 3. Config keys

All keys are in `[agent]`, with the existing env/agent/crew override resolution (session pin, crew, agent, `[agent]`).

| Key | Default | Notes |
|---|---|---|
| `max_iterations` | 40 | existing |
| `max_cost_usd` | 0 (off) | new. Ignored with a one-time Notice when the model price is unknown |
| `meter` | true | new |
| `bash_timeout_s` | 120 | new key, same as today |
| `bash_max_timeout_s` | 600 | new key, same as today. A model `timeout_s` outside 1..max returns an error string and nothing runs |
| `tool_output_max_chars` | 30000 | new key, same as today |
| `static_system` | false (as shipped; flip after the bench) | temporary, deleted in phase 7 |
| `tools` | "full", then "lean" after the bench | temporary profile. Agents and crews may set `tools_extra = [packs or names]` |
| `parallel_tools` | true | read-only tools only |
| `prune_at_pct` | 0.35 | 0 = off. Starts near today's effective size so there is no cost regression. Tune upward from the bench |
| `compact_at_pct` | 0.60 | replaces `compaction_threshold`. Also capped by `window - reserve_tokens` |
| `reserve_tokens` | 16384 | |
| `keep_recent_results` | 6 | |
| `compaction_threshold` (chars) | honored until phase 7 | then ignored with a warning |

## 4. Implementation plan

Every phase ends with `cargo fmt --check`, `cargo clippy -- -D warnings` and `cargo test` green. Each phase is independently shippable and revertable.

### Phase 0. Baseline and test scaffolding (no behavior change)

**Files**
- `src/usage.rs`:
  - Extract `price(&Usage, model) -> Option<f64>` from `TurnAcct`, and have `TurnAcct` call it.
  - Ensure `UsageRecord` stores `cache_read` and `cache_write`.
- The usage CLI report shows cached share of input.
- `tests/e2e.rs`:
  - Extend the fake Bedrock `TcpListener` with an optional scripted reply queue (`FAKE_BEDROCK_SCRIPT=<file.json>`, a list of `{stopReason, content, usage}`).
  - The server falls back to the single `REPLY` when no script is set.
  - It logs request bodies exactly as today.
- `scripts/bench_loop.sh`:
  - Runs about 12 fixed tasks against a fixture repo: fix a failing test, grep and answer, a 5-turn chat, a long-output command, a multi-file refactor, a readonly question and a cron job.
  - It takes `DEV_TEAM_*` overrides and reads `UsageRecord`.
  - It reports input, cached share, output, cost, iterations, wall time and pass.
  - The pass check is a per-task command. It is a script, not a new CLI subcommand.

**Acceptance**
- The unit test for `price` matches the old `TurnAcct` numbers on a fixed `Usage`.
- A new e2e (scripted `tool_use` bash `echo hi`, then `end_turn`) passes on the current code. It asserts that the second request contains the `toolResult`.
- Record the baseline from a real run:
  - Cache-read share on turn 2 and later of a 3-turn chat. This confirms or refutes "per-query system defeats the cache".
  - Fixed overhead per request.

### Phase 1. Loop refactor and loop-top budget checks

**Files**
- `src/backend/bedrock.rs`:
  - Extract `fn one_round(...) -> Round { calls, text, usage, stop }` and `fn run_tool_calls(calls, host, ctl) -> Vec<ToolResultBlock>` (sequential for now).
  - `run_turn` becomes the loop: stop checks (cancel, `max_iterations`, `max_cost_usd`), steer drain, one round, account, tools.
  - Per-iteration `Event::Context`. `Event::Stats` stays once per turn.
  - Handle `max_tokens`:
    - Drop any partial `toolUse` block.
    - Append `[harness] the model response was cut off`, loop, and allow at most 3 in a row.
- Stop reason: as shipped, `max_cost` is the free string `"max_cost"` in `TurnResult.stop_reason`, not a `StopReason` enum variant, so no exhaustive match changed. Callers treat any reason outside `end_turn`, `stop_sequence` and `tool_use` as abnormal (`cron.rs` `ended_abnormally` lists `max_cost` in its doc comment). Adding the enum is deferred to phase 7.
- `src/config.rs`: add `max_cost_usd` (typed, in `AgentCfg`, with every other new `[agent]` key, so env, project and `config.local.toml` layers apply). The cap and `max_iterations` carry across the engine's retries of one turn (context overflow, refusal, empty response) through `TurnControl::spent_usage` and `spent_iterations`.

**Acceptance**
- All existing `bedrock.rs` loop tests pass unchanged.
- New unit tests:
  - Loop stops at `max_cost_usd` with `MaxCost` and a priced model.
  - `max_cost_usd` is a no-op plus one Notice when the model is unpriced.
  - `max_tokens` continues up to 3 times and then stops.
  - A cancel mid-tool leaves no dangling `toolUse`.
  - The `ToolStart` and `ToolEnd` ids pair.
- An httpgw SSE test confirms `max_cost` renders as text.

### Phase 2. Cache-stable system prompt and stable tools order

**Files**
- `src/context.rs`: split `build_system_with` into:
  - `build_system_static`: agent prompt, environment block (date only, no clock), AGENTS.md clipped as today, steering if session-stable, and a skills index with names and one-line descriptions plus the skills base dir once, not per-skill paths.
  - `build_turn_context`: recalled memories, lessons, hook context and the first-turn memory block, returned as a `<context>` text block.
- `src/engine.rs` (`run_turn_inner`):
  - Prepend the `<context>` block to the new user message before it is persisted, so history never changes afterward.
  - Cap the block with a `context_block_max_chars` constant.
  - Dedupe against memory and lesson ids already present in this session's history, by scanning for them.
  - Gate it with `static_system`.
- `src/backend/bedrock.rs` (`build_request_with`): sort advertised tools deterministically, with builtins first and then by name. Unstable HashMap order silently kills the cache.
- Cache point positions are unchanged (tools, system, last message block), so `tests/fixtures/bedrock_runtime_shapes.json` is unchanged.

**Acceptance**
- Unit: the system block is byte-identical across two user turns with different recalled memories.
- Unit: the `tools` array is identical across two builds.
- e2e on the scripted server: two chat turns give identical `system`, and the memory text appears in the user message.
- Update the existing e2e tests that assert memory or lessons in the system prompt to look in the user message.
- Hold the flag default `true` only if the phase 0 baseline shows the cache miss. If it does not, ship the tools-order fix only, and leave `static_system` default false.

### Phase 3. Bash tool v2

**Files**
- `src/tools/builtin.rs` `bash()`:
  - Schema is `{command (required), timeout_s?: int, description?: string}`.
  - `timeout_s` is parsed via `int(float())`. A value outside 1..`bash_max_timeout_s` returns an error string and does not run.
  - Keep `bash -c`, with the existing `sandbox::scoped` when the gate has a sandbox. Spawn with `process_group(0)` and stdin from `/dev/null`.
  - stdout and stderr go to one spill file, `<home>/scratch/out/<session>/<epoch_ms>-<callid>.txt`. Create it through `filemode::create_private` (0600) and pass it as the child's stdout and stderr. The first line is `$ cmd`.
  - The timeout or cancel does `killpg(SIGKILL)`. A spill file over `bash_spill_max_mb` (a constant, 512) also kills.
  - Waiting on the shell process rather than pipe EOF means a backgrounded `nohup CMD > LOG 2>&1 &` no longer hangs the tool call.
  - Read the first 2 MB and the last 2 MB when the file is over 4 MB.
  - Middle-truncate to `tool_output_max_chars` with the marker `...[N chars truncated; full output: PATH]...`.
  - The result ends with `[exit N, 1.2s]` or `[killed after Ns timeout]`.
  - All failures are result strings.
  - The tool description teaches detaching with nohup and reading the log later. It is not a job manager.
  - `sanitize_output` runs on the truncated text, as today. It also runs when the model reads a spill back through `read_file` or `grep`, so redaction holds. The file itself is raw at rest, 0600.
- Unattended runs (cron, task runner): at turn end, `killpg` any process group the turn's bash calls left running. Interactive sessions keep detached work.
- `src/tools/gate.rs` `check_path`: allow reads only of the current session's `scratch/out/<session>/`. It is not granted for other sessions' dirs, and the sensitive-home deny is otherwise unchanged.
- `src/tools/denyrules.rs`: deny invoking the `dev-team` binary or reading its home from bash in member and channel sessions (when `DEV_TEAM_BLOCKED_TOOLS` is set). This closes a bypass of the name-based tool blocklists that already exists and gets worse as bash becomes central.
- Spill sweep: extend `sweep_home` to delete `scratch/out` files older than 1 day. The rest of `scratch/` stays exempt.

**Acceptance**
- Existing bash tests are green: exit code, timeout with background grandchild, truncation.
- New tests:
  - `timeout_s` 0 and 100000 do not run and return an error.
  - Head and tail truncation marker contains an existing 0600 file.
  - A backgrounded `nohup` job returns immediately and its log keeps growing.
  - The group is killed at timeout, including a foreground grandchild.
  - A cancel kills the group.
  - The unattended reap test passes.
  - A gate test shows readonly still denies redirects.
  - A gate test shows a member session cannot run `dev-team ...`.
  - A gate test shows the own-spill read is allowed and another session's is denied.
  - Trust `Exact` and `Pattern` grants still match the untouched command string.
  - Headless Ask is denied with "Not approved", and the loop continues.

### Phase 4. Parallel read-only tools

**Files**
- `src/backend/bedrock.rs` `run_tool_calls`:
  - If `parallel_tools` and every call in the batch is one of `read_file`, `grep`, `glob` or `list_dir`, execute them concurrently.
  - Otherwise run the batch sequentially, as today.
  - Emit `ToolStart` in call order, join, then emit `ToolEnd` in call order. `toolResult` blocks are in `toolUse` order.
- `src/tools/builtin.rs` `LocalTools::gated`: serialize Approver prompts with one mutex so concurrent calls never interleave prompts.
- Keep `ctl.guard` per call.

**Acceptance**
- A scripted response with 3 reads gives results in order, and one cancel stops all three.
- A batch with a write runs sequentially.
- A prompt for an out-of-workspace read blocks only that call's approval.
- The wall time of the 3-read test is about the slowest call, not the sum.

### Phase 5. Lean tool set through deferral

**Files**
- `src/tool_search.rs`:
  - Generalize `Deferral` from `mcp__*` to any tool names or packs.
  - Put a single static index into the system note (all deferred tools by pack: names only) so the system block does not change when a tool is loaded.
  - Loaded tools are sticky for the session. Persist the loaded list sorted in session meta, and append them to the end of the tools array, so loading causes one cache miss and then stability.
- `src/engine.rs`:
  - With `tools = "lean"`, advertise the 7 builtins, `tool_search` and `spawn_run` (trimmed spec), plus any `tools_extra` packs.
  - Everything else is deferred. Apply this after `crews::is_blocked` and `Gate::with_blocked_tools`, so isolation is unchanged.
  - Crew and channel agents declare the packs they need via `tools_extra`, so their behavior does not change.
  - The deferral threshold of 30 tools no longer gates it in lean mode.
- Define the packs: work, session, artifact, run, cron, monitor, workflow, memory, knowledge, notify and crew_log.

**Acceptance**
- The e2e `toolConfig` has at most about 10 tools in lean mode.
- A scripted `tool_search` then loads one tool, and the next request contains it.
- A tool called while still deferred is rejected with "call tool_search first".
- The tools array is stable across later turns.
- The existing `lazy_tools_load_through_tool_search` test passes.
- A blocked tool is never advertised or loadable for a member session.

### Phase 6. Token-aware context management, meter and prompt

**Files**
- `src/usage.rs`: `meter_line(...)`. The format is `[meter] iter 7/40 | context 48.2k/200k (24%, cached 82%) | in 310k out 6.2k | $0.84/$2.00 | 3.2 min`.
  - Context is the real `inputTokens + cacheRead + cacheWrite` of the last response, or a chars/4 estimate marked `~` after a rewrite.
  - The cost segment is hidden when the model is unpriced. The cap shows only when set.
  - It is appended as the final text block of the tool-result user message, and only when the loop continues. It is never appended on `end_turn`, so message roles stay valid.
  - It is persisted, because dropping it later would change the cached prefix.
  - `[meter]` and `[harness]` blocks are a distinct `Block::Harness` variant set only by the loop (user and tool text that starts with those words is ordinary text), with one `is_harness_note(block)` helper. Compaction cut selection must require a user message with no `toolResult`, and rendering, summarization, consolidation and correction-to-lesson detection skip these blocks.
- `src/prune.rs` (small):
  - Stage 1: when the context exceeds `prune_at_pct` of the window, replace tool-result bodies older than the last `keep_recent_results` with a stub: tool name, original size, the spill path if any, and the first 120 chars. Drop old meter blocks at the same time.
  - Prune all old results in one batch, so the cache is invalidated once and then stable.
  - Stage 2: above `compact_at_pct` or `window - reserve_tokens`, call the existing `compact()` on messages before the current user message. If the current turn alone is too large, rely on stage 1 and the overflow ladder.
- `TurnResult` gains `replace_history: Option<Vec<Message>>`, set when pruning or compaction rewrote history. `src/engine.rs` persists it through the existing compact path. As shipped, the char-count pre-turn trigger (`compaction_threshold`, `engine.rs`) still runs as well, so both compaction paths are live. Deleting the char trigger is a known phase 7 item (see phase 7), not done in phase 6.
- The overflow ladder (shrink to 2,000 chars, compact) stays as the reactive fallback.
- `src/agents.rs`: rewrite the default prompt to about 10 descriptive lines (tools, meter, how to finish, where spills live, `tool_search`). Keep any rule that is a safety property.
- `max_cost_usd` appears in the meter when set.

**Acceptance**
- Unit tests:
  - Meter format with and without a price.
  - Cached share.
  - The `~` estimate after a rewrite.
  - Pruning leaves tool pairs intact and recent results untouched.
  - Pruning is idempotent and fires once per threshold crossing, not every iteration.
  - Stage 2 never cuts inside a tool pair or the current turn.
  - A meter text block cannot become a compaction cut point.
- e2e: the scripted run shows the second request carrying a `[meter]` block, and a long scripted session shows exactly one history rewrite.
- A `[meter]` block does not appear in `dev-team` session display or in lesson detection.
- Run the bench for P2 through P6 cumulatively.

### Phase 7. Flip defaults and delete legacy

Only after the bench criteria hold (decision 2).

- Flip `tools` to lean.
- Delete the `static_system` and `tools` flags and the classic prompt and tool-set code paths.
- Delete the char-based compaction trigger. Ignore `compaction_threshold` with a warning.
- Update README and docs. Document that an external sandbox is recommended for untrusted repos.
- Optional separate refactors, no behavior change:
  - Split `run_turn_inner`.
  - Collapse the Backend trait to the single concrete Bedrock implementation.

**Acceptance**
- Full suite is green with no flags.
- Grep shows no references to the removed flags.

### Phase 8 (optional, only if decision 3 says yes). Model-editable context file

- `src/ctxfile.rs`: `<home>/scratch/ctx/<session>/context.json` (0600, atomic write).
  - Hash and reload at the loop top and after tools.
  - Keep the tail of items added since the last save.
  - Validate roles, tool pairs and a user last message.
  - Revert to `last_good` when Bedrock returns a 400 while an edit is pending.
  - Add a `[harness]` note on every adoption, rejection and revert.
  - `last_good` is promoted only after an API success.
- Gate: the session's own `ctx/<session>/` is read and write only through `edit_file` and `write_file`. It is disabled in readonly mode and in unattended runs.
- Persist the adopted history through `replace_history`.
- Acceptance:
  - Hash unchanged is a no-op.
  - A mid-iteration edit keeps the tool result.
  - Invalid JSON and unpaired `toolUse` are ignored with a note.
  - A 400 after an edit restores `last_good`.
  - No effect in readonly mode.

## 5. Ship criteria (per bench, 12 tasks x 3 runs, real Bedrock)

- Pass rate is no lower than baseline. A loss of up to one task is accepted only if explained.
- Cost per task is down at least 20% for the full stack. `static_system` and `lean` each must not raise cost.
- Cache-read share is above 80% on turn 2 and later of multi-turn chats.
- Fixed overhead per request falls from about 12.7k tokens to about 3k or less.
- p50 wall time is not worse by more than 5%.
- Gate denials and approval prompts do not rise for equivalent tasks.

## 6. Key risks and mitigations

- **Cache premise unverified.** The per-query system cache miss is inferred from code. Phase 0 measures it before phase 2 is flipped.
- **Bedrock minimum cacheable prefix.** A lean prefix may fall under the minimum on turn 1. It only adds cost on that turn, and the bench verifies hits.
- **Tool load invalidates the cache once.** Sticky loads plus pack preloading for crews limit this.
- **Persisted context block grows history.** It is capped and deduped.
- **Meter in history confuses renderers and compaction.** The `is_harness_note` helper and the cut-point rule are explicit acceptance tests.
- **Spill files at rest.** They are 0600, scoped to the session, swept at 1 day, and sanitized on every read.
- **Crew isolation through bash.** The `dev-team` deny rule ships in phase 3, before lean tools make bash more central.

## 7. Decisions that need the user

1. **Lean tool set for crew and channel sessions.** Behavior-visible. They would see about 10 tools plus a deferred index instead of 113.
   - Recommended default: lean for all sessions, with crew and channel agents preloading their needed packs via `tools_extra` so nothing changes for them. Flip it only after the bench passes.
2. **Bench spend and flip thresholds.** The bench needs real Bedrock runs (about 36 task runs per variant, cumulative across 5 variants).
   - Recommended default: 12 tasks x 3 runs, the criteria in section 5, and the maintainer runs the bench manually before each phase flip.
3. **Freehand's model-editable transcript (phase 8).** This is the most distinctive Freehand idea, but it is the costliest. It adds a model-writable history channel and cache invalidation on every edit, and it is awkward in readonly and unattended modes.
   - Recommended default: skip for now. Phases 2 through 6 give the cost and size wins deterministically. Revisit only if the bench shows long sessions still degrading after pruning and compaction.