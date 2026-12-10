const settings = phoenix.settings.define({
  replacement: { type: "text", title: "Throwaway text", default: "** **" },
  delayMs: { type: "number", title: "Delay before deleting the throwaway (ms)", default: 200 },
  purgeMs: {
    type: "number",
    title: "Delay between messages in /silentpurge (ms)",
    description: "500-1000 avoids rate limits",
    default: 600,
  },
});

// Flag 4096 sends the throwaway without notifying anyone.
async function silentDelete(channelId: string, messageId: string): Promise<boolean> {
  const sent = await phoenix.discord.post(`/channels/${channelId}/messages`, {
    content: settings.replacement || "** **",
    flags: 4096,
  });
  if (sent.ok) {
    const id = sent.json<{ id?: string }>()?.id;
    await phoenix.sleep(Math.max(0, Math.round(settings.delayMs)));
    if (id) await phoenix.discord.delete(`/channels/${channelId}/messages/${id}`);
  }
  await phoenix.sleep(100);
  return (await phoenix.discord.delete(`/channels/${channelId}/messages/${messageId}`)).ok;
}

phoenix.ui.addMessageAction({
  label: "Silent delete",
  danger: true,
  visible: (ctx) => !!ctx.message && !!ctx.currentUserId && ctx.message.author?.id === ctx.currentUserId,
  onPress(ctx) {
    if (!ctx.channelId) return;
    silentDelete(ctx.channelId, ctx.messageId).then((ok) => {
      if (!ok) phoenix.ui.toast("Silent delete failed");
    });
  },
});

phoenix.commands.register({
  name: "silentpurge",
  description: "Silently delete your last N messages in this channel (max 100)",
  execute(args, ctx) {
    const channelId = ctx.channelId;
    const n = Math.min(100, Math.max(1, parseInt(args.trim(), 10) || 0));
    if (!channelId || !args.trim()) {
      ctx.reply("Usage: /silentpurge 10");
      return;
    }
    return (async () => {
      const me = ctx.currentUserId ?? (await phoenix.discord.me())?.id;
      const mine: string[] = [];
      let before = "";
      for (let page = 0; page < 10 && mine.length < n; page++) {
        const res = await phoenix.discord.get(`/channels/${channelId}/messages?limit=100${before}`);
        const list = res.ok ? res.json<Phoenix.Message[]>() : null;
        if (!Array.isArray(list) || !list.length) break;
        for (const m of list) if (m.author?.id === me && mine.length < n) mine.push(m.id);
        before = `&before=${list[list.length - 1].id}`;
      }
      let done = 0;
      for (const id of mine) {
        if (await silentDelete(channelId, id)) done++;
        await phoenix.sleep(Math.max(250, Math.round(settings.purgeMs)));
      }
      ctx.reply(`SilentDelete: removed ${done} of ${mine.length}`);
    })();
  },
});
