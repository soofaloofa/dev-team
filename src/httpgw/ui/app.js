import { $, el, j, post, api, bus, setToken, hasToken, onUnauthorized, startEvents, toast, views, attempt } from "/ui/core.js";
import chat from "/ui/chat.js";
import crews from "/ui/crews.js";
import channels from "/ui/channels.js";
import work from "/ui/work.js";
import schedule from "/ui/schedule.js";
import memory from "/ui/memory.js";
import knowledge from "/ui/knowledge.js";
import activity from "/ui/activity.js";
import settings from "/ui/settings.js";

const ALL = [chat, crews, channels, work, schedule, memory, knowledge, activity, settings].sort((a, b) => a.order - b.order);
const counts = {};

function showLogin() { $("login").classList.remove("hide"); $("shell").classList.add("hide"); }
function showShell() { $("login").classList.add("hide"); $("shell").classList.remove("hide"); }

function parseHash() {
  const [id, ...rest] = location.hash.replace(/^#\/?/, "").split("/");
  return { id: ALL.find((v) => v.id === id) ? id : ALL[0].id, param: rest.join("/") || null };
}
function go(id, param) { location.hash = "#/" + id + (param ? "/" + param : ""); }

function renderRail(cur) {
  const r = $("rail"); r.textContent = "";
  r.appendChild(el("div", { class: "brand" }, "dev-team"));
  for (const v of ALL) {
    r.appendChild(el("a", { class: v.id === cur ? "on" : "", onclick: () => go(v.id) }, v.icon || "•", el("span", { class: "t" }, v.title), counts[v.id] ? el("span", { class: "n" }, counts[v.id]) : null));
  }
}

let mounted = null;
function render() {
  const { id, param } = parseHash();
  const v = ALL.find((x) => x.id === id);
  renderRail(id);
  $("title").textContent = v.title;
  const root = $("view");
  root.textContent = ""; root.className = "view" + (v.flush ? " flush" : "");
  mounted = { id, root };
  attempt(v.mount(root, { param, go }));
}
window.addEventListener("hashchange", render);

async function loadApprovals() {
  const l = await j("/api/approvals");
  const box = $("appr"); box.textContent = "";
  box.classList.toggle("hide", !l.length);
  $("apc").textContent = l.length;
  for (const a of l) {
    const row = el("div", { class: "a" }, el("b", null, "Approve " + a.tool + "?"), el("code", null, JSON.stringify(a.input)), a.reason ? el("span", null, a.reason) : null);
    for (const [label, approve, always] of [["Allow", true, false], ["Always", true, true], ["Deny", false, false]]) {
      row.appendChild(el("button", { class: "btn sm" + (approve ? " primary" : ""), onclick: () => attempt(post("/api/approvals/" + encodeURIComponent(a.id), { approve, always }).then(loadApprovals)) }, label));
    }
    box.appendChild(row);
  }
  if (counts.work !== l.length) { counts.work = 0; }
}
$("bell").onclick = () => $("appr").classList.toggle("hide");

async function boot() {
  try { await j("/api/sessions"); } catch (e) { showLogin(); return; }
  showShell(); render();
  attempt(loadApprovals());
  ["approval", "approval_resolved"].forEach((n) => bus.addEventListener(n, () => attempt(loadApprovals())));
  startEvents();
  setInterval(() => { if (!document.hidden) loadApprovals().catch(() => {}); }, 5000);
  j("/api/health").then((h) => { $("status").textContent = "v" + h.version; }).catch(() => {});
  try { const me = await (await fetch("/api/auth/me", { credentials: "same-origin" })).json(); if (me.refreshable) setInterval(() => fetch("/api/auth/refresh", { method: "POST", credentials: "same-origin" }), 30 * 60 * 1000); } catch (e) {}
}

onUnauthorized(showLogin);
$("go").onclick = async () => {
  setToken($("tok").value.trim());
  try { await j("/api/sessions"); $("lerr").textContent = ""; boot(); } catch (e) { setToken(null); $("lerr").textContent = "Token rejected."; }
};
$("out").onclick = async () => { try { await post("/api/auth/logout"); } catch (e) {} setToken(null); showLogin(); };
boot();
