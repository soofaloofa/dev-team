'use strict';
const fs = require('fs');
const path = require('path');
const { homeDir } = require('./binary');

const PRIORITY_OK = new Set(['default', 'high', 'urgent', 'critical', 'passive', 'low']);

/** Polls approvals and notifications with the master token (main process only). */
class Poller {
  constructor({ origin, onApprovals, onNote, intervalMs = 5000 }) {
    this.origin = origin;
    this.onApprovals = onApprovals;
    this.onNote = onNote;
    this.intervalMs = intervalMs;
    this.seenApprovals = new Set();
    this.seenNotes = new Set();
    this.primed = false;
    this.timer = null;
  }

  token() {
    try { return fs.readFileSync(path.join(homeDir(), 'gateway.token'), 'utf8').trim(); } catch { return ''; }
  }

  async get(p) {
    const t = this.token();
    if (!t) return null;
    try {
      const r = await fetch(this.origin + p, { headers: { Authorization: `Bearer ${t}` }, signal: AbortSignal.timeout(4000) });
      return r.ok ? await r.json() : null;
    } catch { return null; }
  }

  async tick() {
    const ap = await this.get('/api/approvals');
    const list = Array.isArray(ap) ? ap : (ap && ap.approvals) || [];
    const fresh = [];
    for (const a of list) {
      if (a && a.id && !this.seenApprovals.has(a.id)) { this.seenApprovals.add(a.id); fresh.push(a); }
    }
    if (ap) this.onApprovals(list, this.primed ? fresh : []);

    const nt = await this.get('/api/notify');
    const notes = (nt && nt.notes) || [];
    for (const n of notes) {
      const k = n.key || `${n.ts}|${n.title}`;
      if (this.seenNotes.has(k)) continue;
      this.seenNotes.add(k);
      // On first poll only record: do not blast historical notifications.
      if (this.primed && !n.acked && (!n.priority || PRIORITY_OK.has(n.priority))) this.onNote(n);
    }
    if (ap || nt) this.primed = true;
  }

  start() {
    const loop = async () => {
      try { await this.tick(); } catch { /* keep polling */ }
      this.timer = setTimeout(loop, this.intervalMs);
    };
    loop();
  }

  stop() { if (this.timer) clearTimeout(this.timer); }
}

module.exports = { Poller };
