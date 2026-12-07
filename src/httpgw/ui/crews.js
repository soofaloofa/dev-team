import { el } from "/ui/core.js";

export default {
  id: "crews", title: "Crews", icon: "👥", order: 20,
  async mount(root, ctx) {
    root.appendChild(el("p", { class: "mut" }, "Crews: not built yet."));
  },
};
