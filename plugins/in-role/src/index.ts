import { guildInChannel, snowflake } from "./store";

interface Role {
  id: string;
  name: string;
}

async function show(guild: string, role: string) {
  if (!snowflake.test(guild) || !snowflake.test(role)) return;
  const roles = await phoenix.stores.sql<Role>(
    `SELECT CAST(json_extract(r.value, '$.id') AS TEXT) AS id, json_extract(r.value, '$.name') AS name
     FROM guilds AS g, json_each(CAST(g.v AS TEXT), '$.roles') AS r
     WHERE g.k = ? AND r.type = 'object' AND CAST(json_extract(r.value, '$.id') AS TEXT) = ?`,
    guild.padStart(20, "0"), role,
  );
  if (!roles.length) {
    phoenix.ui.toast("That role is unavailable in this server.");
    return;
  }
  const members = await phoenix.stores.sql<{ id: string; name: string | null }>(
    `SELECT ltrim(substr(m.k, 22), '0') AS id,
       coalesce(json_extract(CAST(m.v AS TEXT), '$.nick'),
         json_extract(CAST(u.v AS TEXT), '$.global_name'),
         json_extract(CAST(u.v AS TEXT), '$.username')) AS name
     FROM members AS m LEFT JOIN users AS u ON u.k = substr(m.k, 22)
     WHERE m.k LIKE ? AND (? = ? OR EXISTS (
       SELECT 1 FROM json_each(CAST(m.v AS TEXT), '$.roles') AS r WHERE CAST(r.value AS TEXT) = ?
     ))
     ORDER BY name COLLATE NOCASE, id LIMIT 501`,
    `${guild.padStart(20, "0")}:%`, role, guild, role,
  );
  const shown = members.slice(0, 500);
  phoenix.ui.openPage({
    title: `Members with ${roles[0].name}`,
    sections: [
      { type: "text", text: members.length > 500 ? "Showing the first 500 cached members." : `${shown.length} cached members` },
      ...(shown.length ? [{ type: "text" as const, text: shown.map(member => member.name ?? member.id).join("\n") }] : []),
    ],
  });
}

async function view(role: string, channel?: string | null, guild?: string) {
  try {
    const id = guild ?? await guildInChannel(channel);
    if (id) await show(id, role);
    else phoenix.ui.toast("Open a server channel to view its roles.");
  } catch {
    phoenix.ui.toast("Could not read the cached role members.");
  }
}

phoenix.commands.register({
  name: "inrole",
  description: "View cached members assigned to a role",
  options: [{ name: "role", description: "Server role", type: "role", required: true }],
  execute(_, { options, channelId }) {
    if (typeof options?.role === "string") return view(options.role, channelId);
  },
});

phoenix.ui.addMenuAction?.({
  target: "role",
  label: "View Members in Role",
  onPress: ({ id, guildId, channelId }) => void view(id, channelId, guildId),
});

function mentionedRoles(content: string) {
  return [...new Set([...content.matchAll(/<@&(\d{1,20})>/g)].map(match => match[1]))];
}

phoenix.ui.addMessageAction({
  label: "View Members in Mentioned Roles",
  visible: ({ message }) => Boolean(message && mentionedRoles(message.content).length),
  onPress: async ({ channelId, message }) => {
    if (!message) return;
    const roles = mentionedRoles(message.content);
    if (roles.length === 1) return view(roles[0], channelId ?? message.channel_id);
    if (!roles.length) return;
    const choice = await phoenix.ui.choose({ title: "Choose a Mentioned Role", options: roles });
    if (choice != null && roles[choice]) await view(roles[choice], channelId ?? message.channel_id);
  },
});
