interface Preset {
  text: string;
  emoji?: string;
  clearAfter: string;
}

const STORE = "presets";
const clearChoices = [
  { name: "Never", value: "never" },
  { name: "30 minutes", value: "30m" },
  { name: "1 hour", value: "1h" },
  { name: "4 hours", value: "4h" },
  { name: "Today", value: "today" },
];

function presets(): Record<string, Preset> {
  return phoenix.storage.get<Record<string, Preset>>(STORE) ?? {};
}

function expiry(clearAfter: string): string | null {
  const minutes: Record<string, number> = { "30m": 30, "1h": 60, "4h": 240 };
  if (clearAfter === "today") {
    const now = new Date();
    return new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1).toISOString();
  }
  return minutes[clearAfter] ? new Date(Date.now() + minutes[clearAfter] * 60000).toISOString() : null;
}

async function apply(preset: Preset | null): Promise<boolean> {
  const response = await phoenix.discord.patch("/users/@me/settings", {
    custom_status: preset
      ? { text: preset.text.trim(), expires_at: expiry(preset.clearAfter), emoji_id: null, emoji_name: preset.emoji ?? null }
      : null,
  });
  return response.ok;
}

phoenix.commands.register({
  name: "statuspreset",
  description: "Save custom statuses and switch between them",
  subcommands: [
    {
      name: "save",
      description: "Save a custom status preset, named by its text",
      options: [
        { name: "text", description: "Status text", type: "text", required: true },
        { name: "emoji", description: "A unicode emoji to show with it", type: "text" },
        { name: "clear", description: "When to clear it after using the preset", type: "text", choices: clearChoices },
      ],
    },
    { name: "use", description: "Set a saved preset as your status", options: [{ name: "text", description: "Preset text", type: "text", required: true }] },
    { name: "delete", description: "Delete a saved preset", options: [{ name: "text", description: "Preset text", type: "text", required: true }] },
    { name: "list", description: "List saved presets" },
    { name: "clear", description: "Clear your custom status" },
  ],
  async execute(_args, ctx) {
    const action = ctx.subcommand?.[0];
    const text = typeof ctx.options?.text === "string" ? ctx.options.text.trim() : "";
    const all = presets();
    if (action === "save") {
      if (!text) return void ctx.reply("A preset needs some text.");
      const emoji = typeof ctx.options?.emoji === "string" && ctx.options.emoji.trim() ? ctx.options.emoji.trim() : undefined;
      const clearAfter = typeof ctx.options?.clear === "string" ? ctx.options.clear : "never";
      phoenix.storage.set(STORE, { ...all, [text]: { text, emoji, clearAfter } });
      ctx.reply(`Saved the preset "${text}".`);
    } else if (action === "use") {
      const preset = all[text];
      if (!preset) return void ctx.reply(`There is no preset called "${text}".`);
      ctx.reply((await apply(preset)) ? `Status set to "${text}".` : "Could not set the status.");
    } else if (action === "delete") {
      if (!all[text]) return void ctx.reply(`There is no preset called "${text}".`);
      const { [text]: _removed, ...rest } = all;
      phoenix.storage.set(STORE, rest);
      ctx.reply(`Deleted the preset "${text}".`);
    } else if (action === "list") {
      const names = Object.values(all).map(preset => `${preset.emoji ? `${preset.emoji} ` : ""}${preset.text}`);
      ctx.reply(names.length ? names.join("\n") : "No presets saved yet.");
    } else if (action === "clear") {
      ctx.reply((await apply(null)) ? "Custom status cleared." : "Could not clear the status.");
    }
  },
});
