import { el } from "/ui/core.js";

export default {
  id: "schedule", title: "Schedule", icon: "⏰", order: 50,
  async mount(root, ctx) {
    root.appendChild(el("p", { class: "mut" }, "Schedule: not built yet."));
  },
};
