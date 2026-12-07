import { el } from "/ui/core.js";

export default {
  id: "settings", title: "Settings", icon: "🔧", order: 90,
  async mount(root, ctx) {
    root.appendChild(el("p", { class: "mut" }, "Settings: not built yet."));
  },
};
