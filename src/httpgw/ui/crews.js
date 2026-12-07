// Crews: roster, standing-thread chat, rules/briefing/memory, workers + swim-lane timeline, conductor runs.
import { el, j, post, put, del, api, readSse, bus, toast, attempt, poll, ago, when, clip, badge, tabs } from "/ui/core.js";

const enc = encodeURIComponent;
const RUNS_KEY = "dt_crew_runs";
const runsLoad = () => { try { return JSON.parse(localStorage.getItem(RUNS_KEY) || "[]"); } catch (e) { return []; } };
const runsSave = (l) => { try { localStorage.setItem(RUNS_KEY, JSON.stringify(l.slice(0, 8))); } catch (e) {} };
const ms = (s) => (s ? Date.parse(s) : 0);
const dur = (n) => (n < 1000 ? "0s" : n < 60000 ? Math.round(n / 1000) + "s" : Math.floor(n / 60000) + "m" + String(Math.round((n % 60000) / 1000)).padStart(2, "0") + "s");
const short = (m) => (m ? String(m).replace(/^(us|eu|global|apac)\./, "").replace(/^anthropic\./, "").replace(/-v\d+:\d+$/, "") : "");

/* ---------------------------------------------------------------- small UI pieces */
export function confirmDialog(title, body, label = "Delete") {
  return new Promise((resolve) => {
    const done = (v) => { document.removeEventListener("keydown", key, true); back.remove(); resolve(v); };
    const key = (e) => { if (e.key === "Escape") { e.stopPropagation(); done(false); } };
    const ok = el("button", { class: "btn danger", type: "button", onclick: () => done(true) }, label);
    const back = el("div", { class: "crew-back", onclick: (e) => { if (e.target === back) done(false); } },
      el("div", { class: "crew-modal", role: "dialog", "aria-modal": "true", "aria-label": title },
        el("h3", null, title), el("p", { class: "mut" }, body),
        el("div", { class: "row crew-end" }, el("button", { class: "btn", type: "button", onclick: () => done(false) }, "Cancel"), ok)));
    document.addEventListener("keydown", key, true);
    document.body.appendChild(back);
    ok.focus();
  });
}

/** Minimal markdown (fences, headings, lists, bold, inline code) built with DOM nodes only. */
function inl(text, parent) {
  const re = /(`[^`\n]+`)|(\*\*[^*\n]+\*\*)/g; let last = 0, m;
  while ((m = re.exec(text))) {
    if (m.index > last) parent.appendChild(document.createTextNode(text.slice(last, m.index)));
    parent.appendChild(m[1] ? el("code", { class: "crew-ic" }, m[1].slice(1, -1)) : el("strong", null, m[2].slice(2, -2)));
    last = re.lastIndex;
  }
  if (last < text.length) parent.appendChild(document.createTextNode(text.slice(last)));
  return parent;
}
function rich(text) {
  const box = el("div", { class: "crew-md" });
  String(text || "").split(/```/).forEach((part, i) => {
    if (i % 2) { const nl = part.indexOf("\n"); box.appendChild(el("pre", { class: "crew-code" }, nl >= 0 && nl < 20 ? part.slice(nl + 1) : part)); return; }
    let para = [];
    const flush = () => { if (para.length) { box.appendChild(inl(para.join("\n"), el("div", { class: "crew-p" }))); para = []; } };
    for (const line of part.split("\n")) {
      let m;
      if (!line.trim()) flush();
      else if ((m = /^(#{1,6})\s+(.*)$/.exec(line))) { flush(); box.appendChild(inl(m[2], el("div", { class: "crew-hd" }))); }
      else if ((m = /^\s*([-*]|\d+\.)\s+(.*)$/.exec(line))) { flush(); box.appendChild(inl(m[2], el("div", { class: "crew-li" }, el("span", { class: "crew-bul" }, /\d/.test(m[1]) ? m[1] : "•")))); }
      else para.push(line);
    }
    flush();
  });
  return box;
}
const argSummary = (i) => {
  if (!i || typeof i !== "object") return "";
  const v = i.command || i.path || i.file_path || i.query || i.url || Object.values(i).find((x) => typeof x === "string") || "";
  return clip(String(v).replace(/\s+/g, " "), 90);
};
function toolCard(name, input) {
  const status = el("span", { class: "crew-tstat" });
  const out = el("div", { class: "hide" });
  const card = el("details", { class: "crew-tool running" },
    el("summary", null, el("span", { class: "crew-tdot" }), el("b", null, name || "tool"), el("span", { class: "crew-targ" }, argSummary(input)), el("span", { class: "sp" }), status),
    el("div", { class: "crew-tbody" }, el("pre", null, typeof input === "string" ? input : JSON.stringify(input, null, 2)), out));
  return { card, status, out };
}
function finishTool(t, output, isErr) {
  t.card.classList.remove("running"); t.card.classList.add(isErr ? "err" : "ok");
  t.status.textContent = isErr ? "error" : "done";
  t.out.classList.remove("hide"); t.out.textContent = "";
  t.out.appendChild(el("pre", { class: "crew-tres" }, output == null || output === "" ? "(no output)" : typeof output === "string" ? output : JSON.stringify(output, null, 2)));
  if (isErr) t.card.open = true;
}
function renderMessages(msgs, into) {
  const tools = new Map(); let wrap = null;
  for (const m of msgs) {
    const bl = m.content || [];
    if (m.role === "user") {
      for (const b of bl) if (b.type === "tool_result") { const t = tools.get(b.tool_use_id); if (t) finishTool(t, b.content, b.is_error); }
      const txt = bl.filter((b) => b.type === "text").map((b) => b.text).join("\n");
      if (txt.trim()) { into.appendChild(userBubble(txt)); wrap = null; }
    } else {
      const fresh = !wrap; if (fresh) wrap = el("div", { class: "crew-msg asst" }, el("div", { class: "crew-who" }, "Reply"));
      let any = false;
      for (const b of bl) {
        if (b.type === "text" && b.text.trim()) { wrap.appendChild(rich(b.text)); any = true; }
        else if (b.type === "tool_use") { const t = toolCard(b.name, b.input); tools.set(b.id, t); wrap.appendChild(t.card); any = true; }
      }
      if (any && fresh) into.appendChild(wrap); else if (!any && fresh) wrap = null;
    }
  }
  for (const t of tools.values()) if (t.out.classList.contains("hide")) t.card.classList.remove("running");
}
const userBubble = (t, cls) => el("div", { class: "crew-msg user" + (cls ? " " + cls : "") }, el("div", { class: "crew-who" }, "You"), el("div", { class: "crew-utext" }, t));
const note = (t, bad) => el("div", { class: "crew-note" + (bad ? " bad" : "") }, t);

/* ---------------------------------------------------------------- timeline (swim lanes) */
function timelineView(tl, rootRunning) {
  const wk = (tl.workers || []).slice().sort((a, b) => ms(a.created) - ms(b.created));
  const evs = tl.events || [];
  const box = el("div", { class: "crew-tl" });
  if (!wk.length && !evs.length) {
    box.appendChild(el("div", { class: "crew-empty" }, el("b", null, "No lanes yet"), el("span", { class: "mut" }, "Workers and hand-offs appear here as soon as the conductor delegates work.")));
    return box;
  }
  const anyLive = rootRunning || wk.some((w) => w.state === "working");
  const times = [...wk.map((w) => ms(w.created)), ...wk.map((w) => ms(w.updated)), ...evs.map((e) => ms(e.ts))].filter(Boolean);
  const t0 = Math.min(...times);
  const t1 = Math.max(...times, anyLive ? Date.now() : 0, t0 + 1000);
  const span = t1 - t0;
  const pct = (t) => Math.max(0, Math.min(100, ((t - t0) / span) * 100));
  const itemLane = new Map((tl.items || []).filter((i) => i.worker_session).map((i) => [i.id, i.worker_session]));
  const lanes = [{ id: null, label: "conductor", sub: tl.goal ? clip(tl.goal, 70) : "hand-offs", state: rootRunning ? "working" : "idle", from: t0, to: t1 }];
  for (const w of wk) lanes.push({ id: w.id, label: w.agent || "worker", sub: w.title || w.id, state: w.state, from: ms(w.created), to: w.state === "working" ? Date.now() : Math.max(ms(w.updated), ms(w.created) + 400), item: w.item, w });

  const axis = el("div", { class: "crew-axis" });
  for (let i = 0; i <= 4; i++) axis.appendChild(el("span", { style: `left:${i * 25}%` }, "+" + dur((span * i) / 4)));
  box.appendChild(el("div", { class: "crew-lane head" }, el("div", { class: "crew-ll" }), axis));
  for (const ln of lanes) {
    const track = el("div", { class: "crew-track" });
    if (ln.id) track.appendChild(el("div", { class: "crew-bar " + (ln.state || "idle"), style: `left:${pct(ln.from)}%;width:${Math.max(0.8, pct(ln.to) - pct(ln.from))}%`, title: `${ln.state} · ${dur(ln.to - ln.from)}` }));
    else track.appendChild(el("div", { class: "crew-bar cond " + ln.state, style: "left:0;width:100%" }));
    for (const e of evs) {
      if (e.kind !== "handoff") continue;
      const sess = e.session || itemLane.get(e.item) || null;
      const target = sess && lanes.some((l) => l.id === sess) ? sess : null;
      if (target !== ln.id) continue;
      track.appendChild(el("i", { class: "crew-mk" + (e.action ? " a-" + e.action : ""), style: `left:${pct(ms(e.ts))}%`, title: `${new Date(e.ts).toLocaleTimeString()} · ${e.text || e.kind}` }));
    }
    const lab = el("div", { class: "crew-ll" },
      el("b", null, el("span", { class: "crew-sdot " + (ln.state || "idle") }), ln.label),
      el("small", { class: "mut", title: ln.sub }, ln.sub));
    box.appendChild(el("div", { class: "crew-lane" }, lab, track));
  }
  if ((tl.items || []).length) {
    box.appendChild(el("h4", { class: "crew-h4" }, "Work items" + (tl.round ? " · round " + tl.round : "")));
    box.appendChild(el("div", { class: "crew-items" }, tl.items.map((i) => el("div", { class: "crew-item" }, badge(i.state || "open", /accept|done|closed/.test(i.state || "") ? "ok" : /fail|abandon/.test(i.state || "") ? "bad" : ""), el("span", null, i.title || i.id)))));
  }
  if (evs.length) {
    box.appendChild(el("h4", { class: "crew-h4" }, "Events"));
    box.appendChild(el("div", { class: "crew-evs" }, evs.slice(-60).map((e) => el("div", { class: "crew-ev" },
      el("span", { class: "mut mono" }, new Date(e.ts).toLocaleTimeString()), badge(e.kind === "handoff" ? "hand-off" : e.kind.replace("lane_", "lane "), e.kind === "handoff" ? "run" : ""), el("span", null, e.text || "")))));
  }
  return box;
}

function workersTable(workers, go) {
  if (!workers || !workers.length) return el("p", { class: "mut" }, "No worker sessions.");
  const rows = workers.map((w) => el("tr", null,
    el("td", { style: `padding-left:${8 + (w.depth > 1 ? (w.depth - 1) * 14 : 0)}px` }, el("a", { class: "crew-link", onclick: () => go("chat", w.id) }, w.id.slice(0, 8))),
    el("td", null, w.agent), el("td", null, badge(w.state, w.state === "working" ? "run" : w.state === "closed" ? "" : "ok")),
    el("td", { class: "crew-wt" }, clip(w.title, 80)), el("td", null, String(w.messages ?? "")), el("td", { class: "mut" }, w.updated ? ago(w.updated) : "")));
  return el("div", { class: "crew-tw" }, el("table", null, el("tr", null, ["Session", "Agent", "State", "Task", "Msgs", "Updated"].map((c) => el("th", null, c))), rows));
}

/* ---------------------------------------------------------------- the view */
export default {
  id: "crews", title: "Crews", icon: "👥", order: 20,
  async mount(root, ctx) {
    let crews = [], conductor = "", warnings = [], agents = [], models = [];
    let sel = ctx.param || null, detailCtl = null;
    let q = "";
    const gone = () => !wrap.isConnected;

    const conductTa = el("textarea", { class: "crew-goal", rows: 2, placeholder: "Describe a goal. The conductor will split it across your crews and follow it to the end.", "aria-label": "Goal" });
    const conductBtn = el("button", { class: "btn primary", type: "button" }, "Conduct");
    const recent = el("div", { class: "crew-recent" });
    const box = el("section", { class: "card crew-conduct" + (sel ? " compact" : "") },
      el("div", { class: "crew-ch" }, el("h3", null, "Conduct a goal"), el("span", { class: "mut" }, "Cmd/Ctrl+Enter to start")),
      el("div", { class: "crew-cr" }, conductTa, conductBtn), recent);
    const rosterBox = el("div", { class: "crew-cards" });
    const search = el("input", { type: "search", placeholder: "Filter crews…", class: "crew-search", "aria-label": "Filter crews", oninput: () => { q = search.value.trim().toLowerCase(); drawRoster(); } });
    const roster = el("aside", { class: "crew-roster" },
      el("div", { class: "crew-rh" }, search, el("button", { class: "btn primary", type: "button", onclick: () => ctx.go("crews", "_new") }, "+ Add")),
      rosterBox);
    const detail = el("section", { class: "crew-detail" });
    const wrap = el("div", { class: "crew-wrap" }, roster, detail);
    const warn = el("div", { class: "crew-warn hide" });
    root.append(box, warn, wrap);

    /* ---------- conduct */
    const startConduct = async () => {
      const goal = conductTa.value.trim();
      if (!goal) { conductTa.focus(); return; }
      conductBtn.disabled = true; conductBtn.textContent = "Starting…";
      const r = await attempt(post("/api/crews/conduct", { goal }));
      conductBtn.disabled = false; conductBtn.textContent = "Conduct";
      if (!r) return;
      conductTa.value = "";
      runsSave([{ id: r.session, goal, ts: Date.now() }, ...runsLoad().filter((x) => x.id !== r.session)]);
      drawRecent();
      ctx.go("crews", r.session);
    };
    conductBtn.onclick = startConduct;
    conductTa.addEventListener("keydown", (e) => { if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) { e.preventDefault(); startConduct(); } });
    function drawRecent() {
      recent.textContent = "";
      const l = runsLoad();
      if (!l.length) return;
      recent.appendChild(el("span", { class: "mut crew-rl" }, "Recent runs"));
      for (const r of l) recent.appendChild(el("a", { class: "crew-chip run" + (r.id === sel ? " on" : ""), title: r.goal, onclick: () => ctx.go("crews", r.id) }, clip(r.goal, 36)));
    }

    /* ---------- roster */
    const byName = (n) => crews.find((c) => c.name === n);
    function drawRoster() {
      rosterBox.textContent = "";
      const list = crews.filter((c) => !q || [c.name, c.display_name, c.description, c.triggers].join(" ").toLowerCase().includes(q));
      if (!crews.length) {
        rosterBox.appendChild(el("div", { class: "crew-empty" }, el("b", null, "No crews yet"), el("span", { class: "mut" }, "A crew member is an agent with its own standing thread, rules and memory."),
          el("button", { class: "btn primary", type: "button", onclick: () => ctx.go("crews", "_new") }, "Add your first crew")));
        return;
      }
      if (!list.length) rosterBox.appendChild(el("p", { class: "mut crew-none" }, "No crews match."));
      for (const c of list) {
        const trig = (c.triggers || "").split(",").map((s) => s.trim()).filter(Boolean);
        const card = el("div", { class: "crew-card" + (c.name === sel ? " on" : "") + (c.paused ? " paused" : ""), tabindex: 0, role: "button", "aria-pressed": c.name === sel ? "true" : "false",
          style: c.session_color ? `--cc:${c.session_color}` : null,
          onclick: () => ctx.go("crews", c.name), onkeydown: (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); ctx.go("crews", c.name); } } },
          el("div", { class: "crew-ct" },
            el("span", { class: "crew-sdot " + (c.running ? "working" : c.paused ? "paused" : "idle"), title: c.running ? "working" : c.paused ? "paused" : "idle" }),
            el("b", { class: "crew-cn" }, c.display_name || c.name),
            el("span", { class: "sp" }),
            c.running ? badge("working", "run") : null, c.paused ? badge("paused") : null, c.queue_depth ? badge(c.queue_depth + " queued") : null),
          c.description ? el("div", { class: "crew-cd" }, c.description) : null,
          el("div", { class: "crew-cb" }, c.model ? badge(short(c.model)) : null, c.backend ? badge(c.backend) : null, c.approval ? badge(c.approval, c.approval === "readonly" ? "ok" : "") : null, c.default ? badge("default", "ok") : null),
          trig.length ? el("div", { class: "crew-trig" }, trig.slice(0, 6).map((t) => el("span", { class: "crew-chip" }, t))) : null,
          el("div", { class: "crew-cf mut" }, c.last_activity ? "active " + ago(c.last_activity) : "no activity yet"));
        rosterBox.appendChild(card);
      }
    }
    async function loadRoster() {
      const d = await j("/api/crews");
      crews = d.crews || []; conductor = d.conductor || ""; warnings = d.warnings || [];
      warn.classList.toggle("hide", !warnings.length); warn.textContent = warnings.join(" · ");
      drawRoster();
    }

    /* ---------- detail routing */
    function select() {
      if (detailCtl) { detailCtl.stop(); detailCtl = null; }
      detail.textContent = "";
      wrap.classList.toggle("has-detail", !!sel);
      drawRoster(); drawRecent();
      if (!sel) {
        detail.appendChild(el("div", { class: "crew-empty big" }, el("b", null, "Select a crew member"),
          el("span", { class: "mut" }, "Open a crew to chat with its standing thread, review rules and memory, or watch its workers. Or hand the whole goal to the conductor above."),
          crews.length ? null : el("button", { class: "btn primary", type: "button", onclick: () => ctx.go("crews", "_new") }, "Add a crew")));
        return;
      }
      const back = el("button", { class: "btn crew-back-btn", type: "button", onclick: () => ctx.go("crews") }, "← Crews");
      if (sel === "_new") { detail.append(back, formView(null)); return; }
      const c = byName(sel);
      if (c) { detailCtl = crewDetail(c, back); }
      else detailCtl = runDetail(sel, back);
    }

    /* ---------- form */
    function formView(c) {
      const edit = !!c;
      const f = {
        name: el("input", { value: c ? c.name : "", placeholder: "coder", disabled: edit, pattern: "[A-Za-z0-9_-]+", maxlength: 48, "aria-label": "Name" }),
        display: el("input", { value: (c && c.display_name) || "", placeholder: "Optional display name" }),
        desc: el("textarea", { rows: 2, placeholder: "What this crew member is good at (used to route tasks)" }),
        agent: el("select"), backend: el("select"),
        model: el("input", { value: (c && c.model) || "", list: "crew-models", placeholder: "haiku, sonnet, opus or a model id" }),
        trig: el("input", { value: (c && c.triggers) || "", placeholder: "code, python, review (comma separated keywords)" }),
        ws: el("input", { value: (c && c.workspace) || "", placeholder: "Default: a private workspace directory" }),
        mem: el("input", { value: (c && c.memory_store) || "", placeholder: "Default: the crew name" }),
        color: el("input", { type: "color", value: (c && c.session_color) || "#2155cd" }),
        colorOn: el("input", { type: "checkbox" }),
      };
      f.desc.value = (c && c.description) || "";
      f.colorOn.checked = !!(c && c.session_color);
      const tmpl = c ? c.agent : "dev-team";
      for (const a of agents.length ? agents : [{ name: "dev-team" }]) f.agent.appendChild(el("option", { value: a.name, selected: a.name === tmpl }, a.name));
      [["", "Default backend"], ["bedrock", "Bedrock (Converse API)"], ["claude", "Claude Code"]].forEach(([v, l]) => f.backend.appendChild(el("option", { value: v, selected: edit && c.backend === v }, l)));
      const appr = el("span", { class: "mut" });
      const showAppr = () => { const a = agents.find((x) => x.name === f.agent.value); appr.textContent = "Approval mode comes from the agent template" + (a && a.approval_mode ? ": " + a.approval_mode : " (the global default applies)") + "."; };
      f.agent.onchange = showAppr; showAppr();
      const err = el("p", { class: "crew-ferr" });
      const lab = (t, node, hint) => el("label", { class: "crew-f" }, el("span", { class: "crew-fl" }, t), node, hint ? el("small", { class: "mut" }, hint) : null);
      const save = el("button", { class: "btn primary", type: "submit" }, edit ? "Save changes" : "Create crew");
      const form = el("form", { class: "crew-form", novalidate: true, onsubmit: async (e) => {
        e.preventDefault(); err.textContent = "";
        const name = f.name.value.trim();
        if (!/^[A-Za-z0-9_-]+$/.test(name)) { err.textContent = "Name must be letters, digits, - or _."; f.name.focus(); return; }
        const body = { name, display_name: f.display.value.trim(), description: f.desc.value.trim(), agent: f.agent.value, model: f.model.value.trim(),
          backend: f.backend.value, triggers: f.trig.value.trim(), workspace: f.ws.value.trim(), memory_store: f.mem.value.trim(), session_color: f.colorOn.checked ? f.color.value : "" };
        if (!edit) for (const k of Object.keys(body)) if (body[k] === "") delete body[k];
        save.disabled = true;
        try { await post("/api/crews", body); toast(edit ? "Saved " + name : "Created " + name); await loadRoster(); ctx.go("crews", name); }
        catch (x) { err.textContent = x.message; }
        save.disabled = false;
      } },
        el("h3", null, edit ? "Edit " + c.name : "Add a crew member"),
        lab("Name", f.name, edit ? "The name is permanent." : "Letters, digits, - and _."), lab("Display name", f.display), lab("Description", f.desc),
        el("div", { class: "crew-f2" }, lab("Agent template", f.agent), lab("Backend", f.backend)),
        el("div", { class: "crew-f2" }, lab("Model", f.model), lab("Triggers", f.trig)),
        el("div", { class: "crew-f" }, appr),
        lab("Workspace", f.ws, "Working directory for this member."), lab("Memory store", f.mem, "Private facts live in this store."),
        el("div", { class: "crew-f row" }, el("span", { class: "crew-fl" }, "Color"), f.colorOn, f.color, el("small", { class: "mut" }, "tints this member's card")),
        err, el("div", { class: "row crew-end" }, el("button", { class: "btn", type: "button", onclick: () => ctx.go("crews", edit ? c.name : null) }, "Cancel"), save));
      const dl = el("datalist", { id: "crew-models" }, models.map((m) => el("option", { value: m.key }, m.display)));
      setTimeout(() => (edit ? f.desc : f.name).focus(), 0);
      return el("div", { class: "crew-formwrap" }, form, dl);
    }

    /* ---------- conductor run */
    function runDetail(id, back) {
      let alive = true, running = true, lastText = null;
      const head = el("div", { class: "crew-dh" });
      const answer = el("div");
      const tlBox = el("div");
      const wBox = el("div");
      detail.append(back, head, answer, el("h4", { class: "crew-h4" }, "Timeline"), tlBox, el("h4", { class: "crew-h4" }, "Workers"), wBox);
      async function refresh() {
        if (!alive || gone()) { alive = false; bus.removeEventListener("turn_done", onDone); return; }
        let s = null, tl = null;
        try { s = await j("/api/sessions/" + enc(id) + "?limit=6"); } catch (e) { s = null; }
        try { tl = await j("/api/crews/" + enc(id) + "/timeline"); } catch (e) { if (!tl && !s) { head.textContent = ""; head.appendChild(el("div", { class: "crew-empty" }, el("b", null, "Not found"), el("span", { class: "mut" }, "No crew or conductor run named “" + id + "”."))); alive = false; return; } }
        if (!alive) return;
        running = !!(s && s.running);
        const title = (s && s.meta && s.meta.title) || "Conductor run";
        head.textContent = "";
        head.append(el("div", { class: "crew-dt" }, el("h3", null, title.replace(/^conductor:\s*/, "")), el("span", { class: "sp" }), running ? badge("running", "run") : badge("finished", "ok"),
          s && s.meta ? el("span", { class: "mut" }, "started " + ago(s.meta.created)) : null),
          el("div", { class: "crew-cb" }, badge("conductor " + (conductor || ((s && s.meta && s.meta.agent) || ""))), el("a", { class: "crew-link", onclick: () => ctx.go("chat", id) }, "Open conductor session")));
        const msgs = (s && s.messages) || [];
        const lastAsst = [...msgs].reverse().find((m) => m.role === "assistant" && (m.content || []).some((b) => b.type === "text" && b.text.trim()));
        const text = lastAsst ? lastAsst.content.filter((b) => b.type === "text").map((b) => b.text).join("\n") : "";
        if (text !== lastText) {
          lastText = text; answer.textContent = "";
          if (text && !running) answer.appendChild(el("div", { class: "card crew-answer" }, el("div", { class: "crew-who" }, "Conductor result"), rich(text)));
          else if (running) answer.appendChild(el("div", { class: "crew-live mut" }, el("span", { class: "crew-sdot working" }), "The conductor is working. This page follows it live."));
        }
        if (tl) { tlBox.textContent = ""; tlBox.appendChild(timelineView(tl, running)); wBox.textContent = ""; wBox.appendChild(workersTable(tl.workers, ctx.go)); }
        const next = running || (tl && (tl.workers || []).some((w) => w.state === "working")) ? 2000 : 6000;
        if (alive) timer = setTimeout(refresh, next);
      }
      let timer = 0;
      const onDone = (e) => { if (e.detail && e.detail.session === id) { clearTimeout(timer); refresh(); } };
      bus.addEventListener("turn_done", onDone);
      refresh();
      return { stop() { alive = false; clearTimeout(timer); bus.removeEventListener("turn_done", onDone); } };
    }

    /* ---------- crew detail */
    function crewDetail(c0, back) {
      const name = c0.name;
      let alive = true, c = c0, full = null, tab = "thread", ctl = null, busy = false;
      const enc_n = enc(name);
      const head = el("div", { class: "crew-dh" });
      const tabBar = el("div");
      const panes = { thread: el("div", { class: "crew-pane" }), rules: el("div", { class: "crew-pane hide" }), briefing: el("div", { class: "crew-pane hide" }), memory: el("div", { class: "crew-pane hide" }), workers: el("div", { class: "crew-pane hide" }) };
      detail.append(back, head, tabBar, ...Object.values(panes));
      const loaded = {};

      function drawHead() {
        head.textContent = "";
        const act = [];
        act.push(el("button", { class: "btn sm", type: "button", onclick: () => { detail.textContent = ""; detail.append(back, formView(full || c)); if (detailCtl) detailCtl.stop(); detailCtl = { stop() { alive = false; } }; } }, "Edit"));
        act.push(el("button", { class: "btn sm", type: "button", onclick: async (b) => {
          b = b || {}; const r = await attempt(post("/api/crews/" + enc_n + (c.paused ? "/resume" : "/pause")));
          if (r) { toast(c.paused ? "Resumed " + name : "Paused " + name); await loadRoster(); await refreshFull(); }
        } }, c.paused ? "Resume" : "Pause"));
        act.push(el("button", { class: "btn sm danger", type: "button", onclick: async () => {
          if (!(await confirmDialog("Delete " + name + "?", "This removes the crew from config.toml. Its memory store and conversation thread are kept on disk.", "Delete crew"))) return;
          const r = await attempt(del("/api/crews/" + enc_n).then(() => true));
          if (r) { toast("Deleted " + name); await loadRoster(); ctx.go("crews"); }
        } }, "Delete"));
        head.append(el("div", { class: "crew-dt" },
          el("span", { class: "crew-sdot big " + (c.running ? "working" : c.paused ? "paused" : "idle") }),
          el("h3", null, c.display_name || c.name), c.display_name ? el("span", { class: "mut" }, c.name) : null, el("span", { class: "sp" }),
          c.running ? badge("working", "run") : null, c.paused ? badge("paused") : null, c.queue_depth ? badge(c.queue_depth + " queued") : null, ...act),
          c.description ? el("p", { class: "crew-dd" }, c.description) : null,
          el("div", { class: "crew-cb" }, c.model ? badge(short(c.model)) : null, badge(c.backend || "default backend"), c.approval ? badge("approval: " + c.approval) : null, c.agent ? badge("agent: " + c.agent) : null,
            ...(c.triggers || "").split(",").map((s) => s.trim()).filter(Boolean).map((t) => el("span", { class: "crew-chip" }, t)),
            c.workspace ? el("span", { class: "mut mono crew-ws", title: c.workspace }, c.workspace) : null,
            c.last_activity ? el("span", { class: "mut" }, "active " + ago(c.last_activity)) : null));
        if (c.paused) head.appendChild(el("div", { class: "crew-pausebar" }, "Paused. Messages queue and run when you resume."));
      }
      function drawTabs() {
        tabBar.textContent = "";
        tabBar.appendChild(tabs([["thread", "Thread"], ["rules", "Rules" + (full ? " (" + (full.rules || []).length + ")" : "")], ["briefing", "Briefing"], ["memory", "Memory" + (full ? " (" + (full.memory || []).length + ")" : "")], ["workers", "Workers & Timeline"]], tab, (t) => { tab = t; showTab(); }));
      }
      async function refreshFull() {
        if (!alive) return;
        try { full = await j("/api/crews/" + enc_n); c = Object.assign(c, full); } catch (e) { return; }
        if (!alive) return;
        drawHead(); drawTabs();
        if (tab !== "thread") loaded[tab] = false, showTab(true);
        updateComposer();
      }
      function showTab(keep) {
        for (const [k, p] of Object.entries(panes)) p.classList.toggle("hide", k !== tab);
        drawTabs();
        if (!keep && loaded[tab]) { if (tab === "workers") buildWorkers(); return; }
        loaded[tab] = true;
        ({ rules: buildRules, briefing: buildBriefing, memory: buildMemory, workers: buildWorkers, thread: () => {} })[tab]();
      }

      /* -- thread */
      const log = el("div", { class: "crew-log" });
      const ta = el("textarea", { class: "crew-ta", rows: 2, placeholder: "Message " + (c.display_name || name) + "…  (Enter to send, Shift+Enter for a new line)", "aria-label": "Message" });
      const modeSel = el("select", { class: "hide", title: "How to deliver while the member is busy", "aria-label": "Delivery mode" }, el("option", { value: "queue" }, "Queue after turn"), el("option", { value: "steer" }, "Steer running turn"));
      const sendBtn = el("button", { class: "btn primary", type: "button" }, "Send");
      const stopBtn = el("button", { class: "btn hide", type: "button", onclick: () => { if (ctl) ctl.abort(); else if (c.thread_session) attempt(post("/api/sessions/" + enc(c.thread_session) + "/cancel")); } }, "Stop");
      const hint = el("div", { class: "crew-hint mut" });
      const comp = el("div", { class: "crew-comp" }, el("div", { class: "crew-cr" }, ta, el("div", { class: "crew-cbtn" }, sendBtn, stopBtn, modeSel)), hint);
      panes.thread.append(log, comp);
      let knownTotal = -1, stick = true;
      log.addEventListener("scroll", () => { stick = log.scrollHeight - log.scrollTop - log.clientHeight < 60; });
      const toBottom = () => { if (stick) log.scrollTop = log.scrollHeight; };
      function updateComposer() {
        const b = busy || c.running;
        stopBtn.classList.toggle("hide", !b);
        modeSel.classList.toggle("hide", !(c.running && !busy) && !c.paused);
        hint.textContent = c.paused ? "Paused: new messages queue until you resume." : b ? "Working…" : "";
      }
      async function loadThread(force) {
        const sid = c.thread_session;
        if (!sid) { if (knownTotal !== 0) { log.textContent = ""; log.appendChild(el("div", { class: "crew-empty" }, el("b", null, "No conversation yet"), el("span", { class: "mut" }, "Send " + (c.display_name || name) + " a message to start its standing thread. It keeps this thread over time."))); knownTotal = 0; } return; }
        if (busy) return;
        let d; try { d = await j("/api/sessions/" + enc(sid) + "?limit=120"); } catch (e) { return; }
        if (busy || !alive) return;
        if (!force && d.total === knownTotal && !d.running) return;
        knownTotal = d.total;
        log.textContent = "";
        if (d.total > d.messages.length) log.appendChild(note("Showing the latest " + d.messages.length + " of " + d.total + " messages. Open the session in Chat for the full history."));
        renderMessages(d.messages, log);
        if (!d.messages.length) log.appendChild(el("div", { class: "crew-empty" }, el("b", null, "No conversation yet")));
        if (d.running) log.appendChild(el("div", { class: "crew-live mut" }, el("span", { class: "crew-sdot working" }), "Working…"));
        stick = true; toBottom();
      }
      async function send() {
        const text = ta.value.trim();
        if (!text || busy) return;
        ta.value = ""; busy = true; ctl = new AbortController(); updateComposer();
        const bubble = userBubble(text); if (log.querySelector(".crew-empty")) log.textContent = "";
        log.appendChild(bubble); stick = true; toBottom();
        let asst = null, seg = null, tools = new Map();
        const box = () => { if (!asst) { asst = el("div", { class: "crew-msg asst" }, el("div", { class: "crew-who" }, "Reply")); log.appendChild(asst); } return asst; };
        const live = el("div", { class: "crew-live mut" }, el("span", { class: "crew-sdot working" }), "Working…"); log.appendChild(live);
        try {
          const r = await api("/api/crews/" + enc_n + "/message", { method: "POST", body: { text, stream: true, mode: modeSel.value }, headers: { Accept: "text/event-stream" }, signal: ctl.signal });
          const ct = r.headers.get("content-type") || "";
          if (!r.ok) { let m = "HTTP " + r.status; try { m = (await r.json()).error.message || m; } catch (e) {} throw new Error(m); }
          if (!ct.includes("event-stream")) {
            const d = await r.json(); live.remove();
            if (d.queued || r.status === 202) { bubble.classList.add("queued"); log.appendChild(note(d.result || "Queued for the member.")); }
            else if (d.text) box().appendChild(rich(d.text));
          } else {
            await readSse(r, (ev, d) => {
              switch (ev) {
                case "text": live.remove(); if (!seg) { seg = el("div", { class: "crew-md" }); box().appendChild(seg); seg._t = ""; } seg._t += d.text || ""; { const n = rich(seg._t); seg.replaceWith(n); n._t = seg._t; seg = n; } break;
                case "tool_start": { live.remove(); seg = null; const t = toolCard(d.name, d.input); tools.set(d.id, t); box().appendChild(t.card); break; }
                case "tool_end": { const t = tools.get(d.id); if (t) finishTool(t, d.output, d.is_error); seg = null; break; }
                case "notice": log.appendChild(note(d.text)); asst = null; seg = null; break;
                case "approval": if (d.id) { const row = el("div", { class: "crew-appr" }, el("b", null, "Approve " + d.tool + "?"), el("code", null, clip(typeof d.input === "string" ? d.input : JSON.stringify(d.input), 200)));
                  for (const [l, ap, al] of [["Allow", true, false], ["Always", true, true], ["Deny", false, false]]) row.appendChild(el("button", { class: "btn sm" + (ap && !al ? " primary" : ""), type: "button", onclick: () => attempt(post("/api/approvals/" + enc(d.id), { approve: ap, always: al }).then(() => row.remove())) }, l));
                  box().appendChild(row); } break;
                case "error": log.appendChild(note("Error: " + (d.message || "turn failed"), true)); asst = null; seg = null; break;
                default: break;
              }
              toBottom();
            });
          }
        } catch (e) {
          if (e.name !== "AbortError") { log.appendChild(note("Error: " + e.message, true)); ta.value = ta.value || text; } else log.appendChild(note("Stopped."));
        } finally {
          live.remove(); busy = false; ctl = null;
          for (const t of tools.values()) t.card.classList.remove("running");
          updateComposer(); knownTotal = -1;
          loadRoster().then(refreshFull).then(() => loadThread(true));
        }
      }
      sendBtn.onclick = send;
      ta.addEventListener("keydown", (e) => { if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); send(); } });

      /* -- rules */
      const unsupported = (e, cli) => (/HTTP 404|HTTP 405|not found|no such route|no route/i.test(e.message) ? "This gateway build cannot edit this yet. Use the CLI: " + cli : e.message);
      function buildRules() {
        const p = panes.rules; p.textContent = "";
        const rules = (full && full.rules) || [];
        const inp = el("input", { class: "crew-rin", placeholder: "Add a permanent rule, e.g. “Always run the tests before saying you are done”", maxlength: 500, "aria-label": "New rule" });
        const add = async () => {
          const t = inp.value.trim(); if (!t) return;
          try { await post("/api/crews/" + enc_n + "/rules", { text: t }); inp.value = ""; toast("Rule added"); await refreshFull(); }
          catch (e) { toast(unsupported(e, "dev-team crew rules " + name + " add \"…\""), true); }
        };
        inp.addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); add(); } });
        p.append(el("p", { class: "mut" }, "Rules are permanent instructions added to every turn of this member's prompt."),
          el("div", { class: "row crew-radd" }, inp, el("button", { class: "btn primary", type: "button", onclick: add }, "Add rule")));
        if (!rules.length) p.appendChild(el("div", { class: "crew-empty" }, el("b", null, "No rules yet"), el("span", { class: "mut" }, "Rules keep a member consistent across sessions.")));
        else p.appendChild(el("ol", { class: "crew-rules" }, rules.map((r, i) => el("li", null, el("span", { class: "crew-rt" }, r),
          el("button", { class: "btn sm danger", type: "button", onclick: async () => {
            if (!(await confirmDialog("Remove rule " + (i + 1) + "?", r, "Remove"))) return;
            try { await del("/api/crews/" + enc_n + "/rules/" + (i + 1)); toast("Rule removed"); await refreshFull(); }
            catch (e) { toast(unsupported(e, "dev-team crew rules " + name + " rm " + (i + 1)), true); }
          } }, "Remove")))));
      }
      /* -- briefing */
      function buildBriefing() {
        const p = panes.briefing; p.textContent = "";
        const b = (full && full.briefing) || "";
        const area = el("textarea", { class: "crew-brief", rows: 12, placeholder: "The member keeps its own running briefing here: current focus, decisions, where it left off." });
        area.value = b;
        const save = el("button", { class: "btn primary", type: "button", disabled: true, onclick: async () => {
          try { await put("/api/crews/" + enc_n + "/briefing", { text: area.value }); toast("Briefing saved"); save.disabled = true; await refreshFull(); }
          catch (e) { toast(unsupported(e, "dev-team crew briefing " + name + " --set \"…\""), true); }
        } }, "Save");
        area.oninput = () => (save.disabled = area.value === b);
        p.append(el("p", { class: "mut" }, "The briefing is the member's self-maintained summary of ongoing work. It is loaded into every turn."), area, el("div", { class: "row crew-end" }, save));
        if (!b) p.insertBefore(el("p", { class: "mut" }, "Empty so far. The member writes it as it works."), area);
      }
      /* -- memory */
      function buildMemory() {
        const p = panes.memory; p.textContent = "";
        const facts = (full && full.memory) || [];
        const store = (full && full.memory_store) || name;
        p.appendChild(el("p", { class: "mut" }, "Private facts in the “" + store + "” memory store, visible to this member only."));
        const inp = el("input", { class: "crew-rin", placeholder: "Add a fact for this member to remember", "aria-label": "New fact" });
        const add = async () => {
          const t = inp.value.trim(); if (!t) return;
          try { await post("/api/crews/" + enc_n + "/memory", { text: t }); inp.value = ""; toast("Fact saved"); await refreshFull(); }
          catch (e) { toast(unsupported(e, "dev-team crew memory " + name + " add \"…\""), true); }
        };
        inp.addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); add(); } });
        p.appendChild(el("div", { class: "row crew-radd" }, inp, el("button", { class: "btn primary", type: "button", onclick: add }, "Add fact")));
        if (!facts.length) { p.appendChild(el("div", { class: "crew-empty" }, el("b", null, "No private memories yet"), el("span", { class: "mut" }, "Facts the member saves while working appear here."))); return; }
        p.appendChild(el("div", { class: "crew-facts" }, facts.map((f) => {
          const text = typeof f === "string" ? f : f.text || f.content || f.fact || f.value || JSON.stringify(f);
          return el("div", { class: "crew-fact" }, el("div", { class: "crew-ftext" }, text),
            el("div", { class: "crew-fmeta mut" }, f.kind ? badge(f.kind) : null, ...(Array.isArray(f.tags) ? f.tags : []).map((t) => el("span", { class: "crew-chip" }, t)), f.created || f.ts ? el("span", null, ago(f.created || f.ts)) : null));
        })));
      }
      /* -- workers */
      async function buildWorkers() {
        const p = panes.workers;
        if (!p.firstChild) p.appendChild(el("p", { class: "mut" }, "Loading…"));
        let tl; try { tl = await j("/api/crews/" + enc_n + "/timeline"); } catch (e) { p.textContent = ""; p.appendChild(note(e.message, true)); return; }
        if (!alive || tab !== "workers") return;
        p.textContent = "";
        if (!tl.root) { p.appendChild(el("div", { class: "crew-empty" }, el("b", null, "No thread yet"), el("span", { class: "mut" }, "Workers appear once this member has started delegating."))); return; }
        const live = (tl.workers || []).some((w) => w.state === "working");
        if (!(tl.workers || []).length && !(tl.events || []).length) { p.appendChild(timelineView(tl, false)); return; }
        p.append(el("h4", { class: "crew-h4" }, "Timeline"), timelineView(tl, c.running), el("h4", { class: "crew-h4" }, "Workers"), workersTable(tl.workers, ctx.go));
        if (live || c.running) wtimer = setTimeout(() => { if (alive && tab === "workers") buildWorkers(); }, 2500);
      }
      let wtimer = 0;

      drawHead(); drawTabs(); updateComposer();
      loadThread(true); refreshFull();
      const iv = setInterval(() => { if (gone()) return api_stop(); if (!alive || document.hidden) return; loadThread(false); }, 3000);
      const api_stop = () => { alive = false; clearInterval(iv); clearTimeout(wtimer); bus.removeEventListener("turn_done", onDone); };
      const onDone = () => { if (gone()) return api_stop(); loadRoster(); refreshFull(); loadThread(true); };
      bus.addEventListener("turn_done", onDone);
      return { stop() { alive = false; clearInterval(iv); clearTimeout(wtimer); bus.removeEventListener("turn_done", onDone); if (ctl) ctl.abort(); } };
    }

    /* ---------- boot */
    drawRecent();
    const [, ag, md] = await Promise.all([loadRoster().catch((e) => { rosterBox.appendChild(note(e.message, true)); }), j("/api/agents").catch(() => []), j("/api/models").catch(() => ({ models: [] }))]);
    agents = ag || []; models = (md && md.models) || [];
    select();
    poll(wrap, async () => { await loadRoster(); }, 4000);
    const onAny = () => { if (!wrap.isConnected) return bus.removeEventListener("turn_done", onAny); loadRoster().catch(() => {}); };
    bus.addEventListener("turn_done", onAny);
  },
};
