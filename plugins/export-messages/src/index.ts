const settings = phoenix.settings.define({
  exportContacts: {
    type: "switch",
    title: "Export contacts",
    description: "Adds /exportcontacts, which copies a list of your friends, blocked users and requests to the clipboard (applies when the plugin is reloaded).",
    default: false,
  },
});

function format(message: Phoenix.Message): string {
  const author = message.author;
  let out = `[${new Date(message.timestamp).toLocaleString()}] ${author.username}`;
  if (author.discriminator !== "0") out += `#${author.discriminator}`;
  out += `: ${message.content}`;
  if (message.attachments?.length) {
    out += "\n  Attachments:";
    for (const file of message.attachments) out += `\n    - ${file.filename} (${file.url})`;
  }
  if (message.embeds?.length) {
    out += "\n  Embeds:";
    for (const embed of message.embeds) {
      if (embed.title) out += `\n    Title: ${embed.title}`;
      if (embed.description) out += `\n    Description: ${embed.description}`;
      if (embed.url) out += `\n    URL: ${embed.url}`;
    }
  }
  return out;
}

phoenix.ui.addMessageAction({
  label: "Export Message",
  visible: ctx => !!ctx.message,
  onPress(ctx) {
    if (!ctx.message) return;
    phoenix.ui.copy(format(ctx.message));
    phoenix.ui.toast("Message copied to the clipboard as text.");
  },
});

interface Relationship {
  type: number;
  user: { username: string; discriminator: string };
}

const name = (entry: Relationship) => (entry.user.discriminator === "0" ? entry.user.username : `${entry.user.username}#${entry.user.discriminator}`);

if (settings.exportContacts) {
  phoenix.commands.register({
    name: "exportcontacts",
    description: "Copy your friends, blocked users and requests to the clipboard",
    async execute(_args, ctx) {
      const response = await phoenix.discord.get("/users/@me/relationships");
      const list = response.ok ? response.json<Relationship[]>() : null;
      if (!Array.isArray(list)) {
        ctx.reply("Could not load your contacts.");
        return;
      }
      const section = (title: string, type: number) => `${title}:\n${list.filter(entry => entry.type === type).map(name).join("\n")}`;
      phoenix.ui.copy([
        section("Friends", 1),
        section("Blocked", 2),
        section("Incoming requests", 3),
        section("Outgoing requests", 4),
      ].join("\n\n"));
      ctx.reply("Your contacts were copied to the clipboard.");
    },
  });
}
