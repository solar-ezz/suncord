const emojiKey = (e: Phoenix.PartialEmoji) => encodeURIComponent(e.id ? `${e.name}:${e.id}` : `${e.name}`);
const label = (e: Phoenix.PartialEmoji) => (e.id ? `:${e.name}:` : `${e.name}`);

phoenix.ui.addMessageAction({
  label: "Who reacted",
  visible: (ctx) => !!ctx.message?.reactions?.length,
  onPress(ctx) {
    const reactions = ctx.message?.reactions ?? [];
    const channelId = ctx.channelId;
    if (!channelId) return;
    (async () => {
      const lines: string[] = [];
      for (const r of reactions) {
        const res = await phoenix.discord.get(
          `/channels/${channelId}/messages/${ctx.messageId}/reactions/${emojiKey(r.emoji)}?limit=100`,
        );
        const users = (res.ok ? res.json<Phoenix.User[]>() : null) ?? [];
        const who = users.map((u) => u.global_name || u.username).join(", ");
        const more = r.count > users.length ? ` + ${r.count - users.length} more` : "";
        lines.push(`${label(r.emoji)}  ${r.count}\n  ${who || "(couldn't load)"}${more}`);
      }
      phoenix.ui.showSheet({ title: "Who reacted", text: lines.join("\n\n") });
    })();
  },
});
