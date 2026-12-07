import { el } from "/ui/core.js";

export default {
  id: "knowledge", title: "Knowledge", icon: "📚", order: 70,
  async mount(root, ctx) {
    root.appendChild(el("p", { class: "mut" }, "Knowledge: not built yet."));
  },
};
