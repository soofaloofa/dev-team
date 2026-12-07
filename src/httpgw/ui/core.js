// Shared helpers for every dashboard view: DOM, authenticated fetch, SSE, toasts, tables.
let tok = null;
try { tok = sessionStorage.getItem("dt_tok"); } catch (e) {}

export const $ = (id) => document.getElementById(id);

/** el("div", {class:"x", onclick:fn}, "text" | node | [children]) */
export function el(tag, attrs, ...kids) {
  const e = document.createElement(tag);
  if (attrs && (typeof attrs !== "object" || attrs instanceof Node || Array.isArray(attrs))) { kids.unshift(attrs); attrs = null; }
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v == null || v === false) continue;
    if (k === "class") e.className = v;
    else if (k.startsWith("on") && typeof v === "function") e.addEventListener(k.slice(2), v);
    else if (k === "value") e.value = v;
    else e.setAttribute(k, v === true ? "" : v);
  }
  for (const kid of kids.flat()) {
    if (kid == null || kid === false) continue;
    e.appendChild(kid instanceof Node ? kid : document.createTextNode(String(kid)));
  }
  return e;
}

export function setToken(t) {
  tok = t;
  try { t ? sessionStorage.setItem("dt_tok", t) : sessionStorage.removeItem("dt_tok"); } catch (e) {}
}
export const hasToken = () => !!tok;

export class Unauthorized extends Error {}
const authListeners = [];
export const onUnauthorized = (f) => authListeners.push(f);

export async function api(path, opt = {}) {
  opt = { credentials: "same-origin", ...opt, headers: { ...(opt.headers || {}) } };
  if (tok) opt.headers.Authorization = "Bearer " + tok;
  if (opt.body && typeof opt.body !== "string") { opt.body = JSON.stringify(opt.body); opt.headers["Content-Type"] = "application/json"; }
  const r = await fetch(path, opt);
  if (r.status === 401) { authListeners.forEach((f) => f()); throw new Unauthorized("unauthorized"); }
  return r;
}

/** JSON request; throws Error(message) on a non-2xx. */
export async function j(path, opt) {
  const r = await api(path, opt);
  let d = null;
  try { d = await r.json(); } catch (e) {}
  if (!r.ok) throw new Error((d && d.error && d.error.message) || "HTTP " + r.status);
  return d;
}
export const post = (path, body = {}) => j(path, { method: "POST", body });
export const put = (path, body = {}) => j(path, { method: "PUT", body });
export const del = (path) => j(path, { method: "DELETE" });

/** Read a text/event-stream response, calling onEvent(name, data) per frame. */
export async function readSse(resp, onEvent) {
  const rd = resp.body.getReader(), dec = new TextDecoder();
  let buf = "";
  for (;;) {
    const x = await rd.read();
    if (x.done) break;
    buf += dec.decode(x.value, { stream: true });
    let i;
    while ((i = buf.indexOf("\n\n")) >= 0) {
      const fr = buf.slice(0, i); buf = buf.slice(i + 2);
      let ev = "message", data = "";
      for (const l of fr.split("\n")) {
        if (l.startsWith("event: ")) ev = l.slice(7); else if (l.startsWith("data: ")) data += l.slice(6);
      }
      if (!data) continue;
      try { onEvent(ev, JSON.parse(data)); } catch (e) {}
    }
  }
}

// Global event bus fed by GET /api/events (approvals, ...). Views: bus.addEventListener(name, e => e.detail).
export const bus = new EventTarget();
let sseOn = false;
export async function startEvents() {
  if (sseOn) return;
  sseOn = true;
  for (;;) {
    try {
      const r = await api("/api/events", { headers: { Accept: "text/event-stream" } });
      if (r.ok) await readSse(r, (name, d) => bus.dispatchEvent(new CustomEvent(name, { detail: d })));
    } catch (e) { if (e instanceof Unauthorized) { sseOn = false; return; } }
    await new Promise((r) => setTimeout(r, 3000));
  }
}

export function toast(msg, bad) {
  const t = el("div", { class: "toast" + (bad ? " bad" : "") }, msg);
  $("toasts").appendChild(t);
  setTimeout(() => t.remove(), bad ? 7000 : 3500);
}
/** Run an async action; toast any failure. */
export const attempt = (p) => Promise.resolve(p).catch((e) => { toast(e.message, true); });

export function ago(ts) {
  const t = typeof ts === "number" ? (ts > 1e12 ? ts : ts * 1000) : Date.parse(ts);
  if (!t) return "";
  const s = Math.max(0, (Date.now() - t) / 1000);
  if (s < 60) return Math.round(s) + "s ago";
  if (s < 3600) return Math.round(s / 60) + "m ago";
  if (s < 86400) return Math.round(s / 3600) + "h ago";
  return Math.round(s / 86400) + "d ago";
}
export const when = (ts) => (ts ? new Date(ts).toLocaleString() : "");
export const money = (n) => "$" + (Number(n) || 0).toFixed(n >= 1 ? 2 : 4);
export const clip = (s, n = 200) => { s = s == null ? "" : String(s); return s.length > n ? s.slice(0, n) + "…" : s; };

export const badge = (text, kind) => el("span", { class: "badge " + (kind || "") }, text);
export const btn = (label, fn, cls = "") => el("button", { class: "btn " + cls, onclick: (e) => fn(e.currentTarget) }, label);

/** table(["col",...], rows) where a cell is text, a Node, or an array of Nodes. */
export function table(cols, rows, empty = "Nothing here yet.") {
  if (!rows.length) return el("p", { class: "mut" }, empty);
  return el("table", null,
    el("tr", null, cols.map((c) => el("th", null, c))),
    rows.map((r) => el("tr", null, r.map((c) => el("td", null, c)))));
}
export function tabs(items, current, onPick) {
  return el("div", { class: "tabs" }, items.map(([id, label]) => el("a", { class: id === current ? "on" : "", onclick: () => onPick(id) }, label)));
}

/** Poll `fn` every `ms` while the view is mounted (stops when `root` leaves the document). */
export function poll(root, fn, ms = 4000) {
  const h = setInterval(() => {
    if (!root.isConnected) return clearInterval(h);
    if (!document.hidden) Promise.resolve(fn()).catch(() => {});
  }, ms);
}

export const views = [];
/** A view: {id, title, order, mount(root, ctx)}; ctx = {param, go(id, param)}. */
export const register = (v) => views.push(v);
