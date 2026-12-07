// Channels: multi-agent group chats. Channel list, Slack-like stream with @mention autocomplete, member state chips, exchange budget.
import { el, j, post, del, bus, toast, attempt, poll, ago, badge, clip } from "/ui/core.js";
import { confirmDialog } from "/ui/crews.js";

const enc = encodeURIComponent;
const HUMAN = "human";
const STATES = { pending: "pending", working: "working", listening: "listening", done: "done", failed: "failed" };
const hue = (s) => { let h = 0; for (const c of String(s)) h = (h * 31 + c.charCodeAt(0)) % 360; return h; };
const clock = (ts) => { const d = new Date(ts); return isNaN(d) ? "" : d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }); };

/** Message body: fences, `code`, **bold** and highlighted @mentions; textContent only. */
function body(text, ids) {
  const box = el("div", { class: "chan-body" });
  const known = new Set(ids.map((s) => s.toLowerCase()));
  const re = /(`[^`\n]+`)|(\*\*[^*\n]+\*\*)|(@[\w-]+)/g;
  String(text || "").split(/```/).forEach((part, i) => {
    if (i % 2) { const nl = part.indexOf("\n"); box.appendChild(el("pre", { class: "crew-code" }, nl >= 0 && nl < 20 ? part.slice(nl + 1) : part)); return; }
    if (!part.trim()) return;
    const p = el("div", { class: "chan-p" }); let last = 0, m;
    part = part.replace(/^\n+|\n+$/g, "");
    while ((m = re.exec(part))) {
      if (m.index > last) p.appendChild(document.createTextNode(part.slice(last, m.index)));
      if (m[1]) p.appendChild(el("code", { class: "crew-ic" }, m[1].slice(1, -1)));
      else if (m[2]) p.appendChild(el("strong", null, m[2].slice(2, -2)));
      else p.appendChild(el("span", { class: "chan-men" + (known.has(m[3].slice(1).toLowerCase()) || m[3] === "@all" ? " on" : "") }, m[3]));
      last = re.lastIndex;
    }
    if (last < part.length) p.appendChild(document.createTextNode(part.slice(last)));
    box.appendChild(p);
  });
  return box;
}

export default {
  id: "channels", title: "Channels", icon: "#", order: 30, flush: true,
  async mount(root, ctx) {
    let channels = [], presets = [], settings = {}, agents = [];
    let sel = ctx.param && ctx.param !== "_new" ? ctx.param : null;
    const creating = ctx.param === "_new";
    let cur = null; // controller of the open channel
    const gone = () => !wrap.isConnected;

    const listBox = el("div", { class: "chan-items" });
    const side = el("aside", { class: "chan-side" },
      el("div", { class: "chan-sh" }, el("b", null, "Channels"), el("span", { class: "sp" }), el("button", { class: "btn primary sm", type: "button", onclick: () => ctx.go("channels", "_new") }, "+ New")), listBox);
    const main = el("section", { class: "chan-main" });
    const wrap = el("div", { class: "chan-wrap" + (sel || creating ? " has-main" : "") }, side, main);
    root.appendChild(wrap);

    function drawList() {
      listBox.textContent = "";
      if (!channels.length) {
        listBox.appendChild(el("div", { class: "crew-empty" }, el("b", null, "No channels yet"), el("span", { class: "mut" }, "A channel is a shared room where several agents and you talk, hand work off and review each other."),
          el("button", { class: "btn primary", type: "button", onclick: () => ctx.go("channels", "_new") }, "Create a channel")));
        return;
      }
      for (const c of channels.slice().sort((a, b) => String(b.last_message_at || b.created).localeCompare(String(a.last_message_at || a.created)))) {
        const working = c.members.filter((m) => m.state === "working").length;
        listBox.appendChild(el("div", { class: "chan-li" + (c.id === sel ? " on" : ""), tabindex: 0, role: "button", onclick: () => ctx.go("channels", c.id), onkeydown: (e) => { if (e.key === "Enter") ctx.go("channels", c.id); } },
          el("div", { class: "chan-lt" }, el("span", { class: "crew-sdot " + (working ? "working" : "idle") }), el("b", null, "# " + clip(c.topic, 40))),
          el("div", { class: "chan-ls mut" }, c.members.map((m) => m.id).join(", ")),
          el("div", { class: "chan-ls mut" }, c.message_count + " msg" + (c.message_count === 1 ? "" : "s") + (c.last_message_at ? " · " + ago(c.last_message_at) : ""))));
      }
    }
    async function loadList() {
      const d = await j("/api/channels");
      channels = d.channels || []; presets = d.presets || []; settings = d.settings || {};
      drawList();
    }

    /* ---------- create form */
    function createForm() {
      const topic = el("input", { placeholder: "e.g. Plan the 2.0 release", maxlength: 200, "aria-label": "Topic" });
      const rows = el("div", { class: "chan-mrows" });
      const presetSel = el("select", { "aria-label": "Preset" }, el("option", { value: "" }, "Custom members"), presets.map((p) => el("option", { value: p.name }, p.name + "  (" + p.members.join(", ") + ")")));
      const orch = { v: "" };
      const err = el("p", { class: "crew-ferr" });
      const addRow = (v = {}) => {
        const id = el("input", { value: v.id || "", placeholder: "id (e.g. dev)", pattern: "[A-Za-z0-9_-]+", maxlength: 32, "aria-label": "Member id" });
        const ag = el("select", { "aria-label": "Agent template" }, (agents.length ? agents : [{ name: "dev-team" }]).map((a) => el("option", { value: a.name, selected: a.name === (v.agent || "dev-team") }, a.name)));
        const task = el("input", { value: v.task || "", placeholder: "Task / role for this member (optional)", "aria-label": "Task" });
        const listen = el("select", { title: "When this member reacts", "aria-label": "Listen mode" }, [["", "listen: default"], ["all", "hears all"], ["mention", "only @mentions"], ["silent", "silent"]].map(([k, l]) => el("option", { value: k }, l)));
        const lead = el("input", { type: "radio", name: "chan-orch", title: "Orchestrator", "aria-label": "Orchestrator", checked: !!v.orchestrator });
        const row = el("div", { class: "chan-mrow" }, lead, id, ag, listen, task, el("button", { class: "btn sm", type: "button", title: "Remove member", onclick: () => row.remove() }, "✕"));
        row._get = () => ({ id: id.value.trim(), agent: ag.value, task: task.value.trim(), listen: listen.value || undefined, orchestrator: lead.checked });
        rows.appendChild(row);
      };
      addRow({ id: "lead", orchestrator: true }); addRow({ id: "dev" });
      const custom = el("div", { class: "chan-custom" },
        el("div", { class: "chan-mh mut" }, el("span"), el("span", null, "Member"), el("span", null, "Agent"), el("span", null, "Listens"), el("span", null, "Task"), el("span")),
        rows, el("button", { class: "btn sm", type: "button", onclick: () => { if (rows.children.length < (settings.max_channel_agents || 3)) addRow(); else toast("This gateway allows at most " + settings.max_channel_agents + " agents per channel (channels.max_channel_agents).", true); } }, "+ Add member"));
      presetSel.onchange = () => custom.classList.toggle("hide", !!presetSel.value);
      const save = el("button", { class: "btn primary", type: "submit" }, "Create channel");
      const form = el("form", { class: "crew-form chan-form", novalidate: true, onsubmit: async (e) => {
        e.preventDefault(); err.textContent = "";
        const t = topic.value.trim(); if (!t) { err.textContent = "Give the channel a topic."; topic.focus(); return; }
        let b = { topic: t };
        if (presetSel.value) b.preset = presetSel.value;
        else {
          const ms = [...rows.children].map((r) => r._get()).filter((m) => m.id);
          if (!ms.length) { err.textContent = "Add at least one member."; return; }
          if (ms.some((m) => !/^[A-Za-z0-9_-]+$/.test(m.id))) { err.textContent = "Member ids use letters, digits, - and _."; return; }
          if (new Set(ms.map((m) => m.id.toLowerCase())).size !== ms.length) { err.textContent = "Member ids must be unique."; return; }
          b.members = ms; const o = ms.find((m) => m.orchestrator); if (o) b.orchestrator = o.id;
        }
        save.disabled = true;
        try { const r = await post("/api/channels", b); toast("Channel created"); ctx.go("channels", r.id); }
        catch (x) { err.textContent = /limit/i.test(x.message) ? x.message + " Raise channels.max_channels in Settings, or delete an old channel." : x.message; save.disabled = false; }
      } },
        el("h3", null, "New channel"),
        el("label", { class: "crew-f" }, el("span", { class: "crew-fl" }, "Topic"), topic),
        el("label", { class: "crew-f" }, el("span", { class: "crew-fl" }, "Members"), presetSel),
        custom,
        el("p", { class: "mut chan-note" }, "Pick the radio button for the orchestrator, the member who coordinates the others. Agents talk to each other with @id; the exchange budget (" + (settings.max_exchanges || 6) + " replies per pair) stops runaway loops until you post again."),
        err, el("div", { class: "row crew-end" }, el("button", { class: "btn", type: "button", onclick: () => ctx.go("channels") }, "Cancel"), save));
      setTimeout(() => topic.focus(), 0);
      return el("div", { class: "crew-formwrap" }, form);
    }

    /* ---------- one channel */
    function openChannel(id) {
      let alive = true, info = null, lastId = null, shown = new Set(), timer = 0, fetching = false, stick = true, pop = null, popIdx = 0, sending = false;
      const back = el("button", { class: "btn crew-back-btn", type: "button", onclick: () => ctx.go("channels") }, "← Channels");
      const head = el("div", { class: "chan-head" });
      const log = el("div", { class: "chan-log" });
      const typing = el("div", { class: "chan-typing mut" });
      const ta = el("textarea", { class: "chan-ta", rows: 2, placeholder: "Message the channel. Use @name to address a member…", "aria-label": "Message" });
      const popup = el("div", { class: "chan-pop hide", role: "listbox" });
      const send = el("button", { class: "btn primary", type: "button" }, "Send");
      const comp = el("div", { class: "chan-comp" }, popup, el("div", { class: "crew-cr" }, ta, send), el("div", { class: "chan-hint mut" }, "Enter to send, Shift+Enter for a new line. A message from you resets the exchange budget."));
      main.append(back, head, log, typing, comp);
      log.addEventListener("scroll", () => { stick = log.scrollHeight - log.scrollTop - log.clientHeight < 80; });
      const toBottom = () => { if (stick) log.scrollTop = log.scrollHeight; };
      const ids = () => (info ? info.members.map((m) => m.id) : []);

      function drawHead() {
        if (!info) return;
        const counts = info.exchange_counts || {}, max = info.max_exchanges || 6;
        const pairs = Object.entries(counts).sort((a, b) => b[1] - a[1]);
        const top = pairs.length ? pairs[0][1] : 0, pct = Math.min(100, (top / max) * 100);
        const spent = pairs.filter(([, n]) => n >= max);
        head.textContent = "";
        head.append(
          el("div", { class: "chan-ht" }, el("h3", null, "# " + info.topic), el("span", { class: "sp" }),
            el("button", { class: "btn sm danger", type: "button", onclick: async () => {
              if (!(await confirmDialog("Delete this channel?", "Members are stopped and the channel record, including its " + info.message_count + " message(s), is deleted.", "Delete channel"))) return;
              if (await attempt(del("/api/channels/" + enc(id)).then(() => true))) { toast("Channel deleted"); ctx.go("channels"); }
            } }, "Delete")),
          el("div", { class: "chan-members" }, info.members.map((m) => el("span", { class: "chan-mem " + m.state, title: [m.agent, m.role, m.task, "listens: " + (m.listen || "default")].filter(Boolean).join(" · ") },
            el("i", { style: `background:hsl(${hue(m.id)} 55% 50%)` }), m.id, m.orchestrator ? el("em", null, "lead") : null, el("span", { class: "chan-st" }, m.state)))),
          el("div", { class: "chan-budget" + (spent.length ? " spent" : pct >= 66 ? " warm" : "") }, el("span", { class: "mut" }, "Exchange budget"),
            el("span", { class: "meter" }, el("i", { style: `width:${pct}%` })), el("span", { class: "mut" }, top + " / " + max + (pairs.length ? "  busiest pair " + pairs[0][0] : "")),
            spent.length ? badge("spent: post to reset", "bad") : null));
        const w = info.members.filter((m) => m.state === "working").map((m) => m.id);
        typing.textContent = w.length ? w.join(", ") + (w.length > 1 ? " are" : " is") + " working…" : "";
        ta.placeholder = "Message the channel. Try @" + (ids()[0] || "name") + "…";
      }
      function addMessages(msgs) {
        let added = false;
        for (const m of msgs) {
          if (shown.has(m.id)) continue;
          shown.add(m.id); lastId = m.id; added = true;
          if (log.querySelector(".crew-empty")) log.textContent = "";
          if (m.kind === "system") { log.appendChild(el("div", { class: "chan-sys" }, body(m.text, ids()))); continue; }
          const mine = m.sender === HUMAN;
          const prev = log.lastElementChild;
          const cont = prev && prev.dataset && prev.dataset.sender === m.sender && !m.reply_to;
          const row = el("div", { class: "chan-msg" + (mine ? " mine" : "") + (cont ? " cont" : ""), "data-sender": m.sender },
            el("div", { class: "chan-av", style: `background:hsl(${hue(m.sender)} 55% 50%)` }, mine ? "Y" : m.sender.slice(0, 1).toUpperCase()),
            el("div", { class: "chan-mb" },
              el("div", { class: "chan-mh2" }, el("b", null, mine ? "You" : m.sender), m.kind === "agent" ? badge("agent") : null, el("span", { class: "mut" }, clock(m.ts)),
                m.reply_to ? el("span", { class: "mut" }, "↩ reply") : null),
              body(m.text, ids())));
          log.appendChild(row);
        }
        if (added) toBottom();
        if (!shown.size && !log.firstChild) log.appendChild(el("div", { class: "crew-empty" }, el("b", null, "Quiet in here"), el("span", { class: "mut" }, "Say something and address a member with @name to get them going.")));
      }
      async function fetchNew() {
        if (fetching || !alive) return; fetching = true;
        try {
          const d = await j("/api/channels/" + enc(id) + (lastId ? "?since=" + enc(lastId) : ""));
          if (!alive) return;
          if (!lastId && !shown.size) log.textContent = "";
          info = d; drawHead(); addMessages(d.messages || []);
          const c = channels.find((x) => x.id === id); if (c) { Object.assign(c, d); drawList(); }
        } catch (e) {
          if (/not found|404/i.test(e.message)) { alive = false; log.textContent = ""; log.appendChild(el("div", { class: "crew-empty" }, el("b", null, "Channel not found"), el("span", { class: "mut" }, "It may have been deleted."), el("button", { class: "btn", type: "button", onclick: () => ctx.go("channels") }, "Back to channels"))); head.textContent = ""; }
        } finally { fetching = false; }
      }
      function tick() {
        if (!alive || gone()) { alive = false; bus.removeEventListener("channel_message", onMsg); return; }
        if (!document.hidden) fetchNew();
        const busy = info && info.members.some((m) => m.state === "working");
        timer = setTimeout(tick, busy || sending ? 1500 : 5000);
      }
      const onMsg = (e) => { if (gone()) { alive = false; return bus.removeEventListener("channel_message", onMsg); } if (e.detail && e.detail.channel === id) fetchNew(); };
      bus.addEventListener("channel_message", onMsg);

      /* composer + @mention autocomplete */
      const closePop = () => { popup.classList.add("hide"); pop = null; };
      function mentionQuery() {
        const pos = ta.selectionStart, m = /(^|\s)@([\w-]*)$/.exec(ta.value.slice(0, pos));
        return m ? { q: m[2].toLowerCase(), start: pos - m[2].length - 1, pos } : null;
      }
      function updatePop() {
        const mq = mentionQuery(); if (!mq || !info) return closePop();
        const opts = [...info.members.map((m) => ({ id: m.id, sub: [m.orchestrator ? "orchestrator" : "", m.state, m.agent].filter(Boolean).join(" · ") })), { id: "all", sub: "everyone listening" }].filter((o) => o.id.toLowerCase().startsWith(mq.q));
        if (!opts.length) return closePop();
        pop = { opts, mq }; popIdx = Math.min(popIdx, opts.length - 1);
        popup.textContent = "";
        opts.forEach((o, i) => popup.appendChild(el("div", { class: "chan-po" + (i === popIdx ? " on" : ""), role: "option", onmousedown: (e) => { e.preventDefault(); pick(i); } },
          el("span", { class: "chan-av sm", style: `background:hsl(${hue(o.id)} 55% 50%)` }, o.id[0].toUpperCase()), el("b", null, "@" + o.id), el("small", { class: "mut" }, o.sub))));
        popup.classList.remove("hide");
      }
      function pick(i) {
        const o = pop.opts[i], v = ta.value, ins = "@" + o.id + " ";
        ta.value = v.slice(0, pop.mq.start) + ins + v.slice(pop.mq.pos);
        const c = pop.mq.start + ins.length; ta.setSelectionRange(c, c); closePop(); ta.focus();
      }
      ta.addEventListener("input", () => { popIdx = 0; updatePop(); });
      ta.addEventListener("click", updatePop);
      ta.addEventListener("blur", () => setTimeout(closePop, 120));
      ta.addEventListener("keydown", (e) => {
        if (pop) {
          if (e.key === "ArrowDown") { e.preventDefault(); popIdx = (popIdx + 1) % pop.opts.length; updatePop(); return; }
          if (e.key === "ArrowUp") { e.preventDefault(); popIdx = (popIdx + pop.opts.length - 1) % pop.opts.length; updatePop(); return; }
          if (e.key === "Enter" || e.key === "Tab") { e.preventDefault(); pick(popIdx); return; }
          if (e.key === "Escape") { e.preventDefault(); closePop(); return; }
        }
        if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); doSend(); }
      });
      async function doSend() {
        const text = ta.value.trim(); if (!text || sending) return;
        sending = true; send.disabled = true; ta.value = ""; closePop();
        stick = true;
        try { await post("/api/channels/" + enc(id) + "/messages", { text }); await fetchNew(); }
        catch (e) { toast(e.message, true); ta.value = text; }
        sending = false; send.disabled = false; ta.focus();
      }
      send.onclick = doSend;

      log.appendChild(el("p", { class: "mut", style: "padding:12px" }, "Loading…"));
      tick();
      return { stop() { alive = false; clearTimeout(timer); bus.removeEventListener("channel_message", onMsg); } };
    }

    /* ---------- routing */
    main.textContent = "";
    if (creating) {
      [agents] = await Promise.all([j("/api/agents").catch(() => []), loadList().catch(() => {})]);
      main.append(el("button", { class: "btn crew-back-btn", type: "button", onclick: () => ctx.go("channels") }, "← Channels"), createForm());
    } else {
      await loadList().catch((e) => listBox.appendChild(el("div", { class: "crew-note bad" }, e.message)));
      if (sel) cur = openChannel(sel);
      else {
        main.appendChild(el("div", { class: "crew-empty big" }, el("b", null, channels.length ? "Pick a channel" : "Agents working together"),
          el("span", { class: "mut" }, channels.length ? "Open a channel to read the conversation and join in with @mentions." : "Create a channel with a lead, a developer and a reviewer, give them a topic, and watch them hand work off."),
          channels.length ? null : el("button", { class: "btn primary", type: "button", onclick: () => ctx.go("channels", "_new") }, "New channel")));
      }
    }
    poll(wrap, () => loadList(), 6000);
  },
};
