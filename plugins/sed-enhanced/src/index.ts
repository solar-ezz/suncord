const sedRegex = /^s(?<sep>[/|$#@!])(?<match>(?!\1)(?:(?![^\\]\1).)*.|)\1(?<replace>(?!\1)(?:(?![^\\]\1).)*.|)\1?(?<modes>[rgmisudyv]*)$/;

const settings = phoenix.settings.define({
  regexByDefault: {
    type: "switch",
    title: "Regex by default",
    description: "Inverts the `r` flag, so using the `r` flag enables non-regex mode, and omitting it uses regex mode.",
    default: false,
  },
});

interface Own {
  id: string;
  content: string;
  attachments: number;
}

const own = new Map<string, Own>();
let myId: string | null = null;
phoenix.discord.me().then(user => { myId = user?.id ?? null; }, () => {});
phoenix.onAccountSwitch(id => { myId = id; own.clear(); });

phoenix.on(phoenix.gateway.messageCreate, message => {
  // Only plain messages and replies can be edited.
  if (message.author.id === myId && (message.type === 0 || message.type === 19)) {
    own.set(message.channel_id, { id: message.id, content: message.content, attachments: message.attachments?.length ?? 0 });
  }
});
phoenix.on(phoenix.gateway.messageUpdate, message => {
  const entry = own.get(message.channel_id);
  if (entry?.id === message.id && typeof message.content === "string") entry.content = message.content;
});
phoenix.on(phoenix.gateway.messageDelete, payload => {
  if (own.get(payload.channel_id)?.id === payload.id) own.delete(payload.channel_id);
});

phoenix.messages.onSend((text, ctx) => {
  const groups = sedRegex.exec(text.trim())?.groups;
  const channelId = ctx.channelId;
  if (!groups || groups.match == null || groups.replace == null || groups.modes == null || !channelId) return;
  const target = own.get(channelId);
  if (!target) return false;
  let { match: pattern, replace } = groups;
  const flags = groups.modes.split("");
  const isRegex = flags.includes("r") !== settings.regexByDefault;
  let find: string | RegExp = pattern;
  if (isRegex) {
    try {
      find = new RegExp(pattern, flags.filter(flag => "gmisudyv".includes(flag)).join(""));
    } catch {
      return false;
    }
  } else {
    const unescape = /\\([*?+/])/g;
    pattern = pattern.replace(unescape, (_, char: string) => char);
    replace = replace.replace(unescape, (_, char: string) => char);
    find = pattern;
  }
  const replaced = flags.includes("g") ? target.content.replaceAll(find, replace) : target.content.replace(find, replace);
  const path = `/channels/${channelId}/messages/${target.id}`;
  if (!replaced.trim() && target.attachments === 0) void phoenix.discord.delete(path);
  else if (replaced !== target.content) void phoenix.discord.patch(path, { content: replaced });
  return false;
});
