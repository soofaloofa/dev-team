import { el } from "/ui/core.js";

export default {
  id: "work", title: "Work", icon: "⚙", order: 40,
  async mount(root, ctx) {
    root.appendChild(el("p", { class: "mut" }, "Work: not built yet."));
  },
};
