import { el } from "/ui/core.js";

export default {
  id: "chat", title: "Chat", icon: "💬", order: 10,
  async mount(root, ctx) {
    root.appendChild(el("p", { class: "mut" }, "Chat: not built yet."));
  },
};
