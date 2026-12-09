interface Reminder {
  at: number;
  who: string;
  text: string;
  link: string;
}

const KEY = "reminders";
const CHOICES: [string, number][] = [
  ["In 30 minutes", 30 * 60e3],
  ["In 1 hour", 3600e3],
  ["In 3 hours", 3 * 3600e3],
  ["Tomorrow", 24 * 3600e3],
];

const load = (): Reminder[] => phoenix.storage.get<Reminder[]>(KEY) ?? [];
const save = (list: Reminder[]) => phoenix.storage.set(KEY, list);

function add(ctx: Phoenix.MessageContext, ms: number) {
  const m = ctx.message as (Phoenix.Message & { guild_id?: string }) | undefined;
  const list = load();
  list.push({
    at: Date.now() + ms,
    who: m?.author?.global_name || m?.author?.username || "",
    text: (m?.content || "(attachment)").slice(0, 200),
    link: `https://discord.com/channels/${m?.guild_id ?? "@me"}/${ctx.channelId}/${ctx.messageId}`,
  });
  save(list);
  phoenix.ui.toast("Reminder set");
}

phoenix.ui.addMessageAction({
  label: "Remind me",
  visible: (ctx) => !!ctx.message,
  // Desktop shows these as a submenu; phones use onPress.
  children: CHOICES.map(([label, ms]) => ({ label, onPress: (ctx: Phoenix.MessageContext) => add(ctx, ms) })),
  onPress(ctx) {
    phoenix.ui.choose({ title: "Remind me", options: CHOICES.map(([label]) => label) }).then((i) => {
      if (i >= 0) add(ctx, CHOICES[i][1]);
    });
  },
});

phoenix.commands.register({
  name: "reminders",
  description: "List your message reminders",
  execute(_args, ctx) {
    const list = load();
    ctx.reply(
      list.length
        ? list.map((r, i) => `${i + 1}. ${new Date(r.at).toLocaleString()} - ${r.who}: ${r.text.slice(0, 60)}`).join("\n")
        : "No reminders.",
    );
  },
});

let running = true;
phoenix.onUnload(() => {
  running = false;
});

(async () => {
  while (running) {
    const list = load();
    const now = Date.now();
    const due = list.filter((r) => r.at <= now);
    if (due.length) {
      save(list.filter((r) => r.at > now));
      for (const r of due) {
        phoenix.ui.notify({
          title: r.who ? `Reminder: ${r.who}` : "Reminder",
          body: r.text,
          durationMs: 0,
          onPress: () => {
            phoenix.ui.copy(r.link);
            phoenix.ui.toast("Message link copied");
          },
        });
      }
    }
    await phoenix.sleep(20000);
  }
})();
