#!/bin/sh
# Screenshot a dashboard view with headless Chrome against a throwaway gateway.
# usage: scripts/ui-shot.sh <view> [out.png]   (needs DEV_TEAM_HOME with config; default: temp home)
set -e
VIEW=${1:-chat}; OUT=${2:-/tmp/dt-$VIEW.png}
BIN=${DEV_TEAM_BIN:-$(dirname "$0")/../target/debug/dev-team}
PORT=${PORT:-18765}
CHROME=${CHROME:-"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"}
DEV_TEAM_UI_DIR=${DEV_TEAM_UI_DIR:-$(dirname "$0")/../src/httpgw/ui} "$BIN" gateway --listen 127.0.0.1:$PORT >/tmp/dt-gw.log 2>&1 &
GW=$!; trap 'kill $GW 2>/dev/null' EXIT
for i in 1 2 3 4 5 6 7 8 9 10; do curl -sf http://127.0.0.1:$PORT/api/live >/dev/null && break; sleep 0.5; done
LINK=$("$BIN" token --url-only 2>/dev/null | head -1 | sed "s#^http://[^/]*#http://127.0.0.1:$PORT#")
"$CHROME" --headless=new --disable-gpu --window-size=1280,860 --virtual-time-budget=6000 \
  --user-data-dir=$(mktemp -d) --screenshot="$OUT" "$LINK#/$VIEW" >/dev/null 2>&1
echo "$OUT"
