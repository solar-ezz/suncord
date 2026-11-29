const settings = phoenix.settings.define({
  blurImages: {
    type: "switch",
    title: "Blur images",
    description: "Conceal image attachments in NSFW channels until revealed",
    default: true,
  },
  blurVideos: {
    type: "switch",
    title: "Blur videos",
    description: "Conceal video attachments in NSFW channels until revealed",
    default: true,
  },
  blurGifs: {
    type: "switch",
    title: "Blur GIFs",
    description: "Conceal GIF files and GIF embeds in NSFW channels until revealed",
    default: true,
  },
  includeEmbedImages: {
    type: "switch",
    title: "Include embedded images",
    description: "Also conceal image and thumbnail embeds in NSFW channels",
    default: true,
  },
  includeEmbedVideos: {
    type: "switch",
    title: "Include embedded videos",
    description: "Also conceal video embeds and their thumbnails in NSFW channels",
    default: true,
  },
  ignoreOwnMessages: {
    type: "switch",
    title: "Ignore your own messages",
    description: "Do not conceal media sent by your own account",
    default: false,
  },
});

type Json = Record<string, unknown>;

const IS_SPOILER = 1 << 3;
// .gif or .gifv in a path or filename, and the GIF hosts Discord embeds.
const GIF = /\.gifv?(?:$|[?#])|(?:tenor|giphy|klipy)\.com\//i;
const IMAGE = /\.(?:png|jpe?g|webp|avif)(?:$|[?#])/i;
const VIDEO = /\.(?:mp4|mov|webm|mkv|m4v|avi)(?:$|[?#])/i;

const nsfw = new Set<string>();
let self: string | null = null;

const isObj = (value: unknown): value is Json => typeof value === "object" && value !== null;
const str = (value: unknown) => (typeof value === "string" ? value : "");
// Store keys are `guild:channel`, each id zero-padded to 20 digits.
const id = (value: unknown) => {
  const text = String(value ?? "").split(":").pop() ?? "";
  return /^\d+$/.test(text) ? text.replace(/^0+(?=\d)/, "") : null;
};

const urls = (media: Json) => {
  const out = [str(media.url), str(media.proxy_url), str(media.filename)];
  for (const key of ["image", "video", "thumbnail"]) {
    const nested = media[key];
    if (isObj(nested)) out.push(str(nested.url), str(nested.proxy_url));
  }
  return out.filter(Boolean);
};

const isGif = (media: Json) =>
  str(media.content_type).toLowerCase() === "image/gif" ||
  ["gif", "gifv"].includes(str(media.type).toLowerCase()) ||
  urls(media).some((url) => GIF.test(url));

const isKind = (kind: "image" | "video", media: Json) =>
  str(media.content_type).toLowerCase().startsWith(`${kind}/`) ||
  (kind === "image" ? IMAGE : VIDEO).test(str(media.url) || str(media.filename));

const record = (channel: unknown) => {
  if (!isObj(channel)) return;
  const key = id(channel.id);
  if (!key) return;
  if (channel.nsfw === true) nsfw.add(key);
  else if (channel.nsfw === false) nsfw.delete(key);
};

const spoilerAttachment = (attachment: Json) => {
  const flags = typeof attachment.flags === "number" ? attachment.flags : 0;
  if (flags & IS_SPOILER) return false;
  attachment.flags = flags | IS_SPOILER;
  return true;
};

const spoilerEmbed = (embed: Json) => {
  let changed = false;
  for (const media of [embed, embed.image, embed.video, embed.thumbnail]) {
    if (isObj(media) && media.spoiler !== true) {
      media.spoiler = true;
      changed = true;
    }
  }
  return changed;
};

// Discord hides a link's embed, as for a spoilered GIF, when the link sits in `||`.
// The spaces keep the link itself unchanged, or the runtime reads `url||` as a new
// link and drops the whole rewrite.
const spoilerLink = (message: Json, url: string) => {
  const content = str(message.content);
  if (!url || !content.includes(url) || content.includes(`|| ${url} ||`)) return false;
  message.content = content.split(url).join(`|| ${url} ||`);
  return true;
};

// Marks the media in `message`, whose channel the caller has checked: a
// forward's snapshots carry no channel of their own.
const conceal = (message: Json): boolean => {
  if (settings.ignoreOwnMessages && self && isObj(message.author) && id(message.author.id) === self) {
    return false;
  }
  let changed = false;
  for (const attachment of Array.isArray(message.attachments) ? message.attachments : []) {
    if (!isObj(attachment)) continue;
    const hide = isGif(attachment)
      ? settings.blurGifs
      : (settings.blurImages && isKind("image", attachment)) ||
        (settings.blurVideos && isKind("video", attachment));
    if (hide && spoilerAttachment(attachment)) changed = true;
  }
  for (const embed of Array.isArray(message.embeds) ? message.embeds : []) {
    if (!isObj(embed)) continue;
    const video = isObj(embed.video) && urls(embed.video).length > 0;
    const image = [embed.image, embed.thumbnail].some((media) => isObj(media) && urls(media).length > 0);
    const hide = isGif(embed)
      ? settings.blurGifs
      : (settings.includeEmbedVideos && (embed.type === "video" || video || VIDEO.test(str(embed.url)))) ||
        (settings.includeEmbedImages && image);
    if (hide && spoilerEmbed(embed)) changed = true;
    if (hide && spoilerLink(message, str(embed.url))) changed = true;
  }
  for (const snapshot of Array.isArray(message.message_snapshots) ? message.message_snapshots : []) {
    if (isObj(snapshot) && isObj(snapshot.message) && conceal(snapshot.message)) changed = true;
  }
  return changed;
};

const inNsfw = (message: Json, fallback?: string) => {
  const channel = id(message.channel_id) ?? fallback;
  return channel !== undefined && nsfw.has(channel);
};

const apply = (message: unknown) => {
  if (!isObj(message)) return false;
  let changed = inNsfw(message) && conceal(message);
  const reply = message.referenced_message;
  if (isObj(reply) && inNsfw(reply, id(message.channel_id) ?? undefined) && conceal(reply)) {
    changed = true;
  }
  return changed;
};

phoenix.discord.me().then((me) => {
  if (me) self = me.id;
}, (err: unknown) => phoenix.log.warn(`reading the signed-in user: ${String(err)}`));

// Filtered in SQL: `sql` returns at most 10000 rows, fewer than a big account's channels.
phoenix.stores
  .sql<{ k: unknown }>("SELECT k FROM channels WHERE json_extract(CAST(v AS TEXT), '$.nsfw') = 1")
  .then((rows) => {
    for (const row of rows) {
      const key = id(row.k);
      if (key) nsfw.add(key);
    }
  }, (err: unknown) => phoenix.log.warn(`reading the channel cache: ${String(err)}`));

const { gateway } = phoenix;

phoenix.on(gateway.ready, (ready: unknown) => {
  if (!isObj(ready)) return;
  if (isObj(ready.user)) self = id(ready.user.id) ?? self;
  for (const guild of Array.isArray(ready.guilds) ? ready.guilds : []) {
    if (isObj(guild) && Array.isArray(guild.channels)) guild.channels.forEach(record);
  }
  if (Array.isArray(ready.private_channels)) ready.private_channels.forEach(record);
});

phoenix.on(gateway.guildCreate, (guild) => guild.channels?.forEach(record));

for (const event of ["channelCreate", "channelUpdate"]) {
  const sig = gateway[event];
  if (sig) phoenix.on(sig, record);
}

const deleted = gateway.channelDelete;
if (deleted) {
  phoenix.on(deleted, (channel) => {
    const key = isObj(channel) ? id(channel.id) : null;
    if (key) nsfw.delete(key);
  });
}

// `before` returning false would drop the event, so nothing is returned.
for (const sig of [gateway.messageCreate, gateway.messageUpdate]) {
  phoenix.hook(sig, {
    before(message) {
      apply(message);
    },
  });
}

// History, pins, search and edits arrive as API replies rather than events.
const reply = (res: Phoenix.InterceptedResponse) => {
  if (res.status < 200 || res.status >= 300) return;
  const data = res.json();
  let messages: unknown[] = [data];
  if (Array.isArray(data)) messages = data;
  else if (isObj(data) && Array.isArray(data.messages)) messages = data.messages.flat();
  // Pins come as `{ items: [{ message }] }`.
  else if (isObj(data) && Array.isArray(data.items)) {
    messages = data.items.map((item: unknown) => (isObj(item) ? item.message : null));
  }
  let changed = false;
  for (const message of messages) {
    if (apply(message)) changed = true;
  }
  return changed ? { body: data as object } : undefined;
};

for (const filter of [
  { method: "GET", pathPrefix: "/channels/", pathSuffix: "/messages" },
  { method: "POST", pathPrefix: "/channels/", pathSuffix: "/messages" },
  { method: "GET", pathPrefix: "/channels/", pathSuffix: "/pins" },
  { method: "GET", pathPrefix: "/channels/", pathSuffix: "/messages/search" },
  { method: "GET", pathPrefix: "/guilds/", pathSuffix: "/messages/search" },
  { method: "PATCH", pathPrefix: "/channels/", pathIncludes: "/messages/" },
]) {
  phoenix.discord.onResponse(filter, reply);
}
