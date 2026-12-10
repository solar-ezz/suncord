// The user's newest message per channel, learnt from the gateway as they send.
const lastOwn = new Map<string, { id: string; content: string }>();
let myId: string | null = null;

phoenix.discord
  .me()
  .then((u) => {
    myId = u?.id ?? null;
  })
  .catch(() => {});

phoenix.on(phoenix.gateway.messageCreate, (m) => {
  if (myId && m.author?.id === myId) lastOwn.set(m.channel_id, { id: m.id, content: m.content ?? "" });
});

// s<d>pattern<d>replacement<d>flags with any non-space delimiter; \<d> escapes it.
function parse(text: string): { re: RegExp; to: string } | null {
  if (text.length < 4 || text[0] !== "s") return null;
  const d = text[1];
  if (/[\sA-Za-z0-9\\]/.test(d)) return null;
  const parts: string[] = [];
  let cur = "";
  for (let i = 2; i < text.length; i++) {
    const c = text[i];
    if (c === "\\" && text[i + 1] === d) {
      cur += d;
      i++;
      continue;
    }
    if (c === d && parts.length < 2) {
      parts.push(cur);
      cur = "";
      continue;
    }
    cur += c;
  }
  if (parts.length !== 2 || !/^[gimsu]*$/.test(cur)) return null;
  try {
    return { re: new RegExp(parts[0], cur), to: parts[1] };
  } catch {
    return null;
  }
}

phoenix.messages.onSend((text, ctx) => {
  const sed = parse(text.trim());
  const channelId = ctx.channelId;
  if (!sed || !channelId) return;
  const last = lastOwn.get(channelId);
  if (!last) {
    ctx.reply("sed: no message of yours seen in this channel since start-up");
    return false;
  }
  const content = last.content.replace(sed.re, sed.to);
  if (content === last.content) {
    ctx.reply("sed: no match");
    return false;
  }
  phoenix.discord.patch(`/channels/${channelId}/messages/${last.id}`, { content }).then((res) => {
    if (res.ok) last.content = content;
    else ctx.reply(`sed: edit failed (HTTP ${res.status})`);
  });
  return false;
});
