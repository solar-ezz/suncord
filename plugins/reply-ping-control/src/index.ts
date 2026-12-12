const settings = phoenix.settings.define({
  alwaysPingOnReply: {
    type: "switch",
    title: "Always ping on reply",
    description: "Always get pinged when someone replies to your messages",
    default: false,
  },
  replyPingWhitelist: {
    type: "text",
    title: "Always ping from",
    description: "Comma-separated list of user IDs to always receive reply pings from",
    default: "",
  },
  replyPingBlacklist: {
    type: "text",
    title: "Never ping from",
    description: "Comma-separated list of user IDs to never receive reply pings from",
    default: "",
  },
});

let me: Phoenix.CurrentUser | null = null;
phoenix.discord.me().then(user => { me = user; }, () => {});
phoenix.onAccountSwitch(() => { phoenix.discord.me().then(user => { me = user; }, () => {}); });

const ids = (list: string) => list.split(",").map(id => id.trim()).filter(Boolean);

phoenix.hook(phoenix.gateway.messageCreate, {
  before(message) {
    if (!me || message.author.id === me.id) return;
    const replied = message.referenced_message;
    if (!replied || replied.author.id !== me.id) return;
    const author = message.author.id;
    const ping = !ids(settings.replyPingBlacklist).includes(author) &&
      (settings.alwaysPingOnReply || ids(settings.replyPingWhitelist).includes(author));
    const mentioned = message.mentions.some(user => user.id === me?.id);
    if (!ping) {
      if (mentioned) message.mentions = message.mentions.filter(user => user.id !== me?.id);
    } else if (!mentioned) {
      message.mentions = [...message.mentions, me];
    }
  },
});
