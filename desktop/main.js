'use strict';
const {
  app, BrowserWindow, Menu, Tray, Notification, dialog, shell, ipcMain, nativeImage, clipboard,
} = require('electron');
const fs = require('fs');
const path = require('path');
const { locateBinary, homeDir } = require('./lib/binary');
const { Gateway, freePort, run } = require('./lib/gateway');
const { Poller } = require('./lib/poller');

const smokeArg = process.argv.find((a) => a.startsWith('--smoke'));
const SMOKE = !!smokeArg;
const SMOKE_PNG = smokeArg && smokeArg.includes('=') ? smokeArg.split('=')[1] : (SMOKE ? 'smoke.png' : '');
const IS_DEV = !app.isPackaged;

if (process.env.DEV_TEAM_DESKTOP_USERDATA) app.setPath('userData', process.env.DEV_TEAM_DESKTOP_USERDATA);
else if (SMOKE) app.setPath('userData', fs.mkdtempSync(path.join(require('os').tmpdir(), 'dt-desktop-')));
if (process.env.DEV_TEAM_DESKTOP_LOGS) app.setPath('logs', process.env.DEV_TEAM_DESKTOP_LOGS);

let win = null;
let tray = null;
let gw = null;
let poller = null;
let bin = null;
let quitting = false;
let pendingApprovals = 0;
let lastUrl = null; // gateway origin
let reauthTimer = null;

function log(...a) {
  const line = `${new Date().toISOString()} ${a.map((x) => (x instanceof Error ? x.stack : String(x))).join(' ')}\n`;
  try {
    fs.mkdirSync(app.getPath('logs'), { recursive: true });
    fs.appendFileSync(path.join(app.getPath('logs'), 'desktop.log'), line);
  } catch { /* ignore */ }
  if (SMOKE || IS_DEV) process.stderr.write(line);
}

function fail(msg) {
  if (SMOKE) {
    process.stdout.write(JSON.stringify({ ok: false, error: msg }) + '\n');
    app.exit(1);
  } else {
    dialog.showErrorBox('Dev Team', msg);
    app.exit(1);
  }
}

// ---------- single instance / deep links ----------
if (!SMOKE && !app.requestSingleInstanceLock()) {
  app.exit(0);
}
app.setAsDefaultProtocolClient('dev-team');
app.on('second-instance', (_e, argv) => {
  showWindow();
  const link = argv.find((a) => a.startsWith('dev-team://'));
  if (link) handleDeepLink(link);
});
app.on('open-url', (e, url) => { e.preventDefault(); handleDeepLink(url); });

function handleDeepLink(url) {
  try {
    const u = new URL(url);
    // dev-team://chat/<session>  ->  #/chat/<session>
    const route = [u.hostname, ...u.pathname.split('/').filter(Boolean)].join('/');
    if (win && /^[a-z0-9_\-/.:]*$/i.test(route)) {
      showWindow();
      win.webContents.executeJavaScript(`location.hash = ${JSON.stringify('#/' + route)}`).catch(() => {});
    }
  } catch (e) { log('bad deep link', url, e); }
}

// ---------- window state ----------
const stateFile = () => path.join(app.getPath('userData'), 'window-state.json');
function loadState() {
  try { return JSON.parse(fs.readFileSync(stateFile(), 'utf8')); } catch { return {}; }
}
function saveState() {
  if (!win || win.isDestroyed()) return;
  try {
    const b = win.isMaximized() || win.isFullScreen() ? (win.getNormalBounds ? win.getNormalBounds() : win.getBounds()) : win.getBounds();
    fs.writeFileSync(stateFile(), JSON.stringify({ ...b, maximized: win.isMaximized() }));
  } catch { /* ignore */ }
}

// ---------- first-run setup ----------
function configPath() { return path.join(homeDir(), 'config.toml'); }

function askSetup() {
  return new Promise((resolve) => {
    const w = new BrowserWindow({
      width: 460, height: 560, resizable: false, minimizable: false, title: 'Dev Team setup', show: true,
      webPreferences: { preload: path.join(__dirname, 'renderer', 'setup-preload.js'), contextIsolation: true, sandbox: true, nodeIntegration: false },
    });
    w.setMenuBarVisibility(false);
    w.loadFile(path.join(__dirname, 'renderer', 'setup.html'));
    let done = false;
    const finish = (v) => { if (done) return; done = true; ipcMain.removeAllListeners('setup:submit'); ipcMain.removeAllListeners('setup:cancel'); if (!w.isDestroyed()) w.close(); resolve(v); };
    ipcMain.once('setup:submit', async (e, v) => {
      const status = (t) => { if (!w.isDestroyed()) w.webContents.send('setup:status', t); };
      status('Writing configuration...');
      const code = await runSetup(v);
      if (code !== 0) { status('Setup failed; see logs.'); return; }
      status('Checking environment...');
      const d = await run(bin, ['doctor'], { timeout: 45000 });
      const text = (d.stdout + d.stderr).split('\n').filter((l) => /\[(warn|fail|err)/i.test(l)).join('\n') || 'Environment looks ready.';
      status(text);
      await new Promise((r) => setTimeout(r, 1500));
      finish(true);
    });
    ipcMain.once('setup:cancel', () => finish(false));
    w.on('closed', () => finish(false));
  });
}

async function runSetup(v) {
  const args = ['setup', '--yes'];
  if (v && v.backend) args.push('--backend', v.backend);
  if (v && v.backend === 'bedrock') {
    if (v.region) args.push('--region', v.region);
    if (v.profile) args.push('--profile', v.profile);
  }
  if (v && v.approval) args.push('--approval', v.approval);
  const r = await run(bin, args, { timeout: 30000 });
  log('setup', args.join(' '), 'exit', r.code, r.stderr);
  return r.code;
}

async function ensureConfigured() {
  if (fs.existsSync(configPath())) return true;
  if (SMOKE) return (await runSetup({})) === 0;
  const ok = await askSetup();
  return ok && fs.existsSync(configPath());
}

// ---------- sign-in ----------
async function signInUrl() {
  const r = await run(bin, ['token', '--url-only'], { timeout: 15000 });
  const line = r.stdout.split(/\r?\n/).map((s) => s.trim()).find((s) => /^https?:\/\//.test(s));
  if (!line) throw new Error('dev-team token produced no URL: ' + r.stderr);
  const u = new URL(line);
  const o = new URL(gw.origin);
  u.protocol = o.protocol; u.host = o.host;
  return u.toString();
}

async function loadDashboard() {
  const url = await signInUrl();
  await win.loadURL(url);
}

// Session cookie expiry: if the page reports it is signed out and cannot refresh, re-mint.
function watchSession() {
  clearInterval(reauthTimer);
  reauthTimer = setInterval(async () => {
    if (!win || win.isDestroyed() || win.webContents.isLoading()) return;
    try {
      const st = await win.webContents.executeJavaScript(
        "fetch('/api/auth/me',{credentials:'same-origin'}).then(r=>r.status).catch(()=>0)");
      if (st === 401 || st === 403) { log('session expired; re-signing in'); await loadDashboard(); }
    } catch (e) { log('watchSession', e); }
  }, 60000);
}

// ---------- window ----------
function createWindow() {
  const st = loadState();
  win = new BrowserWindow({
    width: st.width || 1360, height: st.height || 880, x: st.x, y: st.y,
    minWidth: 380, minHeight: 520, title: 'Dev Team', show: !SMOKE,
    backgroundColor: '#14161a',
    webPreferences: { contextIsolation: true, sandbox: true, nodeIntegration: false, spellcheck: true },
  });
  if (st.maximized) win.maximize();
  const inOrigin = (u) => { try { return new URL(u).origin === lastUrl; } catch { return false; } };
  win.webContents.setWindowOpenHandler(({ url }) => {
    if (/^https?:|^mailto:/.test(url)) shell.openExternal(url);
    return { action: 'deny' };
  });
  win.webContents.on('will-navigate', (e, url) => {
    if (inOrigin(url)) return;
    e.preventDefault();
    if (/^https?:|^mailto:/.test(url)) shell.openExternal(url);
  });
  win.webContents.on('will-attach-webview', (e) => e.preventDefault());
  win.webContents.on('did-fail-load', (_e, code, desc, url) => log('did-fail-load', code, desc, url));
  win.webContents.on('render-process-gone', (_e, d) => log('render gone', JSON.stringify(d)));
  for (const ev of ['resize', 'move']) win.on(ev, () => { clearTimeout(win._st); win._st = setTimeout(saveState, 400); });
  win.on('close', (e) => {
    saveState();
    if (!quitting && !SMOKE) {
      e.preventDefault();
      win.hide(); // gateway keeps running; Quit from tray/menu stops it
      if (process.platform === 'darwin' && app.dock) app.dock.hide();
    }
  });
  win.on('closed', () => { win = null; });
}

function showWindow() {
  if (!win || win.isDestroyed()) { createWindow(); loadDashboard().catch((e) => log(e)); return; }
  if (process.platform === 'darwin' && app.dock) app.dock.show();
  if (win.isMinimized()) win.restore();
  win.show(); win.focus();
}

// ---------- tray / menu ----------
function trayIcon() {
  const n = 32; const buf = Buffer.alloc(n * n * 4);
  for (let y = 0; y < n; y++) for (let x = 0; x < n; x++) {
    const dx = x - 15.5; const dy = y - 15.5; const d = Math.hypot(dx, dy);
    const i = (y * n + x) * 4;
    if (d < 14) { // BGRA
      buf[i] = 0xe8; buf[i + 1] = 0x6f; buf[i + 2] = 0x3b; buf[i + 3] = 255;
      if (Math.abs(dx) < 3 && Math.abs(dy) < 8) { buf[i] = buf[i + 1] = buf[i + 2] = 255; }
    }
  }
  const img = nativeImage.createFromBitmap(buf, { width: n, height: n, scaleFactor: 2 });
  return img;
}

function rebuildTray() {
  if (!tray) return;
  const menu = Menu.buildFromTemplate([
    { label: 'Open Dev Team', click: showWindow },
    { label: `Pending approvals (${pendingApprovals})`, enabled: pendingApprovals > 0, click: () => { showWindow(); win && win.webContents.executeJavaScript("document.getElementById('bell')?.click()").catch(() => {}); } },
    { type: 'separator' },
    { label: 'Quit', click: () => app.quit() },
  ]);
  tray.setContextMenu(menu);
  tray.setToolTip(pendingApprovals ? `Dev Team - ${pendingApprovals} pending approval(s)` : 'Dev Team');
  if (process.platform === 'darwin') tray.setTitle(pendingApprovals ? String(pendingApprovals) : '');
}

function createTray() {
  tray = new Tray(trayIcon());
  tray.on('click', showWindow);
  rebuildTray();
}

async function copyMobileLink() {
  try {
    const r = await win.webContents.executeJavaScript(
      "fetch('/api/auth/mobile-link',{method:'POST',credentials:'same-origin'}).then(async r=>({s:r.status,b:await r.json().catch(()=>({}))}))");
    if (r.s !== 200) throw new Error(r.b && r.b.error ? JSON.stringify(r.b.error) : 'HTTP ' + r.s);
    clipboard.writeText(r.b.url);
    dialog.showMessageBox(win, {
      type: 'info', message: 'Mobile link copied',
      detail: `Valid for ${r.b.ttl_secs}s. It points at ${new URL(r.b.url).host} (this machine, loopback). To use it on a phone, expose the gateway on your network or tunnel, and replace the host.`,
    });
  } catch (e) { dialog.showErrorBox('Mobile link failed', String(e.message || e)); }
}

async function checkDoctor() {
  const r = await run(bin, ['doctor'], { timeout: 60000 });
  const out = (r.stdout + r.stderr).trim();
  dialog.showMessageBox(win || undefined, { type: r.code === 0 ? 'info' : 'warning', message: 'dev-team doctor', detail: out.slice(-3500) });
}

function buildMenu() {
  const isMac = process.platform === 'darwin';
  const login = app.getLoginItemSettings().openAtLogin;
  const tpl = [
    ...(isMac ? [{ role: 'appMenu' }] : []),
    { label: 'File', submenu: [
      { label: 'Copy Dashboard Link for Mobile', click: copyMobileLink },
      { label: 'Start at Login', type: 'checkbox', checked: login, click: (i) => { app.setLoginItemSettings({ openAtLogin: i.checked }); } },
      { type: 'separator' },
      isMac ? { role: 'close' } : { label: 'Quit', accelerator: 'Ctrl+Q', click: () => app.quit() },
    ] },
    { role: 'editMenu' },
    { label: 'View', submenu: [
      { label: 'Reload', accelerator: 'CmdOrCtrl+R', click: () => win && win.webContents.reload() },
      ...(IS_DEV ? [{ role: 'toggleDevTools' }] : []),
      { type: 'separator' }, { role: 'resetZoom' }, { role: 'zoomIn' }, { role: 'zoomOut' }, { role: 'togglefullscreen' },
    ] },
    { role: 'windowMenu' },
    { label: 'Tools', submenu: [
      { label: 'Check Doctor...', click: checkDoctor },
      { label: 'Open Logs', click: () => shell.openPath(app.getPath('logs')) },
      { label: 'Open Data Folder', click: () => shell.openPath(homeDir()) },
    ] },
  ];
  Menu.setApplicationMenu(Menu.buildFromTemplate(tpl));
}

// ---------- notifications ----------
function notify(title, body, onClick) {
  if (!Notification.isSupported()) return;
  const n = new Notification({ title, body: String(body || '').slice(0, 240) });
  n.on('click', onClick || showWindow);
  n.show();
}

function startPoller() {
  poller = new Poller({
    origin: gw.origin,
    onApprovals: (list, fresh) => {
      if (list.length !== pendingApprovals) { pendingApprovals = list.length; rebuildTray(); if (app.setBadgeCount) app.setBadgeCount(pendingApprovals); }
      for (const a of fresh) notify('Approval needed', `${a.tool || 'action'}${a.reason ? ': ' + a.reason : ''}`);
    },
    onNote: (n) => notify(n.title || 'Dev Team', n.body || ''),
  });
  poller.start();
}

// ---------- smoke ----------
async function smoke() {
  const deadline = Date.now() + (Number(process.env.DEV_TEAM_SMOKE_TIMEOUT_MS) || 40000);
  while (Date.now() < deadline) {
    const ok = await win.webContents.executeJavaScript(`(() => {
      const shell = document.getElementById('shell');
      const view = document.getElementById('view');
      return !!shell && !shell.classList.contains('hide') && (location.hash === '' || location.hash.startsWith('#/chat')) && document.getElementById('title')?.textContent === 'Chat' && !!view && view.children.length > 0;
    })()`).catch(() => false);
    if (ok) break;
    await new Promise((r) => setTimeout(r, 300));
    if (Date.now() >= deadline) {
      const info = await win.webContents.executeJavaScript('JSON.stringify({url:location.href.replace(/token=[^&]*/,"token=*"),shellHidden:document.getElementById("shell")?.className,viewKids:document.getElementById("view")?.children.length,text:document.body.innerText.slice(0,200)})').catch((e) => String(e));
      try { fs.writeFileSync(SMOKE_PNG, (await win.webContents.capturePage()).toPNG()); } catch { /* ignore */ }
      throw new Error('Chat view did not render within 40s: ' + info);
    }
  }
  await new Promise((r) => setTimeout(r, 800)); // let async content settle
  const img = await win.webContents.capturePage();
  fs.writeFileSync(SMOKE_PNG, img.toPNG());
  const title = win.webContents.getTitle();
  const port = gw.port;
  process.stdout.write(JSON.stringify({ ok: true, port, title, png: path.resolve(SMOKE_PNG) }) + '\n');
}

// ---------- boot ----------
app.whenReady().then(async () => {
  try {
    try { ({ bin } = { bin: locateBinary(app).bin }); } catch (e) { return fail(e.message); }
    log('binary', bin);
    if (!(await ensureConfigured())) return fail('dev-team is not configured; setup was cancelled or failed.');
    const port = await freePort();
    gw = new Gateway({ bin, logDir: app.getPath('logs'), port });
    lastUrl = gw.origin;
    gw.on('restart', (i) => log('gateway crashed; restarting in', i.delay, 'ms'));
    gw.on('up', () => log('gateway up'));
    gw.on('error', (e) => log('gateway spawn error', e));
    gw.start();
    if (!(await gw.waitReady())) return fail(`Gateway did not become ready. See ${gw.logPath}`);
    log('gateway ready on', port);

    buildMenu();
    createWindow();
    if (!SMOKE) { createTray(); startPoller(); watchSession(); }
    await loadDashboard();
    if (SMOKE) {
      try { await smoke(); await shutdown(); app.exit(0); } catch (e) { await shutdown(); return fail(String(e.message || e)); }
    }
  } catch (e) {
    log(e);
    await shutdown();
    fail(String(e && e.message || e));
  }
});

app.on('activate', showWindow);
app.on('window-all-closed', () => { /* stay alive in tray */ });

let shuttingDown = null;
function shutdown() {
  if (!shuttingDown) {
    shuttingDown = (async () => {
      clearInterval(reauthTimer);
      if (poller) poller.stop();
      if (gw) await gw.stop();
    })();
  }
  return shuttingDown;
}
app.on('before-quit', (e) => {
  quitting = true;
  if (!shuttingDown) {
    e.preventDefault();
    shutdown().finally(() => app.exit(0));
  }
});
process.on('SIGTERM', () => { quitting = true; shutdown().finally(() => app.exit(0)); });
process.on('SIGINT', () => { quitting = true; shutdown().finally(() => app.exit(0)); });
