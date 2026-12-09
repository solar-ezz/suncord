// The message "Edit locally" picked, waiting for its replacement text from the message box.
let pending: { channelId: string; id: string } | null = null;

phoenix.ui.addMessageAction({
  label: "Delete locally",
  visible: (ctx) => !!ctx.message && !!ctx.channelId,
  onPress(ctx) {
    if (!ctx.channelId || !phoenix.messages.deleteLocal(ctx.channelId, ctx.messageId)) {
      phoenix.ui.toast("Couldn't hide it");
    }
  },
});

phoenix.ui.addMessageAction({
  label: "Edit locally",
  visible: (ctx) => !!ctx.message && !!ctx.channelId,
  onPress(ctx) {
    if (!ctx.channelId) return;
    pending = { channelId: ctx.channelId, id: ctx.messageId };
    phoenix.ui.toast("Type the new text and send it: it replaces the message on this device only");
  },
});

phoenix.messages.onSend((text, ctx) => {
  if (!pending || ctx.channelId !== pending.channelId) return;
  const target = pending;
  pending = null;
  phoenix.messages.updateLocal({ id: target.id, channel_id: target.channelId, content: text });
  return false;
});
