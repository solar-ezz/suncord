const settings = phoenix.settings.define({
  mutedUserIds: {
    type: "text",
    title: "Silenced user IDs",
    description: "Comma-separated Discord user IDs to silence pings from.",
    default: "",
  },
});

function silenced(): Set<string> {
  return new Set(settings.mutedUserIds.split(/[\s,]+/).filter(id => /^\d{1,20}$/.test(id)));
}

function strip(message: Phoenix.GatewayMessage): void {
  const muted = silenced();
  if (!muted.size || !muted.has(String(message.author?.id ?? ""))) return;
  message.mention_everyone = false;
  message.mention_roles = [];
  message.mentions = [];
}

phoenix.hook(phoenix.gateway.messageCreate, { before: strip });
phoenix.hook(phoenix.gateway.messageUpdate, { before: strip });
