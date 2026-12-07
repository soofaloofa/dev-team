// Schedule view: cron jobs grouped by folder, run history drawer, create/edit form, heartbeat tasks.
import { el, j, post, put, del, toast, attempt, badge, btn, poll, ago, when, clip } from "/ui/core.js";

// ---------------------------------------------------------------- schedule -> human text
const DOW = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const DOW_ABBR = { sun: 0, mon: 1, tue: 2, wed: 3, thu: 4, fri: 5, sat: 6 };
const MON = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const UNIT = { s: "second", m: "minute", h: "hour", d: "day", w: "week" };
const pad = (n) => String(n).padStart(2, "0");
const plural = (n, w) => (n === 1 ? w : n + " " + w + "s");

function dowText(f) {
  f = f.toLowerCase().replace(/[a-z]{3}/g, (m) => (m in DOW_ABBR ? DOW_ABBR[m] : m));
  if (f === "*") return "every day";
  if (f === "1-5") return "on weekdays";
  if (f === "0,6" || f === "6,0" || f === "6,7") return "on weekends";
  const parts = [];
  for (const p of f.split(",")) {
    const m = p.match(/^(\d)(?:-(\d))?$/);
    if (!m) return null;
    const a = +m[1] % 7;
    parts.push(m[2] != null ? DOW[a] + " to " + DOW[+m[2] % 7] : DOW[a]);
  }
  return "on " + parts.join(", ");
}

/** Best-effort English for the schedule grammar ("every 30m", "at <date>", 5-field cron). */
export function humanSchedule(s) {
  s = (s || "").trim();
  if (!s) return "";
  let m = s.match(/^every\s+(\d+)\s*([smhdw])\w*$/i);
  if (m) return "Every " + plural(+m[1], UNIT[m[2].toLowerCase()]);
  m = s.match(/^at\s+(.+)$/i);
  if (m) {
    const d = new Date(m[1].replace(" ", "T"));
    return "Once, " + (isNaN(d) ? m[1] : d.toLocaleString([], { dateStyle: "medium", timeStyle: "short" }));
  }
  const f = s.split(/\s+/);
  if (f.length === 5) {
    const [mi, h, dom, mon, dow] = f;
    const tm = /^\d+$/.test(mi) && /^\d+$/.test(h) ? pad(h) + ":" + pad(mi) : null;
    let step;
    if (s === "* * * * *") return "Every minute";
    if ((step = mi.match(/^\*\/(\d+)$/)) && h === "*" && dom === "*" && mon === "*" && dow === "*") return "Every " + plural(+step[1], "minute");
    if (/^\d+$/.test(mi) && h === "*" && dom === "*" && mon === "*" && dow === "*") return mi === "0" ? "Every hour, on the hour" : "Every hour at :" + pad(mi);
    if (/^\d+$/.test(mi) && (step = h.match(/^\*\/(\d+)$/)) && dom === "*" && mon === "*" && dow === "*") return "Every " + plural(+step[1], "hour") + " at :" + pad(mi);
    if (tm && dom === "*" && mon === "*") {
      const d = dowText(dow);
      if (d) return "At " + tm + " " + d;
    }
    if (tm && /^\d+$/.test(dom) && dow === "*") {
      const mm = /^\d+$/.test(mon) ? " of " + MON[(+mon - 1) % 12] : mon === "*" ? " of every month" : "";
      return "At " + tm + " on day " + dom + mm;
    }
  }
  return "Cron " + s;
}

function until(ts) {
  const t = Date.parse(ts);
  if (!t) return "";
  const s = (t - Date.now()) / 1000;
  if (s < 0) return "due";
  if (s < 90) return "in " + Math.round(s) + "s";
  if (s < 5400) return "in " + Math.round(s / 60) + "m";
  if (s < 129600) return "in " + Math.round(s / 3600) + "h";
  return "in " + Math.round(s / 86400) + "d";
}

function statusOf(jb) {
  if (!jb.enabled) return jb.auto_paused ? ["auto-paused", "bad"] : ["paused", ""];
  if (jb.last_status === "running") return ["running", "run"];
  if (jb.never_runs) return ["never runs", "bad"];
  if (jb.failure_backoff_until && Date.parse(jb.failure_backoff_until) > Date.now()) return ["backing off", "bad"];
  if (jb.consecutive_failures > 0) return [jb.acked ? "failed (acked)" : "failing x" + jb.consecutive_failures, "bad"];
  if (jb.last_status === "interrupted") return ["interrupted", ""];
  if (!jb.last_run) return ["scheduled", ""];
  return ["ok", "ok"];
}
const failing = (jb) => jb.enabled === false ? !!jb.auto_paused : jb.consecutive_failures > 0;
const jobTitle = (jb) => jb.name || (jb.command ? "$ " + clip(jb.command, 70) : clip(jb.prompt || "(no prompt)", 70));

// ---------------------------------------------------------------- modal / drawer
const stack = [];
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && stack.length) { e.stopPropagation(); stack[stack.length - 1](); }
});

function modal(title, body, opt = {}) {
  const back = el("div", { class: "sch-back" + (opt.side ? " side" : ""), onmousedown: (e) => { if (e.target === back) close(); } });
  const box = el("div", { class: "sch-modal" + (opt.side ? " side" : "") + (opt.wide ? " wide" : ""), role: "dialog", "aria-modal": "true", "aria-label": title },
    el("div", { class: "sch-mh" }, el("b", null, title), el("span", { class: "sp" }), el("button", { class: "btn sm", "aria-label": "Close", onclick: () => close() }, "Close")),
    el("div", { class: "sch-mb" }, body));
  back.appendChild(box);
  function close() {
    const i = stack.indexOf(close);
    if (i >= 0) stack.splice(i, 1);
    back.remove();
    if (opt.onClose) opt.onClose();
  }
  stack.push(close);
  document.body.appendChild(back);
  const first = box.querySelector("input:not([disabled]),textarea:not([disabled]),select:not([disabled])");
  if (first) first.focus();
  return { close, box };
}

function confirmBox(title, text, label, onYes) {
  const m = modal(title, el("div", null, el("p", null, text),
    el("div", { class: "row sch-end" }, btn("Cancel", () => m.close()), btn(label, async (b) => { b.disabled = true; try { await onYes(); m.close(); } catch (e) { toast(e.message, true); b.disabled = false; } }, "danger"))));
  return m;
}

function promptBox(title, label, value, okLabel, onOk) {
  const input = el("input", { value: value || "", maxlength: 60, "aria-label": label, style: "width:100%" });
  const err = el("p", { class: "sch-err" });
  const go = async (b) => {
    if (!input.value.trim()) { err.textContent = "A name is required."; return; }
    b.disabled = true;
    try { await onOk(input.value.trim()); m.close(); } catch (e) { err.textContent = e.message; b.disabled = false; }
  };
  const okb = btn(okLabel, go, "primary");
  input.addEventListener("keydown", (e) => { if (e.key === "Enter") go(okb); });
  const m = modal(title, el("div", null, el("label", { class: "mut" }, label), input, err, el("div", { class: "row sch-end" }, btn("Cancel", () => m.close()), okb)));
  return m;
}

// ---------------------------------------------------------------- history drawer
function openHistory(jb, refresh) {
  const out = el("div", null, el("p", { class: "mut" }, "Loading..."));
  const info = el("div", { class: "sch-hinfo" });
  const m = modal(jobTitle(jb), el("div", null, info, out), { side: true });
  const load = async () => {
    const [cur, h] = await Promise.all([j("/api/crons/" + jb.id), j("/api/crons/" + jb.id + "/history?limit=50")]);
    info.textContent = "";
    const [st, kind] = statusOf(cur);
    info.append(
      el("div", { class: "row" }, badge(st, kind), el("span", null, humanSchedule(cur.schedule)), el("code", null, cur.schedule),
        cur.timezone ? badge(cur.timezone) : null, el("span", { class: "sp" }),
        btn("Run now", (b) => attempt(runNow(cur, b).then(() => setTimeout(() => attempt(load()), 1200))), "sm primary")),
      cur.last_error ? el("p", { class: "sch-errbox" }, clip(cur.last_error, 400)) : null,
      el("div", { class: "kv mut sch-kv" },
        el("span", null, "Next"), el("span", null, cur.next_run && cur.enabled ? when(cur.next_run) + " (" + until(cur.next_run) + ")" : "-"),
        el("span", null, "Agent"), el("span", null, cur.agent),
        el("span", null, "Directory"), el("code", null, cur.cwd),
        cur.approval_mode ? [el("span", null, "Approval"), el("span", null, cur.approval_mode)] : null,
        el("span", null, "Timeout"), el("span", null, cur.effective_timeout_secs + "s")),
      cur.consecutive_failures > 0 && !cur.acked ? btn("Acknowledge failure", (b) => attempt(post("/api/crons/" + cur.id + "/ack", { acked: true }).then(() => { toast("Acknowledged"); refresh(); return load(); })), "sm") : null);
    out.textContent = "";
    const rows = (h.history || []).slice().reverse();
    if (!rows.length) { out.appendChild(el("p", { class: "mut" }, "This job has not run yet.")); return; }
    out.appendChild(el("h3", null, "Runs (" + rows.length + ")"));
    for (const r of rows) {
      const secs = Math.max(0, Math.round((Date.parse(r.finished) - Date.parse(r.started)) / 1000));
      out.appendChild(el("details", { class: "sch-run" + (r.ok ? "" : " bad") },
        el("summary", null, badge(r.idle ? "idle" : r.timed_out ? "timed out" : r.ok ? "ok" : "failed", r.ok ? "ok" : "bad"), " ", el("span", { title: when(r.started) }, ago(r.started)), el("span", { class: "mut" }, " . " + secs + "s . "), el("span", { class: "sch-sum" }, clip((r.output || "").replace(/\s+/g, " "), 90))),
        el("pre", null, r.output || "(no output)")));
    }
  };
  attempt(load());
  poll(m.box, load, 4000);
}

async function runNow(jb, b) {
  if (b) b.disabled = true;
  try { await post("/api/crons/" + jb.id + "/run", {}); toast("Started: " + jobTitle(jb)); }
  finally { if (b) setTimeout(() => (b.disabled = false), 1500); }
}

// ---------------------------------------------------------------- create / edit form
const TZ = ["local", "utc", "America/New_York", "America/Chicago", "America/Denver", "America/Los_Angeles", "Europe/London", "Europe/Berlin", "Asia/Kolkata", "Asia/Tokyo", "Australia/Sydney"];

async function openForm(S, jb, refresh) {
  const edit = !!jb;
  let agents = [];
  try { agents = await j("/api/agents"); } catch (e) {}
  const f = (label, node, hint) => el("label", { class: "sch-f" }, el("span", { class: "sch-fl" }, label), node, hint ? el("small", { class: "mut" }, hint) : null);
  const sched = el("input", { value: jb ? jb.schedule : "", placeholder: "every 30m  |  0 9 * * mon-fri  |  at 2030-01-01 09:00", required: true });
  const preview = el("small", { class: "sch-prev" });
  const upPrev = () => { preview.textContent = sched.value.trim() ? "= " + humanSchedule(sched.value) : "Interval, one-off time or 5-field cron expression."; };
  sched.addEventListener("input", upPrev); upPrev();
  const isCmd = el("input", { type: "checkbox", checked: !!(jb && jb.command), disabled: edit });
  const cmd = el("input", { value: (jb && jb.command) || "", placeholder: "e.g. df -h /", disabled: edit });
  const prompt = el("textarea", { rows: 4, placeholder: "What should the agent do each time?" }, jb ? jb.prompt : "");
  const agent = el("input", { value: jb ? jb.agent : "dev-team", list: "sch-agents", disabled: edit });
  const dl = el("datalist", { id: "sch-agents" }, agents.map((a) => el("option", { value: a.name })));
  const tz = el("input", { value: (jb && jb.timezone) || "", list: "sch-tz", placeholder: "local" });
  const tzl = el("datalist", { id: "sch-tz" }, TZ.map((t) => el("option", { value: t })));
  const cwd = el("input", { value: jb ? jb.cwd : "", placeholder: "gateway working directory", disabled: edit });
  const folder = el("select", null, el("option", { value: "" }, "No folder"), S.folders.map((x) => el("option", { value: x.id, selected: jb && jb.folder_id === x.id }, x.name)));
  const timeout = el("input", { type: "number", min: 10, value: jb && jb.timeout_secs ? jb.timeout_secs : "", placeholder: "1800" });
  const pause = el("input", { type: "number", min: 0, value: jb && jb.auto_pause_after_failures != null ? jb.auto_pause_after_failures : "", placeholder: "5 (0 = never)" });
  const skip = el("input", { value: jb ? (jb.skip_dates || []).join(", ") : "", placeholder: "2026-12-25, 2027-01-01" });
  const err = el("p", { class: "sch-err" });
  const cmdRow = f("Shell command", cmd, "Runs instead of an agent turn. Needs the master API token.");
  const promptRow = f(isCmd.checked ? "Description" : "Prompt", prompt);
  const sync = () => { cmdRow.classList.toggle("hide", !isCmd.checked); promptRow.firstChild.textContent = isCmd.checked ? "Description" : "Prompt"; };
  isCmd.addEventListener("change", sync); sync();

  const submit = async (b) => {
    err.textContent = "";
    if (!sched.value.trim()) { err.textContent = "A schedule is required."; sched.focus(); return; }
    if (isCmd.checked && !cmd.value.trim()) { err.textContent = "Enter a shell command."; cmd.focus(); return; }
    if (!isCmd.checked && !prompt.value.trim()) { err.textContent = "Enter a prompt."; prompt.focus(); return; }
    const dates = skip.value.split(/[,\s]+/).filter(Boolean);
    if (dates.some((d) => !/^\d{4}-\d{2}-\d{2}$/.test(d))) { err.textContent = "Skip dates must look like 2026-12-25."; skip.focus(); return; }
    const body = { schedule: sched.value.trim(), prompt: prompt.value.trim(), timezone: tz.value.trim(), skip_dates: dates, folder_id: folder.value };
    if (timeout.value) body.timeout_secs = +timeout.value;
    if (pause.value !== "") body.auto_pause_after_failures = +pause.value;
    if (!edit) {
      body.agent = agent.value.trim();
      if (isCmd.checked) body.command = cmd.value.trim();
      if (cwd.value.trim()) body.cwd = cwd.value.trim();
    }
    b.disabled = true;
    try {
      const r = edit ? await j("/api/crons/" + jb.id, { method: "PATCH", body }) : await post("/api/crons", body);
      const warn = (r.warnings || [])[0];
      toast(warn ? (edit ? "Saved. " : "Created. ") + warn : edit ? "Job saved" : "Job created", !!warn);
      m.close(); refresh();
    } catch (e) { err.textContent = e.message; b.disabled = false; }
  };
  const form = el("form", { class: "sch-form", onsubmit: (e) => e.preventDefault() },
    f("Schedule", sched), preview,
    el("label", { class: "sch-chk" }, isCmd, "Run a shell command instead of an agent prompt"),
    cmdRow, promptRow,
    el("div", { class: "sch-2" }, f("Agent", agent), f("Folder", folder)),
    el("div", { class: "sch-2" }, f("Timezone", tz), f("Timeout (seconds)", timeout)),
    f("Working directory", cwd, edit ? "Agent, command and directory are fixed once a job exists." : "Must be inside the gateway's working root."),
    el("div", { class: "sch-2" }, f("Auto-pause after failures", pause), f("Skip dates", skip)),
    dl, tzl, err,
    el("div", { class: "row sch-end" }, btn("Cancel", () => m.close()), btn(edit ? "Save changes" : "Create job", submit, "primary")));
  form.addEventListener("keydown", (e) => { if (e.key === "Enter" && e.target.tagName === "INPUT" && e.target.type !== "checkbox") { e.preventDefault(); submit(form.querySelector(".btn.primary")); } });
  const m = modal(edit ? "Edit job" : "New job", form, { wide: true });
}

// ---------------------------------------------------------------- the view
function jobRow(S, jb, refresh) {
  const [st, kind] = statusOf(jb);
  const lastOk = jb.last_status && /^ok/.test(jb.last_status);
  return el("div", { class: "sch-job" + (jb.enabled ? "" : " off") },
    el("div", { class: "sch-main" },
      el("div", { class: "sch-t" }, el("a", { class: "sch-name", tabindex: 0, onclick: () => openHistory(jb, refresh), onkeydown: (e) => { if (e.key === "Enter") openHistory(jb, refresh); } }, jobTitle(jb)), badge(st, kind),
        jb.command ? badge("command") : null, jb.notify_only ? badge("reminder") : null, jb.agent !== "dev-team" ? badge(jb.agent) : null, jb.approval_mode ? badge(jb.approval_mode) : null),
      el("div", { class: "sch-s" }, el("span", null, humanSchedule(jb.schedule)), el("code", { class: "mut" }, jb.schedule), jb.timezone ? el("span", { class: "mut" }, jb.timezone) : null),
      jb.name && (jb.prompt || jb.command) ? el("div", { class: "sch-p mut" }, clip(jb.command ? "$ " + jb.command : jb.prompt, 120)) : null,
      jb.last_status && !lastOk && jb.last_status !== "running" ? el("div", { class: "sch-lerr" }, clip(jb.last_error || jb.last_status, 160)) : null),
    el("div", { class: "sch-meta mut" },
      el("div", { title: jb.next_run ? when(jb.next_run) : "" }, "Next: ", jb.enabled && jb.next_run ? until(jb.next_run) : "-"),
      el("div", { title: jb.last_run ? when(jb.last_run) : "" }, "Last: ", jb.last_run ? ago(jb.last_run) : "never")),
    el("div", { class: "sch-act" },
      btn("Run", (b) => attempt(runNow(jb, b).then(() => setTimeout(refresh, 1200))), "sm"),
      btn(jb.enabled ? "Pause" : "Resume", (b) => { b.disabled = true; attempt(post("/api/crons/" + jb.id + "/enable", { enabled: !jb.enabled }).then(refresh)); }, "sm"),
      failing(jb) && !jb.acked ? btn("Ack", (b) => { b.disabled = true; attempt(post("/api/crons/" + jb.id + "/ack", { acked: true }).then(() => { toast("Failure acknowledged"); return refresh(); })); }, "sm") : null,
      btn("History", () => openHistory(jb, refresh), "sm"),
      btn("Edit", () => attempt(openForm(S, jb, refresh)), "sm"),
      btn("Delete", () => confirmBox("Delete job?", "\"" + jobTitle(jb) + "\" and its schedule will be removed. This cannot be undone.", "Delete", () => del("/api/crons/" + jb.id).then(() => { toast("Job deleted"); refresh(); })), "sm danger")));
}

function folderSection(S, folder, jobs, refresh) {
  const key = folder ? folder.id : "_";
  const open = !S.collapsed.has(key);
  const head = el("div", { class: "sch-fh" },
    el("button", { class: "sch-fold", "aria-expanded": open, onclick: () => { open ? S.collapsed.add(key) : S.collapsed.delete(key); draw(S, refresh); } }, open ? "v" : ">"),
    el("b", null, folder ? folder.name : "Unfiled"), el("span", { class: "mut" }, jobs.length + (jobs.length === 1 ? " job" : " jobs")), el("span", { class: "sp" }),
    folder ? [
      btn("Rename", () => promptBox("Rename folder", "Folder name", folder.name, "Rename", (name) => j("/api/cron-folders/" + folder.id, { method: "PATCH", body: { name } }).then(() => { toast("Folder renamed"); refresh(); })), "sm"),
      btn("Delete", () => confirmBox("Delete folder?", "Delete \"" + folder.name + "\"? Its " + jobs.length + " job(s) are kept and become unfiled.", "Delete folder", () => del("/api/cron-folders/" + folder.id).then(() => { toast("Folder deleted"); refresh(); })), "sm danger"),
    ] : null);
  return el("section", { class: "sch-folder" }, head,
    open ? (jobs.length ? jobs.map((x) => jobRow(S, x, refresh)) : el("p", { class: "mut sch-empty" }, "No jobs in this folder. Use Edit on a job to file it here.")) : null);
}

function heartbeatSection(S, refresh) {
  const text = el("input", { placeholder: "e.g. Check the inbox for urgent customer emails", "aria-label": "Task text", style: "flex:1;min-width:200px" });
  const dest = el("input", { placeholder: "deliver: blank, silent, or a route", "aria-label": "Delivery", style: "width:210px" });
  const add = async (b) => {
    if (!text.value.trim()) { toast("Enter the task text", true); text.focus(); return; }
    b.disabled = true;
    try { await post("/api/heartbeat/tasks", { text: text.value.trim(), deliver: dest.value.trim() }); toast("Heartbeat task added"); text.value = ""; dest.value = ""; refresh(); }
    catch (e) { toast(e.message, true); } finally { b.disabled = false; }
  };
  text.addEventListener("keydown", (e) => { if (e.key === "Enter") add(e.target.nextSibling.nextSibling); });
  const list = S.hb.length
    ? S.hb.map((t) => el("div", { class: "sch-hb" }, el("span", { class: "mut mono" }, "L" + t.line), el("span", { class: "sch-hbt" }, t.text), t.deliver ? badge(t.deliver, t.deliver === "silent" ? "" : "run") : badge("default")))
    : el("p", { class: "mut sch-empty" }, "No heartbeat tasks. Add one below and it runs on every heartbeat pass.");
  return el("section", { class: "sch-hbsec" },
    el("h3", null, "Heartbeat tasks"),
    el("p", { class: "mut" }, "Unattended checks the agent runs on every heartbeat. Remove tasks by editing HEARTBEAT.md."),
    S.warnings.map((w) => el("p", { class: "sch-errbox" }, w)), list,
    el("div", { class: "row sch-hbadd" }, text, dest, btn("Add task", add, "primary")));
}

function draw(S, refresh) {
  const q = S.q.trim().toLowerCase();
  const match = (jb) => {
    if (S.status === "enabled" && !jb.enabled) return false;
    if (S.status === "paused" && jb.enabled) return false;
    if (S.status === "failing" && !(jb.consecutive_failures > 0 || jb.auto_paused)) return false;
    return !q || [jb.name, jb.prompt, jb.command, jb.schedule, jb.agent].some((x) => x && String(x).toLowerCase().includes(q));
  };
  const vis = S.jobs.filter(match);
  const sort = (a, b) => (a.next_run && a.enabled ? Date.parse(a.next_run) : 9e15) - (b.next_run && b.enabled ? Date.parse(b.next_run) : 9e15);
  S.stats.textContent = S.jobs.length + " jobs . " + S.jobs.filter((x) => x.enabled).length + " enabled . " + S.jobs.filter((x) => x.consecutive_failures > 0).length + " failing";
  const sig = JSON.stringify([S.hb, S.warnings]);
  if (sig !== S.hbSig) { S.hbSig = sig; S.hbBox.textContent = ""; S.hbBox.appendChild(heartbeatSection(S, refresh)); }
  const box = S.list; box.textContent = "";
  if (!S.jobs.length && !S.folders.length) {
    box.appendChild(el("div", { class: "card sch-blank" }, el("h3", null, "No scheduled jobs yet"),
      el("p", { class: "mut" }, "Schedule an agent to do recurring work: triage pull requests every 30 minutes, write a daily digest, audit dependencies weekly."),
      btn("Create the first job", () => attempt(openForm(S, null, refresh)), "primary")));
    return;
  }
  const filtering = q || S.status !== "all";
  for (const fo of S.folders) {
    const js = vis.filter((x) => x.folder_id === fo.id).sort(sort);
    if (filtering && !js.length) continue;
    box.appendChild(folderSection(S, fo, js, refresh));
  }
  const known = new Set(S.folders.map((x) => x.id));
  const loose = vis.filter((x) => !x.folder_id || !known.has(x.folder_id)).sort(sort);
  if (loose.length || (!S.folders.length && !filtering)) box.appendChild(folderSection(S, null, loose, refresh));
  if (filtering && !vis.length) box.appendChild(el("p", { class: "mut" }, "No jobs match this filter."));
}

export default {
  id: "schedule", title: "Schedule", icon: "⏰", order: 50,
  async mount(root) {
    const S = { jobs: [], folders: [], hb: [], warnings: [], collapsed: new Set(), q: "", status: "all", list: el("div", { class: "sch-list" }), hbBox: el("div"), stats: el("span", { class: "mut" }) };
    let busy = false;
    const refresh = async () => {
      if (busy) return; busy = true;
      try {
        const [c, fo, hb] = await Promise.all([j("/api/crons"), j("/api/cron-folders"), j("/api/heartbeat/tasks")]);
        S.jobs = c.jobs || []; S.folders = (fo.folders || []).slice().sort((a, b) => a.order - b.order);
        S.hb = hb.tasks || []; S.warnings = hb.warnings || [];
        if (root.isConnected) draw(S, refresh);
      } finally { busy = false; }
    };
    const search = el("input", { type: "search", placeholder: "Filter jobs", "aria-label": "Filter jobs", oninput: (e) => { S.q = e.target.value; draw(S, refresh); } });
    const sel = el("select", { "aria-label": "Status filter", onchange: (e) => { S.status = e.target.value; draw(S, refresh); } },
      ["all", "enabled", "paused", "failing"].map((v) => el("option", { value: v }, v === "all" ? "All statuses" : v[0].toUpperCase() + v.slice(1))));
    root.append(
      el("div", { class: "sch-bar" }, el("h2", null, "Scheduled jobs"), S.stats, el("span", { class: "sp" }), search, sel,
        btn("New folder", () => promptBox("New folder", "Folder name", "", "Create", (name) => post("/api/cron-folders", { name }).then(() => { toast("Folder created"); refresh(); }))),
        btn("New job", () => attempt(openForm(S, null, refresh)), "primary")),
      S.list, S.hbBox);
    S.list.appendChild(el("p", { class: "mut" }, "Loading..."));
    try { await refresh(); } catch (e) { S.list.textContent = ""; S.list.appendChild(el("p", { class: "sch-errbox" }, "Could not load jobs: " + e.message)); }
    poll(root, refresh, 6000);
  },
};
