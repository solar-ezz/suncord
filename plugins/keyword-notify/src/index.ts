interface Entry {
  regex: string;
  ignoreCase: boolean;
  listType: "whitelist" | "blacklist";
  listIds: string[];
}

const settings = phoenix.settings.define({
  ignoreBots: { type: "switch", title: "Ignore bots", description: "Ignore messages from bots", default: true },
});

const STORE = "entries";
const entries = (): Entry[] => phoenix.storage.get<Entry[]>(STORE) ?? [];
const save = (list: Entry[]) => phoenix.storage.set(STORE, list);

let me: Phoenix.CurrentUser | null = null;
phoenix.discord.me().then(user => { me = user; }, () => {});
phoenix.onAccountSwitch(() => { phoenix.discord.me().then(user => { me = user; }, () => {}); });

function matches(text: string | undefined, regex: string, ignoreCase: boolean): boolean {
  if (!text) return false;
  try {
    return new RegExp(regex, ignoreCase ? "i" : "").test(text);
  } catch {
    return false;
  }
}

function hit(message: Phoenix.GatewayMessage): boolean {
  for (const entry of entries()) {
    if (!entry.regex) continue;
    const whitelist = entry.listType === "whitelist";
    const listed = entry.listIds.some(id => id.trim() === message.channel_id || id.trim() === message.author.id || (!!message.guild_id && id.trim() === message.guild_id));
    if (whitelist !== listed) continue;
    if (settings.ignoreBots && message.author.bot && (!whitelist || !entry.listIds.includes(message.author.id))) continue;
    if (matches(message.content, entry.regex, entry.ignoreCase)) return true;
    for (const embed of message.embeds ?? []) {
      if (matches(embed.description, entry.regex, entry.ignoreCase) || matches(embed.title, entry.regex, entry.ignoreCase)) return true;
      for (const field of embed.fields ?? []) {
        if (matches(field.value, entry.regex, entry.ignoreCase) || matches(field.name, entry.regex, entry.ignoreCase)) return true;
      }
    }
  }
  return false;
}

phoenix.hook(phoenix.gateway.messageCreate, {
  before(message) {
    if (!me || message.author.id === me.id || message.mentions.some(user => user.id === me?.id)) return;
    if (hit(message)) message.mentions = [...message.mentions, me];
  },
});

const index = { name: "number", description: "Entry number from /keywordnotify list", type: "integer", required: true } as const;

phoenix.commands.register({
  name: "keywordnotify",
  description: "Manage keyword notifications",
  subcommands: [
    {
      name: "add",
      description: "Add a keyword or regex",
      options: [
        { name: "regex", description: "Keyword or regular expression, like example|other", type: "text", required: true },
        { name: "ignorecase", description: "Ignore letter case", type: "boolean" },
      ],
    },
    { name: "remove", description: "Remove an entry", options: [index] },
    {
      name: "mode",
      description: "Make an entry's ID list a whitelist or a blacklist",
      options: [index, { name: "type", description: "List type", type: "text", required: true, choices: [{ name: "Whitelist", value: "whitelist" }, { name: "Blacklist", value: "blacklist" }] }],
    },
    { name: "addid", description: "Add a user, channel or server ID to an entry's list", options: [index, { name: "id", description: "User, channel or server ID", type: "text", required: true }] },
    { name: "removeid", description: "Remove an ID from an entry's list", options: [index, { name: "id", description: "ID to remove", type: "text", required: true }] },
    { name: "list", description: "Show your entries" },
  ],
  execute(_args, ctx) {
    const action = ctx.subcommand?.[0];
    const list = entries();
    const entry = list[Number(ctx.options?.number) - 1];
    const text = (name: string) => (typeof ctx.options?.[name] === "string" ? (ctx.options[name] as string).trim() : "");
    if (action === "add") {
      const regex = text("regex");
      try {
        new RegExp(regex);
      } catch {
        return void ctx.reply("That is not a valid regular expression.");
      }
      save([...list, { regex, ignoreCase: ctx.options?.ignorecase === true, listType: "blacklist", listIds: [] }]);
      return void ctx.reply(`Added entry ${list.length + 1}.`);
    }
    if (action === "list") {
      return void ctx.reply(
        list.length
          ? list.map((item, i) => `${i + 1}. /${item.regex}/${item.ignoreCase ? "i" : ""} ${item.listType} [${item.listIds.join(", ")}]`).join("\n")
          : "No keyword entries yet.",
      );
    }
    if (!entry) return void ctx.reply("There is no entry with that number.");
    if (action === "remove") save(list.filter(item => item !== entry));
    else if (action === "mode") entry.listType = text("type") === "whitelist" ? "whitelist" : "blacklist";
    else if (action === "addid" && /^\d{1,20}$/.test(text("id"))) entry.listIds = [...new Set([...entry.listIds, text("id")])];
    else if (action === "removeid") entry.listIds = entry.listIds.filter(id => id !== text("id"));
    else return void ctx.reply("That ID is not valid.");
    if (action !== "remove") save(list);
    ctx.reply("Done.");
  },
});
