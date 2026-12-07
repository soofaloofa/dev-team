// Work view: background subagent runs, spec-driven tasks and the task queue, declarative workflows.
import { el, j, post, toast, attempt, badge, btn, tabs, poll, bus, ago, when, clip } from "/ui/core.js";

const TABS = [["runs", "Runs"], ["tasks", "Tasks"], ["workflows", "Workflows"]];
const DONE = new Set(["done", "finished", "failed", "cancelled", "canceled", "dead", "error"]);
const kindOf = (s) => (s === "done" || s === "finished" ? "ok" : s === "failed" || s === "dead" || s === "error" ? "bad"
  : s === "running" || s === "planning" ? "run" : "");
const sbadge = (s) => badge(s || "?", kindOf(s));

function dur(secs) {
  secs = Math.max(0, Math.round(Number(secs) || 0));
  if (secs < 60) return secs + "s";
  if (secs < 3600) return Math.floor(secs / 60) + "m " + (secs % 60) + "s";
  return Math.floor(secs / 3600) + "h " + Math.floor((secs % 3600) / 60) + "m";
}
const between = (a, b) => (a ? dur(((b ? Date.parse(b) : Date.now()) - Date.parse(a)) / 1000) : "");

function empty(title, hint, action) {
  return el("div", { class: "work-empty" }, el("b", null, title), el("span", { class: "mut" }, hint), action || null);
}
function confirmBtn(label, what, fn, cls = "danger sm") {
  return btn(label, async (b) => {
    if (!confirm(what)) return;
    b.disabled = true;
    await attempt(fn());
    b.disabled = false;
  }, cls);
}
function field(label, input, hint) {
  return el("label", { class: "work-f" }, el("span", { class: "mut" }, label), input, hint ? el("small", { class: "mut" }, hint) : null);
}
/** Run `fn` while the button shows a busy state. */
async function busy(b, fn) {
  b.disabled = true;
  try { return await fn(); } finally { b.disabled = false; }
}
/** Skip a refresh while the user is typing inside `box` so inputs are not wiped. */
const typing = (box) => box.contains(document.activeElement) && /^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement.tagName);

// ------------------------------------------------------------------------------------- runs
function runsTab(box) {
  const open = new Set(), drafts = new Map();
  let agents = [], formOpen = false, last = null;
  const form = el("div", { class: "work-form card hide" });
  const list = el("div", { class: "work-list" });
  const head = el("div", { class: "row work-bar" },
    el("h3", null, "Background runs"), el("span", { class: "mut" }, "Subagents working independently of any chat."), el("span", { class: "sp" }),
    btn("New run", () => toggleForm(), "primary"));
  box.append(head, form, list);

  function toggleForm(on = !formOpen) {
    formOpen = on;
    form.classList.toggle("hide", !on);
    if (on) buildForm();
  }
  function buildForm() {
    const ag = el("select", null, agents.map((a) => el("option", { value: a.name }, a.name + (a.description ? " — " + clip(a.description, 50) : ""))));
    const task = el("textarea", { rows: 4, placeholder: "What should the subagent do? Be specific about the outcome." });
    const cwd = el("input", { placeholder: "optional working directory inside the gateway root" });
    const go = async (b) => {
      if (!task.value.trim()) { toast("Describe the task first.", true); task.focus(); return; }
      await busy(b, async () => {
        const body = { agent: ag.value, task: task.value.trim() };
        if (cwd.value.trim()) body.cwd = cwd.value.trim();
        const r = await attempt(post("/api/runs", body));
        if (r) { toast("Run " + r.id + " started"); task.value = ""; toggleForm(false); open.add(r.id); refresh(); }
      });
    };
    task.addEventListener("keydown", (e) => { if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) { e.preventDefault(); form.querySelector(".primary").click(); } });
    form.replaceChildren(
      el("div", { class: "work-fg" }, field("Agent", ag), field("Working directory", cwd)),
      field("Task", task, "Ctrl/Cmd+Enter to start."),
      el("div", { class: "row" }, btn("Start run", go, "primary"), btn("Cancel", () => toggleForm(false))));
    task.focus();
  }

  function card(r) {
    const live = !DONE.has(r.state);
    const body = el("div", { class: "work-body" });
    const det = el("details", { class: "work-card card", open: open.has(r.id) ? "" : null },
      el("summary", null,
        sbadge(r.state), el("b", { class: "work-agent" }, r.agent || "agent"),
        el("span", { class: "work-title" }, clip(r.prompt || "(no prompt)", 140)),
        el("span", { class: "mut work-t" }, dur(r.elapsed_secs)),
        r.released ? badge("released") : null),
      body);
    det.addEventListener("toggle", () => { det.open ? open.add(r.id) : open.delete(r.id); });
    body.append(el("div", { class: "kv mut" }, el("span", null, "Run"), el("code", null, r.id),
      r.session_id ? el("span", null, "Session") : null, r.session_id ? el("a", { href: "#/chat/" + r.session_id }, r.session_id) : null,
      r.parent ? el("span", null, "Parent") : null, r.parent ? el("code", null, r.parent) : null));
    if (r.prompt && r.prompt.length > 140) body.append(el("pre", { class: "work-pre" }, r.prompt));
    if (r.error) body.append(el("div", { class: "work-err" }, r.error));
    if (r.result) body.append(el("div", { class: "mut" }, "Result"), el("pre", { class: "work-pre" }, clip(r.result, 20000)));
    else if (live) body.append(el("p", { class: "mut" }, r.state === "queued" ? "Waiting for a free slot…" : "Working… the result appears here when it finishes."));
    const acts = el("div", { class: "row" });
    if (live) {
      const steer = el("input", { class: "work-steer", placeholder: "Steer this run with a new instruction…", value: drafts.get(r.id) || "" });
      steer.addEventListener("input", () => drafts.set(r.id, steer.value));
      const send = async (b, mode) => {
        if (!steer.value.trim()) { steer.focus(); return; }
        await busy(b, async () => {
          const x = await attempt(post("/api/runs/" + r.id + "/steer", { text: steer.value.trim(), mode }));
          if (x) { toast(mode === "queue" ? "Queued for the next turn" : "Steering sent"); steer.value = ""; drafts.delete(r.id); }
        });
      };
      steer.addEventListener("keydown", (e) => { if (e.key === "Enter") send(e.target.nextSibling, "steer"); });
      acts.append(steer, btn("Steer", (b) => send(b, "steer"), "sm primary"), btn("Queue", (b) => send(b, "queue"), "sm"),
        confirmBtn("Cancel run", "Cancel run " + r.id + "?", async () => { await post("/api/runs/" + r.id + "/cancel"); toast("Run cancelled"); refresh(); }));
    } else if (!r.released) {
      acts.append(btn("Release", (b) => busy(b, async () => { await attempt(post("/api/runs/" + r.id + "/release")); refresh(); }), "sm"),
        el("span", { class: "mut" }, "Release frees the run's slot and result memory."));
    }
    body.append(acts);
    return det;
  }

  async function refresh() {
    if (typing(box)) return;
    const rows = await j("/api/runs").catch((e) => { if (last === null) list.replaceChildren(el("p", { class: "work-err" }, e.message)); return null; });
    if (!rows) return;
    last = rows;
    rows.sort((a, b) => (DONE.has(a.state) - DONE.has(b.state)) || 0);
    if (!rows.length) list.replaceChildren(empty("No background runs", "Start one to delegate a task to a subagent that keeps working while you do something else.", btn("New run", () => toggleForm(true), "primary")));
    else list.replaceChildren(...rows.map(card));
  }
  attempt(j("/api/agents").then((a) => { agents = a; }));
  const h = () => refresh();
  bus.addEventListener("run_done", h);
  const stop = setInterval(() => { if (!box.isConnected) { clearInterval(stop); bus.removeEventListener("run_done", h); } }, 2000);
  poll(box, refresh, 2500);
  return refresh();
}

// ------------------------------------------------------------------------------------- tasks
function stepIcon(s) {
  return { done: "✓", failed: "✗", running: "●", skipped: "–", cancelled: "⊘", pending: "○" }[s] || "○";
}
function tasksTab(box) {
  const open = new Set();
  let filter = "", agents = [], formOpen = false;
  const form = el("div", { class: "work-form card hide" });
  const chips = el("div", { class: "row work-chips" });
  const list = el("div", { class: "work-list" });
  const head = el("div", { class: "row work-bar" },
    el("h3", null, "Tasks"), el("span", { class: "mut" }, "Spec-driven runs with verified steps, and the queue of one-shot prompts."), el("span", { class: "sp" }),
    btn("New task", () => toggleForm(), "primary"));
  box.append(head, form, chips, list);

  function toggleForm(on = !formOpen) { formOpen = on; form.classList.toggle("hide", !on); if (on) buildForm(); }
  function buildForm() {
    let mode = "run";
    const ag = el("select", null, agents.map((a) => el("option", { value: a.name }, a.name)));
    const title = el("input", { placeholder: "optional short title" });
    const text = el("textarea", { rows: 8, placeholder: "Paste a spec or describe the goal. The agent plans steps, executes each and validates before moving on." });
    const validate = el("input", { placeholder: "optional shell command that must pass at the end, e.g. cargo test (owner token only)" });
    const modeSel = el("select", { onchange: () => { mode = modeSel.value; title.parentNode.classList.toggle("hide", mode !== "run"); validate.parentNode.classList.toggle("hide", mode !== "run"); } },
      el("option", { value: "run" }, "Spec run (planned steps, validated)"), el("option", { value: "queue" }, "Queue (single prompt, retried)"));
    const go = async (b) => {
      const v = text.value.trim();
      if (!v) { toast("Enter a spec or prompt first.", true); text.focus(); return; }
      await busy(b, async () => {
        const body = mode === "run" ? { mode: "run", goal: v, agent: ag.value } : { prompt: v, agent: ag.value };
        if (mode === "run" && title.value.trim()) body.title = title.value.trim();
        if (mode === "run" && validate.value.trim()) body.validate = validate.value.trim();
        const r = await attempt(post("/api/tasks", body));
        if (r) { toast("Task " + r.id + " created"); text.value = ""; toggleForm(false); refresh(); }
      });
    };
    text.addEventListener("keydown", (e) => { if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) { e.preventDefault(); form.querySelector(".primary").click(); } });
    form.replaceChildren(
      el("div", { class: "work-fg" }, field("Mode", modeSel), field("Agent", ag), field("Title", title), field("Validate command", validate)),
      field("Spec or prompt", text, "Ctrl/Cmd+Enter to create."),
      el("div", { class: "row" }, btn("Create task", go, "primary"), btn("Cancel", () => toggleForm(false))));
    text.focus();
  }

  function stepsView(st) {
    const steps = (st.state_detail && st.state_detail.steps) || [];
    if (!steps.length) return el("p", { class: "mut" }, st.state === "planning" ? "Planning steps…" : "No steps yet.");
    return el("div", { class: "work-steps" }, steps.map((s) => el("div", { class: "work-step " + s.status },
      el("span", { class: "work-si" }, stepIcon(s.status)),
      el("div", { class: "work-sb" },
        el("div", { class: "row" }, el("b", null, s.n + ". " + s.title), badge(s.status, kindOf(s.status)),
          s.attempts > 1 ? badge("attempt " + s.attempts, "") : null,
          s.verification === "passed" || s.verification === "failed" ? badge("tests " + s.verification, s.verification === "passed" ? "ok" : s.verification === "failed" ? "bad" : "") : null,
          s.requires_approval || s.force_approval ? badge("needs approval") : null),
        s.validate ? el("div", { class: "mut" }, "validate: ", el("code", null, s.validate)) : null,
        s.last_error ? el("div", { class: "work-err" }, clip(s.last_error, 600)) : null,
        s.result ? el("details", null, el("summary", { class: "mut" }, "result"), el("pre", { class: "work-pre" }, clip(s.result, 6000))) : null))));
  }

  async function fillDetail(t, body) {
    const st = await j("/api/tasks/" + t.id).catch((e) => { body.replaceChildren(el("p", { class: "work-err" }, e.message)); return null; });
    if (!st) return;
    const kids = [];
    if (t.source === "run") {
      const spec = (st.state_detail && st.state_detail.spec) || {};
      if (spec.goal) kids.push(el("div", { class: "mut" }, "Goal"), el("pre", { class: "work-pre" }, clip(spec.goal, 4000)));
      for (const p of st.pending_approvals || []) {
        kids.push(el("div", { class: "work-appr" }, el("span", null, "Step " + p.step + " awaits approval: " + p.title),
          btn("Approve", async (b) => { await busy(b, () => attempt(post("/api/tasks/" + t.id + "/approval", { step: p.step, approve: true }))); refresh(true); }, "sm primary"),
          btn("Deny", async (b) => { await busy(b, () => attempt(post("/api/tasks/" + t.id + "/approval", { step: p.step, approve: false }))); refresh(true); }, "sm danger")));
      }
      if (st.error) kids.push(el("div", { class: "work-err" }, st.error));
      kids.push(stepsView(st));
      const g = st.state_detail && st.state_detail.git;
      if (g) kids.push(el("div", { class: "mut" }, "Branch ", el("code", null, g.branch || ""), g.worktree ? " in " + g.worktree : ""));
    } else {
      kids.push(el("div", { class: "kv mut" }, el("span", null, "Attempts"), el("span", null, t.attempts + " of " + t.max_attempts),
        el("span", null, "Lane"), el("span", null, t.lane || ""), t.next_run_at ? el("span", null, "Next run") : null, t.next_run_at ? el("span", null, when(t.next_run_at)) : null));
      if (st.record && st.record.params && st.record.params.prompt) kids.push(el("pre", { class: "work-pre" }, st.record.params.prompt));
      if (st.result) kids.push(el("div", { class: "mut" }, "Result"), el("pre", { class: "work-pre" }, st.result));
      const evs = st.events || [];
      if (evs.length) kids.push(el("details", null, el("summary", { class: "mut" }, evs.length + " events"),
        el("pre", { class: "work-pre" }, evs.map((e) => e.kind + " " + clip(JSON.stringify(e.data), 200)).join("\n"))));
    }
    body.replaceChildren(...kids);
  }

  function row(t) {
    const live = !DONE.has(t.state);
    const info = el("div", { class: "work-info" }, el("p", { class: "mut" }, "Loading…"));
    const body = el("div", { class: "work-body" }, info);
    const pct = t.steps_total ? Math.round((100 * t.steps_done) / t.steps_total) : 0;
    const det = el("details", { class: "work-card card", open: open.has(t.id) ? "" : null },
      el("summary", null, sbadge(t.state), badge(t.source === "run" ? "spec" : "queue"),
        el("span", { class: "work-title" }, t.title),
        t.source === "run" && t.steps_total ? el("span", { class: "work-prog", title: t.steps_done + " of " + t.steps_total + " steps" },
          el("span", { class: "meter" }, el("i", { style: "width:" + pct + "%" })), el("small", { class: "mut" }, " " + t.steps_done + "/" + t.steps_total)) : null,
        t.source === "queue" && t.attempts ? el("small", { class: "mut" }, "try " + t.attempts + "/" + t.max_attempts) : null,
        el("span", { class: "mut work-t" }, ago(t.updated_at))),
      body);
    const load = () => fillDetail(t, info);
    det.addEventListener("toggle", () => { if (det.open) { open.add(t.id); load(); } else open.delete(t.id); });
    if (open.has(t.id)) load();
    const bar = el("div", { class: "row work-rowact" }, el("code", { class: "mut" }, t.id), el("span", { class: "sp" }),
      t.agent ? el("span", { class: "mut" }, t.agent) : null,
      live ? confirmBtn("Cancel", "Cancel task " + t.id + "?", async () => { await post("/api/tasks/" + t.id + "/cancel"); toast("Task cancelled"); refresh(true); }) : null);
    body.append(bar);
    return det;
  }

  async function refresh(force) {
    if (!force && typing(box)) return;
    const d = await j("/api/tasks" + (filter ? "?state=" + filter : "")).catch((e) => { list.replaceChildren(el("p", { class: "work-err" }, e.message)); return null; });
    if (!d) return;
    const counts = d.counts || {};
    const allN = Object.values(counts).reduce((a, b) => a + b, 0);
    chips.replaceChildren(...[["", "All", allN], ...Object.entries(counts).map(([k, n]) => [k, k, n])].map(([k, label, n]) =>
      el("button", { class: "work-chip" + (filter === k ? " on" : ""), onclick: () => { filter = k; refresh(true); } }, label + " " + n)));
    if (!d.tasks.length) list.replaceChildren(empty(filter ? "No " + filter + " tasks" : "No tasks yet",
      "Paste a spec and the agent breaks it into steps, runs each and validates the result.", filter ? null : btn("New task", () => toggleForm(true), "primary")));
    else list.replaceChildren(...d.tasks.map(row));
  }
  attempt(j("/api/agents").then((a) => { agents = a; }));
  const h = () => refresh(true);
  bus.addEventListener("task_done", h);
  const stop = setInterval(() => { if (!box.isConnected) { clearInterval(stop); bus.removeEventListener("task_done", h); } }, 2000);
  poll(box, () => refresh(false), 3000);
  return refresh(true);
}

// ------------------------------------------------------------------------------------- workflows
function workflowsTab(box) {
  const open = new Set();
  let wfs = [];
  const wfBox = el("div", { class: "grid work-wf" });
  const runsBox = el("div", { class: "work-list" });
  box.append(el("div", { class: "row work-bar" }, el("h3", null, "Workflows"), el("span", { class: "mut" }, "Declarative multi-step pipelines."), el("span", { class: "sp" })),
    wfBox, el("h3", { class: "work-h" }, "Run history"), runsBox);

  function wfCard(w) {
    const entries = Object.entries(w.args || {});
    const form = el("div", { class: "work-argform hide" });
    const inputs = {};
    form.append(...entries.map(([k, a]) => {
      const inp = el("input", { placeholder: a.default != null && a.default !== "" ? String(a.default) : a.required ? "required" : "optional" });
      inputs[k] = inp;
      return field(k + (a.required ? " *" : ""), inp, a.description);
    }));
    const run = async (b) => {
      const args = {};
      for (const [k, a] of entries) {
        const v = inputs[k].value.trim();
        if (v) args[k] = /^-?\d+(\.\d+)?$/.test(v) && typeof a.default === "number" ? Number(v) : v;
        else if (a.required) { toast("`" + k + "` is required", true); inputs[k].focus(); return; }
      }
      await busy(b, async () => {
        const r = await attempt(post("/api/workflows/" + encodeURIComponent(w.name) + "/run", { args }));
        if (r) { toast("Started " + w.name); open.add(r.run_id); form.classList.add("hide"); refreshRuns(); }
      });
    };
    form.append(btn("Start", run, "primary sm"));
    const card = el("div", { class: "card work-wfc" },
      el("div", { class: "row" }, el("b", null, w.name), badge(w.source), w.valid === false ? badge("invalid", "bad") : null, el("span", { class: "sp" }),
        btn("Run", () => {
          if (!entries.length) return run(card.querySelector(".primary"));
          form.classList.toggle("hide"); const f = form.querySelector("input"); f && f.focus();
        }, "primary sm")),
      el("p", { class: "mut" }, w.description || ""),
      el("div", { class: "row mut" }, (w.phases || []).map((p, i) => badge((i + 1) + ". " + p)), w.steps != null ? el("small", null, w.steps + " steps") : null),
      form);
    return card;
  }

  function nodeView(r, body) {
    const calls = (r.calls || []).slice().sort((a, b) => (a.idx ?? 1e9) - (b.idx ?? 1e9));
    const kids = [];
    if (r.error) kids.push(el("div", { class: "work-err" }, r.error));
    if (r.phases && r.phases.length) kids.push(el("div", { class: "row" }, r.phases.map((p) => badge(p))));
    if (calls.length) kids.push(el("div", { class: "mut" }, "Nodes"), el("div", { class: "work-steps" }, calls.map((c) => el("div", { class: "work-step " + (c.ok ? "done" : "failed") },
      el("span", { class: "work-si" }, c.ok ? "✓" : "✗"),
      el("div", { class: "work-sb" }, el("div", { class: "row" }, el("code", null, clip(c.key, 80)), c.cost ? el("small", { class: "mut" }, c.cost.toLocaleString() + " tokens") : null),
        c.error ? el("div", { class: "work-err" }, clip(c.error, 400)) : null)))));
    else if (r.status === "running") kids.push(el("p", { class: "mut" }, "Waiting for the first node…"));
    if (r.result != null) kids.push(el("div", { class: "mut" }, "Result"), el("pre", { class: "work-pre" }, clip(typeof r.result === "string" ? r.result : JSON.stringify(r.result, null, 2), 20000)));
    const evs = r.events || [];
    if (evs.length) kids.push(el("details", null, el("summary", { class: "mut" }, evs.length + " events"),
      el("pre", { class: "work-pre" }, evs.map((e) => e.ts.slice(11, 19) + " " + e.type + " " + clip(JSON.stringify(e.data), 160)).join("\n"))));
    body.replaceChildren(...kids);
  }

  function runRow(r) {
    const body = el("div", { class: "work-body" }, el("p", { class: "mut" }, "Loading…"));
    const live = r.status === "running";
    const det = el("details", { class: "work-card card", open: open.has(r.run_id) ? "" : null },
      el("summary", null, sbadge(r.status), el("b", null, r.name),
        el("span", { class: "work-title mut" }, Object.entries(r.args || {}).map(([k, v]) => k + "=" + clip(v, 30)).join(" ")),
        el("span", { class: "mut work-t" }, between(r.started, r.finished) + " · " + ago(r.started))),
      body);
    const load = async () => {
      const x = await j("/api/workflows/runs/" + r.run_id).catch((e) => { body.replaceChildren(el("p", { class: "work-err" }, e.message)); return null; });
      if (x) { nodeView(x, body); if (live && x.cancellable !== false) body.append(confirmBtn("Cancel run", "Cancel workflow run " + r.run_id + "?", async () => { await post("/api/workflows/runs/" + r.run_id + "/cancel"); refreshRuns(); })); }
    };
    det.addEventListener("toggle", () => { if (det.open) { open.add(r.run_id); load(); } else open.delete(r.run_id); });
    if (open.has(r.run_id)) load();
    return det;
  }

  async function refreshRuns() {
    const d = await j("/api/workflows/runs").catch((e) => { runsBox.replaceChildren(el("p", { class: "work-err" }, e.message)); return null; });
    if (!d) return;
    if (!d.runs.length) runsBox.replaceChildren(empty("No workflow runs yet", "Pick a workflow above and press Run."));
    else runsBox.replaceChildren(...d.runs.map(runRow));
  }
  attempt(j("/api/workflows").then((d) => {
    wfs = d.workflows;
    wfBox.replaceChildren(...(wfs.length ? wfs.map(wfCard) : [empty("No workflows", "Add a workflow definition to your project or home directory.")]));
  }));
  const h = () => refreshRuns();
  bus.addEventListener("workflow_done", h);
  const stop = setInterval(() => { if (!box.isConnected) { clearInterval(stop); bus.removeEventListener("workflow_done", h); } }, 2000);
  poll(box, () => (typing(wfBox) ? null : refreshRuns()), 3000);
  return refreshRuns();
}

// ------------------------------------------------------------------------------------- view
export default {
  id: "work", title: "Work", icon: "⚙", order: 40,
  async mount(root, ctx) {
    const cur = TABS.some(([id]) => id === ctx.param) ? ctx.param : "runs";
    const box = el("div", { class: "work" });
    root.append(tabs(TABS, cur, (id) => ctx.go("work", id)), box);
    await ({ runs: runsTab, tasks: tasksTab, workflows: workflowsTab }[cur])(box);
  },
};
