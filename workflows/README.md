# Declarative workflows

A workflow is a JSON graph of steps run by `dev-team workflow run <name|file.json>`. The three
KiroCrew examples are translated in `builtin/` (shipped in the binary): `review-changes` (pipeline +
nested fan-out + structured output), `exhaustive-bug-hunt` (loop-until-dry + budget early stop) and
`ticket-triage` (cross-run state, cron self-scheduling, notification inbox).

```
dev-team workflow list | show NAME | validate NAME|FILE | save FILE
dev-team workflow run NAME -a cr=CR-1 [--args-json '{}'] [--budget TOKENS] [--timeout SECS] [--yes] [--json] [-q]
dev-team workflow runs | status RUN | events RUN [--json] | resume RUN
```

Definitions load from `.dev-team/workflows/` (project), `~/.dev-team/workflows/defs/` (user), then builtin.
Runs are recorded under `~/.dev-team/workflows/runs/<id>/`: `run.json`, `events.jsonl` (the typed event
journal) and `calls.jsonl` (a checkpoint of every successful agent call; `resume` replays those and
re-runs what failed).

## Shape

```json
{ "name": "...", "description": "...", "phases": ["A", "B"],
  "args": {"cr": {"required": true}, "n": {"default": 2}},
  "consts": {"xs": [1, 2]},
  "schemas": {"findings": {"type": "object", "required": ["findings"]}},
  "limits": {"max_agents": 1000, "timeout_secs": 3600, "concurrency": 4,
             "max_loop_iterations": 1000, "step_timeout_secs": 1800, "budget_total": null},
  "steps": [ ... ], "result": <expr, used when no `return` fires> }
```

Steps (`kind`): `agent`, `set`, `foreach`, `parallel`, `loop`, `break`, `return`, `log`, `phase`,
`state_get`, `state_set`, `cron_ensure`, `notify`, `approve`. Any step may carry `id` (its result is
`steps.<id>`) and `when` (skip unless truthy; a skipped step leaves null).

* `agent`: `prompt`, `agent`, `label`, `schema` (name or inline), `session` (named shared session),
  `cwd`, `timeout_secs`, `retries` (schema re-asks, default 2), `on_error` (`null` default | `fail`).
  A failed call is `null`; a schema step that never validates is `null`.
* `foreach`: `over`, `as` (default `item`; `index` is also bound), `steps`, `yield`, `parallel`
  (default true), `limit`. Each item runs its own chain (no barrier between stages); the result is the
  list of per-item `yield`s in order.
* `parallel`: `branches: [{id?, steps}]`, result is the list of branch results.
* `loop`: `while` (checked before), `until` (checked after), `max_iterations` (default 20), `steps`;
  `iteration` is bound; `break` ends it; the result is `{iterations, stopped}`. `set` writes `vars.*`.

## Expressions

A string is a template: `"{{steps.review.findings}}"` keeps its type, `"CR={{args.cr}}"` interpolates.
Roots: `args`, `vars`, `steps`, `consts`, `budget` (`total`, `spent`, `remaining`; null when unbounded),
`now`, `run`, plus foreach / operator bindings. A path through null is null. An object with one `$` key
is an operator: `$len $not $and $or $eq $ne $gt $gte $lt $lte $in $contains $add $sub $mul $div
$concat $if $default $get $pluck $filter $map $any $all $flatten $compact $unique $join $merge $keys
$str $json $truthy $first $last $slice $append $substr $lower $ref`. Everything is statically linted
by `workflow validate` (unknown names, dangling `steps.<id>`, undeclared args, bad operators).

## Ceilings

Wall clock (60s..6h), agent calls per run, a token budget (estimated as characters / 4, charged per
live call; checked before each call), loop iterations, per-call timeout. A ceiling ends the run with
`run_failed` / `where: "ceiling"`. `run_started` is always the first event and exactly one terminal
event (`run_finished`, `run_failed`, `run_cancelled`) the last; `run_resumed` marks a resume.
