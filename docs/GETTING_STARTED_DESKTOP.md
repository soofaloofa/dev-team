# Getting started with the desktop app

The desktop app is a window around the dashboard, with its own background gateway. You do not need a terminal after the first launch.

## 1. Prerequisites

- Rust toolchain (to build the `dev-team` binary) and Node 18+ (for Electron).
- Bedrock: AWS credentials that can call Bedrock Converse (`aws sso login --profile <p>`, access keys, or `AWS_BEARER_TOKEN_BEDROCK`) and model access enabled in your region.
  Or the `claude` CLI, logged in, if you prefer the `claude` backend.

## 2. Build and launch

    cargo build --release
    cd desktop && npm install
    DEV_TEAM_BIN=../target/release/dev-team npm start

On a first run (no `~/.dev-team/config.toml`) a setup window asks for backend, region, AWS profile and approval mode. It writes the config, runs `dev-team doctor` and shows any warnings, then opens the dashboard. If the `claude` binary isn't runnable, the backend defaults to `bedrock`.

To install it like a normal app: `desktop/scripts/build.sh` (dmg/zip on macOS, AppImage/deb on Linux, nsis on Windows; unsigned, default icon). Use `--dir` for an unpacked app.

## 3. Your first ten minutes

1. **Chat**: type a message in the composer. Replies stream in. When the agent wants to run a tool that needs permission, an approval card appears: **Allow**, **Always** (remember this rule) or **Deny**.
2. **Crews**: create a crew (a named team with members, rules, a briefing and shared memory). Each crew has a standing thread; the conductor routes work between members and shows a timeline.
3. **Work**: start a background run or task, or run a workflow. Watch progress and results here while you keep chatting.
4. **Schedule**: add a cron job or heartbeat so an agent works on a timetable. Unattended jobs can't ask for approval, so give them `auto` approval or rules that allow what they need.
5. **Memory** and **Knowledge**: save facts and lessons the agents recall later; add sources they can search.
6. **Settings**: edit config, models, MCP servers and skills; run Doctor.

## 4. The views

| View | What it is for |
| --- | --- |
| Chat | Sessions list, streaming conversation, approval cards, context meter and cost |
| Crews | Create crews, edit members, rules, briefing and crew memory; conductor timeline |
| Channels | Shared multi-agent channels (limited to 1 unless `channels.max_channels` is raised) |
| Work | Background runs, tasks and workflows |
| Schedule | Cron jobs and heartbeat |
| Memory | Facts and lessons |
| Knowledge | Searchable sources (full-text plus vector ranking) |
| Activity | Usage, audit trail and logs |
| Settings | Config editor, models, MCP, skills, Doctor |

## 5. Approvals and notifications

Approvals can arrive while the window is hidden. The tray (menu bar) icon shows **Pending approvals (N)**, and a native notification fires for each new one. Click it to open the app. Approval modes (`ask`, `auto`, `readonly`) are set in setup or Settings; `readonly` blocks anything that writes.

## 6. Running day to day

- Closing the window hides it; the gateway and scheduled jobs keep running. **Quit** from the tray or menu stops everything.
- Menu items: Open Logs, Open Data Folder, Check Doctor, Copy Dashboard Link for Mobile, Start at Login.
- Data lives in `~/.dev-team` (override with `DEV_TEAM_HOME`). The same data is available from the CLI (`dev-team chat`, `dev-team crew ...`), so the CLI and app can be mixed.
- Config changes made in Settings need an app restart to take effect.

## 7. Known limits

- No session rename, per-chat model override or image upload in chat yet.
- Inline approval cards show only for turns started in the same tab; others appear in the approvals list and tray.
- Memory fact and knowledge-source add/remove show CLI commands instead of forms.
- The mobile link uses the loopback host; replace the host once you expose the gateway.
- Installers are unsigned; tray, notifications and login-item are not tested on every OS.

See `DESKTOP.md` for internals, environment variables and troubleshooting, and `DASHBOARD_API.md` for the HTTP API.
