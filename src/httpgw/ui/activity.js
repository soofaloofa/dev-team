import { el } from "/ui/core.js";

export default {
  id: "activity", title: "Activity", icon: "📈", order: 80,
  async mount(root, ctx) {
    root.appendChild(el("p", { class: "mut" }, "Activity: not built yet."));
  },
};
