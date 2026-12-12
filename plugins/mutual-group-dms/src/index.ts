interface Group {
  id: string;
  name: string | null;
  icon: string | null;
  recipients: string[];
}

async function groups(userId: string): Promise<Group[]> {
  const rows = await phoenix.stores.sql<{ v: string }>(
    "SELECT CAST(v AS TEXT) AS v FROM channels WHERE json_extract(CAST(v AS TEXT), '$.type') = 3 LIMIT 5000",
  );
  const found: Group[] = [];
  for (const row of rows) {
    let channel: { id?: unknown; name?: unknown; icon?: unknown; recipients?: unknown };
    try {
      channel = JSON.parse(row.v);
    } catch {
      continue;
    }
    if (typeof channel.id !== "string" || !Array.isArray(channel.recipients)) continue;
    const recipients = channel.recipients.flatMap((recipient: unknown) => {
      const id = typeof recipient === "object" && recipient && "id" in recipient ? recipient.id : recipient;
      return typeof id === "string" ? [id] : [];
    });
    if (!recipients.includes(userId)) continue;
    found.push({
      id: channel.id,
      name: typeof channel.name === "string" && channel.name ? channel.name : null,
      icon: typeof channel.icon === "string" && /^[a-z0-9_]+$/i.test(channel.icon) ? channel.icon : null,
      recipients,
    });
  }
  return found;
}

async function names(userIds: string[]): Promise<Map<string, string>> {
  const found = new Map<string, string>();
  for (const id of userIds) {
    const [row] = await phoenix.stores.sql<{ name: string | null }>(
      "SELECT coalesce(json_extract(CAST(v AS TEXT), '$.global_name'), json_extract(CAST(v AS TEXT), '$.username')) AS name FROM users WHERE k = ? LIMIT 1",
      id.padStart(20, "0"),
    );
    if (row?.name) found.set(id, row.name);
  }
  return found;
}

phoenix.ui.addProfileTab({
  title: "Mutual Groups",
  async render(ctx) {
    const userId = ctx.userId;
    if (!userId || userId === ctx.currentUserId) return [];
    const mutual = await groups(userId);
    if (!mutual.length) return [{ type: "text", text: "No mutual groups" }];
    const known = await names([...new Set(mutual.flatMap(group => group.recipients))].slice(0, 100));
    return mutual.map(group => ({
      type: "entry" as const,
      avatar: group.icon ? `https://cdn.discordapp.com/channel-icons/${group.id}/${group.icon}.png?size=64` : undefined,
      title: group.name ?? (group.recipients.map(id => known.get(id)).filter(Boolean).join(", ") || "Group DM"),
      subtitle: `${group.recipients.length + 1} Members`,
      text: "",
      actions: [{ label: "Copy ID", onPress: () => phoenix.ui.copy(group.id) }],
    }));
  },
});
