type SearchHit = Phoenix.Message & { guild_id?: string };

async function guildOf(channelId: string): Promise<string | null> {
  const res = await phoenix.discord.get(`/channels/${channelId}`);
  return res.ok ? (res.json<{ guild_id?: string }>()?.guild_id ?? null) : null;
}

async function lastMessage(userId: string, channelId: string) {
  const guildId = await guildOf(channelId);
  const base = guildId ? `/guilds/${guildId}/messages/search` : `/channels/${channelId}/messages/search`;
  for (let tries = 0; tries < 3; tries++) {
    const res = await phoenix.discord.get(`${base}?author_id=${userId}&sort_by=timestamp&sort_order=desc&offset=0`);
    // 202 means Discord is still indexing the server.
    if (res.status === 202) {
      await phoenix.sleep(2000);
      continue;
    }
    const message = res.ok ? res.json<{ messages?: SearchHit[][] }>()?.messages?.[0]?.[0] : undefined;
    return message ? { message, guildId } : null;
  }
  return null;
}

async function show(userId: string, channelId: string) {
  const hit = await lastMessage(userId, channelId);
  if (!hit) {
    phoenix.ui.toast("No messages found");
    return;
  }
  const { message: m, guildId } = hit;
  const link = `https://discord.com/channels/${guildId ?? "@me"}/${m.channel_id}/${m.id}`;
  const pick = await phoenix.ui.showSheet({
    title: `Last message by ${m.author?.global_name || m.author?.username}`,
    text: `${new Date(m.timestamp).toLocaleString()}  in <#${m.channel_id}>\n\n${m.content || "(no text)"}\n\n${link}`,
    options: ["Copy link"],
  });
  if (pick === 0) {
    phoenix.ui.copy(link);
    phoenix.ui.toast("Link copied");
  }
}

phoenix.ui.addMenuAction?.({
  target: "user",
  label: "Last message here",
  onPress(ctx) {
    if (ctx.channelId) show(ctx.userId ?? ctx.id, ctx.channelId);
    else phoenix.ui.toast("Open a channel first, or use /lastactive @user");
  },
});

phoenix.commands.register({
  name: "lastactive",
  description: "Last message by @user (or yourself) in this server or DM",
  execute(args, ctx) {
    if (!ctx.channelId) return;
    const id = args.match(/\d{15,21}/)?.[0] ?? ctx.currentUserId;
    if (!id) {
      ctx.reply("Usage: /lastactive @user");
      return;
    }
    return show(id, ctx.channelId);
  },
});
