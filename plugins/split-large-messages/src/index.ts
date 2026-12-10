const settings = phoenix.settings.define({
  limit: {
    type: "number",
    title: "Characters per message",
    description: "2000 normally, 4000 with Nitro",
    default: 2000,
  },
  delayMs: { type: "number", title: "Delay between parts (ms)", default: 600 },
});

// Cut at the last newline, then space, before the limit, so words stay whole.
function split(text: string, limit: number): string[] {
  const parts: string[] = [];
  let rest = text;
  while (rest.length > limit) {
    let cut = rest.lastIndexOf("\n", limit);
    if (cut < limit * 0.5) cut = rest.lastIndexOf(" ", limit);
    if (cut < limit * 0.5) cut = limit;
    parts.push(rest.slice(0, cut));
    rest = rest.slice(cut).replace(/^[\n ]/, "");
  }
  if (rest.length) parts.push(rest);
  return parts;
}

async function sendRest(channelId: string, parts: string[]) {
  for (const content of parts) {
    await phoenix.sleep(Math.max(250, Math.round(settings.delayMs)));
    const res = await phoenix.discord.post(`/channels/${channelId}/messages`, { content });
    if (!res.ok) {
      phoenix.ui.toast(`SplitLargeMessages: a part failed (HTTP ${res.status})`);
      return;
    }
  }
}

phoenix.messages.onSend((text, ctx) => {
  const limit = Math.max(100, Math.round(settings.limit));
  if (text.length <= limit || !ctx.channelId) return;
  const parts = split(text, limit);
  sendRest(ctx.channelId, parts.slice(1));
  return parts[0];
});
