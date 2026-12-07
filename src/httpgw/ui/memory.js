import { el, j, post, put, del, api, toast, attempt, table, tabs, badge, btn, ago, when, clip } from "/ui/core.js";

const TABS = [["facts", "Facts"], ["lessons", "Lessons"], ["docs", "Documents"], ["settings", "Settings"], ["portability", "Portability"]];
const MAX_DOC = 512 * 1024;
const bytes = (n) => (n < 1024 ? n + " B" : (n / 1024).toFixed(1) + " KiB");
const scopeLabel = (s) => (s ? s : "global");
const empty = (title, hint) => el("div", { class: "mem-empty" }, el("b", null, title), hint ? el("div", { class: "mut" }, hint) : null);
const shortScope = (s) => (s ? s.split("/").filter(Boolean).slice(-2).join("/") || s : "global");

function copyBtn(text, label = "Copy command") {
  return btn(label, async (b) => {
    try { await navigator.clipboard.writeText(text); toast("Copied"); } catch (e) { toast("Copy failed; select the text manually", true); }
  }, "sm");
}

// ------------------------------------------------------------------ facts
async function factsTab(box) {
  box.textContent = "";
  box.appendChild(el("p", { class: "mut" }, "Loading facts…"));
  const all = await j("/api/memory?limit=1000");
  const f = { q: "", kind: "", scope: "" };
  const kinds = [...new Set(all.map((x) => x.kind))].sort();
  const scopes = [...new Set(all.map((x) => scopeLabel(x.repo_scope)))].sort();
  const list = el("div", { class: "mem-list" });
  const count = el("span", { class: "mut" });
  const adder = el("div", { class: "card mem-add hide" });

  const draw = () => {
    list.textContent = "";
    const q = f.q.toLowerCase();
    const rows = all.filter((x) =>
      (!f.kind || x.kind === f.kind) && (!f.scope || scopeLabel(x.repo_scope) === f.scope) &&
      (!q || (x.text + " " + (x.tags || []).join(" ") + " " + (x.key || "")).toLowerCase().includes(q)));
    count.textContent = rows.length + " of " + all.length;
    if (!all.length) { list.appendChild(empty("No facts yet", "Facts are saved by agents as they learn, or add one with the button above.")); return; }
    if (!rows.length) { list.appendChild(empty("No facts match these filters")); return; }
    for (const x of rows) {
      const now = Date.now();
      const expired = x.valid_until && Date.parse(x.valid_until) <= now, future = x.valid_from && Date.parse(x.valid_from) > now;
      const det = el("div", { class: "mem-meta" },
        badge(x.kind, x.kind === "pinned" ? "run" : ""),
        el("span", { class: "mut", title: x.repo_scope || "global scope" }, "scope: " + shortScope(x.repo_scope)),
        (x.tags || []).map((t) => el("span", { class: "mem-tag" }, "#" + t)),
        x.key ? el("code", null, x.key) : null,
        expired ? badge("expired", "bad") : null, future ? badge("not yet valid") : null,
        x.confidence != null ? el("span", { class: "mut" }, "conf " + x.confidence) : null,
        el("span", { class: "sp" }),
        el("span", { class: "mut", title: when(x.created) }, ago(x.created)),
        el("code", { class: "mut", title: "id" }, x.id));
      list.appendChild(el("div", { class: "mem-item" + (expired ? " dim" : "") }, el("div", { class: "mem-text" }, x.text), det,
        el("div", { class: "mem-rm hide" }, el("code", null, "dev-team memory rm " + x.id), copyBtn("dev-team memory rm " + x.id))));
    }
    for (const it of list.querySelectorAll(".mem-item")) {
      it.addEventListener("click", (e) => { if (e.target.closest("button,input")) return; it.querySelector(".mem-rm").classList.toggle("hide"); });
    }
  };

  const buildAdder = () => {
    adder.textContent = "";
    const text = el("textarea", { rows: 2, placeholder: "The fact to remember" });
    const kind = el("select", null, ["fact", "preference", "decision", "pinned"].map((k) => el("option", { value: k }, k)));
    const tag = el("input", { placeholder: "tags, comma separated" });
    const glob = el("input", { type: "checkbox", checked: true });
    const cmd = el("code", { class: "mem-cmd" });
    const upd = () => {
      const t = tag.value.split(",").map((s) => s.trim()).filter(Boolean).map((s) => " --tag " + s).join("");
      cmd.textContent = "dev-team memory add " + JSON.stringify(text.value || "…") + " --kind " + kind.value + t + (glob.checked ? " --global" : "");
    };
    [text, kind, tag, glob].forEach((n) => n.addEventListener("input", upd)); upd();
    adder.append(
      el("div", { class: "mut" }, "The gateway has no endpoint for writing facts yet; build the command here and run it in a terminal (changes appear here on reload)."),
      text, el("div", { class: "row" }, kind, tag, el("label", { class: "row" }, glob, "global")),
      el("div", { class: "row" }, cmd, copyBtn(null, "Copy")));
    adder.querySelector(".btn").onclick = () => navigator.clipboard.writeText(cmd.textContent).then(() => toast("Copied"), () => toast("Copy failed", true));
  };

  box.textContent = "";
  box.appendChild(el("div", { class: "row mem-bar" },
    el("input", { type: "search", placeholder: "Search facts, tags, keys", class: "mem-search", oninput: (e) => { f.q = e.target.value; draw(); } }),
    el("select", { onchange: (e) => { f.kind = e.target.value; draw(); } }, el("option", { value: "" }, "All kinds"), kinds.map((k) => el("option", { value: k }, k))),
    el("select", { onchange: (e) => { f.scope = e.target.value; draw(); } }, el("option", { value: "" }, "All scopes"), scopes.map((k) => el("option", { value: k }, shortScope(k === "global" ? "" : k)))),
    count, el("span", { class: "sp" }),
    btn("Add fact", () => { adder.classList.toggle("hide"); buildAdder(); }, "primary"),
    btn("Refresh", () => attempt(factsTab(box)))));
  box.append(adder, list);
  draw();
}

// ------------------------------------------------------------------ lessons
const PAGE = 20;
async function lessonsTab(box, st) {
  const d = await j("/api/lessons?limit=" + PAGE + "&offset=" + st.offset);
  box.textContent = "";
  const scopes = [...new Set([...(st.scopes || []), ...d.lessons.map((l) => scopeLabel(l.repo_scope))])]; st.scopes = scopes;
  const reload = () => attempt(lessonsTab(box, st));

  const form = el("div", { class: "card mem-add" });
  const text = el("textarea", { rows: 2, placeholder: "A lesson agents should remember (injected into prompts)" });
  const scope = el("input", { placeholder: "repo scope path (blank = global)", class: "mem-scope" });
  const addB = btn("Add lesson", async (b) => {
    if (!text.value.trim()) return toast("Lesson text is required", true);
    b.disabled = true;
    await attempt(post("/api/lessons", { text: text.value.trim(), repo_scope: scope.value.trim() || undefined }).then(() => { toast("Lesson added"); st.offset = 0; reload(); }));
    b.disabled = false;
  }, "primary");
  text.addEventListener("keydown", (e) => { if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) addB.click(); });
  form.append(text, el("div", { class: "row" }, scope, addB, el("span", { class: "mut" }, "Ctrl/Cmd+Enter to add")));

  const rows = d.lessons.filter((l) => !st.scope || scopeLabel(l.repo_scope) === st.scope);
  const list = el("div", { class: "mem-list" });
  if (!d.total) list.appendChild(empty("No lessons yet", "Lessons are short rules agents learn from corrections. Add one above."));
  else if (!rows.length) list.appendChild(empty("No lessons on this page match the scope filter"));
  for (const l of rows) list.appendChild(lessonRow(l, reload));

  const last = Math.min(d.offset + d.returned, d.total);
  box.append(
    el("div", { class: "row mem-bar" },
      el("select", { onchange: (e) => { st.scope = e.target.value; reload(); } }, el("option", { value: "" }, "All scopes"),
        scopes.map((s) => el("option", { value: s, selected: s === st.scope }, shortScope(s === "global" ? "" : s)))),
      el("span", { class: "mut" }, d.total ? (d.offset + 1) + "–" + last + " of " + d.total : "0 lessons"), el("span", { class: "sp" }),
      btn("‹ Newer", () => { st.offset = Math.max(0, st.offset - PAGE); reload(); }, "sm" + (d.offset ? "" : " hide")),
      btn("Older ›", () => { st.offset += PAGE; reload(); }, "sm" + (d.omitted ? "" : " hide"))),
    form, list);
}

function lessonRow(l, reload) {
  const item = el("div", { class: "mem-item" });
  const view = () => {
    item.textContent = "";
    item.append(el("div", { class: "mem-text" }, l.text), el("div", { class: "mem-meta" },
      el("span", { class: "mut", title: l.repo_scope || "global" }, "scope: " + shortScope(l.repo_scope)),
      l.category ? badge(l.category) : null, l.source ? el("span", { class: "mut" }, l.source) : null, l.mode ? badge(l.mode) : null,
      el("span", { class: "sp" }), el("span", { class: "mut", title: when(l.created) }, ago(l.created)),
      btn("Edit", edit, "sm"), btn("Delete", remove, "sm danger")));
  };
  const remove = (b) => {
    if (!confirm("Delete this lesson?\n\n" + clip(l.text, 160))) return;
    attempt(del("/api/lessons/" + encodeURIComponent(l.id)).then(() => { toast("Lesson deleted"); reload(); }));
  };
  const edit = () => {
    item.textContent = "";
    const t = el("textarea", { rows: 3 }); t.value = l.text;
    const s = el("input", { class: "mem-scope", placeholder: "repo scope (blank = global)" }); s.value = l.repo_scope || "";
    const save = btn("Save", async (b) => {
      const nt = t.value.trim();
      if (!nt) return toast("Lesson text is required", true);
      if (nt === l.text && (s.value.trim() || null) === (l.repo_scope || null)) return view();
      b.disabled = true;
      // No update endpoint: add the replacement first so a failure never loses the lesson.
      await attempt(post("/api/lessons", { text: nt, repo_scope: s.value.trim() || undefined })
        .then(() => del("/api/lessons/" + encodeURIComponent(l.id))).then(() => { toast("Lesson updated"); reload(); }));
      b.disabled = false;
    }, "primary");
    t.addEventListener("keydown", (e) => { if (e.key === "Escape") view(); if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) save.click(); });
    item.append(t, el("div", { class: "row" }, s, save, btn("Cancel", view), el("span", { class: "mut" }, "Saving replaces the lesson (new id and date).")));
    t.focus();
  };
  view();
  return item;
}

// ------------------------------------------------------------------ documents
const DOCS = [["preferences", "Preferences", "Durable preferences injected into every session (preferences.md)."],
  ["projects", "Projects", "Notes about active projects and their conventions (projects.md)."],
  ["history", "History", "Consolidated session history; edit one day at a time."]];

async function docsTab(box, st) {
  box.textContent = "";
  const cur = st.doc || "preferences";
  const bar = el("div", { class: "row mem-bar" }, DOCS.map(([id, label]) =>
    btn(label, () => { if (dirty() && !confirm("Discard unsaved changes?")) return; st.doc = id; st.day = null; attempt(docsTab(box, st)); }, "sm" + (id === cur ? " primary" : ""))));
  const info = DOCS.find((d) => d[0] === cur);
  box.append(bar, el("p", { class: "mut" }, info[2]));

  const isHist = cur === "history";
  let days = [], day = st.day, base = "";
  if (isHist) {
    const h = await j("/api/memory/history");
    days = h.days || [];
    if (!day && days.length) day = days[days.length - 1].date;
    if (!days.length) { box.appendChild(empty("No history yet", "Daily history files appear after sessions are consolidated.")); return; }
    box.appendChild(el("div", { class: "row mem-bar" }, el("label", { class: "row" }, "Day",
      el("select", { onchange: (e) => { if (dirty() && !confirm("Discard unsaved changes?")) { e.target.value = day; return; } st.day = e.target.value; attempt(docsTab(box, st)); } },
        days.slice().reverse().map((d) => el("option", { value: d.date, selected: d.date === day }, d.date + " (" + d.entries + ")"))))));
    base = (await j("/api/memory/history?date=" + encodeURIComponent(day))).content;
  } else base = (await j("/api/memory/" + cur)).content;

  const ta = el("textarea", { class: "mem-doc", spellcheck: "false", rows: 18 }); ta.value = base;
  const stat = el("span", { class: "mut" });
  const saveB = btn("Save", async (b) => {
    if (new Blob([ta.value]).size > MAX_DOC) return;
    b.disabled = true;
    await attempt(put("/api/memory/" + cur, isHist ? { content: ta.value, date: day } : { content: ta.value }).then(() => { base = ta.value; toast("Saved"); upd(); }));
    upd();
  }, "primary");
  const revert = btn("Revert", () => { ta.value = base; upd(); });
  const dirty = () => ta.value !== base;
  const upd = () => {
    const n = new Blob([ta.value]).size, over = n > MAX_DOC;
    stat.textContent = "";
    stat.append(bytes(n) + " / " + bytes(MAX_DOC));
    if (over) stat.append(el("b", { class: "mem-bad" }, " — over the size limit, shorten it to save"));
    saveB.disabled = !dirty() || over; revert.disabled = !dirty();
    dot.classList.toggle("hide", !dirty());
  };
  const dot = el("span", { class: "mem-dirty" }, "● unsaved changes");
  ta.addEventListener("input", upd);
  ta.addEventListener("keydown", (e) => { if ((e.metaKey || e.ctrlKey) && e.key === "s") { e.preventDefault(); if (!saveB.disabled) saveB.click(); } });
  window.__memDirty = dirty;
  box.append(ta, el("div", { class: "row" }, saveB, revert, dot, el("span", { class: "sp" }), stat));
  if (!base) box.insertBefore(el("p", { class: "mut" }, "Empty. Write markdown below and save to create it."), ta);
  upd();
}

// ------------------------------------------------------------------ settings
async function settingsTab(box) {
  const s = await j("/api/memory/settings");
  box.textContent = "";
  const hours = el("input", { type: "number", min: 0.5, max: 24, step: 0.5, value: s.history_idle_hours });
  const days = el("input", { type: "number", min: 0, max: 36500, step: 1, value: s.history_max_days });
  const save = btn("Save settings", async (b) => {
    const h = Number(hours.value), d = Number(days.value);
    if (!(h >= 0.5 && h <= 24)) return toast("Idle hours must be between 0.5 and 24", true);
    if (!Number.isInteger(d) || d < 0 || d > 36500) return toast("Max days must be a whole number 0-36500", true);
    b.disabled = true;
    await attempt(put("/api/memory/settings", { history_idle_hours: h, history_max_days: d }).then((r) => { hours.value = r.history_idle_hours; days.value = r.history_max_days; toast("Settings saved"); }));
    b.disabled = false;
  }, "primary");
  box.append(el("div", { class: "card mem-form" },
    el("label", null, el("b", null, "History idle hours"), hours, el("small", { class: "mut" }, "A session idle this long is consolidated into the daily history (0.5-24).")),
    el("label", null, el("b", null, "History retention (days)"), days, el("small", { class: "mut" }, "Older daily files are dropped. 0 keeps everything.")),
    el("div", { class: "row" }, save)),
    el("div", { class: "card mem-form" }, el("b", null, "Embeddings"),
      el("p", { class: "mut" }, "The embedding provider, model and mode are not exposed by the memory settings endpoint. Change them with the CLI:"),
      el("code", null, "dev-team config set memory.embedding_provider bedrock"),
      el("code", null, "dev-team memory reindex")));
}

// ------------------------------------------------------------------ portability
function rawHeaders() { let t = null; try { t = sessionStorage.getItem("dt_tok"); } catch (e) {} return t ? { Authorization: "Bearer " + t } : {}; }

async function portTab(box) {
  box.textContent = "";
  const out = el("div");
  const file = el("input", { type: "file", accept: ".gz,.tgz,application/gzip" });
  let blob = null;
  const post_ = (url, body) => fetch(url, { method: "POST", credentials: "same-origin", headers: { ...rawHeaders(), "Content-Type": "application/gzip" }, body });
  const showPreview = (p) => {
    out.textContent = "";
    const bad = (p.unsafe_paths || []).concat(p.refused_paths || []);
    out.append(el("div", { class: "card" },
      el("b", null, "Import preview"),
      el("div", { class: "kv" }, el("span", { class: "mut" }, "Files"), String(p.files), el("span", { class: "mut" }, "Would overwrite"), String(p.would_overwrite)),
      bad.length ? el("div", { class: "mem-bad" }, "Refused (unsafe or credential paths): " + bad.slice(0, 8).join(", ")) : null,
      el("div", { class: "mem-files mono" }, (p.listed || []).map((n) => el("div", null, n))),
      el("div", { class: "row" },
        btn("Import and overwrite", async (b) => {
          if (!confirm("Importing overwrites " + p.would_overwrite + " existing file(s). A safety snapshot is taken first. Continue?")) return;
          b.disabled = true;
          try {
            const r = await post_("/api/portability/import?confirm=1", blob); const d = await r.json().catch(() => ({}));
            if (!r.ok) throw new Error((d.error && d.error.message) || "HTTP " + r.status);
            toast(d.message || "Imported"); out.textContent = ""; file.value = ""; blob = null;
          } catch (e) { toast(e.message, true); b.disabled = false; }
        }, "danger" + (p.ok ? "" : " hide")),
        btn("Cancel", () => { out.textContent = ""; file.value = ""; blob = null; }))));
  };
  file.addEventListener("change", async () => {
    const f = file.files[0]; if (!f) return;
    blob = f; out.textContent = "";
    try {
      const r = await post_("/api/portability/preview", f); const d = await r.json().catch(() => ({}));
      if (!r.ok) throw new Error((d.error && d.error.message) || "HTTP " + r.status);
      showPreview(d);
    } catch (e) { toast(e.message, true); }
  });
  box.append(
    el("div", { class: "card mem-form" }, el("b", null, "Export"),
      el("p", { class: "mut" }, "Download memory, lessons, crews and config as a .tar.gz. Credentials and gateway secrets are never included."),
      el("div", { class: "row" }, btn("Download export", async (b) => {
        b.disabled = true;
        try {
          const r = await api("/api/portability/export"); if (!r.ok) throw new Error("HTTP " + r.status);
          const u = URL.createObjectURL(await r.blob());
          const a = el("a", { href: u, download: "dev-team-export-" + new Date().toISOString().slice(0, 10) + ".tar.gz" }); document.body.appendChild(a); a.click(); a.remove(); setTimeout(() => URL.revokeObjectURL(u), 5000);
        } catch (e) { toast("Export failed: " + e.message, true); }
        b.disabled = false;
      }, "primary"))),
    el("div", { class: "card mem-form" }, el("b", null, "Import"),
      el("p", { class: "mut" }, "Choose an export archive to preview what it contains. Nothing changes until you confirm."), file, out));
}

export default {
  id: "memory", title: "Memory", icon: "🧠", order: 60,
  async mount(root, ctx) {
    let cur = TABS.some((t) => t[0] === ctx.param) ? ctx.param : "facts";
    const st = { offset: 0, scope: "", doc: "preferences" };
    const bar = el("div"), body = el("div", { class: "mem-body" });
    root.append(bar, body);
    const draw = async () => {
      bar.textContent = ""; bar.appendChild(tabs(TABS, cur, (id) => {
        if (window.__memDirty && window.__memDirty() && !confirm("Discard unsaved changes?")) return;
        window.__memDirty = null; cur = id; try { history.replaceState(null, "", "#/memory/" + id); } catch (e) {} draw();
      }));
      body.textContent = ""; body.appendChild(el("p", { class: "mut" }, "Loading…"));
      const mine = cur, tmp = el("div");
      try {
        await ({ facts: factsTab, lessons: (b) => lessonsTab(b, st), docs: (b) => docsTab(b, st), settings: settingsTab, portability: portTab }[cur])(tmp);
        if (mine === cur) { body.textContent = ""; body.appendChild(tmp); tmp.className = ""; }
      } catch (e) { body.textContent = ""; body.appendChild(el("div", { class: "mem-empty" }, el("b", { class: "mem-bad" }, "Could not load: " + e.message), btn("Retry", draw))); }
    };
    await draw();
  },
};
