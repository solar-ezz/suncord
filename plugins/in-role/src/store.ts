export const snowflake = /^\d{1,20}$/;

export async function guildInChannel(channel?: string | null): Promise<string | undefined> {
  if (!channel || !snowflake.test(channel)) return;
  const [row] = await phoenix.stores.sql<{ k: string }>(
    "SELECT k FROM channels WHERE k LIKE ? LIMIT 1",
    `%:${channel.padStart(20, "0")}`,
  );
  const guild = row?.k.split(":")[0].replace(/^0+/, "");
  if (guild && snowflake.test(guild)) return guild;
}
