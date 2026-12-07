# Desktop app (Electron)

`desktop/` is an Electron shell that owns its own gateway: it spawns `dev-team gateway --listen 127.0.0.1:<free port>`, signs in with `dev-team token --url-only`, and shows the dashboard in a locked-down window (contextIsolation, sandbox, no nodeIntegration, navigation restricted to the gateway origin; external links open in the default browser).

## Run

    cd desktop && npm install && npm start

The binary is found in this order: `DEV_TEAM_BIN`, bundled `resources/bin/dev-team`, `dev-team` on PATH, `../target/release/dev-team`, `../target/debug/dev-team`.
If `~/.dev-team/config.toml` is missing, a first-run window asks for backend, region, profile and approval mode, runs `dev-team setup --yes ...`, then `dev-team doctor` and shows any warnings.

## Behavior

- Single instance. Closing the window hides it; the gateway keeps running. Quit (tray or menu) kills the gateway's whole process group.
- Gateway crashes restart with exponential backoff (0.5s up to 30s). Logs go to the app log dir (`gateway.log`, `desktop.log`).
- Tray/menu-bar: Open, Pending approvals (N), Quit. Native notifications for new approvals and notifications: the main process polls `/api/approvals` and `/api/notify` with the master token from `$DEV_TEAM_HOME/gateway.token`; the token never reaches the page.
- If the session expires and cannot refresh, the app re-mints a sign-in link automatically (checked every 60s).
- Menu: Reload, DevTools (unpackaged only), Open Logs, Open Data Folder, Check Doctor, Copy Dashboard Link for Mobile, Start at Login. `dev-team://chat/<id>` deep links route to `#/chat/<id>`.
- The mobile link points at the loopback host; replace the host after exposing the gateway on your network.

## Smoke test

    DEV_TEAM_BIN=/path/to/dev-team DEV_TEAM_HOME=$(mktemp -d) npm run smoke
    SMOKE_PNG=out.png npm run smoke      # or: electron . --smoke=out.png

Starts everything, waits for the Chat view, writes a PNG, prints `{"ok":true,"port":...,"title":...,"png":...}` and exits 0 (non-zero with `{"ok":false,"error":...}` on failure). Smoke uses a temp userData dir and no tray.

## Build

    desktop/scripts/build.sh            # cargo build --release, stage binary, npm run dist
    desktop/scripts/build.sh --dir      # unpacked app only (verified on macOS arm64)

Targets: mac dmg+zip, linux AppImage+deb, win nsis. Installers are unsigned and no icon is set (default Electron icon).

## Environment

| Variable | Effect |
| --- | --- |
| `DEV_TEAM_BIN` | binary to run |
| `DEV_TEAM_HOME` | data dir (default `~/.dev-team`); also holds the token file |
| `DEV_TEAM_DESKTOP_USERDATA` | override Electron userData (window state) |
| `DEV_TEAM_DESKTOP_LOGS` | override log dir |
| `DEV_TEAM_SMOKE_TIMEOUT_MS` | smoke wait for Chat (default 40000) |
| `AWS_PROFILE`, `AWS_REGION` | passed through to the gateway for Bedrock |

## Troubleshooting

- "dev-team binary not found": the error lists every path tried; set `DEV_TEAM_BIN`.
- Gateway not ready: read `gateway.log` in the logs dir (Tools > Open Logs).
- Bedrock warnings: Tools > Check Doctor; run `aws sso login --profile <p>`.
- Blank or signed-out page after sleep: restart the app to mint a fresh link.
- Orphaned gateway after a hard kill: `pkill -f "dev-team gateway"`.
