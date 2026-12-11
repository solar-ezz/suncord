const badge = phoenix.ui.addMessageAccessory({
  render: ({ message }) => message?.pinned ? { text: "📌 Pinned", color: 0xff949ba4 } : null,
});

phoenix.on(phoenix.gateway.messageUpdate, message => {
  if (typeof message.pinned === "boolean") badge.update?.(message.id);
});
