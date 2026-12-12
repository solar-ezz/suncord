const MAX_SHOWN = 5;
const MAX_REACTIONS = 10;

interface Reactor {
  id: string;
}

// Reactor lists by message and emoji, filled once per reaction and kept until a reaction event
// for the message arrives (when this build reports them).
const cache = new Map<string, Reactor[]>();
let queue: Promise<unknown> = Promise.resolve();

function emojiKey(emoji: Phoenix.PartialEmoji): string {
  return emoji.id ? `${emoji.name ?? "_"}:${emoji.id}` : (emoji.name ?? "");
}

function emojiMarkup(emoji: Phoenix.PartialEmoji): string {
  if (!emoji.id) return emoji.name ?? "";
  return `<${emoji.animated ? "a" : ""}:${emoji.name ?? "_"}:${emoji.id}>`;
}

// Reactor lookups are rate limited, so they run one at a time with a short pause.
function fetchReactors(channelId: string, messageId: string, emoji: Phoenix.PartialEmoji): Promise<Reactor[]> {
  const run = async (): Promise<Reactor[]> => {
    try {
      const response = await phoenix.discord.get(
        `/channels/${channelId}/messages/${messageId}/reactions/${encodeURIComponent(emojiKey(emoji))}?limit=100&type=0`,
      );
      if (!response.ok) return [];
      const users = response.json<Reactor[]>();
      return Array.isArray(users) ? users.filter(user => typeof user?.id === "string") : [];
    } catch {
      return [];
    } finally {
      await phoenix.sleep(250);
    }
  };
  const result = queue.then(run, run);
  queue = result;
  return result;
}

let accessory: Phoenix.Remover | undefined;

accessory = phoenix.ui.addMessageAccessory({
  async render(ctx) {
    const message = ctx.message;
    const reactions = message?.reactions;
    if (!message || !reactions?.length || reactions.length > MAX_REACTIONS) return null;
    const lines: string[] = [];
    for (const reaction of reactions) {
      const k = `${message.id}:${emojiKey(reaction.emoji)}`;
      let users = cache.get(k);
      if (!users) {
        users = await fetchReactors(message.channel_id, message.id, reaction.emoji);
        cache.set(k, users);
      }
      if (!users.length) continue;
      const shown = users.slice(0, MAX_SHOWN).map(user => `<@${user.id}>`).join(" ");
      const more = reaction.count - Math.min(users.length, MAX_SHOWN);
      lines.push(`${emojiMarkup(reaction.emoji)} ${shown}${more > 0 ? ` +${more}` : ""}`);
    }
    return lines.length ? { text: lines.join("\n"), markup: true } : null;
  },
});

// Reaction events are not part of the typed gateway, so they are looked up by name and used only
// where this build has them: the message's cached reactors are dropped and the line redrawn.
for (const name of ["messageReactionAdd", "messageReactionRemove", "messageReactionRemoveAll", "messageReactionRemoveEmoji"]) {
  const sig = phoenix.gateway[name];
  if (!sig) continue;
  phoenix.on(sig, payload => {
    const event = payload as { message_id?: unknown; messageId?: unknown } | null;
    const id = event?.message_id ?? event?.messageId;
    if (typeof id !== "string") return;
    for (const k of [...cache.keys()]) if (k.startsWith(`${id}:`)) cache.delete(k);
    accessory?.update?.(id);
  });
}
