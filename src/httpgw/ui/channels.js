import { el } from "/ui/core.js";

export default {
  id: "channels", title: "Channels", icon: "#", order: 30,
  async mount(root, ctx) {
    root.appendChild(el("p", { class: "mut" }, "Channels: not built yet."));
  },
};
