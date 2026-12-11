interface ChannelRow {
  k: string;
  recipients: string | null;
}

async function candidates(channel: string): Promise<string[]> {
  const [row] = await phoenix.stores.sql<ChannelRow>(
    "SELECT k, json_extract(CAST(v AS TEXT), '$.recipients') AS recipients FROM channels WHERE k LIKE ? LIMIT 1",
    `%:${channel.padStart(20, "0")}`,
  );
  if (!row) return [];
  const guild = row.k.split(":")[0];
  if (/^\d{20}$/.test(guild) && !/^0+$/.test(guild)) {
    const members = await phoenix.stores.sql<{ id: string }>(
      "SELECT substr(k, 22) AS id FROM members WHERE k LIKE ? ORDER BY random() LIMIT 128",
      `${guild}:%`,
    );
    return members.map(member => member.id.replace(/^0+/, "")).filter(id => /^\d{1,20}$/.test(id));
  }
  const recipients: unknown = JSON.parse(row.recipients ?? "[]");
  if (!Array.isArray(recipients)) return [];
  return recipients.flatMap((recipient: unknown) => {
    const id = typeof recipient === "object" && recipient && "id" in recipient ? recipient.id : recipient;
    return typeof id === "string" && /^\d{1,20}$/.test(id) ? [id] : [];
  });
}

phoenix.discord.onRequest({ method: "POST", pathPrefix: "/channels/", pathSuffix: "/messages" }, async request => {
  const channel = /^\/channels\/(\d{1,20})\/messages$/.exec(request.path.split("?")[0])?.[1];
  const message = request.json<{ content?: string }>();
  if (!channel || typeof message?.content !== "string" || !/@someone\b/.test(message.content)) return;
  try {
    const members = await candidates(channel);
    if (members.length) {
      return { body: {
        ...message,
        content: message.content.replace(/@someone\b/g, () => `<@${members[Math.floor(Math.random() * members.length)]}>`),
      } };
    }
  } catch {
    phoenix.ui.toast("Could not look up a random member.");
  }
});
