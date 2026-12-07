// Chat: session list, streaming transcript, tool cards, inline approvals, mid-turn controls.
import { el, j, post, del, api, readSse, bus, toast, attempt, poll, ago, money, clip, badge } from "/ui/core.js";

/* ------------------------------------------------------------------ markdown (DOM only) */
const INLINE_SRC = /(`+)([^`]+?)\1|\*\*([^*][\s\S]*?)\*\*|~~([\s\S]+?)~~|\*([^\s*](?:[^*\n]*[^\s*])?)\*|\[([^\]\n]+)\]\(((?:https?:\/\/|mailto:)[^\s)]+)\)|(https?:\/\/[^\s<>)\]]+[^\s<>)\].,;:!?'"])/g;

function inline(text, parent) {
  let last = 0, m;
  const re = new RegExp(INLINE_SRC.source, "g"); // per call: inline() recurses
  while ((m = re.exec(text))) {
    if (m.index > last) parent.appendChild(document.createTextNode(text.slice(last, m.index)));
    if (m[2] != null) parent.appendChild(el("code", { class: "chat-ic" }, m[2]));
    else if (m[3] != null) { const b = el("strong"); inline(m[3], b); parent.appendChild(b); }
    else if (m[4] != null) { const s = el("s"); inline(m[4], s); parent.appendChild(s); }
    else if (m[5] != null) { const i = el("em"); inline(m[5], i); parent.appendChild(i); }
    else if (m[7] != null) { const a = link(m[7]); inline(m[6], a); parent.appendChild(a); }
    else parent.appendChild(link(m[8], m[8]));
    last = re.lastIndex;
  }
  if (last < text.length) parent.appendChild(document.createTextNode(text.slice(last)));
  return parent;
}
const link = (href, text) => el("a", { href, target: "_blank", rel: "noopener noreferrer" }, text);

function copyText(t, b) {
  const done = () => { if (b) { const o = b.textContent; b.textContent = "Copied"; setTimeout(() => (b.textContent = o), 1200); } else toast("Copied"); };
  if (navigator.clipboard && window.isSecureContext !== false) navigator.clipboard.writeText(t).then(done, () => legacyCopy(t, done));
  else legacyCopy(t, done);
}
function legacyCopy(t, done) {
  const ta = el("textarea", { style: "position:fixed;opacity:0" }); ta.value = t; document.body.appendChild(ta); ta.select();
  try { document.execCommand("copy"); done(); } catch (e) { toast("Copy failed", true); }
  ta.remove();
}

const LI = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/;
const TSEP = /^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)*\|?\s*$/;
const isBlockStart = (l) => /^\s*(`{3,}|~{3,})/.test(l) || /^#{1,6}\s/.test(l) || /^\s*>/.test(l) || LI.test(l) || /^\s*([-*_])(\s*\1){2,}\s*$/.test(l);
const cells = (l) => l.trim().replace(/^\|/, "").replace(/\|$/, "").split("|").map((c) => c.trim());

function codeBlock(lang, code) {
  const head = el("div", { class: "chat-code-h" }, el("span", null, lang || "text"), el("span", { class: "sp" }),
    el("button", { class: "chat-copy", type: "button", onclick: (e) => copyText(code, e.currentTarget) }, "Copy"));
  return el("div", { class: "chat-code" }, head, el("pre", null, el("code", null, code)));
}

function blocks(lines, root) {
  let i = 0;
  const n = lines.length;
  while (i < n) {
    const l = lines[i];
    let m;
    if (/^\s*$/.test(l)) { i++; continue; }
    if ((m = l.match(/^\s*(`{3,}|~{3,})\s*([\w+#.-]*)/))) {
      const fence = m[1], body = [];
      i++;
      while (i < n && !(lines[i].trim().startsWith(fence) && /^\s*(`{3,}|~{3,})\s*$/.test(lines[i]))) body.push(lines[i++]);
      i++;
      root.appendChild(codeBlock(m[2], body.join("\n")));
    } else if ((m = l.match(/^(#{1,6})\s+(.*?)\s*#*$/))) {
      root.appendChild(inline(m[2], el("h" + Math.min(6, m[1].length + 1), { class: "chat-h" })));
      i++;
    } else if (/^\s*([-*_])(\s*\1){2,}\s*$/.test(l)) { root.appendChild(el("hr")); i++; }
    else if (/^\s*>/.test(l)) {
      const q = [];
      while (i < n && /^\s*>/.test(lines[i])) q.push(lines[i++].replace(/^\s*>\s?/, ""));
      const bq = el("blockquote"); blocks(q, bq); root.appendChild(bq);
    } else if (l.includes("|") && i + 1 < n && TSEP.test(lines[i + 1]) && lines[i + 1].includes("-")) {
      const head = cells(l), rows = [];
      i += 2;
      while (i < n && lines[i].includes("|") && lines[i].trim()) rows.push(cells(lines[i++]));
      const t = el("table", null, el("thead", null, el("tr", null, head.map((c) => inline(c, el("th"))))),
        el("tbody", null, rows.map((r) => el("tr", null, head.map((_, k) => inline(r[k] || "", el("td")))))));
      root.appendChild(el("div", { class: "chat-tw" }, t));
    } else if ((m = l.match(LI))) {
      i = parseList(lines, i, root);
    } else {
      const p = [l];
      i++;
      while (i < n && lines[i].trim() && !isBlockStart(lines[i]) && !(lines[i].includes("|") && i + 1 < n && TSEP.test(lines[i + 1]))) p.push(lines[i++]);
      root.appendChild(inline(p.join("\n"), el("p", { class: "chat-p" })));
    }
  }
}

function parseList(lines, i, root) {
  const n = lines.length, first = lines[i].match(LI), base = first[1].length;
  const ordered = /\d/.test(first[2]);
  const list = el(ordered ? "ol" : "ul", { class: "chat-ul" });
  if (ordered && parseInt(first[2], 10) !== 1) list.start = parseInt(first[2], 10);
  let item = null, buf = [];
  const flush = () => {
    if (!item) return;
    const ind = Math.min(...buf.filter((b) => b.trim()).map((b) => b.length - b.trimStart().length), 1e9);
    if (buf.some((b) => b.trim())) blocks(buf.map((b) => b.slice(Math.min(ind, b.length - b.trimStart().length))), item);
    list.appendChild(item); item = null; buf = [];
  };
  while (i < n) {
    const l = lines[i];
    if (!l.trim()) {
      let k = i; while (k < n && !lines[k].trim()) k++;
      if (k < n && item && ((LI.test(lines[k]) && lines[k].match(LI)[1].length >= base && (lines[k].match(LI)[1].length > base || /\d/.test(lines[k].match(LI)[2]) === ordered)) || lines[k].length - lines[k].trimStart().length > base)) {
        if (!(LI.test(lines[k]) && lines[k].match(LI)[1].length === base)) buf.push("");
        i = k; continue;
      }
      break;
    }
    const m = l.match(LI);
    if (m && m[1].length <= base) {
      if (m[1].length < base || /\d/.test(m[2]) !== ordered) break;
      flush(); item = el("li"); inline(m[3], item);
    } else if (item && l.length - l.trimStart().length > base) buf.push(l);
    else break;
    i++;
  }
  flush();
  root.appendChild(list);
  return i;
}

function md(text) {
  const root = el("div", { class: "chat-md" });
  blocks(String(text || "").replace(/\r\n/g, "\n").split("\n"), root);
  return root;
}

export { md };
/* ------------------------------------------------------------------ small helpers */
const kfmt = (n) => (n >= 1e6 ? (n / 1e6).toFixed(1) + "M" : n >= 1e3 ? (n / 1e3).toFixed(n >= 1e4 ? 0 : 1) + "k" : String(n || 0));
const dur = (ms) => (ms < 1000 ? ms + "ms" : ms < 60000 ? (ms / 1000).toFixed(1) + "s" : Math.floor(ms / 60000) + "m" + Math.round((ms % 60000) / 1000) + "s");
const pretty = (v) => { try { return JSON.stringify(v, null, 2); } catch (e) { return String(v); } };
function argSummary(input) {
  if (input == null) return "";
  if (typeof input !== "object") return clip(input, 90);
  for (const k of ["command", "path", "file_path", "pattern", "query", "url", "name", "prompt", "text", "task", "agent"]) {
    if (typeof input[k] === "string" && input[k]) return clip(input[k].replace(/\s+/g, " "), 90);
  }
  const ks = Object.keys(input);
  if (!ks.length) return "";
  const v = input[ks[0]];
  return clip(ks[0] + "=" + (typeof v === "string" ? v : JSON.stringify(v)), 90);
}
const shortModel = (m) => String(m).replace(/^(us|eu|apac|global)\./, "").replace(/^anthropic\./, "").replace(/-v\d+:\d+$/, "").replace(/-20\d{6}$/, "");
const sessTitle = (s) => (s && s.title && s.title.trim()) || "New session";

const COMMANDS = [
  ["/help", "List the slash commands"],
  ["/new", "Start a new session  (/new <agent>)"],
  ["/side", "Ask a side question without touching the transcript  (/side <question>)"],
  ["/steer", "Inject guidance into the running turn  (/steer <text>)"],
  ["/queue", "Queue a message for after the running turn  (/queue <text>)"],
  ["/stop", "Cancel the running turn"],
  ["/model", "Show the model serving this session"],
  ["/clear", "Clear this view (the stored transcript is untouched)"],
];

/* ------------------------------------------------------------------ per-session state (survives view remounts) */
const SESS = new Map();
function sess(id) {
  if (!SESS.has(id)) SESS.set(id, { id, log: el("div", { class: "chat-inner" }), loaded: false, busy: false, ctl: null, tools: new Map(), seg: null, think: null, assistant: null,
    meta: null, total: 0, first: 0, model: null, ctx: null, usage: null, draft: "", scroll: null, running: false, last: 0 });
  return SESS.get(id);
}
let UI = null; // the mounted view's controller

/* ------------------------------------------------------------------ transcript building */
function userBubble(text, cls) { return el("div", { class: "chat-msg user" + (cls ? " " + cls : "") }, el("div", { class: "chat-who" }, "You"), el("div", { class: "chat-utext" }, text)); }
function note(text, kind) { return el("div", { class: "chat-note " + (kind || "") }, text); }

function toolCard(name, input) {
  const status = el("span", { class: "chat-tstat" });
  const inp = el("pre", { class: "chat-tin" }, typeof input === "object" && input && Object.keys(input).length === 1 && typeof input.command === "string" ? input.command : pretty(input));
  const out = el("div", { class: "chat-tout hide" });
  const card = el("details", { class: "chat-tool running" },
    el("summary", null, el("span", { class: "chat-tdot" }), el("b", null, name), el("span", { class: "chat-targ" }, argSummary(input)), el("span", { class: "sp" }), status),
    el("div", { class: "chat-tbody" }, el("div", { class: "chat-tlab" }, "Input"), inp, out));
  return { card, status, out, name, start: Date.now() };
}
function finishTool(t, output, isErr, ms) {
  t.card.classList.remove("running"); t.card.classList.add(isErr ? "err" : "ok");
  t.status.textContent = (isErr ? "error" : "done") + (ms != null ? " · " + dur(ms) : "");
  t.out.classList.remove("hide"); t.out.textContent = "";
  t.out.appendChild(el("div", { class: "chat-tlab" }, isErr ? "Error" : "Result"));
  t.out.appendChild(el("pre", { class: "chat-tres" }, output || "(no output)"));
}

/** Render stored messages (Message{role,content:[Block]}) into `into`; tool results are paired by id. */
function renderMessages(msgs, into) {
  const tools = new Map();
  let wrap = null;
  for (const m of msgs) {
    const blocksIn = m.content || [];
    if (m.role === "user") {
      const texts = blocksIn.filter((b) => b.type === "text").map((b) => b.text).join("\n");
      for (const b of blocksIn) if (b.type === "tool_result") { const t = tools.get(b.tool_use_id); if (t) finishTool(t, b.content, b.is_error, null); else into.appendChild(note("Tool result: " + clip(b.content, 300))); }
      if (texts.trim()) { into.appendChild(userBubble(texts)); wrap = null; }
    } else {
      const fresh = !wrap;
      if (fresh) wrap = el("div", { class: "chat-msg asst" });
      let any = false;
      for (const b of blocksIn) {
        if (b.type === "text" && b.text.trim()) { wrap.appendChild(md(b.text)); any = true; }
        else if (b.type === "tool_use") { const t = toolCard(b.name, b.input); tools.set(b.id, t); wrap.appendChild(t.card); any = true; }
      }
      if (any && fresh) { wrap.insertBefore(el("div", { class: "chat-who" }, "Assistant"), wrap.firstChild); into.appendChild(wrap); }
      else if (!any && fresh) wrap = null;
    }
  }
  // Tool calls whose result never arrived keep a neutral look.
  for (const t of tools.values()) if (t.out.classList.contains("hide")) t.card.classList.remove("running");
}

/* ------------------------------------------------------------------ live turn */
function assistantBox(s) {
  if (!s.assistant || !s.assistant.isConnected) {
    s.assistant = el("div", { class: "chat-msg asst" }, el("div", { class: "chat-who" }, "Assistant"));
    s.log.appendChild(s.assistant); s.seg = null; s.think = null;
  }
  return s.assistant;
}
const touch = (s) => { if (UI && UI.cur === s.id) UI.after(); };

function renderSeg(s) {
  if (!s.seg) return;
  if (s.seg.raf) return;
  s.seg.raf = requestAnimationFrame(() => {
    if (!s.seg) return;
    s.seg.raf = 0;
    const nu = md(s.seg.text); nu.classList.add("chat-live");
    s.seg.node.replaceWith(nu); s.seg.node = nu;
    touch(s);
  });
}

function onEvent(s, name, d) {
  const box = () => assistantBox(s);
  switch (name) {
    case "text":
      if (!s.seg) { const node = el("div", { class: "chat-md" }); box().appendChild(node); s.seg = { text: "", node, raf: 0 }; s.think = null; }
      s.seg.text += d.text || ""; renderSeg(s); break;
    case "thinking":
      if (!s.think) { const body = el("div", { class: "chat-tkbody" }); const det = el("details", { class: "chat-think" }, el("summary", null, "Thinking…"), body); box().appendChild(det); s.think = { det, body, text: "" }; s.seg = null; }
      s.think.text += d.text || ""; s.think.body.textContent = s.think.text; touch(s); break;
    case "tool_start": {
      flushSeg(s);
      const t = toolCard(d.name, d.input); s.tools.set(d.id, t); box().appendChild(t.card); s.think = null; touch(s); break;
    }
    case "tool_end": {
      const t = s.tools.get(d.id);
      if (t) { finishTool(t, d.output, d.is_error, Date.now() - t.start); if (d.is_error) t.card.open = true; }
      s.seg = null; touch(s); break;
    }
    case "notice": s.log.appendChild(note(d.text)); s.assistant = null; s.seg = null; touch(s); break;
    case "approval": if (d.id) approvalCard(s, d); break;
    case "approval_resolved": resolveApproval(d.id, d.approved, d.timeout ? "timed out" : d.cancelled ? "cancelled" : null); break;
    case "context": s.ctx = d; touch(s); break;
    case "stats": s.lastStats = d; if (d.model) s.model = d.served_model || d.model; touch(s); break;
    case "error": s.log.appendChild(note("Error: " + (d.message || "turn failed"), "bad")); s.assistant = null; s.seg = null; touch(s); break;
    default: break;
  }
}
function flushSeg(s) {
  if (s.seg) { if (s.seg.raf) cancelAnimationFrame(s.seg.raf); s.seg.raf = 0; const nu = md(s.seg.text); s.seg.node.replaceWith(nu); s.seg = null; }
}
function statsLine(st) {
  const parts = [];
  if (st.duration_ms) parts.push(dur(st.duration_ms));
  parts.push(kfmt(st.input_tokens + (st.cache_read_tokens || 0) + (st.cache_write_tokens || 0)) + " in / " + kfmt(st.output_tokens) + " out");
  if (st.cost_usd != null) parts.push(money(st.cost_usd));
  if (st.model) parts.push(shortModel(st.served_model || st.model));
  return parts.join(" · ");
}

const approvalCards = new Map();
function approvalCard(s, a) {
  flushSeg(s);
  const status = el("span", { class: "chat-astat hide" });
  const actions = el("div", { class: "chat-aact" });
  const card = el("div", { class: "chat-appr" },
    el("div", { class: "chat-ah" }, el("span", null, "Approval needed"), el("b", null, a.tool), el("span", { class: "sp" }), status),
    a.reason ? el("div", { class: "mut chat-areason" }, a.reason) : null,
    el("pre", { class: "chat-ain" }, typeof a.input === "object" && a.input && typeof a.input.command === "string" ? a.input.command : pretty(a.input)), actions);
  for (const [label, approve, always, cls] of [["Allow", true, false, "primary"], ["Always", true, true, ""], ["Deny", false, false, "danger"]]) {
    actions.appendChild(el("button", { class: "btn sm " + cls, type: "button", onclick: (e) => {
      actions.querySelectorAll("button").forEach((b) => (b.disabled = true));
      attempt(post("/api/approvals/" + encodeURIComponent(a.id), { approve, always }).then(() => resolveApproval(a.id, approve, always ? "always allowed" : null)))
        .then(() => actions.querySelectorAll("button").forEach((b) => (b.disabled = false)));
    } }, label));
  }
  approvalCards.set(a.id, { card, actions, status });
  (s.assistant && s.assistant.isConnected ? s.assistant : s.log).appendChild(card);
  s.seg = null; s.think = null;
  touch(s);
}
function resolveApproval(id, approved, extra) {
  const c = approvalCards.get(id);
  if (!c || c.done) return;
  c.done = true;
  c.card.classList.add(approved ? "ok" : "no");
  c.status.classList.remove("hide");
  c.status.textContent = extra || (approved ? "allowed" : "denied");
  c.actions.classList.add("hide");
}

async function runTurn(s, text) {
  s.busy = true; s.ctl = new AbortController(); s.assistant = null; s.seg = null; s.think = null; s.lastStats = null;
  s.log.appendChild(userBubble(text)); touch(s); if (UI) UI.stick();
  if (UI) UI.sessionsChanged();
  try {
    const r = await api("/api/sessions/" + encodeURIComponent(s.id) + "/turns", { method: "POST", body: { text }, headers: { Accept: "text/event-stream" }, signal: s.ctl.signal });
    if (!r.ok) {
      let msg = "HTTP " + r.status;
      try { const d = await r.json(); msg = (d.error && d.error.message) || msg; } catch (e) {}
      if (r.status === 409) { s.log.lastChild.remove(); s.running = true; s.busy = false; UI && UI.draftBack(text); toast("A turn is already running in this session.", true); touch(s); return; }
      throw new Error(msg);
    }
    await readSse(r, (name, d) => { if (name === "done") return; onEvent(s, name, d); });
  } catch (e) {
    if (e.name !== "AbortError") { s.log.appendChild(note("Error: " + e.message, "bad")); s.assistant = null; }
  } finally {
    flushSeg(s);
    for (const t of s.tools.values()) if (t.card.classList.contains("running")) { t.card.classList.remove("running"); t.status.textContent = "interrupted"; }
    s.tools.clear();
    if (s.lastStats && s.assistant && s.assistant.isConnected) s.assistant.appendChild(el("div", { class: "chat-stats" }, statsLine(s.lastStats)));
    s.busy = false; s.ctl = null; s.assistant = null;
    touch(s);
    if (UI) { UI.sessionsChanged(); UI.loadUsage(s); }
  }
}

/* ------------------------------------------------------------------ the view */
export default {
  id: "chat", title: "Chat", icon: "💬", order: 10, flush: true,
  async mount(root, ctx) {
    let list = [], results = null, agents = [], q = "", cur = null, running = new Set(), poller = 0;
    let stuck = true;

    // ---- DOM skeleton
    const search = el("input", { type: "search", placeholder: "Search sessions…", class: "chat-search", "aria-label": "Search sessions" });
    const agentSel = el("select", { class: "chat-agentsel", "aria-label": "Agent" });
    const newPanel = el("div", { class: "chat-newp hide" }, el("label", { class: "mut" }, "Agent"), agentSel,
      el("div", { class: "row" }, el("button", { class: "btn primary sm", type: "button", onclick: () => createSession(agentSel.value) }, "Create"), el("button", { class: "btn sm", type: "button", onclick: () => newPanel.classList.add("hide") }, "Cancel")));
    const listBox = el("div", { class: "chat-slist", role: "list" });
    const side = el("div", { class: "chat-list" },
      el("div", { class: "chat-lh" }, search, el("button", { class: "btn primary", type: "button", title: "New session", onclick: openNew }, "+ New")), newPanel, listBox);

    const hTitle = el("div", { class: "chat-ht" }), hMeta = el("div", { class: "chat-hm" });
    const meterFill = el("i"), meter = el("span", { class: "meter chat-meter hide", title: "Context window use" }, meterFill), meterTxt = el("span", { class: "mut chat-mtxt hide" });
    const costTxt = el("span", { class: "mut chat-cost hide", title: "Session spend" });
    const header = el("div", { class: "chat-head hide" },
      el("button", { class: "btn sm chat-menu", type: "button", onclick: () => side.classList.toggle("open") }, "☰"),
      el("div", { class: "chat-hl" }, hTitle, hMeta), el("span", { class: "sp" }), meter, meterTxt, costTxt,
      el("button", { class: "btn sm danger", type: "button", title: "Delete session", onclick: () => delSession(cur) }, "Delete"));
    const scroll = el("div", { class: "chat-scroll", onscroll: () => { stuck = scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 70; jump.classList.toggle("hide", stuck); } });
    const jump = el("button", { class: "btn sm chat-jump hide", type: "button", onclick: () => { stick(); } }, "↓ Latest");
    const empty = el("div", { class: "chat-empty" });
    const ta = el("textarea", { class: "chat-ta", rows: 1, placeholder: "Message…  (/ commands, @ files, Shift+Enter newline)", "aria-label": "Message" });
    const pop = el("div", { class: "chat-pop hide", role: "listbox" });
    const btnSend = el("button", { class: "btn primary", type: "button", onclick: () => submit() }, "Send");
    const btnStop = el("button", { class: "btn danger hide", type: "button", onclick: () => stopTurn() }, "Stop");
    const btnSteer = el("button", { class: "btn hide", type: "button", title: "Inject into the running turn (Ctrl/Cmd+Enter)", onclick: () => midTurn("steer") }, "Steer");
    const btnQueue = el("button", { class: "btn hide", type: "button", title: "Run after the current turn (Enter)", onclick: () => midTurn("queue") }, "Queue");
    const hint = el("div", { class: "chat-hint mut" });
    const composer = el("div", { class: "chat-comp hide" }, pop, el("div", { class: "chat-cr" }, ta, el("div", { class: "chat-cb" }, btnSend, btnStop, btnSteer, btnQueue)), hint);
    const main = el("div", { class: "main chat-main" }, header, el("div", { class: "chat-sw" }, scroll, jump), composer);
    root.appendChild(el("div", { class: "split chat" }, side, main));
    scroll.appendChild(empty);

    // ---- helpers
    function stick() { scroll.scrollTop = scroll.scrollHeight; stuck = true; jump.classList.add("hide"); }
    function curSess() { return cur ? sess(cur) : null; }
    function setHint() {
      const s = curSess();
      hint.textContent = s && s.busy ? "Turn running — Enter queues, Ctrl/Cmd+Enter steers, Stop cancels." : "";
    }
    function sizeTa() { ta.style.height = "auto"; ta.style.height = Math.min(ta.scrollHeight, 200) + "px"; }
    function draftBack(t) { ta.value = t; sizeTa(); }

    function metaOf(id) { return list.find((x) => x.id === id) || (results && results.find((x) => x.id === id)) || null; }

    function refreshHeader() {
      const s = curSess();
      if (!s) { header.classList.add("hide"); return; }
      header.classList.remove("hide");
      const m = s.meta || metaOf(s.id) || {};
      hTitle.textContent = sessTitle(m);
      hMeta.textContent = "";
      hMeta.appendChild(badge(m.agent || "agent"));
      const model = s.model || m.model_pin || (agents.find((a) => a.name === m.agent) || {}).model;
      if (model && model !== "auto") hMeta.appendChild(badge(shortModel(model)));
      if (m.backend) hMeta.appendChild(badge(m.backend));
      if (s.busy || s.running) hMeta.appendChild(badge("running", "run"));
      if (m.cwd) hMeta.appendChild(el("span", { class: "mut chat-cwd", title: m.cwd }, m.cwd));
      const pct = s.ctx && s.ctx.pct != null ? Math.max(0, Math.min(100, s.ctx.pct)) : null;
      meter.classList.toggle("hide", pct == null); meterTxt.classList.toggle("hide", pct == null);
      if (pct != null) { meterFill.style.width = pct + "%"; meterFill.className = pct > 85 ? "hot" : pct > 65 ? "warm" : ""; meterTxt.textContent = Math.round(pct) + "% · " + kfmt(s.ctx.used) + "/" + kfmt(s.ctx.window); meter.title = "Context window: " + kfmt(s.ctx.used) + " of " + kfmt(s.ctx.window) + " tokens"; }
      const u = s.usage;
      costTxt.classList.toggle("hide", !u);
      if (u) costTxt.textContent = money(u.cost_usd) + " · " + u.turns + (u.turns === 1 ? " turn" : " turns");
    }
    function refreshComposer() {
      const s = curSess(), busy = !!(s && (s.busy || s.running));
      composer.classList.toggle("hide", !s);
      btnSend.classList.toggle("hide", busy);
      for (const b of [btnStop, btnSteer, btnQueue]) b.classList.toggle("hide", !busy);
      setHint();
    }
    function after() {
      refreshHeader(); refreshComposer();
      empty.classList.toggle("hide", !!cur);
      if (stuck) scroll.scrollTop = scroll.scrollHeight; else jump.classList.remove("hide");
    }

    // ---- session list
    function groupRow(label) { return el("div", { class: "chat-grp" }, label); }
    function row(s, snippet) {
      const run = running.has(s.id) || (SESS.get(s.id) || {}).busy;
      return el("div", { class: "li chat-li" + (s.id === cur ? " on" : ""), role: "listitem", tabindex: 0, onclick: () => open(s.id), onkeydown: (e) => { if (e.key === "Enter") open(s.id); } },
        el("span", { class: "chat-dot" + (run ? " run" : ""), title: run ? "Running" : "" }),
        el("div", { class: "chat-lt" }, el("div", { class: "chat-ltitle" }, sessTitle(s)), el("small", null, [s.agent, s.updated ? ago(s.updated) : ""].filter(Boolean).join(" · ")), snippet ? el("small", { class: "chat-snip" }, snippet) : null));
    }
    function renderList() {
      listBox.textContent = "";
      if (results) {
        if (!results.length) listBox.appendChild(el("p", { class: "mut chat-lempty" }, "No sessions match “" + q + "”."));
        for (const s of results) listBox.appendChild(row(s, clip(s.snippet, 90)));
        return;
      }
      if (!list.length) { listBox.appendChild(el("div", { class: "chat-lempty" }, el("p", { class: "mut" }, "No sessions yet."), el("button", { class: "btn primary", type: "button", onclick: openNew }, "Start one"))); return; }
      const sorted = list.slice().sort((a, b) => String(b.updated).localeCompare(String(a.updated)));
      const run = sorted.filter((s) => running.has(s.id) || (SESS.get(s.id) || {}).busy), rest = sorted.filter((s) => !run.includes(s));
      if (run.length) { listBox.appendChild(groupRow("Running")); run.forEach((s) => listBox.appendChild(row(s))); }
      if (rest.length) { if (run.length) listBox.appendChild(groupRow("Recent")); rest.forEach((s) => listBox.appendChild(row(s))); }
    }
    async function loadList() {
      const l = await j("/api/sessions");
      list = l; running = new Set(l.filter((s) => s.running).map((s) => s.id));
      if (cur) { const m = l.find((x) => x.id === cur); const s = SESS.get(cur); if (m && s) { s.meta = Object.assign(s.meta || {}, m); s.running = m.running && !s.busy; } }
      if (!results) renderList();
      if (cur) after();
    }
    let st = 0;
    search.addEventListener("input", () => {
      clearTimeout(st);
      st = setTimeout(async () => {
        q = search.value.trim();
        if (!q) { results = null; renderList(); return; }
        try { const d = await j("/api/sessions/search?q=" + encodeURIComponent(q) + "&limit=30"); if (q === search.value.trim()) { results = d.results; renderList(); } }
        catch (e) { toast(e.message, true); }
      }, 250);
    });
    search.addEventListener("keydown", (e) => { if (e.key === "Escape") { search.value = ""; q = ""; results = null; renderList(); } });

    async function openNew() {
      if (!agents.length) { try { agents = await j("/api/agents"); } catch (e) { toast(e.message, true); } }
      agentSel.textContent = "";
      agents.forEach((a) => agentSel.appendChild(el("option", { value: a.name, title: a.description || "" }, a.name + (a.model ? " (" + a.model + ")" : ""))));
      newPanel.classList.toggle("hide");
      side.classList.add("open");
    }
    async function createSession(agent) {
      const s = await attempt(post("/api/sessions", agent ? { agent } : {}));
      if (!s) return null;
      newPanel.classList.add("hide");
      await attempt(loadList());
      await open(s.id);
      ta.focus();
      return s;
    }
    async function delSession(id) {
      if (!id) return;
      const m = metaOf(id) || {};
      if (!confirm("Delete session “" + sessTitle(m) + "”? This cannot be undone.")) return;
      const ok = await attempt(del("/api/sessions/" + encodeURIComponent(id)).then(() => true));
      if (!ok) return;
      SESS.delete(id);
      if (cur === id) { cur = null; scroll.textContent = ""; scroll.appendChild(empty); history.replaceState(null, "", "#/chat"); }
      toast("Session deleted");
      await attempt(loadList()); after(); renderList();
    }

    // ---- opening / loading a session
    async function open(id, fromHash) {
      const prev = curSess();
      if (prev) { prev.draft = ta.value; prev.scroll = stuck ? null : scroll.scrollTop; }
      cur = id; stuck = true;
      const s = sess(id);
      side.classList.remove("open");
      if (!fromHash) history.replaceState(null, "", "#/chat/" + id);
      scroll.textContent = ""; scroll.appendChild(s.log);
      ta.value = s.draft || ""; sizeTa();
      renderList(); after();
      clearInterval(poller);
      if (!s.loaded && !s.busy) await attempt(loadHistory(s, true));
      if (cur !== id) return;
      loadUsage(s);
      if (s.scroll != null) scroll.scrollTop = s.scroll; else stick();
      after();
      poller = setInterval(() => { if (!root.isConnected) return clearInterval(poller); if (cur === id && s.running && !s.busy && !document.hidden) attempt(refreshRunning(s)); }, 2500);
    }
    async function fetchSession(s) {
      const d = await j("/api/sessions/" + encodeURIComponent(s.id) + "?limit=200");
      s.meta = Object.assign(s.meta || {}, d.meta); s.total = d.total; s.first = d.total - d.messages.length; s.running = d.running && !s.busy;
      return d;
    }
    async function loadHistory(s, withMore) {
      let d;
      try { d = await fetchSession(s); }
      catch (e) {
        if (/no such session/i.test(e.message)) { SESS.delete(s.id); cur = null; history.replaceState(null, "", "#/chat"); scroll.textContent = ""; scroll.appendChild(empty); toast("That session no longer exists.", true); after(); return; }
        throw e;
      }
      s.log.textContent = "";
      if (withMore && s.first > 0) s.log.appendChild(moreButton(s));
      renderMessages(d.messages, s.log);
      if (!d.messages.length) s.log.appendChild(el("div", { class: "chat-start" }, el("h3", null, "New conversation"), el("p", { class: "mut" }, "Ask " + ((s.meta && s.meta.agent) || "the agent") + " to do something. Type / for commands or @ to mention a file.")));
      s.loaded = true;
    }
    function moreButton(s) {
      const b = el("button", { class: "btn sm chat-more", type: "button", onclick: async () => {
        b.disabled = true;
        const d = await attempt(j("/api/sessions/" + encodeURIComponent(s.id) + "/messages?before=" + s.first + "&limit=100"));
        if (!d) { b.disabled = false; return; }
        const frag = el("div"); renderMessages(d.messages, frag);
        const h = scroll.scrollHeight - scroll.scrollTop;
        b.after(...frag.childNodes); s.first = d.start;
        if (!d.has_more) b.remove(); else b.disabled = false;
        scroll.scrollTop = scroll.scrollHeight - h; stuck = false;
      } }, "Load earlier messages");
      return b;
    }
    async function refreshRunning(s) {
      const before = s.total, wasRunning = s.running;
      const d = await fetchSession(s);
      if (d.total !== before || wasRunning !== s.running) {
        s.log.textContent = ""; if (s.first > 0) s.log.appendChild(moreButton(s));
        renderMessages(d.messages, s.log);
        if (s.running) s.log.appendChild(note("Running in another client…"));
        loadUsage(s);
      }
      after();
    }
    async function loadUsage(s) {
      try { const u = await j("/api/usage?session=" + encodeURIComponent(s.id) + "&days=3650"); s.usage = u.total && u.total.turns ? u.total : null; if (cur === s.id) refreshHeader(); } catch (e) {}
    }

    // ---- sending
    function sysNote(text, kind) { const s = curSess(); if (!s) return; const st = s.log.querySelector(".chat-start"); if (st) st.remove(); s.log.appendChild(note(text, kind)); stick(); }
    async function ensureSession(agent) {
      if (cur) return curSess();
      const s = await createSession(agent);
      return s ? sess(s.id) : null;
    }
    async function submit() {
      const text = ta.value.trim();
      if (!text) return;
      const s = curSess();
      if (s && (s.busy || s.running)) { return midTurn("queue"); }
      closePop();
      if (text.startsWith("/")) { const handled = await slash(text); if (handled) { ta.value = ""; sizeTa(); return; } }
      ta.value = ""; sizeTa();
      const t = await ensureSession();
      if (!t) { ta.value = text; return; }
      t.draft = "";
      if (!t.loaded) t.loaded = true;
      if (t.log.querySelector(".chat-start")) t.log.querySelector(".chat-start").remove();
      runTurn(t, text);
    }
    async function midTurn(kind, textArg) {
      const s = curSess(); const t = (textArg || ta.value).trim();
      if (!s || !t) return;
      const r = await attempt(post("/api/sessions/" + encodeURIComponent(s.id) + "/" + kind, { text: t }));
      if (!r) return;
      if (!textArg) { ta.value = ""; sizeTa(); }
      s.log.appendChild(userBubble(t, kind === "steer" ? "steer" : "queued"));
      s.log.lastChild.querySelector(".chat-who").textContent = kind === "steer" ? "You (steering)" : "You (queued" + (r.position ? " #" + r.position : "") + ")";
      stick();
    }
    async function stopTurn() {
      const s = curSess(); if (!s) return;
      await attempt(post("/api/sessions/" + encodeURIComponent(s.id) + "/cancel"));
      if (s.ctl) { /* the server closes the stream with a final event; keep reading so partial output is kept */ }
    }
    async function slash(text) {
      const [cmd, ...rest] = text.split(/\s+/); const arg = rest.join(" ").trim();
      const s = curSess();
      switch (cmd.toLowerCase()) {
        case "/help": {
          if (!s) { toast(COMMANDS.map(([c, d]) => c + " – " + d).join("\n")); return true; }
          sysNote("Commands:\n" + COMMANDS.map(([c, d]) => c + "  " + d).join("\n") + "\n\n@path mentions a file; Shift+Enter inserts a newline.");
          return true;
        }
        case "/new": { if (arg && !agents.length) agents = await j("/api/agents").catch(() => []); if (arg && !agents.find((a) => a.name === arg)) { toast("Unknown agent “" + arg + "”.", true); return true; } await createSession(arg); return true; }
        case "/clear": if (s) { s.log.textContent = ""; s.log.appendChild(note("View cleared. The stored transcript is unchanged.")); } return true;
        case "/stop": if (s && (s.busy || s.running)) await stopTurn(); else toast("Nothing is running."); return true;
        case "/model": {
          if (!s) { toast("Open a session first."); return true; }
          const m = s.meta || {}; const a = agents.find((x) => x.name === m.agent) || {};
          sysNote("Model: " + (s.model || m.model_pin || a.model || "backend default") + "  (backend: " + (m.backend || "?") + "). Switching models mid-session is not exposed by the gateway; set it on the agent.");
          return true;
        }
        case "/steer": case "/queue": if (!arg) { toast("Usage: " + cmd + " <text>", true); return true; } if (!s || !(s.busy || s.running)) { toast("No turn is running; send a normal message.", true); return true; } await midTurn(cmd.slice(1), arg); return true;
        case "/side": {
          if (!arg) { toast("Usage: /side <question>", true); return true; }
          const t = await ensureSession(); if (!t) return true;
          const wrap = el("div", { class: "chat-msg side" }, el("div", { class: "chat-who" }, "Side question"), el("div", { class: "chat-utext" }, arg), el("div", { class: "chat-sideans mut" }, "Thinking…"));
          t.log.appendChild(wrap); stick();
          try { const r = await j("/api/sessions/" + encodeURIComponent(t.id) + "/side", { method: "POST", body: { question: arg } }); wrap.lastChild.textContent = ""; wrap.lastChild.className = "chat-sideans"; wrap.lastChild.appendChild(r.stopped ? el("em", null, "(stopped)") : md(r.answer || "")); }
          catch (e) { wrap.lastChild.textContent = "Error: " + e.message; wrap.lastChild.className = "chat-sideans bad"; }
          touch(t); return true;
        }
        default: toast("Unknown command " + cmd + ". Try /help.", true); return true;
      }
    }

    // ---- popups: slash commands and @ mentions
    let popItems = [], popIdx = 0, popKind = null, mentionTok = null, mentionSeq = 0;
    function closePop() { pop.classList.add("hide"); popItems = []; popKind = null; }
    function showPop(items, kind) {
      popItems = items; popKind = kind; popIdx = 0;
      pop.textContent = "";
      if (!items.length) { pop.classList.add("hide"); return; }
      items.forEach((it, k) => pop.appendChild(el("div", { class: "chat-pi" + (k === 0 ? " on" : ""), role: "option", onmousedown: (e) => { e.preventDefault(); choose(k); } },
        el("span", { class: "chat-pl" }, it.label), it.desc ? el("small", { class: "mut" }, it.desc) : null)));
      pop.classList.remove("hide");
    }
    function movePop(d) { popIdx = (popIdx + d + popItems.length) % popItems.length; [...pop.children].forEach((c, k) => { c.classList.toggle("on", k === popIdx); if (k === popIdx) c.scrollIntoView({ block: "nearest" }); }); }
    function choose(k) {
      const it = popItems[k]; if (!it) return;
      if (popKind === "slash") { ta.value = it.value + " "; closePop(); }
      else if (mentionTok) {
        const v = ta.value, tail = v.slice(mentionTok.end);
        const ins = "@" + it.value + (it.dir ? "" : " ");
        ta.value = v.slice(0, mentionTok.start) + ins + tail;
        const pos = mentionTok.start + ins.length; ta.setSelectionRange(pos, pos);
        closePop(); if (it.dir) updatePop();
      }
      sizeTa(); ta.focus();
    }
    async function updatePop() {
      const v = ta.value, caret = ta.selectionStart;
      if (v.startsWith("/") && !/\s/.test(v.slice(0, caret)) && caret === v.length) {
        mentionTok = null;
        showPop(COMMANDS.filter(([c]) => c.startsWith(v.toLowerCase())).map(([c, d]) => ({ label: c, desc: d, value: c })), "slash"); return;
      }
      const m = /(^|\s)@([^\s]*)$/.exec(v.slice(0, caret));
      if (!m) { closePop(); mentionTok = null; return; }
      const word = m[2]; mentionTok = { start: caret - word.length - 1, end: caret };
      const seq = ++mentionSeq, sid = cur ? "&session=" + encodeURIComponent(cur) : "";
      try {
        let items;
        if (word.includes("/") || !word) {
          const d = await j("/api/path-complete?prefix=" + encodeURIComponent(word) + sid);
          items = d.results.slice(0, 12).map((r) => ({ label: r.path + (r.kind === "dir" ? "/" : ""), desc: r.kind === "dir" ? "folder" : r.size != null ? kfmt(r.size) + "B" : "", value: r.path + (r.kind === "dir" ? "/" : ""), dir: r.kind === "dir" }));
        } else {
          const d = await j("/api/file-search?q=" + encodeURIComponent(word) + "&limit=12" + sid);
          items = d.results.map((r) => ({ label: r.path + (r.is_dir ? "/" : ""), desc: r.is_dir ? "folder" : "", value: r.path + (r.is_dir ? "/" : ""), dir: r.is_dir }));
        }
        if (seq === mentionSeq) showPop(items, "mention");
      } catch (e) { if (seq === mentionSeq) closePop(); }
    }
    ta.addEventListener("input", () => { sizeTa(); updatePop(); });
    ta.addEventListener("blur", () => setTimeout(closePop, 120));
    ta.addEventListener("keydown", (e) => {
      if (!pop.classList.contains("hide") && popItems.length) {
        if (e.key === "ArrowDown") { e.preventDefault(); return movePop(1); }
        if (e.key === "ArrowUp") { e.preventDefault(); return movePop(-1); }
        if (e.key === "Tab" || (e.key === "Enter" && !e.shiftKey && popKind === "mention")) { e.preventDefault(); return choose(popIdx); }
        if (e.key === "Enter" && !e.shiftKey && popKind === "slash" && ta.value.trim() !== popItems[popIdx].value) { e.preventDefault(); return choose(popIdx); }
        if (e.key === "Escape") { e.preventDefault(); return closePop(); }
      }
      if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
        e.preventDefault();
        const s = curSess();
        if ((e.metaKey || e.ctrlKey) && s && (s.busy || s.running)) midTurn("steer"); else submit();
      }
    });

    // ---- wiring
    UI = {
      get cur() { return cur; }, after, stick, draftBack,
      sessionsChanged: () => { renderList(); attempt(loadList()); },
      loadUsage,
    };
    empty.appendChild(el("div", null, el("h2", null, "Chat with your agents"), el("p", { class: "mut" }, "Pick a session on the left or start a new one."), el("button", { class: "btn primary", type: "button", onclick: openNew }, "+ New session")));
    after();
    await attempt(loadList());
    attempt(j("/api/agents").then((a) => { agents = a; }));
    poll(root, loadList, 4000);
    if (ctx.param && /^[\w-]+$/.test(ctx.param)) await open(ctx.param, true);
    else if (cur == null && list.length && window.matchMedia("(min-width: 761px)").matches) await open(list.slice().sort((a, b) => String(b.updated).localeCompare(String(a.updated)))[0].id, true);
    // Global approval events: if our session is running elsewhere and gets blocked, tell the user where to act.
    bus.addEventListener("approval", () => { if (root.isConnected) loadList().catch(() => {}); });
  },
};
