interface Profile {
  theme_colors?: number[] | null;
}

interface ProfileResponse {
  user_profile?: Profile;
  guild_member_profile?: Profile;
}

async function findGuild(channelId?: string | null) {
  const channel = channelId ?? (await phoenix.stores.sql<{ id: string }>(
    "SELECT json_extract(CAST(v AS TEXT), '$.channel_id') AS id FROM meta WHERE k = ?",
    "selected",
  ))[0]?.id;
  if (!channel || !/^\d+$/.test(channel)) return;
  const rows = await phoenix.stores.sql<{ k: string }>(
    "SELECT k FROM channels WHERE k LIKE ? LIMIT 1",
    `%:${channel.padStart(20, "0")}`,
  );
  const guild = rows[0]?.k.split(":")[0].replace(/^0+/, "");
  return guild || undefined;
}

function formattedColors(profile?: Profile) {
  const colors = profile?.theme_colors;
  if (!Array.isArray(colors) || colors.length < 2) return;
  const [primary, secondary] = colors;
  const valid = (color: number) => Number.isInteger(color) && color >= 0 && color <= 0xffffff;
  if (!valid(primary) || !valid(secondary)) return;
  const hex = (color: number) => color.toString(16).padStart(6, "0");
  return `Primary-color #${hex(primary)}, Secondary-Color #${hex(secondary)}`;
}

async function colorChoices(userId: string, guildId?: string) {
  if (!/^\d+$/.test(userId)) return [];
  const guild = guildId && /^\d+$/.test(guildId) ? `&guild_id=${guildId}` : "";
  const response = await phoenix.discord.get(
    `/users/${userId}/profile?with_mutual_guilds=false&with_mutual_friends=false${guild}`,
  );
  if (!response.ok) throw new Error(`Profile lookup failed (${response.status})`);
  const profile = response.json<ProfileResponse>();
  const personalColors = formattedColors(profile.user_profile);
  const serverColors = formattedColors(profile.guild_member_profile);
  const choices: { label: string; colors: string }[] = [];
  if (personalColors) choices.push({ label: "Copy Personal Profile Colors", colors: personalColors });
  if (serverColors) choices.push({ label: "Copy Server Profile Colors", colors: serverColors });
  return choices;
}

function copy(colors: string) {
  phoenix.ui.copy(colors);
  phoenix.ui.toast("Profile colors copied.");
}

phoenix.ui.addMenuAction?.({
  target: "user",
  label: "Copy Profile Colors",
  async onPress({ id, guildId, channelId }) {
    try {
      const choices = await colorChoices(id, guildId ?? await findGuild(channelId));
      if (choices.length === 0) {
        phoenix.ui.toast("No profile colors found.");
        return;
      }
      const index = choices.length === 1 ? 0 : await phoenix.ui.choose({
        title: "Copy Profile Colors",
        options: choices.map(choice => choice.label),
      });
      const choice = choices[index];
      if (choice) copy(choice.colors);
    } catch {
      phoenix.ui.toast("Could not load profile colors.");
    }
  },
});

phoenix.ui.addProfileTab({
  title: "Profile Colors",
  async render({ userId, channelId }) {
    if (!userId) return [{ type: "text", text: "No profile colors found." }];
    try {
      const choices = await colorChoices(userId, await findGuild(channelId));
      if (!choices.length) return [{ type: "text", text: "No profile colors found." }];
      return choices.map(({ label, colors }) => ({
        type: "button",
        label,
        onPress: () => copy(colors),
      }));
    } catch {
      return [{ type: "text", text: "Could not load profile colors." }];
    }
  },
});
