import { el } from "/ui/core.js";

export default {
  id: "memory", title: "Memory", icon: "🧠", order: 60,
  async mount(root, ctx) {
    root.appendChild(el("p", { class: "mut" }, "Memory: not built yet."));
  },
};
