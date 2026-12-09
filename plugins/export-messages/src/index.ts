function line(m: Phoenix.Message): string {
  const time = new Date(m.timestamp).toISOString().replace("T", " ").slice(0, 16);
  const who = m.author?.global_name || m.author?.username || "?";
  const files = (m.attachments ?? []).map((a) => ` [${a.filename}] ${a.url}`).join("");
  return `[${time}] ${who}: ${m.content ?? ""}${files}`;
}

phoenix.commands.register({
  name: "export",
  description: "Export the last N messages here (default 100, max 1000)",
  execute(args, ctx) {
    const channelId = ctx.channelId;
    if (!channelId) return;
    const n = Math.min(1000, Math.max(1, parseInt(args.trim(), 10) || 100));
    return (async () => {
      const all: Phoenix.Message[] = [];
      let before = "";
      while (all.length < n) {
        const res = await phoenix.discord.get(
          `/channels/${channelId}/messages?limit=${Math.min(100, n - all.length)}${before}`,
        );
        const page = res.ok ? res.json<Phoenix.Message[]>() : null;
        if (!Array.isArray(page) || !page.length) break;
        all.push(...page);
        before = `&before=${page[page.length - 1].id}`;
      }
      const text = all.reverse().map(line).join("\n");
      const pick = await phoenix.ui.showSheet({
        title: `Export: ${all.length} messages`,
        text,
        monospace: true,
        options: ["Copy all"],
      });
      if (pick === 0) {
        phoenix.ui.copy(text);
        phoenix.ui.toast("Copied");
      }
    })();
  },
});
