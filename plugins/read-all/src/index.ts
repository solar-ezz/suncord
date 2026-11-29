// Like Vencord's ReadAllNotificationsButton: a button under Home in the server
// list that marks every server as read at once.
//
// It goes through the client's own commands, the ones its "Mark As Read" on a
// server runs, so the plugin sends no request of its own.

/** Servers with an unread channel, from the client's read states. */
async function unreadServers(): Promise<string[]> {
  const unread = await phoenix.discord.command<unknown>("list_unread_channels");
  const servers = new Set<string>();
  if (Array.isArray(unread)) {
    for (const entry of unread) {
      if (typeof entry !== "object" || entry === null) continue;
      const guildId = (entry as Record<string, unknown>).guild_id;
      // Direct messages have no server and stay unread, as on Vencord.
      if (typeof guildId === "string") servers.add(guildId);
    }
  }
  return [...servers];
}

async function readAll(): Promise<void> {
  const guildIds = await unreadServers();
  if (guildIds.length === 0) return;
  await phoenix.discord.command("ack_guilds", { guild_ids: guildIds });
}

const button = phoenix.ui.addServerListButton?.({
  label: "Read All",
  onPress() {
    readAll().catch((err) => phoenix.log.warn(`read-all: ${err}`));
  },
});

if (!button) phoenix.log.info("read-all: this Sunbird can't add buttons to the server list");
