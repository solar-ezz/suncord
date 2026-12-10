interface Connection {
  type: string;
  name: string;
  verified?: boolean;
}

const NAMES: Record<string, string> = {
  battlenet: "Battle.net",
  bluesky: "Bluesky",
  crunchyroll: "Crunchyroll",
  domain: "Domain",
  ebay: "eBay",
  epicgames: "Epic Games",
  facebook: "Facebook",
  github: "GitHub",
  instagram: "Instagram",
  leagueoflegends: "League",
  mastodon: "Mastodon",
  paypal: "PayPal",
  playstation: "PlayStation",
  reddit: "Reddit",
  riotgames: "Riot",
  roblox: "Roblox",
  skype: "Skype",
  spotify: "Spotify",
  steam: "Steam",
  tiktok: "TikTok",
  twitch: "Twitch",
  twitter: "X",
  xbox: "Xbox",
  youtube: "YouTube",
};
const cache = new Map<string, { list: Connection[]; at: number }>();

async function connections(userId: string): Promise<Connection[]> {
  const hit = cache.get(userId);
  if (hit && Date.now() - hit.at < 5 * 60e3) return hit.list;
  const res = await phoenix.discord.get(`/users/${userId}/profile?with_mutual_guilds=false`);
  const list = res.ok ? (res.json<{ connected_accounts?: Connection[] }>()?.connected_accounts ?? []) : [];
  cache.set(userId, { list, at: Date.now() });
  return list;
}

phoenix.ui.addProfileSection({
  title: "Connections",
  async render(ctx) {
    if (!ctx.userId) return null;
    const list = await connections(ctx.userId);
    if (!list.length) return null;
    return list.map((c) => `${NAMES[c.type] ?? c.type}: ${c.name}${c.verified ? " ✓" : ""}`).join("\n");
  },
});
