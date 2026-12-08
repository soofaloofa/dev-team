# The loop: one simple Freehand-like design

dev-team has one agent loop (`BedrockBackend::run_turn`), with no mode flags. It follows the
ideas of Microsoft's Freehand: a short descriptive prompt, a small tool set, a per-turn meter, and
a model that manages its own context by editing a transcript file. The benchmark gating of the
original plan was waived by the user.

## What the loop is

- **Static system prompt.** A short description of the tools, the meter and how to finish.
  Per-turn material (recalled memories, lessons, hook context) rides in a `<context>` block at the
  start of the user message, so the system block and the history prefix stay byte-stable and cache.
- **Small tool set.** Advertised: `bash`, `read_file`, `write_file`, `edit_file`, `grep`, `glob`,
  `list_dir`, `spawn_run` (trimmed) and `tool_search`. Every other tool is deferred by name behind
  `tool_search`, grouped in packs (`pack_of` in `src/tool_search.rs`). Loads are sticky per session.
  `agent.tools_extra` (or `tools_extra` on an agent) keeps packs or tools advertised. Blocked tools
  are removed before deferral, so isolation is unchanged.
- **Bash.** `timeout_s` set by the model, process-group kill, output spilled to a 0600 file,
  head and tail truncation, `[exit N, 1.2s]` trailer. Detaching is `nohup CMD > LOG 2>&1 &`.
- **Parallel read-only tools.** A batch made only of `read_file`, `grep`, `glob` and `list_dir`
  runs concurrently; results keep call order.
- **Meter.** Each tool-result message ends with a `[meter]` line (iteration, context use and cached
  share, tokens, cost against `max_cost_usd`, elapsed). It is a `Block::Harness`, never user text.
- **Budgets.** `max_iterations`, `max_cost_usd` (a stop reason `max_cost`), and automatic
  continuation of a reply cut off by `max_tokens` (at most 3 in a row).
- **Every tool call still goes through `ToolHost::execute`** (gate, approver, audit, sanitizer).

## Context management

Keeping the context small is the model's job. The loop writes the history to
`<home>/scratch/ctx/<session>/context.json` after every iteration and reloads it when the model
edited it (`src/ctxfile.rs`):

- Bodies over 4000 chars are written as a stub naming a side file in `bodies/`; an untouched stub
  is restored to the full text on reload. Text is redacted as the session store does. Body files
  that are no longer named are removed on save; the whole directory is swept after a day.
- A valid edit (roles alternate after merging same-role neighbours, each `tool_use` has its
  `tool_result` first in the next message, last message from the user) is adopted, keeping what the
  loop added since the last save, and persisted with `replace_history`. An invalid edit is ignored
  with a `[harness]` note.
- The harness never follows symlinks for the file, its directory or `bodies/`.
- A Bedrock 400 that is not a context overflow, while an edit is pending, reverts to the last
  accepted context.
- Access goes through the normal file-tool gate: the session's own directory only, never in
  readonly mode. The model can rewrite its own history; that is inherent, and every call still
  passes the gate.

The only automatic step is a reactive fallback in the engine: on a context overflow it compacts
once and retries. When the history has no plain user message to cut at (one long agentic turn), it
instead elides old tool-result bodies, keeping every pair, and retries. A second overflow fails the
turn.

## Decisions

- One loop, no flags. Deleted rather than deprecated: `src/prune.rs` and the keys `static_system`,
  `tools`, `tool_search`, `tool_search_threshold`, `parallel_tools`, `meter`, `prune_at_pct`,
  `compact_at_pct`, `keep_recent_results`, `reserve_tokens`, `compaction_threshold`.
- Rejected: a bash-only tool set (breaks path gating), `bash -lc`, routing crew tools through the
  CLI, a job manager, a second loop.
