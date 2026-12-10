function quote(m: Phoenix.Message): string {
  const who = m.author?.global_name || m.author?.username || "someone";
  const body = (m.content || "(attachment)")
    .split("\n")
    .map((line) => `> ${line}`)
    .join("\n");
  return `${body}\n- ${who}\n`;
}

phoenix.ui.addMessageAction({
  label: "Quote",
  visible: (ctx) => !!ctx.message,
  onPress(ctx) {
    if (!ctx.message) return;
    phoenix.ui.copy(quote(ctx.message));
    phoenix.ui.toast("Quote copied, paste it in the message box");
  },
});
