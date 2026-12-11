interface GuildProperties {
  name?: string;
  description?: string | null;
  joined_at?: string | null;
  vanity_url_code?: string | null;
  preferred_locale?: string | null;
  verification_level?: number;
  premium_subscription_count?: number;
  premium_tier?: number;
  member_count?: number;
}

interface CachedGuild extends GuildProperties {
  properties?: GuildProperties;
  roles?: unknown[] | Record<string, unknown>;
}

const verification = ["None", "Low", "Medium", "High", "Highest"];

function date(value?: string | null) {
  if (!value) return undefined;
  const timestamp = Date.parse(value);
  return Number.isFinite(timestamp) ? new Date(timestamp).toLocaleString() : undefined;
}

async function show(id: string) {
  if (!/^\d{1,20}$/.test(id)) return;
  const key = id.padStart(20, "0");
  const [row] = await phoenix.stores.sql<{ data: string; owner: string | null; channels: number }>(
    `SELECT CAST(v AS TEXT) AS data,
       CAST(coalesce(json_extract(CAST(v AS TEXT), '$.properties.owner_id'), json_extract(CAST(v AS TEXT), '$.owner_id')) AS TEXT) AS owner,
       (SELECT count(*) FROM channels WHERE k LIKE ?) AS channels
     FROM guilds WHERE k = ? LIMIT 1`,
    `${key}:%`, key,
  );
  if (!row) {
    phoenix.ui.toast("Server details are unavailable in the cache.");
    return;
  }
  const cached = JSON.parse(row.data) as CachedGuild;
  const guild = { ...cached, ...cached.properties };
  const fields: Phoenix.PageSection[] = [];
  function add(title: string, value: string | number | null | undefined) {
    if (value != null && value !== "") fields.push({ type: "text", title, text: String(value) });
  }
  const created = Number(BigInt(id) >> 22n) + 1420070400000;
  add("Description", guild.description);
  add("Server ID", id);
  add("Owner ID", row.owner);
  add("Created", new Date(created).toLocaleString());
  add("Joined", date(guild.joined_at));
  add("Vanity Link", guild.vanity_url_code && `https://discord.gg/${guild.vanity_url_code}`);
  add("Preferred Locale", guild.preferred_locale);
  add("Verification Level", guild.verification_level == null ? undefined : verification[guild.verification_level]);
  add("Boosts", guild.premium_subscription_count);
  add("Boost Level", guild.premium_tier);
  add("Members", guild.member_count);
  add("Cached Channels", row.channels);
  add("Roles", cached.roles && Math.max(0, Object.keys(cached.roles).length - 1));
  phoenix.ui.openPage({ title: guild.name || "Server Info", sections: fields });
}

phoenix.ui.addMenuAction?.({
  target: "guild",
  label: "Server Info",
  async onPress({ id }) {
    try {
      await show(id);
    } catch {
      phoenix.ui.toast("Could not read the cached server details.");
    }
  },
});
