'use strict';
const net = require('net');
const fs = require('fs');
const path = require('path');
const { spawn, execFile } = require('child_process');
const { EventEmitter } = require('events');

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once('error', reject);
    s.listen(0, '127.0.0.1', () => {
      const { port } = s.address();
      s.close(() => resolve(port));
    });
  });
}

function run(bin, args, opts = {}) {
  return new Promise((resolve) => {
    execFile(bin, args, { encoding: 'utf8', timeout: opts.timeout || 60000, env: { ...process.env, ...(opts.env || {}) }, maxBuffer: 8 << 20 },
      (err, stdout, stderr) => resolve({ code: err ? (typeof err.code === 'number' ? err.code : 1) : 0, stdout, stderr, err }));
  });
}

/** Supervises `dev-team gateway --listen 127.0.0.1:<port>`. Emits 'up', 'down', 'restart'. */
class Gateway extends EventEmitter {
  constructor({ bin, logDir, port }) {
    super();
    this.bin = bin;
    this.port = port;
    this.logDir = logDir;
    this.child = null;
    this.stopping = false;
    this.failures = 0;
    this.startedAt = 0;
    fs.mkdirSync(logDir, { recursive: true });
    this.logPath = path.join(logDir, 'gateway.log');
  }

  get origin() { return `http://127.0.0.1:${this.port}`; }

  start() {
    if (this.child || this.stopping) return;
    const out = fs.openSync(this.logPath, 'a');
    fs.writeSync(out, `\n--- ${new Date().toISOString()} starting gateway on ${this.port} ---\n`);
    const child = spawn(this.bin, ['gateway', '--listen', `127.0.0.1:${this.port}`], {
      detached: process.platform !== 'win32', // own process group so we can kill the tree
      stdio: ['ignore', out, out],
      windowsHide: true,
      env: process.env,
    });
    fs.closeSync(out);
    this.child = child;
    this.startedAt = Date.now();
    child.on('error', (e) => this.emit('error', e));
    child.on('exit', (code, sig) => {
      this.child = null;
      this.emit('down', { code, sig });
      if (this.stopping) return;
      // Healthy for >30s resets the backoff.
      if (Date.now() - this.startedAt > 30000) this.failures = 0;
      this.failures += 1;
      const delay = Math.min(30000, 500 * 2 ** (this.failures - 1));
      this.emit('restart', { delay, failures: this.failures });
      this.timer = setTimeout(() => { this.timer = null; this.start(); }, delay);
    });
  }

  async waitReady(timeoutMs = 30000) {
    const end = Date.now() + timeoutMs;
    while (Date.now() < end) {
      if (await this.ping()) return true;
      await new Promise((r) => setTimeout(r, 250));
    }
    return false;
  }

  async ping() {
    try {
      const r = await fetch(`${this.origin}/api/ready`, { signal: AbortSignal.timeout(2000) });
      return r.ok;
    } catch { return false; }
  }

  killTree(sig) {
    const c = this.child;
    if (!c || !c.pid) return;
    try {
      if (process.platform === 'win32') execFile('taskkill', ['/pid', String(c.pid), '/T', '/F']);
      else process.kill(-c.pid, sig);
    } catch { try { c.kill(sig); } catch { /* gone */ } }
  }

  async stop() {
    this.stopping = true;
    if (this.timer) clearTimeout(this.timer);
    const c = this.child;
    if (!c) return;
    const done = new Promise((r) => c.once('exit', r));
    this.killTree('SIGTERM');
    const t = setTimeout(() => this.killTree('SIGKILL'), 4000);
    await Promise.race([done, new Promise((r) => setTimeout(r, 5000))]);
    clearTimeout(t);
  }
}

module.exports = { Gateway, freePort, run };
