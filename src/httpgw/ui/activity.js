// Activity view: notification inbox, usage charts and live gateway status.
// This module also keeps the left-rail unread badge up to date (it is imported at app start).
import { $, el, j, post, bus, toast, attempt, badge, btn, tabs, poll, ago, when, money, clip } from "/ui/core.js";

const VIEW_ID = "activity";
const SVGNS = "http://www.w3.org/2000/svg";
const svg = (tag, attrs, ...kids) => {
  const e = document.createElementNS(SVGNS, tag);
  for (const [k, v] of Object.entries(attrs || {})) e.setAttribute(k, v);
  for (const k of kids.flat()) if (k != null) e.appendChild(typeof k === "string" ? document.createTextNode(k) : k);
  return e;
};

// ---------------------------------------------------------------- rail badge
let unread = 0, lastFetch = 0;
function applyBadge() {
  const rail = $("rail");
  if (!rail) return;
  for (const a of rail.querySelectorAll("a")) {
    const t = a.querySelector(".t");
    if (!t || t.textContent !== "Activity") continue;
    let n = a.querySelector(".n");
    if (unread > 0) {
      if (!n) { n = el("span", { class: "n", title: "Unread notifications" }); a.appendChild(n); }
      const txt = unread > 99 ? "99+" : String(unread);
      if (n.textContent !== txt) n.textContent = txt;
    } else if (n) n.remove();
  }
}
function setUnread(n) {
  if (n === unread) return;
  unread = n;
  applyBadge();
  bus.dispatchEvent(new CustomEvent("unread", { detail: { count: n } }));
}
async function pollUnread() {
  lastFetch = Date.now();
  try { setUnread((await j("/api/status")).notifications_unread || 0); } catch (e) {}
}
try {
  const rail = $("rail");
  if (rail) new MutationObserver(applyBadge).observe(rail, { childList: true });
  setInterval(() => {
    const shell = $("shell");
    if (!shell || shell.classList.contains("hide") || document.hidden) return;
    if (Date.now() - lastFetch > 20000) pollUnread();
  }, 1000);
  ["run_done", "notification_dismiss", "notification"].forEach((n) => bus.addEventListener(n, () => pollUnread()));
} catch (e) {}

// ---------------------------------------------------------------- formatting
const num = (n) => {
  n = Number(n) || 0;
  if (n >= 1e9) return (n / 1e9).toFixed(2) + "B";
  if (n >= 1e6) return (n / 1e6).toFixed(2) + "M";
  if (n >= 1e4) return (n / 1e3).toFixed(1) + "k";
  return n.toLocaleString();
};
function dur(s) {
  s = Math.max(0, Math.floor(Number(s) || 0));
  const d = Math.floor(s / 86400), h = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60);
  if (d) return d + "d " + h + "h";
  if (h) return h + "h " + m + "m";
  if (m) return m + "m " + (s % 60) + "s";
  return s + "s";
}
const shortModel = (m) => String(m).replace(/^(us|eu|apac|global)\./, "").replace(/^anthropic\./, "").replace(/-v\d+:\d+$/, "").replace(/-\d{8}$/, "");
const stat = (label, value, sub, cls) => el("div", { class: "card act-stat " + (cls || "") }, el("div", { class: "act-sl mut" }, label), el("div", { class: "act-sv" }, value), sub ? el("div", { class: "mut act-ss" }, sub) : null);
const errbox = (m) => el("p", { class: "act-errbox" }, m);

// ---------------------------------------------------------------- inbox
const PRI = { critical: "bad", default: "", passive: "" };

async function mountInbox(root, ctx) {
  const st = { notes: [], unreadOnly: false };
  const list = el("div", { class: "act-list" });
  const count = el("span", { class: "mut" });
  const markAll = btn("Mark all read", (b) => { b.disabled = true; attempt(post("/api/notify/ack", { acked: true }).then(() => { toast("All notifications marked read"); return load(); })); });
  const filt = el("select", { "aria-label": "Show", onchange: (e) => { st.unreadOnly = e.target.value === "unread"; draw(); } },
    el("option", { value: "all" }, "All notifications"), el("option", { value: "unread" }, "Unread only"));
  root.append(el("div", { class: "act-bar" }, el("h2", null, "Inbox"), count, el("span", { class: "sp" }), filt, markAll), list);

  async function load() {
    const d = await j("/api/notify");
    const open = new Set(st.notes.filter((n) => n._open).map((n) => n.ts));
    st.notes = (d.notes || []).slice().sort((a, b) => (a.ts < b.ts ? 1 : -1));
    st.notes.forEach((n) => { n._open = open.has(n.ts); });
    setUnread(d.unread || 0);
    draw();
  }
  function noteCard(n) {
    const expanded = n._open;
    const long = (n.body || "").length > 280 || (n.body || "").split("\n").length > 5;
    const card = el("article", { class: "act-note" + (n.acked ? "" : " unread") + " pri-" + n.priority },
      el("div", { class: "act-nh" },
        el("b", { class: "act-nt" }, n.title || "(untitled)"),
        n.priority !== "default" ? badge(n.priority, PRI[n.priority]) : null,
        badge(n.source), el("span", { class: "sp" }),
        el("span", { class: "mut", title: when(n.ts) }, ago(n.ts))),
      n.body ? el("div", { class: "act-nb" }, expanded || !long ? n.body : clip(n.body.split("\n").slice(0, 5).join("\n"), 280)) : null,
      el("div", { class: "row act-na" },
        long ? btn(expanded ? "Show less" : "Show more", () => { n._open = !n._open; draw(); }, "sm") : null,
        n.url && /^https?:\/\//.test(n.url) ? el("a", { href: n.url, target: "_blank", rel: "noopener noreferrer", class: "btn sm" }, "Open link") : null,
        n.url && n.url.startsWith("session:") ? btn("Open session", () => ctx.go("chat", n.url.slice(8)), "sm") : null,
        n.session && !(n.url || "").startsWith("session:") ? btn("Open session", () => ctx.go("chat", n.session), "sm") : null,
        el("span", { class: "sp" }),
        btn(n.acked ? "Mark unread" : "Mark read", (b) => { b.disabled = true; attempt(post("/api/notify/ack", { id: n.ts, acked: !n.acked }).then(load)); }, "sm"),
        n.key ? btn("Dismiss", (b) => { b.disabled = true; attempt(post("/api/notify/dismiss", { source: n.source, key: n.key }).then(() => { toast("Dismissed"); return load(); })); }, "sm danger") : null));
    return card;
  }
  function draw() {
    const un = st.notes.filter((n) => !n.acked).length;
    count.textContent = un ? un + " unread of " + st.notes.length : st.notes.length + " notifications, all read";
    markAll.disabled = !un;
    list.textContent = "";
    const shown = st.unreadOnly ? st.notes.filter((n) => !n.acked) : st.notes;
    if (!shown.length) {
      list.appendChild(el("div", { class: "card act-empty" }, el("h3", null, st.unreadOnly && st.notes.length ? "You are all caught up" : "Nothing in the inbox"),
        el("p", { class: "mut" }, st.unreadOnly && st.notes.length ? "No unread notifications." : "Results from scheduled jobs, monitors and agents land here.")));
      return;
    }
    for (const n of shown) list.appendChild(noteCard(n));
  }
  list.appendChild(el("p", { class: "mut" }, "Loading..."));
  try { await load(); } catch (e) { list.textContent = ""; list.appendChild(errbox("Could not load notifications: " + e.message)); }
  poll(root, load, 8000);
}

// ---------------------------------------------------------------- usage
function dayKeys(days) {
  const out = [], now = new Date();
  for (let i = days - 1; i >= 0; i--) out.push(new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), now.getUTCDate() - i)).toISOString().slice(0, 10));
  return out;
}
const tokensOf = (g) => (g.input_tokens || 0) + (g.output_tokens || 0);

function barChart(keys, groups, metric, width) {
  const W = Math.max(300, Math.min(900, width || 760)), H = W < 500 ? 200 : 220, L = 52, R = 8, T = 10, B = 26;
  const val = (k) => { const g = groups[k]; return g ? (metric === "cost" ? g.cost_usd || 0 : tokensOf(g)) : 0; };
  const fmt = metric === "cost" ? money : num;
  const max = Math.max(...keys.map(val), 0) || 1;
  // round the axis max up to 1/2/5 * 10^n
  const p = Math.pow(10, Math.floor(Math.log10(max))), f = max / p;
  const top = (f <= 1 ? 1 : f <= 2 ? 2 : f <= 5 ? 5 : 10) * p;
  const iw = W - L - R, ih = H - T - B, bw = iw / keys.length;
  const s = svg("svg", { viewBox: "0 0 " + W + " " + H, class: "act-chart", role: "img", "aria-label": "Daily " + (metric === "cost" ? "cost" : "tokens") });
  for (let i = 0; i <= 4; i++) {
    const y = T + ih - (ih * i) / 4;
    s.append(svg("line", { x1: L, x2: W - R, y1: y, y2: y, class: "act-grid" }), svg("text", { x: L - 6, y: y + 4, class: "act-ax", "text-anchor": "end" }, metric === "cost" ? "$" + ((top * i) / 4).toFixed(top >= 5 ? 0 : 2) : fmt((top * i) / 4)));
  }
  const every = Math.ceil(keys.length / Math.max(3, Math.floor(W / 70)));
  keys.forEach((k, i) => {
    const v = val(k), h = (v / top) * ih, x = L + i * bw;
    const g = groups[k];
    s.append(svg("rect", { x: x + bw * 0.12, y: T + ih - Math.max(h, v > 0 ? 1.5 : 0), width: Math.max(bw * 0.76, 1), height: Math.max(h, v > 0 ? 1.5 : 0), rx: 2, class: "act-col" },
      svg("title", null, k + "\n" + fmt(v) + (g ? "\n" + g.turns + " turns" : ""))));
    if (i % every === (keys.length - 1) % every) s.append(svg("text", { x: x + bw / 2, y: H - 8, class: "act-ax", "text-anchor": "middle" }, k.slice(5)));
  });
  return s;
}

function breakdown(title, groups, label) {
  const rows = Object.entries(groups).sort((a, b) => b[1].cost_usd - a[1].cost_usd);
  const max = Math.max(...rows.map((r) => r[1].cost_usd), 0) || 1;
  return el("section", { class: "card act-bd" }, el("h3", null, title),
    rows.length ? rows.map(([k, g]) => el("div", { class: "act-bdr" },
      el("div", { class: "act-bdn", title: k }, label ? label(k) : k),
      el("div", { class: "act-bdbar", title: money(g.cost_usd) + " . " + g.turns + " turns" }, el("i", { style: "width:" + Math.max(2, (g.cost_usd / max) * 100) + "%" })),
      el("div", { class: "act-bdv" }, money(g.cost_usd)),
      el("div", { class: "act-bdt mut" }, g.turns + " turns . " + num(tokensOf(g)) + " tok"))) : el("p", { class: "mut" }, "No data in this range."));
}

async function mountUsage(root) {
  const st = { days: 14, metric: "cost" };
  const body = el("div", null, el("p", { class: "mut" }, "Loading..."));
  const rng = el("select", { "aria-label": "Range", onchange: (e) => { st.days = +e.target.value; load(); } },
    [[7, "Last 7 days"], [14, "Last 14 days"], [30, "Last 30 days"], [90, "Last 90 days"]].map(([v, l]) => el("option", { value: v, selected: v === st.days }, l)));
  const met = el("select", { "aria-label": "Metric", onchange: (e) => { st.metric = e.target.value; if (st.data) draw(); } },
    el("option", { value: "cost" }, "Cost (USD)"), el("option", { value: "tokens" }, "Tokens (in+out)"));
  root.append(el("div", { class: "act-bar" }, el("h2", null, "Usage"), el("span", { class: "sp" }), met, rng), body);
  async function load() {
    try {
      const q = "?days=" + st.days + "&by=";
      const [d, m, a] = await Promise.all([j("/api/usage" + q + "day"), j("/api/usage" + q + "model"), j("/api/usage" + q + "agent")]);
      st.data = { d, m, a };
      draw();
    } catch (e) { body.textContent = ""; body.appendChild(errbox("Could not load usage: " + e.message)); }
  }
  function draw() {
    const { d, m, a } = st.data, t = d.total || {};
    body.textContent = "";
    if (!t.turns) {
      body.appendChild(el("div", { class: "card act-empty" }, el("h3", null, "No usage recorded"), el("p", { class: "mut" }, "Nothing was run in the last " + st.days + " days. Cost and token totals appear after the first agent turn.")));
      return;
    }
    body.append(
      el("div", { class: "act-stats" },
        stat("Total cost", money(t.cost_usd), t.unpriced_turns ? t.unpriced_turns + " turns unpriced" : "last " + st.days + " days"),
        stat("Turns", num(t.turns), "avg " + money(t.cost_usd / t.turns) + " per turn"),
        stat("Input tokens", num(t.input_tokens)), stat("Output tokens", num(t.output_tokens)),
        stat("Cache read", num(t.cache_read_tokens)), stat("Cache write", num(t.cache_write_tokens))),
      el("section", { class: "card act-chartbox" }, el("h3", null, st.metric === "cost" ? "Cost per day" : "Tokens per day"), barChart(dayKeys(st.days), d.groups || {}, st.metric, body.clientWidth - 30)),
      el("div", { class: "act-two" }, breakdown("By model", m.groups || {}, shortModel), breakdown("By agent", a.groups || {})));
  }
  await load();
  poll(root, load, 30000);
}

// ---------------------------------------------------------------- status
const hist = { load: [], rss: [], free: [] };
function spark(vals, max) {
  const W = 160, H = 34;
  const s = svg("svg", { viewBox: "0 0 " + W + " " + H, class: "act-spark", "aria-hidden": "true", preserveAspectRatio: "none" });
  if (vals.length < 2) return s;
  const lo = max ? 0 : Math.min(...vals), top = max ? Math.max(max, ...vals) : Math.max(...vals);
  const span = top - lo || 1;
  const pts = vals.map((v, i) => (i / (vals.length - 1)) * W + "," + (H - 2 - ((v - lo) / span) * (H - 4))).join(" ");
  s.append(svg("polyline", { points: pts, class: "act-line", fill: "none" }));
  return s;
}
function meter(label, value, pct, sub, series, smax) {
  const p = Math.max(0, Math.min(100, pct || 0));
  return el("div", { class: "card act-meter" },
    el("div", { class: "act-ml" }, el("span", { class: "mut" }, label), el("b", null, value)),
    pct == null ? null : el("div", { class: "act-mbar" + (p > 85 ? " hot" : p > 60 ? " warm" : ""), role: "meter", "aria-valuenow": Math.round(p), "aria-valuemin": 0, "aria-valuemax": 100, "aria-label": label }, el("i", { style: "width:" + p + "%" })),
    el("div", { class: "row act-ms" }, el("span", { class: "mut" }, sub), el("span", { class: "sp" }), series ? spark(series, smax) : null));
}

async function mountStatus(root, ctx) {
  const body = el("div", null, el("p", { class: "mut" }, "Loading..."));
  const live = el("span", { class: "act-live" }, "connecting");
  root.append(el("div", { class: "act-bar" }, el("h2", null, "Status"), el("span", { class: "sp" }), live), body);
  async function load() {
    let s, y, sm;
    try { [s, y, sm] = await Promise.all([j("/api/status"), j("/api/system"), j("/api/summary")]); }
    catch (e) {
      live.className = "act-live bad"; live.textContent = "gateway not responding";
      if (!body.firstChild || body.firstChild.classList.contains("mut")) { body.textContent = ""; body.appendChild(errbox("Could not reach the gateway: " + e.message)); }
      return;
    }
    live.className = "act-live ok"; live.textContent = "live . updated " + new Date().toLocaleTimeString();
    setUnread(s.notifications_unread || 0);
    hist.load.push(y.load_avg || 0); hist.rss.push(y.rss_mb || 0); hist.free.push(y.mem_free_mb || 0);
    for (const k of Object.keys(hist)) if (hist[k].length > 60) hist[k].shift();
    const cpus = y.cpus || 1, cr = sm.cron || {};
    body.textContent = "";
    body.append(
      el("div", { class: "act-stats" },
        stat("Version", "v" + s.version, s.backend + " backend"),
        stat("Uptime", dur(y.uptime_secs), y.os + " " + y.arch),
        stat("Sessions running", String(s.sessions.running), s.sessions.total + " total", s.sessions.running ? "on" : ""),
        stat("Runs active", String(s.runs.active), s.runs.total + " total", s.runs.active ? "on" : ""),
        stat("Pending approvals", String(s.pending_approvals), s.pending_approvals ? "waiting on you" : "none waiting", s.pending_approvals ? "warn" : ""),
        stat("Unread", String(s.notifications_unread), "notifications")),
      el("h3", null, "System"),
      el("div", { class: "act-meters" },
        meter("CPU load (1 min)", (y.load_avg || 0).toFixed(2), ((y.load_avg || 0) / cpus) * 100, "of " + cpus + " cores", hist.load, cpus),
        meter("Gateway memory", (y.rss_mb || 0).toFixed(0) + " MB", ((y.rss_mb || 0) / 1024) * 100, "resident (1 GB scale)", hist.rss),
        meter("Free memory", num(y.mem_free_mb) + " MB", null, "available to the OS", hist.free)),
      el("h3", null, "Scheduler"),
      el("div", { class: "act-stats" },
        stat("Jobs on", String(cr.on || 0), (cr.total || 0) + " total"),
        stat("Paused", String(cr.off || 0), cr.auto_paused ? cr.auto_paused + " auto-paused" : ""),
        stat("Failing", String(cr.failing || 0), (cr.failing_jobs || []).map((f) => f.label || f.id || f).slice(0, 2).join(", "), cr.failing ? "bad" : ""),
        stat("Next run", cr.next ? ago2(cr.next.at) : "-", cr.next ? clip(cr.next.label, 36) : "nothing scheduled")),
      el("div", { class: "row act-links" }, btn("Open schedule", () => ctx.go("schedule"), "sm"), btn("Open inbox", () => ctx.go("activity", "inbox"), "sm")));
  }
  function ago2(ts) {
    const s = (Date.parse(ts) - Date.now()) / 1000;
    return s <= 0 ? "due now" : "in " + dur(s);
  }
  await load();
  poll(root, load, 3000);
}

// ---------------------------------------------------------------- view
const TABS = [["inbox", "Inbox"], ["usage", "Usage"], ["status", "Status"]];
export default {
  id: VIEW_ID, title: "Activity", icon: "📈", order: 80,
  async mount(root, ctx) {
    const cur = TABS.some(([id]) => id === ctx.param) ? ctx.param : "inbox";
    const bar = tabs(TABS, cur, (id) => ctx.go(VIEW_ID, id));
    const un = bar.firstChild;
    if (un) {
      const tn = el("span", { class: "act-tn" });
      const upd = () => { tn.textContent = unread; tn.classList.toggle("hide", !unread); };
      upd(); un.appendChild(tn);
      const h = () => (root.isConnected ? upd() : bus.removeEventListener("unread", h));
      bus.addEventListener("unread", h);
    }
    root.appendChild(bar);
    const pane = el("div", { class: "act-pane" });
    root.appendChild(pane);
    await ({ inbox: mountInbox, usage: mountUsage, status: mountStatus }[cur])(pane, ctx);
  },
};
