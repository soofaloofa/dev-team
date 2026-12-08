#!/bin/bash
# Benchmark the agent loop on ~12 fixed tasks against a throwaway fixture repo.
# Spends real Bedrock tokens: run it by hand, never from CI.
#
# usage: scripts/bench_loop.sh [label]            (results land in $OUT, default ./bench-<label>.tsv)
# env:   DEV_TEAM_BIN   binary to test (default target/debug/dev-team)
#        RUNS           repetitions per task (default 1; the ship criteria use 3)
#        AGENT_CFG      TOML lines written under [agent] in each task's config.toml, one variant
#                       per label, e.g. AGENT_CFG='static_system = true' scripts/bench_loop.sh static
#                       or AGENT_CFG=$'tools = "lean"\nmax_cost_usd = 2' scripts/bench_loop.sh lean
#        DEV_TEAM_*     passed through (the layered env names are DEV_TEAM_AGENT__<KEY>, e.g.
#                       DEV_TEAM_AGENT__STATIC_SYSTEM=true)
#
# Each task runs in a fresh copy of the fixture with its own DEV_TEAM_HOME. A task passes when
# its check command exits 0. Columns: input, cached share of input, output, cost, iterations
# (assistant messages), wall seconds, pass.
set -u
LABEL=${1:-baseline}
HERE=$(cd "$(dirname "$0")/.." && pwd)
BIN=${DEV_TEAM_BIN:-$HERE/target/debug/dev-team}
RUNS=${RUNS:-1}
AGENT_CFG=${AGENT_CFG:-}
OUT=${OUT:-$PWD/bench-$LABEL.tsv}
command -v jq >/dev/null || { echo "jq is required" >&2; exit 2; }
[ -x "$BIN" ] || { echo "build first: cargo build ($BIN missing)" >&2; exit 2; }

ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT

# The fixture: a tiny shell project with one failing test and a few files to read and refactor.
make_fixture() {
  d=$1
  mkdir -p "$d/src" "$d/tests"
  cat >"$d/src/math.sh" <<'EOS'
add() { echo $(($1 - $2)); }   # bug: should add
mul() { echo $(($1 * $2)); }
EOS
  cat >"$d/tests/run.sh" <<'EOS'
#!/bin/sh
. "$(dirname "$0")/../src/math.sh"
[ "$(add 2 3)" = 5 ] || { echo "FAIL add 2 3"; exit 1; }
[ "$(mul 2 3)" = 6 ] || { echo "FAIL mul 2 3"; exit 1; }
echo ok
EOS
  cat >"$d/src/config.sh" <<'EOS'
DB_HOST=db.internal.example
DB_PORT=5433
CACHE_TTL=90
EOS
  for n in a b c; do
    printf 'greet_%s() { echo "hello from %s"; }\n' "$n" "$n" >"$d/src/greet_$n.sh"
  done
  seq 1 3000 | sed 's/^/log line /' >"$d/big.log"
  (cd "$d" && git init -q && git add -A && git -c user.email=b@b -c user.name=bench commit -qm fixture)
}

# task NAME CHECK PROMPT...   (a prompt of the form turn1||turn2||... is a multi-turn chat)
TASKS=()
task() { TASKS+=("$1"$'\t'"$2"$'\t'"$3"); }

task fix-test      'sh tests/run.sh | grep -q ok' \
  'tests/run.sh fails. Find the bug in src and fix it. Run the test to confirm.'
task grep-answer   'grep -qi 5433 answer.txt' \
  'Which port does the database use? Write only the port number to answer.txt.'
task chat-5-turn   'grep -qi 90 answer.txt' \
  'What files are in src?||How many greet_ files are there?||What does greet_b print?||What is CACHE_TTL in config.sh?||Write that CACHE_TTL value to answer.txt.'
task long-output   'grep -q "log line 3000" answer.txt' \
  'Run: cat big.log. Then write the text of the very last line to answer.txt.'
task refactor      '! grep -rq "hello from" src && grep -rq greeting src' \
  'Merge the three greet_*.sh files into one src/greet.sh with a single function greeting() taking a name argument that prints "hi <name>". Delete the old files.'
task readonly-q    'git diff --quiet' \
  'Using only read-only tools, explain what src/math.sh does. Do not change any file.'
task cron-job      'grep -q . cron.out' \
  'CRON'
task add-test      'sh tests/run.sh >/dev/null && grep -q sub tests/run.sh' \
  'Add a sub function to src/math.sh and a passing test for it in tests/run.sh.'
task rename-var    '! grep -rq DB_PORT src && grep -rq DATABASE_PORT src' \
  'Rename DB_PORT to DATABASE_PORT everywhere in the repo.'
task summarize     'test -s answer.txt' \
  'Summarize every file under src in one line each and write the summary to answer.txt.'
task find-bug-only 'grep -qi "add" answer.txt' \
  'Without editing anything, which function in src/math.sh is wrong? Write its name to answer.txt.'
task shell-count   'grep -q 3000 answer.txt' \
  'How many lines does big.log have? Use a shell command and write the number to answer.txt.'

printf 'task\trun\tinput\tcached_share\toutput\tcost_usd\titerations\twall_s\tpass\n' >"$OUT"

run_task() {
  name=$1; check=$2; prompt=$3; run=$4
  work=$ROOT/$name-$run; home=$ROOT/home-$name-$run
  make_fixture "$work"; mkdir -p "$home"
  # Each variant is a set of [agent] keys; the config file is where the loop reads them.
  [ -n "$AGENT_CFG" ] && printf '[agent]\n%s\n' "$AGENT_CFG" >"$home/config.toml"
  export DEV_TEAM_HOME=$home DEV_TEAM_BACKEND=bedrock
  start=$(date +%s)
  sid=""
  if [ "$prompt" = CRON ]; then
    id=$(cd "$work" && "$BIN" cron add "every 1h" --command 'wc -l big.log > cron.out' "bench job" | cut -f1)
    (cd "$work" && "$BIN" cron run "$id" >/dev/null 2>&1)
  else
    IFS='|' read -ra turns <<<"${prompt//||/|}"
    for t in "${turns[@]}"; do
      if [ -z "$sid" ]; then
        out=$(cd "$work" && "$BIN" run --json --approval auto "$t" 2>/dev/null)
        sid=$(jq -r '.session_id' <<<"$out" 2>/dev/null)
      else
        (cd "$work" && "$BIN" run --json --approval auto --session "$sid" "$t" >/dev/null 2>&1)
      fi
    done
  fi
  wall=$(( $(date +%s) - start ))
  if [ -n "$sid" ]; then
    u=$("$BIN" usage --session "$sid" --json 2>/dev/null)
    iters=$("$BIN" sessions show "$sid" 2>/dev/null | grep -c '^\[assistant\]')
  else
    u='{}'; iters=0
  fi
  in=$(jq -r '.total.input_tokens // 0' <<<"$u")
  cr=$(jq -r '.total.cache_read_tokens // 0' <<<"$u")
  cw=$(jq -r '.total.cache_write_tokens // 0' <<<"$u")
  outt=$(jq -r '.total.output_tokens // 0' <<<"$u")
  cost=$(jq -r '.total.cost_usd // 0' <<<"$u")
  share=$(awk -v i="$in" -v r="$cr" -v w="$cw" 'BEGIN{p=i+r+w; printf "%.2f", p?r/p:0}')
  if (cd "$work" && bash -c "$check") >/dev/null 2>&1; then pass=1; else pass=0; fi
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$name" "$run" "$((in + cr + cw))" "$share" "$outt" "$cost" "$iters" "$wall" "$pass" >>"$OUT"
}

for line in "${TASKS[@]}"; do
  IFS=$'\t' read -r name check prompt <<<"$line"
  for r in $(seq 1 "$RUNS"); do
    echo "== $name (run $r)" >&2
    run_task "$name" "$check" "$prompt" "$r"
  done
done

echo "results: $OUT" >&2
column -t -s $'\t' "$OUT"
awk -F'\t' 'NR>1{n++; c+=$6; p+=$9; w+=$8} END{printf "tasks %d  pass %d  cost $%.2f  wall %ds\n", n, p, c, w}' "$OUT"
