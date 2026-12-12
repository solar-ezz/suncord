const providers = {
  amazonMusic: "Amazon Music",
  spotify: "Spotify",
  itunes: "iTunes",
  appleMusic: "Apple Music",
  youtube: "YouTube",
  youtubeMusic: "YouTube Music",
  google: "Google",
  googleMusic: "Google Music",
  pandora: "Pandora",
  deezer: "Deezer",
  tidal: "Tidal",
  amazonStore: "Amazon Store",
  soundcloud: "SoundCloud",
  napster: "Napster",
  yandex: "Yandex",
  spinrilla: "Spinrilla",
  audius: "Audius",
  audiomack: "Audiomack",
  anghami: "Anghami",
  boomplay: "Boomplay",
  bandcamp: "Bandcamp",
} as const;

const settings = phoenix.settings.define({
  services: {
    type: "multiselect",
    title: "Services",
    description: "Streaming services to list links for",
    options: Object.entries(providers).map(([value, label]) => ({ value, label })),
    default: Object.keys(providers),
  },
  userCountry: {
    type: "text",
    title: "Country",
    description: "Country used for lookup (two letter country code)",
    default: "US",
  },
  includeMetadata: {
    type: "switch",
    title: "Include track info",
    description: "Include the track title and artist name as a header.",
    default: true,
  },
});

interface SongLinkResult {
  info: { title: string; artist: string } | null;
  links: Record<string, { url: string }>;
}

const cache = new Map<string, Promise<SongLinkResult>>();

async function resolve(url: string): Promise<SongLinkResult> {
  const country = /^[A-Za-z]{2}$/.test(settings.userCountry) ? settings.userCountry.toUpperCase() : "US";
  const response = await phoenix.fetch(
    `https://api.song.link/v1-alpha.1/links?url=${encodeURIComponent(url)}&userCountry=${country}`,
  );
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  const raw = response.json<{
    entitiesByUniqueId?: Record<string, { title?: string; artistName?: string }>;
    linksByPlatform?: Record<string, { url?: string }>;
  }>();
  const entity = Object.entries(raw.entitiesByUniqueId ?? {}).find(([id]) => !id.includes("YOUTUBE"))?.[1];
  const links: Record<string, { url: string }> = {};
  for (const [name, data] of Object.entries(raw.linksByPlatform ?? {})) {
    if (typeof data?.url === "string" && /^https:\/\//.test(data.url)) links[name] = { url: data.url };
  }
  return { info: entity?.title && entity.artistName ? { title: entity.title, artist: entity.artistName } : null, links };
}

function lookup(url: string): Promise<SongLinkResult> {
  let hit = cache.get(url);
  if (!hit) {
    hit = resolve(url);
    cache.set(url, hit);
    hit.catch(() => cache.delete(url));
  }
  return hit;
}

function format(data: SongLinkResult): string | null {
  const enabled = new Set<string>(settings.services);
  const lines: string[] = [];
  for (const [key, name] of Object.entries(providers)) {
    const link = data.links[key];
    if (enabled.has(key) && link) lines.push(`- [${name}](<${link.url}>)`);
  }
  if (!lines.length) return null;
  const parts: string[] = [];
  if (settings.includeMetadata && data.info) parts.push(`### **${data.info.title}** — *${data.info.artist}*`);
  parts.push(lines.join("\n"));
  return parts.join("\n");
}

const patterns = [
  /https:\/\/(?:open|play)\.spotify\.com\/track\/[a-zA-Z0-9]+/,
  /https:\/\/(?:music|itunes)\.apple\.com\/[a-z]{2}\/album\/\S+/,
  /https:\/\/music\.youtube\.com\/watch\?v=[0-9A-Za-z_-]+/,
  /https:\/\/tidal\.com\/track\/[0-9]+\/u/,
];
const musicLinks = new RegExp(patterns.map(pattern => pattern.source).join("|"), "g");

phoenix.ui.addMessageAccessory({
  async render(ctx) {
    const content = ctx.message?.content;
    if (!content) return null;
    const urls = [...new Set(content.match(musicLinks) ?? [])];
    if (!urls.length) return null;
    const blocks: string[] = [];
    const seen = new Set<string>();
    for (const url of urls) {
      try {
        const data = await lookup(url);
        // Two links to the same track show one list, as upstream does.
        const identity = data.info ? `${data.info.title}\0${data.info.artist}` : url;
        if (seen.has(identity)) continue;
        seen.add(identity);
        const text = format(data);
        if (text) blocks.push(text);
      } catch {
        // A lookup that failed leaves that link without a list.
      }
    }
    return blocks.length ? { text: blocks.join("\n"), markup: true } : null;
  },
});

phoenix.commands.register({
  name: "musiclink",
  description: "Convert a music link to other streaming platforms.",
  options: [{
    name: "url",
    description: "Music link (Spotify, Deezer, YouTube, Tidal, Apple Music, SoundCloud)",
    type: "text",
    required: true,
  }],
  async execute(args, ctx) {
    const value = ctx.options?.url;
    const url = (typeof value === "string" ? value : args).trim();
    if (!/^https:\/\//.test(url)) {
      ctx.reply("Please provide a music link.");
      return;
    }
    ctx.reply("This will take a moment...");
    try {
      const text = format(await lookup(url));
      if (!text) {
        ctx.reply("No alternative platforms found for this link.");
        return;
      }
      await phoenix.discord.post(`/channels/${ctx.channelId}/messages`, { content: text });
    } catch {
      ctx.reply("Failed to resolve music link");
    }
  },
});
