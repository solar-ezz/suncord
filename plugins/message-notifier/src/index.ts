const settings = phoenix.settings.define({
  users: {
    type: "text",
    title: "User IDs",
    description: "Comma separated list of user ids to get message toasts for",
    default: "",
  },
});

phoenix.on(phoenix.gateway.messageCreate, message => {
  // Type 0 is a plain message, 19 a reply; system messages don't count.
  if (message.type !== 0 && message.type !== 19) return;
  const ids = settings.users.split(",").map(id => id.trim()).filter(Boolean);
  if (!ids.includes(message.author.id)) return;
  phoenix.ui.toast(`${message.author.global_name ?? message.author.username} sent a message`);
});
