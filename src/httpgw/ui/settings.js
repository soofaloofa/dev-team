// Settings view: config registry, models, agents and skills, MCP servers, security, doctor.
import { el, j, post, put, del, toast, attempt, badge, btn, tabs, ago, when, clip } from "/ui/core.js";

const TABS = [["general", "General"], ["models", "Models"], ["agents", "Agents & Skills"], ["mcp", "MCP servers"], ["security", "Security"], ["doctor", "Doctor"]];

const empty = (title, hint) => el("div", { class: "set-empty" }, el("b", null, title), hint ? el("span", { class: "mut" }, hint) : null);
const money = (n) => "$" + Number(n || 0).toFixed(2);
const rc = (n, ...k) => n.replaceChildren(...k.flat().filter((x) => x != null && x !== false));
const loading = () => el("p", { class: "mut" }, "Loading…");
const errBox = (e) => el("p", { class: "set-err" }, "Could not load: " + (e.message || e));
async function busy(b, fn) { b.disabled = true; try { return await fn(); } finally { b.disabled = false; } }
const field = (label, input, hint) => el("label", { class: "set-f" }, el("span", { class: "mut" }, label), input, hint ? el("small", { class: "mut" }, hint) : null);
/** Fetch into `box` with loading and error states. */
async function load(box, fn) {
  rc(box, loading());
  try { await fn(); } catch (e) { rc(box, errBox(e)); }
}

// ------------------------------------------------------------------------------------- general
const ORIGIN_KIND = { default: "", user: "ok", local: "ok", project: "run", env: "run", "ambient-env": "", cli: "run" };

function fmtVal(v) { return v == null ? "" : typeof v === "object" ? JSON.stringify(v) : String(v); }

/** An input for one registry key. Returns {node, get(): {value} | {error}, set(v), onChange(fn)}. */
function editor(k) {
  const listeners = [];
  const fire = () => listeners.forEach((f) => f());
  let node, get, set;
  const dflt = fmtVal(k.default);
  if (k.sensitive) {
    node = el("input", { type: "password", placeholder: "••••••••  (enter a new value to replace)", autocomplete: "off" });
    get = () => (node.value ? { value: k.type === "list" ? node.value.split(",").map((s) => s.trim()).filter(Boolean) : node.value } : { skip: true });
    set = () => { node.value = ""; };
  } else if (k.type === "boolean") {
    node = el("select", null, el("option", { value: "" }, "(default: " + (k.default == null ? "unset" : k.default) + ")"), el("option", { value: "true" }, "true"), el("option", { value: "false" }, "false"));
    get = () => (node.value === "" ? { value: null } : { value: node.value === "true" });
    set = (v) => { node.value = v == null ? "" : String(v); };
  } else if (k.enum) {
    node = el("select", null, el("option", { value: "" }, "(default: " + (k.default == null ? "unset" : k.default) + ")"), k.enum.map((x) => el("option", { value: x }, x)));
    get = () => ({ value: node.value === "" ? null : node.value });
    set = (v) => { node.value = v == null ? "" : String(v); };
  } else if (k.type === "integer" || k.type === "float") {
    const b = k.bounds || {};
    node = el("input", { type: "number", step: k.type === "integer" ? "1" : "any", min: b.min, max: b.max, placeholder: dflt ? "default " + dflt : "unset" });
    get = () => {
      if (node.value.trim() === "") return { value: null };
      const n = Number(node.value);
      if (!Number.isFinite(n)) return { error: "not a number" };
      if (k.type === "integer" && !Number.isInteger(n)) return { error: "must be a whole number" };
      return { value: n };
    };
    set = (v) => { node.value = v == null ? "" : String(v); };
  } else if (k.type === "list") {
    node = el("textarea", { rows: 2, placeholder: "one entry per line" + (dflt && dflt !== "[]" ? "\n(default " + dflt + ")" : "") });
    get = () => { const l = node.value.split("\n").map((s) => s.trim()).filter(Boolean); return { value: l }; };
    set = (v) => { node.value = Array.isArray(v) ? v.join("\n") : ""; };
  } else if (k.type === "object") {
    node = el("textarea", { rows: 3, class: "mono", placeholder: "{ } JSON object" });
    get = () => {
      if (!node.value.trim()) return { value: null };
      try { const o = JSON.parse(node.value); if (o === null || typeof o !== "object" || Array.isArray(o)) return { error: "must be a JSON object" }; return { value: o }; }
      catch (e) { return { error: "invalid JSON: " + e.message }; }
    };
    set = (v) => { node.value = v == null || (typeof v === "object" && !Object.keys(v).length) ? "" : JSON.stringify(v, null, 2); };
  } else {
    node = el("input", { type: "text", placeholder: dflt ? "default " + dflt : "unset" });
    get = () => ({ value: node.value === "" ? null : node.value });
    set = (v) => { node.value = v == null ? "" : String(v); };
  }
  node.addEventListener("input", fire);
  node.addEventListener("change", fire);
  set(k.sensitive ? null : k.value);
  return { node, get, set, onChange: (f) => listeners.push(f) };
}

function configRow(k, state) {
  const ed = editor(k);
  const err = el("div", { class: "set-err hide" });
  const origin = el("span");
  const setOrigin = (o) => { rc(origin, badge(o, ORIGIN_KIND[o] || "")); };
  setOrigin(k.origin);
  let cur = k;
  const save = btn("Save", (b) => doSave(b, false), "sm primary");
  const saveLocal = btn("Save to local", (b) => doSave(b, true), "sm");
  const reset = btn("Reset", (b) => doSave(b, false, true), "sm");
  save.disabled = saveLocal.disabled = true;
  const bounds = k.bounds ? el("small", { class: "mut" }, "allowed " + (k.bounds.min != null ? k.bounds.min : "-inf") + " to " + (k.bounds.max != null ? k.bounds.max : "inf")) : null;

  const dirty = () => {
    const g = ed.get();
    if (g.skip) return false;
    if (g.error) return true;
    return JSON.stringify(g.value) !== JSON.stringify(cur.value == null ? null : cur.value);
  };
  ed.onChange(() => { err.classList.add("hide"); const d = dirty(); save.disabled = saveLocal.disabled = !d; row.classList.toggle("dirty", d); });

  async function doSave(b, local, remove) {
    let value = null;
    if (!remove) {
      const g = ed.get();
      if (g.error) { err.textContent = g.error; err.classList.remove("hide"); return; }
      value = g.value;
    }
    await busy(b, async () => {
      try {
        const r = await put("/api/config", { key: k.key, value, local });
        cur = { ...cur, value: r.value, origin: r.origin };
        ed.set(r.value); setOrigin(r.origin);
        err.classList.add("hide"); row.classList.remove("dirty"); save.disabled = saveLocal.disabled = true;
        toast(k.key + (remove ? " reset" : " saved") + (r.restart_required ? " (applies after restart)" : ""));
        if (r.restart_required) state.restart();
      } catch (e) { err.textContent = e.message; err.classList.remove("hide"); }
    });
    save.disabled = saveLocal.disabled = !dirty();
  }
  const row = el("div", { class: "set-row" },
    el("div", { class: "set-key" }, el("code", null, k.key), k.owner_only ? badge("owner only") : null, k.sensitive ? badge("secret") : null, origin),
    el("div", { class: "set-in" }, ed.node, bounds, err),
    el("div", { class: "set-act" }, save, saveLocal, k.origin === "default" ? null : reset));
  row.dataset.key = k.key.toLowerCase();
  return row;
}

async function generalTab(box) {
  await load(box, async () => {
    const reg = await j("/api/config/registry");
    const groups = new Map();
    for (const k of reg.keys) {
      if (/^(crews|channels|channel_presets|connections|mcp_servers)(\.|$)/.test(k.key)) continue;
      const g = k.key.includes(".") ? k.key.split(".")[0] : "general";
      if (!groups.has(g)) groups.set(g, []);
      groups.get(g).push(k);
    }
    const order = ["general", ...[...groups.keys()].filter((g) => g !== "general").sort()];
    const banner = el("div", { class: "set-restart hide" }, "Saved. The running gateway reads its config at start; restart it for changes to apply everywhere.");
    const state = { restart: () => banner.classList.remove("hide") };
    const q = el("input", { class: "set-search", type: "search", placeholder: "Search settings (key or section)…" });
    const onlySet = el("input", { type: "checkbox" });
    const sections = order.map((g) => {
      const rows = groups.get(g).map((k) => configRow(k, state));
      const nSet = groups.get(g).filter((k) => k.origin !== "default").length;
      const d = el("details", { class: "set-sec", open: g === "general" ? "" : null },
        el("summary", null, el("b", null, g), el("span", { class: "mut" }, groups.get(g).length + " settings" + (nSet ? ", " + nSet + " customized" : ""))),
        el("div", { class: "set-rows" }, rows));
      return { g, d, rows, keys: groups.get(g) };
    });
    const apply = () => {
      const s = q.value.trim().toLowerCase();
      let shown = 0;
      for (const sec of sections) {
        let n = 0;
        sec.rows.forEach((r, i) => {
          const k = sec.keys[i];
          const hit = (!s || r.dataset.key.includes(s) || sec.g.includes(s)) && (!onlySet.checked || k.origin !== "default");
          r.classList.toggle("hide", !hit); if (hit) n++;
        });
        sec.d.classList.toggle("hide", n === 0);
        if (s) sec.d.open = n > 0;
        shown += n;
      }
      none.classList.toggle("hide", shown > 0);
    };
    const none = el("div", { class: "set-empty hide" }, el("b", null, "No settings match"), el("span", { class: "mut" }, "Try a shorter search."));
    q.addEventListener("input", apply); onlySet.addEventListener("change", apply);
    const files = reg.files || {};
    const warn = (reg.warnings || []).length ? el("div", { class: "set-restart" }, reg.warnings.join(" ")) : null;
    rc(box, ...[
      el("div", { class: "row set-bar" }, q, el("label", { class: "row mut" }, onlySet, "Customized only"), el("span", { class: "sp" }),
        el("span", { class: "mut" }, reg.keys.length + " settings")),
      el("p", { class: "mut set-files" }, "Saved to ", el("code", null, files.user || "config.toml"), ". \"Save to local\" writes ", el("code", null, files.local || "config.local.toml"), " instead (machine-specific overrides). Clearing a field and saving removes the key."),
      banner, warn, ...sections.map((s) => s.d), none].filter(Boolean));
  });
}

// ------------------------------------------------------------------------------------- models
async function modelsTab(box) {
  await load(box, async () => {
    const [m, reg] = await Promise.all([j("/api/models"), j("/api/config/registry")]);
    const keyVal = (key) => (reg.keys.find((k) => k.key === key) || {}).value;
    let configured = keyVal("model") || m.configured || m.default;
    const isCur = (x) => x.key === configured || (x.aliases || []).includes(configured) || x.resolved_id === configured || x.base_id === configured;
    const fb = el("textarea", { rows: 2, placeholder: "one model per line, tried in order when the default fails" });
    fb.value = (keyVal("fallback_models") || []).join("\n");
    const rows = el("tbody");
    const draw = () => rc(rows, ...m.models.map((x) => el("tr", { class: isCur(x) ? "set-cur" : "" },
      el("td", null, el("b", null, x.display), isCur(x) ? badge("default", "run") : null, el("div", null, el("code", { class: "mut" }, x.key))),
      el("td", null, (x.aliases || []).map((a) => badge(a))),
      el("td", { class: "num" }, x.window.toLocaleString() + (x.window_1m ? " (1M)" : "")),
      el("td", { class: "num" }, (x.max_output || 0).toLocaleString()),
      el("td", { class: "num" }, money(x.pricing.input) + " / " + money(x.pricing.output), el("div", { class: "mut" }, "cache " + money(x.pricing.cache_read) + " / " + money(x.pricing.cache_write))),
      el("td", null, badge(x.effort || "none"), x.caching ? badge("cache", "ok") : null),
      el("td", null, isCur(x) ? null : btn("Make default", async (b) => {
        await busy(b, async () => {
          const r = await attempt(put("/api/config", { key: "model", value: x.aliases && x.aliases[0] ? x.aliases[0] : x.key }));
          if (r) { configured = r.value; toast("Default model: " + x.display); draw(); }
        });
      }, "sm")))));
    draw();
    const tbl = el("div", { class: "set-tw" }, el("table", null, el("thead", null, el("tr", null, ["Model", "Aliases", "Context", "Max out", "USD / M tokens (in / out)", "Features", ""].map((h) => el("th", null, h)))), rows));
    rc(box, 
      el("div", { class: "row set-bar" }, el("h3", null, "Models"),
        el("span", { class: "mut" }, "Backend ", el("b", null, m.backend), m.region ? " · region " + m.region : ""), el("span", { class: "sp" }),
        el("span", { class: "mut" }, "Configured default: "), el("code", null, configured || "(builtin " + m.default + ")")),
      tbl,
      el("h3", null, "Fallback models"),
      el("div", { class: "set-form card" }, field("Fallbacks", fb, "Used in order when the primary model errors or is throttled."),
        el("div", { class: "row" }, btn("Save fallbacks", async (b) => {
          await busy(b, async () => {
            const v = fb.value.split("\n").map((s) => s.trim()).filter(Boolean);
            const r = await attempt(put("/api/config", { key: "fallback_models", value: v }));
            if (r) toast("Fallbacks saved");
          });
        }, "primary"), el("span", { class: "mut" }, "Custom models can be added in ", el("code", null, "models.json"), " in the home directory.")))
    );
  });
}

// ------------------------------------------------------------------------------------- agents & skills
function agentCard(a) {
  const chips = (label, v) => (v && v.length ? el("div", { class: "row" }, el("span", { class: "mut" }, label), (Array.isArray(v) ? v : [v]).map((x) => badge(x))) : null);
  return el("div", { class: "card set-agent" },
    el("div", { class: "row" }, el("b", null, a.name), a.approval_mode ? badge(a.approval_mode, a.approval_mode === "readonly" ? "ok" : "") : null, a.model ? badge(a.model) : null, a.backend ? badge(a.backend) : null),
    el("p", { class: "mut" }, a.description || "No description."),
    el("div", { class: "kv set-kv" },
      el("span", { class: "mut" }, "Max iterations"), el("span", null, a.max_iterations == null ? "default" : a.max_iterations),
      el("span", { class: "mut" }, "Memory"), el("span", null, a.memory_mode || "default")),
    chips("Skills", a.skills), chips("Tools", a.tools), chips("MCP", a.mcp_servers),
    a.welcome_message ? el("p", { class: "mut set-welcome" }, "“" + clip(a.welcome_message, 160) + "”") : null);
}

const NEW_SKILL = "---\nname: my-skill\ndescription: One sentence on when to use this skill\n---\n# My skill\n\nInstructions for the agent.\n";

function skillsPanel(box) {
  const list = el("div", { class: "set-skills" });
  const pane = el("div", { class: "set-skillpane card" }, el("p", { class: "mut" }, "Select a skill to read it."));
  let skills = [], sel = null;
  const q = el("input", { type: "search", placeholder: "Filter skills…", class: "set-search" });

  function drawList() {
    const s = q.value.trim().toLowerCase();
    const rows = skills.filter((x) => !s || (x.name + " " + x.description).toLowerCase().includes(s));
    rc(list, ...(rows.length ? rows.map((x) => el("div", { class: "li set-skill" + (sel === x.name ? " on" : ""), onclick: () => open(x.name) },
      el("div", { class: "row" }, el("b", null, x.name), badge(x.source, x.editable ? "ok" : "")), el("small", null, x.description)))
      : [el("p", { class: "mut" }, "No skills match.")]));
  }
  async function open(name) {
    sel = name; drawList();
    rc(pane, loading());
    try {
      const s = await j("/api/skills/" + encodeURIComponent(name));
      viewSkill(s);
    } catch (e) { rc(pane, errBox(e)); }
  }
  function viewSkill(s) {
    const meta = skills.find((x) => x.name === s.name) || s;
    const head = el("div", { class: "row" }, el("h3", null, s.name), badge(meta.source || ""), el("span", { class: "sp" }),
      btn(meta.editable ? "Edit" : "Customize as user skill", () => editSkill(s.name, s.content, !meta.editable), "sm primary"));
    rc(pane, head, meta.path ? el("div", { class: "mut" }, el("code", null, meta.path)) : null, el("pre", { class: "set-pre" }, s.content || "(empty)"));
  }
  function editSkill(name, content, isNew) {
    const nm = el("input", { value: name, disabled: isNew === "new" ? null : "" });
    const ta = el("textarea", { class: "set-skilled mono", rows: 18 }); ta.value = content;
    const err = el("div", { class: "set-err hide" });
    const saveIt = async (b) => {
      const n = nm.value.trim();
      if (!/^[a-z0-9_-]{1,64}$/.test(n)) { err.textContent = "Name must be 1-64 characters of a-z, 0-9, _ or -."; err.classList.remove("hide"); nm.focus(); return; }
      if (!ta.value.trim()) { err.textContent = "Content cannot be empty."; err.classList.remove("hide"); return; }
      await busy(b, async () => {
        try {
          const r = await put("/api/skills/" + encodeURIComponent(n), { content: ta.value });
          toast((r.created ? "Created " : "Saved ") + n + (r.overrides ? " (overrides " + r.overrides + ")" : ""));
          await refresh(); await open(n);
        } catch (e) { err.textContent = e.message; err.classList.remove("hide"); }
      });
    };
    ta.addEventListener("keydown", (e) => { if (e.key === "s" && (e.metaKey || e.ctrlKey)) { e.preventDefault(); saveIt(pane.querySelector(".primary")); } });
    rc(pane, el("div", { class: "row" }, el("h3", null, isNew === "new" ? "New skill" : "Edit skill")),
      field("Name", nm, isNew && isNew !== "new" ? "A user skill with this name shadows the " + "builtin one." : null), field("SKILL.md", ta), err,
      el("div", { class: "row" }, btn("Save", saveIt, "primary"), btn("Cancel", () => (name && skills.some((x) => x.name === name) ? open(name) : rc(pane, el("p", { class: "mut" }, "Select a skill to read it."))))));
    (isNew === "new" ? nm : ta).focus();
  }
  async function refresh() { skills = (await j("/api/skills")).skills; drawList(); }
  q.addEventListener("input", drawList);
  box.append(el("div", { class: "set-split" },
    el("div", { class: "set-skcol" }, el("div", { class: "row set-bar" }, q, btn("New", () => editSkill("", NEW_SKILL, "new"), "primary sm")), list), pane));
  return load(list, refresh);
}

async function agentsTab(box) {
  await load(box, async () => {
    const agents = await j("/api/agents");
    const skillsBox = el("div");
    rc(box, el("h3", null, "Agents"),
      agents.length ? el("div", { class: "grid" }, agents.map(agentCard)) : empty("No agents", "Define agents in your home or project directory."),
      el("h3", { class: "set-h" }, "Skills"), skillsBox);
    await skillsPanel(skillsBox);
  });
}

// ------------------------------------------------------------------------------------- mcp
const STATUS_KIND = { ok: "ok", error: "bad", timeout: "bad", refused: "bad", needs_auth: "", disabled: "", unapproved: "" };

function serverCard(s, refresh) {
  const out = el("div", { class: "set-probe" });
  let stBadge;
  const state = s.disabled ? "disabled" : s.quarantined ? "quarantined" : s.last_status || "unprobed";
  const toolRow = (t) => {
    const short = t.replace(/^mcp__.+?__/, "");
    const cb = el("input", { type: "checkbox", checked: "" });
    cb.addEventListener("change", async () => {
      const r = await attempt(post("/api/mcp/servers/" + encodeURIComponent(s.name) + "/enabled", { enabled: cb.checked, tool: short }));
      if (!r) cb.checked = !cb.checked; else toast(short + (cb.checked ? " enabled" : " disabled"));
    });
    return el("label", { class: "set-tool" }, cb, el("code", null, short));
  };
  // A probe lists only enabled tools, so a disabled one is re-enabled by name.
  const showTools = (tools) => {
    const name = el("input", { placeholder: "tool name", class: "set-toolname" });
    const setTool = (b, enabled) => name.value.trim() ? busy(b, async () => {
      const r = await attempt(post("/api/mcp/servers/" + encodeURIComponent(s.name) + "/enabled", { enabled, tool: name.value.trim() }));
      if (r) { toast(name.value.trim() + (enabled ? " enabled" : " disabled")); name.value = ""; }
    }) : name.focus();
    out.append(el("details", { class: "set-tools" }, el("summary", { class: "mut" }, (tools || []).length + " enabled tools"),
      el("div", { class: "set-toollist" }, (tools || []).map(toolRow)),
      el("div", { class: "row" }, name, btn("Enable", (b) => setTool(b, true), "sm"), btn("Disable", (b) => setTool(b, false), "sm"))));
  };
  const probe = btn("Probe", (b) => busy(b, async () => {
    rc(out, el("span", { class: "mut" }, "Probing…"));
    try {
      const r = await post("/api/mcp/servers/" + encodeURIComponent(s.name) + "/probe");
      rc(out, el("div", { class: "row" }, badge(r.status, STATUS_KIND[r.status] || ""), r.error ? el("span", { class: "set-err" }, clip(r.error, 300)) : null, r.hint ? el("span", { class: "mut" }, r.hint) : null));
      if (r.tools) showTools(r.tools);
      toast(s.name + ": " + r.status, r.status !== "ok");
      stBadge.textContent = r.status; stBadge.className = "badge " + (STATUS_KIND[r.status] || "");
    } catch (e) { rc(out, el("span", { class: "set-err" }, e.message)); }
  }), "sm");
  const toggle = btn(s.disabled ? "Enable" : "Disable", (b) => busy(b, async () => {
    const r = await attempt(post("/api/mcp/servers/" + encodeURIComponent(s.name) + "/enabled", { enabled: !!s.disabled }));
    if (r) { toast(s.name + (s.disabled ? " enabled" : " disabled")); refresh(); }
  }), "sm");
  const rm = btn("Remove", (b) => {
    if (!confirm("Remove MCP server `" + s.name + "`?")) return;
    return busy(b, async () => { const r = await attempt(del("/api/mcp/servers/" + encodeURIComponent(s.name))); if (r) { toast("Removed " + s.name); refresh(); } });
  }, "sm danger");
  return el("div", { class: "card set-mcp" },
    el("div", { class: "row" }, el("b", null, s.name), badge(s.transport), (stBadge = badge(state, s.quarantined || s.last_status === "error" ? "bad" : s.last_status === "ok" && !s.disabled ? "ok" : "")),
      s.approved === false ? badge("not approved", "bad") : null, el("span", { class: "sp" }), probe, toggle, rm),
    el("code", { class: "set-target mut" }, s.target),
    el("div", { class: "row mut" }, el("span", null, "origin " + s.origin), s.tools != null ? el("span", null, s.tools + " tools") : null,
      s.failures ? el("span", { class: "set-err" }, s.failures + " failures") : null, s.probed_at ? el("span", null, "probed " + ago(s.probed_at)) : null),
    s.quarantined ? el("div", { class: "set-restart" }, "Quarantined after repeated failures; a successful probe clears it.") : null,
    s.hint ? el("div", { class: "mut" }, s.hint) : null, out);
}

function addServerForm(refresh) {
  let kind = "http";
  const name = el("input", { placeholder: "e.g. github" });
  const url = el("input", { placeholder: "https://example.com/mcp" });
  const headers = el("textarea", { rows: 2, placeholder: "Header: value (one per line)" });
  const cmd = el("input", { placeholder: "e.g. npx" });
  const args = el("input", { placeholder: "space-separated, e.g. -y @modelcontextprotocol/server-filesystem /tmp" });
  const env = el("textarea", { rows: 2, placeholder: "KEY=value (one per line)" });
  const force = el("input", { type: "checkbox" });
  const httpBox = el("div", { class: "set-fgrp" }, field("URL", url), field("Headers", headers, "Stored in mcp.json in the home directory."));
  const stdioBox = el("div", { class: "set-fgrp hide" }, field("Command", cmd, "Adding a command server needs the owner token."), field("Arguments", args), field("Environment", env));
  const type = el("select", { onchange: () => { kind = type.value; httpBox.classList.toggle("hide", kind !== "http"); stdioBox.classList.toggle("hide", kind !== "stdio"); } },
    el("option", { value: "http" }, "HTTP (streamable)"), el("option", { value: "stdio" }, "stdio (command)"));
  const err = el("div", { class: "set-err hide" });
  const form = el("div", { class: "set-form card hide" }, el("h3", null, "Add MCP server"), field("Name", name), field("Transport", type), httpBox, stdioBox,
    el("label", { class: "row mut" }, force, "Replace if a server with this name exists"), err,
    el("div", { class: "row" }, btn("Add server", async (b) => {
      const n = name.value.trim();
      const body = { name: n };
      if (!n) { err.textContent = "Name is required."; err.classList.remove("hide"); return; }
      if (kind === "http") {
        if (!/^https?:\/\//.test(url.value.trim())) { err.textContent = "Enter an http(s) URL."; err.classList.remove("hide"); return; }
        body.url = url.value.trim();
        const h = {}; for (const l of headers.value.split("\n")) { const i = l.indexOf(":"); if (i > 0) h[l.slice(0, i).trim()] = l.slice(i + 1).trim(); }
        if (Object.keys(h).length) body.headers = h;
      } else {
        if (!cmd.value.trim()) { err.textContent = "Command is required."; err.classList.remove("hide"); return; }
        body.command = cmd.value.trim();
        body.args = args.value.trim() ? args.value.trim().split(/\s+/) : [];
        const e = {}; for (const l of env.value.split("\n")) { const i = l.indexOf("="); if (i > 0) e[l.slice(0, i).trim()] = l.slice(i + 1); }
        if (Object.keys(e).length) body.env = e;
      }
      if (force.checked) body.force = true;
      await busy(b, async () => {
        try { await post("/api/mcp/servers", body); toast("Added " + n); form.classList.add("hide"); refresh(); }
        catch (e2) { err.textContent = e2.message; err.classList.remove("hide"); }
      });
    }, "primary"), btn("Cancel", () => form.classList.add("hide"))));
  return form;
}

async function mcpTab(box) {
  const list = el("div", { class: "set-mcps" });
  let form;
  const refresh = async () => {
    const d = await j("/api/mcp/servers");
    rc(list, ...(d.servers.length ? d.servers.map((s) => serverCard(s, refresh)) : [empty("No MCP servers", "Add a server to give agents more tools.")]),
      ...(d.warnings || []).map((w) => el("div", { class: "set-restart" }, w)));
  };
  form = addServerForm(refresh);
  rc(box, el("div", { class: "row set-bar" }, el("h3", null, "MCP servers"), el("span", { class: "mut" }, "Tool providers agents can call."), el("span", { class: "sp" }),
    btn("Add server", () => { form.classList.toggle("hide"); }, "primary")), form, list,
    el("p", { class: "mut" }, "Servers defined in config.toml change on disk but stay loaded until the gateway restarts."));
  await load(list, refresh);
}

// ------------------------------------------------------------------------------------- security
async function securityTab(box) {
  await load(box, async () => {
    const reg = await j("/api/config/registry");
    const kv = (key) => (reg.keys.find((k) => k.key === key) || {});
    const pol = ["approval_mode", "sandbox", "profile", "hooks.auto_approve_tools", "hooks.auto_deny_tools", "hooks.confirm_tools"].map((k) => kv(k)).filter((k) => k.key);
    const gov = kv("governance").value;
    const summary = el("div", { class: "card set-pol" }, el("h3", null, "Governance and gate rules"),
      el("div", { class: "kv set-kv" }, pol.map((k) => [el("code", { class: "mut" }, k.key),
        Array.isArray(k.value) ? (k.value.length ? el("span", null, k.value.map((x) => badge(x))) : el("span", { class: "mut" }, "none")) : el("span", null, k.value == null ? el("span", { class: "mut" }, "unset") : String(k.value))]).flat()),
      gov && Object.keys(gov).length ? el("pre", { class: "set-pre" }, JSON.stringify(gov, null, 2)) : el("p", { class: "mut" }, "No governance policy configured: the built-in gate applies (approval mode above). Policy keys are owner-only and edited in General."));
    const outcome = el("select", null, ["", "allow", "deny", "invoked", "error"].map((x) => el("option", { value: x }, x || "any outcome")));
    const op = el("input", { placeholder: "operation contains…", type: "search" });
    const since = el("select", null, [["", "any time"], ["1h", "last hour"], ["24h", "last 24h"], ["7d", "last 7 days"]].map(([v, l]) => el("option", { value: v }, l)));
    const verify = el("span");
    const tbl = el("div", { class: "set-tw" });
    const draw = async (withVerify) => {
      const p = new URLSearchParams({ limit: "100" });
      if (outcome.value) p.set("outcome", outcome.value);
      if (op.value.trim()) p.set("operation", op.value.trim());
      if (since.value) p.set("since", since.value);
      if (withVerify) p.set("verify", "1");
      let d;
      try { d = await j("/api/audit?" + p); } catch (e) { rc(tbl, errBox(e)); return; }
      if (d.verify) {
        const v = d.verify;
        rc(verify, badge("chain " + v.integrity + " (" + v.entries + " entries)", v.integrity === "ok" ? "ok" : v.integrity === "compromised" ? "bad" : ""),
          v.problems && v.problems.length ? el("div", { class: "set-err" }, v.problems.slice(0, 5).join("; ")) : null);
      }
      if (!d.enabled) { rc(tbl, empty("Audit log is disabled", "Enable auditing to record tool calls and config changes.")); return; }
      if (!d.events.length) { rc(tbl, empty("No matching events", "Adjust the filters above.")); return; }
      rc(tbl, el("table", null, el("thead", null, el("tr", null, ["When", "Event", "Operation", "Outcome", "Resource"].map((h) => el("th", null, h)))),
        d.events.map((e) => {
          const det = el("tr", { class: "hide" }, el("td", { colspan: 5 }, el("pre", { class: "set-pre" }, JSON.stringify({ source: e.source, agent: e.agent, caller: e.caller_identity, error: e.error, ...e.metadata }, null, 2))));
          const r = el("tr", { class: "set-ev", onclick: () => det.classList.toggle("hide") },
            el("td", { title: when(e.timestamp), class: "nowrap" }, ago(e.timestamp)), el("td", null, e.event_type), el("td", null, el("code", null, e.operation)),
            el("td", null, badge(e.outcome, e.outcome === "allow" ? "ok" : e.outcome === "deny" || e.outcome === "error" ? "bad" : "")),
            el("td", { class: "set-res" }, clip(e.resources, 120)));
          return [r, det];
        }).flat()));
    };
    [outcome, since].forEach((x) => x.addEventListener("change", () => draw(false)));
    op.addEventListener("keydown", (e) => { if (e.key === "Enter") draw(false); });
    rc(box, summary, el("div", { class: "row set-bar set-h" }, el("h3", null, "Audit log"), el("span", { class: "sp" }), outcome, since, op,
      btn("Search", (b) => busy(b, () => draw(false)), "sm"), btn("Verify chain", (b) => busy(b, () => draw(true)), "sm primary")), verify, tbl,
      el("p", { class: "mut" }, "Rows expand on click. The chain check recomputes the hash chain to detect edited or deleted entries."));
    await draw(true);
  });
}

// ------------------------------------------------------------------------------------- doctor
const ICON = { ok: "✓", warn: "!", fail: "✗" };
const SETUP = /aws|bedrock|region|credential/i;
const FIXES = {
  "aws region": "Set a region below, or export AWS_REGION. Bedrock models are only available in some regions (us-east-1 is a safe default).",
  "aws credentials": "Run `aws sso login --profile <name>` or `aws configure`, then pick that profile below. The gateway reads credentials the same way the AWS CLI does.",
  bedrock: "Run the check with network tests enabled. If it fails, confirm model access is granted in the Bedrock console for this region and that your credentials can call bedrock:InvokeModel.",
};

async function doctorTab(box) {
  let online = false;
  const body = el("div");
  const sum = el("span", { class: "row" });
  const run = async () => {
    rc(body, loading());
    let d;
    try { d = await j("/api/doctor" + (online ? "?online=1" : "")); } catch (e) { rc(body, errBox(e)); return; }
    rc(sum, badge(d.summary.ok + " ok", "ok"), d.summary.warn ? badge(d.summary.warn + " warn") : null, d.summary.fail ? badge(d.summary.fail + " fail", "bad") : null);
    const rowFor = (r) => el("div", { class: "set-drow " + r.level },
      el("span", { class: "set-dic" }, ICON[r.level] || "?"),
      el("div", { class: "set-db" }, el("b", null, r.name), el("div", { class: "mut set-dd" }, r.detail),
        r.fix || (r.level !== "ok" && FIXES[r.name]) ? el("div", { class: "set-fix" }, r.fix || FIXES[r.name]) : null));
    const setup = d.rows.filter((r) => SETUP.test(r.name)), rest = d.rows.filter((r) => !SETUP.test(r.name));
    const bad = setup.some((r) => r.level === "fail"), warn = setup.some((r) => r.level === "warn");
    const reg = await j("/api/config/registry").catch(() => ({ keys: [] }));
    const cfg = (k) => (reg.keys.find((x) => x.key === k) || {}).value || "";
    const region = el("input", { placeholder: "us-east-1", value: cfg("region") });
    const profile = el("input", { placeholder: "AWS profile name", value: cfg("profile") });
    const saveKey = (key, inp) => (b) => busy(b, async () => {
      const v = inp.value.trim();
      const r = await attempt(put("/api/config", { key, value: v || null }));
      if (r) { toast(key + " saved (restart the gateway to apply)"); run(); }
    });
    rc(body, 
      el("div", { class: "card set-setup" + (bad ? " bad" : "") },
        el("div", { class: "row" }, el("h3", null, "Bedrock setup"), bad ? badge("needs attention", "bad") : warn ? badge("check") : badge("ready", "ok")),
        setup.map(rowFor),
        el("div", { class: "set-fgrp row" },
          el("div", { class: "set-qf" }, field("AWS region", region), btn("Save region", saveKey("region", region), "sm")),
          el("div", { class: "set-qf" }, field("AWS profile", profile), btn("Save profile", saveKey("profile", profile), "sm")))),
      el("h3", { class: "set-h" }, "Other checks"), el("div", { class: "set-dlist" }, rest.map(rowFor)));
  };
  const net = el("input", { type: "checkbox" });
  net.addEventListener("change", () => { online = net.checked; run(); });
  rc(box, el("div", { class: "row set-bar" }, el("h3", null, "Doctor"), sum, el("span", { class: "sp" }),
    el("label", { class: "row mut" }, net, "Include network checks (Bedrock reachability, STS)"), btn("Re-run", (b) => busy(b, run), "primary")), body);
  await run();
}

// ------------------------------------------------------------------------------------- view
export default {
  id: "settings", title: "Settings", icon: "🔧", order: 90,
  async mount(root, ctx) {
    const cur = TABS.some(([id]) => id === ctx.param) ? ctx.param : "general";
    const box = el("div", { class: "set" });
    const bar = tabs(TABS, cur, (id) => ctx.go("settings", id));
    root.append(bar, box);
    // Surface setup problems on the Doctor tab without waiting for the user to open it.
    j("/api/doctor").then((d) => {
      const n = d.summary.fail || 0, w = d.summary.warn || 0;
      const a = bar.children[TABS.findIndex(([id]) => id === "doctor")];
      if (a && (n || w)) { a.append(" "); a.append(badge(n || w, n ? "bad" : "")); }
    }).catch(() => {});
    await ({ general: generalTab, models: modelsTab, agents: agentsTab, mcp: mcpTab, security: securityTab, doctor: doctorTab }[cur])(box);
  },
};
