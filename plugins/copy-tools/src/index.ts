async function bio(userId: string): Promise<string> {
  const res = await phoenix.discord.get(`/users/${userId}/profile?with_mutual_guilds=false`);
  const profile = res.ok ? res.json<{ user_profile?: { bio?: string }; user?: { bio?: string } }>() : null;
  return profile?.user_profile?.bio || profile?.user?.bio || "";
}

function copy(text: string, what: string) {
  if (!text) {
    phoenix.ui.toast(`No ${what}`);
    return;
  }
  phoenix.ui.copy(text);
  phoenix.ui.toast(`Copied ${what}`);
}

phoenix.ui.addMessageAction({
  label: "Copy author ID",
  visible: (ctx) => !!ctx.message?.author?.id,
  onPress: (ctx) => copy(ctx.message?.author.id ?? "", "user ID"),
});

phoenix.ui.addMessageAction({
  label: "Copy author's bio",
  visible: (ctx) => !!ctx.message?.author?.id,
  onPress: (ctx) => {
    const id = ctx.message?.author.id;
    if (id) bio(id).then((text) => copy(text, "bio"));
  },
});

phoenix.ui.addMenuAction?.({
  target: "user",
  label: "Copy user ID",
  onPress: (ctx) => copy(ctx.userId ?? ctx.id, "user ID"),
});

phoenix.ui.addMenuAction?.({
  target: "user",
  label: "Copy bio",
  onPress: (ctx) => {
    bio(ctx.userId ?? ctx.id).then((text) => copy(text, "bio"));
  },
});
