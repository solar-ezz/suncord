const settings = phoenix.settings.define({
  timePeriod: { type: "number", title: "Burst duration (seconds)", description: "The duration of bursts (in seconds).", default: 3 },
  shouldMergeWithAttachment: {
    type: "switch",
    title: "Merge after attachments",
    description: "Should the message be merged if the last message has an attachment?",
    default: false,
  },
  useSpace: {
    type: "switch",
    title: "Use a space",
    description: "Whether to add a space between messages when merging instead of new lines.",
    default: false,
  },
});

interface Last {
  id: string;
  authorId: string;
  content: string;
  attachments: number;
  timestamp: number;
  type: number;
}

const last = new Map<string, Last>();
let myId: string | null = null;
phoenix.discord.me().then(user => { myId = user?.id ?? null; }, () => {});
phoenix.onAccountSwitch(id => { myId = id; last.clear(); });

phoenix.on(phoenix.gateway.messageCreate, message => {
  last.set(message.channel_id, {
    id: message.id,
    authorId: message.author.id,
    content: message.content,
    attachments: message.attachments?.length ?? 0,
    timestamp: new Date(message.timestamp).getTime(),
    type: message.type,
  });
});
phoenix.on(phoenix.gateway.messageUpdate, message => {
  const entry = last.get(message.channel_id);
  if (entry && entry.id === message.id && typeof message.content === "string") entry.content = message.content;
});
phoenix.on(phoenix.gateway.messageDelete, payload => {
  if (last.get(payload.channel_id)?.id === payload.id) last.delete(payload.channel_id);
});

phoenix.messages.onSend((text, ctx) => {
  const channelId = ctx.channelId;
  const previous = channelId ? last.get(channelId) : undefined;
  if (!channelId || !previous || !text.trim()) return;
  if (previous.authorId !== myId || (previous.type !== 0 && previous.type !== 19)) return;
  if (previous.attachments > 0 && !settings.shouldMergeWithAttachment) return;
  if (Date.now() - previous.timestamp > settings.timePeriod * 1000) return;
  const merged = previous.content + (settings.useSpace ? " " : "\n") + text;
  void phoenix.discord.patch(`/channels/${channelId}/messages/${previous.id}`, { content: merged }).then(
    async response => {
      // If the edit was refused, the message still goes out on its own so nothing typed is lost.
      if (!response.ok) await phoenix.discord.post(`/channels/${channelId}/messages`, { content: text });
    },
    () => phoenix.discord.post(`/channels/${channelId}/messages`, { content: text }),
  );
  return false;
});
