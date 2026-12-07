import { el, j, toast, attempt, badge, btn, ago, when, clip } from "/ui/core.js";

const STOP = new Set(["the", "a", "an", "of", "to", "and", "or", "in", "is", "for"]);

/** DOM-built highlighting: wraps case-insensitive term matches in <mark>. */
export function highlight(text, query) {
  const terms = [...new Set(String(query).toLowerCase().split(/[^\p{L}\p{N}_]+/u).filter((t) => t.length > 1 && !STOP.has(t)))];
  if (!terms.length) return document.createTextNode(text);
  const re = new RegExp("(" + terms.map((t) => t.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("|") + ")", "gi");
  const frag = document.createDocumentFragment();
  text.split(re).forEach((part, i) => frag.appendChild(i % 2 ? el("mark", null, part) : document.createTextNode(part)));
  return frag;
}

/** Trim a long hit to a window around its first match. */
function snippet(text, query, n = 420) {
  text = text.replace(/\s+/g, " ").trim();
  if (text.length <= n) return text;
  const low = text.toLowerCase();
  let at = -1;
  for (const t of String(query).toLowerCase().split(/\s+/).filter((t) => t.length > 1)) { const k = low.indexOf(t); if (k >= 0 && (at < 0 || k < at)) at = k; }
  const s = Math.max(0, (at < 0 ? 0 : at) - 80);
  return (s ? "… " : "") + text.slice(s, s + n) + (s + n < text.length ? " …" : "");
}

const KIND = { folder: "📁", file: "📄", url: "🌐", web: "🌐", text: "✎", artifact: "📦" };
const srcName = (s) => s.title || s.uri;

export default {
  id: "knowledge", title: "Knowledge", icon: "📚", order: 70,
  async mount(root, ctx) {
    const st = { q: "", source: "", sources: [] };
    const srcBox = el("div"), res = el("div", { class: "kn-results" });
    const sel = el("select", { onchange: (e) => { st.source = e.target.value; if (st.q) search(); } }, el("option", { value: "" }, "All sources"));
    const input = el("input", { type: "search", class: "kn-q", placeholder: "Search the knowledge library", autofocus: true });
    const hint = el("div", { class: "card kn-add hide" });

    async function search() {
      const q = input.value.trim(); st.q = q;
      res.textContent = "";
      if (!q) return;
      res.appendChild(el("p", { class: "mut" }, "Searching…"));
      let d;
      try { d = await j("/api/knowledge/search?limit=50&q=" + encodeURIComponent(q)); }
      catch (e) { res.textContent = ""; res.appendChild(el("p", { class: "kn-bad" }, "Search failed: " + e.message)); return; }
      if (st.q !== q) return;
      res.textContent = "";
      const hits = d.hits.filter((h) => !st.source || String(h.source_id) === st.source);
      const legs = [d.vector_used ? "vector" : null, d.graph_used ? "graph" : null, "keyword"].filter(Boolean).join(" + ");
      res.appendChild(el("div", { class: "mut kn-sum" }, hits.length + " result" + (hits.length === 1 ? "" : "s") + " via " + legs + (d.note ? " — " + d.note : "")));
      if (!hits.length) { res.appendChild(el("div", { class: "kn-empty" }, el("b", null, "No matches"), el("div", { class: "mut" }, st.source ? "Try All sources or different words." : "Try different words, or add more sources."))); return; }
      const top = Math.max(...hits.map((h) => h.score || 0)) || 1;
      hits.forEach((h, i) => {
        res.appendChild(el("div", { class: "kn-hit" },
          el("div", { class: "kn-hh" }, el("span", { class: "mut" }, "#" + (i + 1)), el("b", null, h.title || h.label || h.citation),
            el("span", { class: "sp" }), (h.legs || []).map((l) => badge(String(l))),
            el("span", { class: "meter", title: "score " + (h.score || 0).toFixed(3) }, el("i", { style: "width:" + Math.round(((h.score || 0) / top) * 100) + "%" }))),
          el("div", { class: "kn-snip" }, highlight(snippet(h.text, q), q)),
          el("div", { class: "kn-cite mono mut", title: h.source_uri }, h.citation)));
      });
    }

    async function loadSources() {
      let d;
      try { d = await j("/api/knowledge/sources"); } catch (e) { srcBox.textContent = ""; srcBox.append(el("p", { class: "kn-bad" }, "Could not load sources: " + e.message), btn("Retry", () => attempt(loadSources()))); return; }
      st.sources = d.sources;
      sel.textContent = ""; sel.appendChild(el("option", { value: "" }, "All sources"));
      d.sources.forEach((s) => sel.appendChild(el("option", { value: String(s.id), selected: String(s.id) === st.source }, srcName(s))));
      srcBox.textContent = "";
      const t = d.stats || {};
      srcBox.appendChild(el("div", { class: "row kn-head" }, el("h3", null, "Sources"),
        el("span", { class: "mut" }, d.sources.length + " source" + (d.sources.length === 1 ? "" : "s") + (t.chunks != null ? " · " + t.chunks + " chunks" : "")),
        el("span", { class: "sp" }), btn("Add source", () => hint.classList.toggle("hide"), "primary"), btn("Refresh", () => attempt(loadSources()))));
      if (!d.sources.length) { srcBox.appendChild(el("div", { class: "kn-empty" }, el("b", null, "No sources yet"), el("div", { class: "mut" }, "Index a folder of docs, a file or a web page, then search it here or let agents cite it."))); return; }
      const tbl = el("table", { class: "kn-tbl" }, el("tr", null, ["Source", "Kind", "Items", "Chunks", "Synced", ""].map((c) => el("th", null, c))));
      for (const s of d.sources) {
        const items = el("div", { class: "kn-items hide" });
        const tr = el("tr", { class: "kn-row" },
          el("td", null, el("b", null, srcName(s)), el("div", { class: "mut mono kn-uri", title: s.uri }, s.uri)),
          el("td", null, (KIND[s.kind] || "") + " " + s.kind), el("td", null, String(s.items)), el("td", null, String(s.chunks)),
          el("td", { class: "mut", title: when(s.synced_at) }, s.synced_at ? ago(s.synced_at) : "never"),
          el("td", { class: "kn-act" }, btn("Items", async (b) => {
            if (!items.classList.contains("hide")) { items.classList.add("hide"); return; }
            items.textContent = "Loading…"; items.classList.remove("hide");
            try {
              const r = await j("/api/knowledge/items?source=" + s.id + "&limit=200");
              items.textContent = "";
              r.items.forEach((x) => items.appendChild(el("div", { class: "kn-item mono" }, typeof x === "string" ? x : JSON.stringify(x))));
              if (r.total > r.items.length) items.appendChild(el("div", { class: "mut" }, "… " + (r.total - r.items.length) + " more"));
              if (!r.items.length) items.textContent = "No items.";
            } catch (e) { items.textContent = "Failed: " + e.message; }
          }, "sm"), btn("Search in", () => { st.source = String(s.id); sel.value = st.source; input.focus(); if (input.value.trim()) search(); }, "sm")));
        const tr2 = el("tr", { class: "kn-sub" }, el("td", { colspan: 6 }, items));
        tbl.append(tr, tr2);
        if (!items.textContent) tr2.classList.add("kn-sub");
      }
      srcBox.appendChild(el("div", { class: "kn-tw" }, tbl));
    }

    function buildHint() {
      const cmds = [["Folder (kept in sync)", "dev-team knowledge add /path/to/docs"], ["File", "dev-team knowledge add /path/to/file.md"],
        ["Web page (host must be in knowledge.doc_ingest_hosts)", "dev-team knowledge add https://example.com/page"], ["Remove a source", "dev-team knowledge rm <id>"], ["Re-read all sources", "dev-team knowledge sync"]];
      hint.textContent = "";
      hint.append(el("div", { class: "mut" }, "The gateway has no endpoint for adding sources yet. Run one of these in a terminal, then Refresh:"),
        cmds.map(([l, c]) => el("div", { class: "kn-cmd" }, el("div", { class: "mut" }, l), el("div", { class: "row" }, el("code", null, c),
          btn("Copy", () => navigator.clipboard.writeText(c).then(() => toast("Copied"), () => toast("Copy failed", true)), "sm")))));
    }
    buildHint();

    input.addEventListener("keydown", (e) => { if (e.key === "Enter") search(); if (e.key === "Escape") { input.value = ""; search(); } });
    root.append(
      el("div", { class: "row kn-bar" }, input, sel, btn("Search", () => search(), "primary")),
      res, hint, srcBox);
    await loadSources();
    if (ctx.param) { input.value = decodeURIComponent(ctx.param); search(); } else input.focus();
  },
};
