const RED = 0xfff23f42;
const MAX_TRACKED = 10000;
const EPHEMERAL = 64;

const settings = phoenix.settings.define({
  logDeletes: { type: "switch", title: "Log deletes", description: "Whether to log deleted messages", default: true },
  logEdits: { type: "switch", title: "Log edits", description: "Whether to log edited messages", default: true },
  inlineEdits: { type: "switch", title: "Inline edits", description: "Whether to display edit history under the message", default: true },
  ignoreBots: { type: "switch", title: "Ignore bots", description: "Whether to ignore messages by bots", default: false },
  ignoreSelf: { type: "switch", title: "Ignore yourself", description: "Whether to ignore messages by yourself", default: false },
  ignoreSelfEdits: { type: "switch", title: "Ignore your edits", description: "Whether to ignore edits by yourself", default: false },
  ignoreUsers: { type: "text", title: "Ignored users", description: "Comma-separated list of user IDs to ignore", multiline: true, default: "" },
  ignoreChannels: { type: "text", title: "Ignored channels", description: "Comma-separated list of channel IDs to ignore", multiline: true, default: "" },
  ignoreGuilds: { type: "text", title: "Ignored servers", description: "Comma-separated list of guild IDs to ignore", multiline: true, default: "" },
  showEditDiffs: { type: "switch", title: "Show edit diffs", description: "Show visual differences between edited message versions", default: false },
  separatedDiffs: { type: "switch", title: "Separated diffs", description: "Separate additions and removals in diffs for a more readable differential", default: false },
});

interface Version {
  timestamp: string;
  content: string;
}

interface Tracked {
  id: string;
  channelId: string;
  guildId: string | undefined;
  authorId: string;
  bot: boolean;
  content: string;
  flags: number;
  attachments: { id: string; filename: string }[];
  history: Version[];
  removedAttachments: string[];
  deleted: boolean;
}

const tracked = new Map<string, Tracked>();
const diffOff = new Set<string>();
const key = (channelId: string, id: string) => `${channelId}:${id}`;

let myId: string | null = null;
const loadMe = () => phoenix.discord.me().then(user => { myId = user?.id ?? null; }, () => {});
void loadMe();
phoenix.onAccountSwitch(id => { myId = id; });

const ids = (list: string) => new Set(list.split(/[\s,]+/).filter(Boolean));

function ignored(entry: Tracked, edit: boolean): boolean {
  if (edit ? !settings.logEdits : !settings.logDeletes) return true;
  if (settings.ignoreBots && entry.bot) return true;
  if (myId && entry.authorId === myId && (settings.ignoreSelf || (edit && settings.ignoreSelfEdits))) return true;
  if (ids(settings.ignoreUsers).has(entry.authorId)) return true;
  if (ids(settings.ignoreChannels).has(entry.channelId)) return true;
  return !!entry.guildId && ids(settings.ignoreGuilds).has(entry.guildId);
}

function remember(message: Phoenix.GatewayMessage): Tracked {
  const entry: Tracked = {
    id: message.id,
    channelId: message.channel_id,
    guildId: message.guild_id,
    authorId: message.author?.id ?? "",
    bot: !!message.author?.bot,
    content: message.content ?? "",
    flags: message.flags ?? 0,
    attachments: (message.attachments ?? []).map(file => ({ id: file.id, filename: file.filename })),
    history: [],
    removedAttachments: [],
    deleted: false,
  };
  const k = key(entry.channelId, entry.id);
  tracked.delete(k);
  tracked.set(k, entry);
  if (tracked.size > MAX_TRACKED) {
    const oldest = tracked.keys().next().value;
    if (oldest !== undefined) tracked.delete(oldest);
  }
  return entry;
}

let accessory: Phoenix.Remover | undefined;
const redraw = (entry: Tracked) => accessory?.update?.(entry.id);

// Word-level longest-common-subsequence diff. Removed words are struck through and added
// words are bold, since an accessory line takes Discord markup and no colored spans.
type Part = { type: "same" | "added" | "removed"; text: string };

function diff(before: string, after: string): Part[] {
  const a = before.split(/(\s+)/).filter(Boolean);
  const b = after.split(/(\s+)/).filter(Boolean);
  if (a.length * b.length > 250000) return [{ type: "removed", text: before }, { type: "added", text: after }];
  const table = Array.from({ length: a.length + 1 }, () => new Array<number>(b.length + 1).fill(0));
  for (let i = a.length - 1; i >= 0; i--) {
    for (let j = b.length - 1; j >= 0; j--) {
      table[i][j] = a[i] === b[j] ? table[i + 1][j + 1] + 1 : Math.max(table[i + 1][j], table[i][j + 1]);
    }
  }
  const parts: Part[] = [];
  const push = (type: Part["type"], text: string) => {
    const last = parts[parts.length - 1];
    if (last && last.type === type) last.text += text;
    else parts.push({ type, text });
  };
  let i = 0;
  let j = 0;
  while (i < a.length && j < b.length) {
    if (a[i] === b[j]) { push("same", a[i]); i++; j++; }
    else if (table[i + 1][j] >= table[i][j + 1]) push("removed", a[i++]);
    else push("added", b[j++]);
  }
  while (i < a.length) push("removed", a[i++]);
  while (j < b.length) push("added", b[j++]);
  return parts;
}

function mark(parts: Part[], keep: (part: Part) => boolean): string {
  let out = "";
  let previous: Part["type"] | null = null;
  for (const part of parts.filter(keep)) {
    const text = part.text;
    if (!text.trim() || part.type === "same") {
      out += text;
    } else {
      const lead = /^\s*/.exec(text)?.[0] ?? "";
      const trail = /\s*$/.exec(text)?.[0] ?? "";
      const core = text.trim();
      // A replaced word shows as struck-through then bold, kept apart so both render.
      const gap = previous === "removed" && part.type === "added" && !lead ? " " : "";
      out += part.type === "removed" ? `${lead}~~${core}~~${trail}` : `${gap}${lead}**${core}**${trail}`;
    }
    previous = part.type;
  }
  return out;
}

function clip(text: string): string {
  return text.length > 1500 ? `${text.slice(0, 1500)}...` : text;
}

function describe(entry: Tracked, current: string): Rendered {
  const lines: string[] = [];
  if (settings.logEdits && settings.inlineEdits && entry.history.length) {
    const diffs = settings.showEditDiffs && !diffOff.has(key(entry.channelId, entry.id));
    entry.history.forEach((version, index) => {
      const next = entry.history[index + 1]?.content ?? current;
      const when = `<t:${Math.floor(new Date(version.timestamp).getTime() / 1000) || 0}:R>`;
      if (diffs && version.content !== next) {
        const parts = diff(version.content, next);
        if (settings.separatedDiffs) {
          lines.push(`> ${clip(mark(parts, part => part.type !== "added")) || "(empty)"}`);
          if (index === entry.history.length - 1) lines.push(`> ${clip(mark(parts, part => part.type !== "removed")) || "(empty)"}`);
        } else {
          lines.push(`> ${clip(mark(parts, () => true)) || "(empty)"}`);
        }
      } else {
        lines.push(`> ${clip(version.content) || "(empty)"}`);
      }
      lines.push(`-# edited ${when}`);
    });
  }
  for (const name of entry.removedAttachments) lines.push(`-# removed attachment: ${name}`);
  if (entry.deleted) lines.push("-# This message was deleted");
  if (!lines.length) return null;
  return entry.deleted ? { text: lines.join("\n"), markup: true, tint: RED } : { text: lines.join("\n"), markup: true };
}

type Rendered = Phoenix.Rendered;

accessory = phoenix.ui.addMessageAccessory({
  render(ctx) {
    const entry = tracked.get(key(ctx.message?.channel_id ?? ctx.channelId ?? "", ctx.messageId));
    if (!entry) return null;
    return describe(entry, ctx.message?.content ?? entry.content);
  },
});

phoenix.on(phoenix.gateway.messageCreate, message => { remember(message); });

phoenix.hook(phoenix.gateway.messageUpdate, {
  before(message) {
    const entry = tracked.get(key(message.channel_id, message.id));
    if (!entry) {
      remember(message);
      return;
    }
    // Embed resolution and pins also arrive as updates; only a changed body with an edit time is an edit.
    if (message.edited_timestamp && typeof message.content === "string" && message.content !== entry.content && !ignored(entry, true)) {
      entry.history.push({ timestamp: message.edited_timestamp, content: entry.content });
    }
    if (message.attachments && !ignored(entry, true)) {
      const kept = new Set(message.attachments.map(file => file.id));
      for (const file of entry.attachments) {
        if (!kept.has(file.id) && !entry.removedAttachments.includes(file.filename)) entry.removedAttachments.push(file.filename);
      }
    }
    if (typeof message.content === "string") entry.content = message.content;
    if (message.attachments) entry.attachments = message.attachments.map(file => ({ id: file.id, filename: file.filename }));
    redraw(entry);
  },
});

function keepDeleted(channelId: string, id: string): boolean {
  const entry = tracked.get(key(channelId, id));
  if (!entry || entry.deleted) return false;
  if ((entry.flags & EPHEMERAL) === EPHEMERAL || ignored(entry, false)) {
    tracked.delete(key(channelId, id));
    return false;
  }
  entry.deleted = true;
  redraw(entry);
  return true;
}

phoenix.hook(phoenix.gateway.messageDelete, {
  before(payload) {
    if (keepDeleted(payload.channel_id, payload.id)) return false;
  },
});

phoenix.hook(phoenix.gateway.messageDeleteBulk, {
  before(payload) {
    const rest = payload.ids.filter(id => !keepDeleted(payload.channel_id, id));
    if (rest.length === payload.ids.length) return;
    if (!rest.length) return false;
    return { ...payload, ids: rest };
  },
});

function purge(entry: Tracked): void {
  if (entry.deleted) {
    tracked.delete(key(entry.channelId, entry.id));
    // The client never saw the delete, so hand it over now; plugin hooks are skipped for this.
    phoenix.enqueue(phoenix.gateway.messageDelete, { id: entry.id, channel_id: entry.channelId, guild_id: entry.guildId });
  } else {
    entry.history = [];
    entry.removedAttachments = [];
    redraw(entry);
  }
}

const logged = (entry: Tracked | undefined): entry is Tracked => !!entry && (entry.deleted || entry.history.length > 0 || entry.removedAttachments.length > 0);

phoenix.ui.addMessageAction({
  label: "Remove Message History",
  danger: true,
  visible: ctx => logged(tracked.get(key(ctx.message?.channel_id ?? ctx.channelId ?? "", ctx.messageId))),
  onPress(ctx) {
    const entry = tracked.get(key(ctx.message?.channel_id ?? ctx.channelId ?? "", ctx.messageId));
    if (logged(entry)) purge(entry);
  },
});

phoenix.ui.addMessageAction({
  label: "Toggle Diff View",
  visible: ctx => {
    const entry = tracked.get(key(ctx.message?.channel_id ?? ctx.channelId ?? "", ctx.messageId));
    return settings.showEditDiffs && !!entry?.history.length;
  },
  onPress(ctx) {
    const k = key(ctx.message?.channel_id ?? ctx.channelId ?? "", ctx.messageId);
    if (!diffOff.delete(k)) diffOff.add(k);
    const entry = tracked.get(k);
    if (entry) redraw(entry);
  },
});

phoenix.ui.addMenuAction?.({
  target: "channel",
  label: "Clear Message Log",
  danger: true,
  visible: ctx => [...tracked.values()].some(entry => entry.channelId === (ctx.channelId ?? ctx.id) && logged(entry)),
  onPress(ctx) {
    const channel = ctx.channelId ?? ctx.id;
    for (const entry of [...tracked.values()]) {
      if (entry.channelId === channel && logged(entry)) purge(entry);
    }
  },
});
