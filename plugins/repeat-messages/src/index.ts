function repeat(ctx: Phoenix.MessageContext, reply: boolean): void {
  const message = ctx.message;
  if (!message) {
    phoenix.ui.toast("That message is not cached, so it can't be repeated.");
    return;
  }
  let content = message.content ?? "";
  const files = [
    ...(message.attachments ?? []),
    ...(message.message_snapshots ?? []).flatMap(snapshot => snapshot.message.attachments ?? []),
  ];
  if (files.length) {
    content += "\nAttachments:";
    for (const file of files) content += `\n - ${file.filename} (${file.url})`;
  }
  if (!content.trim() && !message.sticker_items?.length) {
    phoenix.ui.toast("Nothing to repeat.");
    return;
  }
  const body: Record<string, unknown> = {
    content,
    allowed_mentions: { parse: [], replied_user: false },
  };
  if (message.sticker_items?.length) body.sticker_ids = message.sticker_items.map(sticker => sticker.id);
  if (reply) body.message_reference = { channel_id: message.channel_id, message_id: message.id };
  phoenix.discord.post(`/channels/${message.channel_id}/messages`, body).then(
    response => {
      if (!response.ok) phoenix.ui.toast(`Could not repeat the message (${response.status}).`);
    },
    () => phoenix.ui.toast("Could not repeat the message."),
  );
}

phoenix.ui.addMessageAction({
  label: "Repeat",
  icon: "message.actions.reply",
  visible: ctx => !!ctx.message,
  children: [
    { label: "Repeat", onPress: ctx => repeat(ctx, false) },
    { label: "Repeat and Reply", onPress: ctx => repeat(ctx, true) },
  ],
});
