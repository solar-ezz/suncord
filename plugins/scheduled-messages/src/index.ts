interface Scheduled {
  at: number;
  channelId: string;
  content: string;
}

const KEY = "queue";
const UNITS: Record<string, number> = { s: 1e3, m: 60e3, h: 3600e3, d: 86400e3 };

const load = (): Scheduled[] => phoenix.storage.get<Scheduled[]>(KEY) ?? [];
const save = (queue: Scheduled[]) => phoenix.storage.set(KEY, queue);

let running = true;
phoenix.onUnload(() => {
  running = false;
});

phoenix.commands.register({
  name: "schedule",
  description: "Send a message later: /schedule 1h30m text",
  execute(args, ctx) {
    const m = args.trim().match(/^((?:\d+[smhd])+)\s+([\s\S]+)$/);
    if (!m || !ctx.channelId) {
      ctx.reply("Usage: /schedule 10m text  (units s m h d, combine like 1h30m)");
      return;
    }
    let ms = 0;
    for (const [, n, unit] of m[1].matchAll(/(\d+)([smhd])/g)) ms += Number(n) * UNITS[unit];
    const at = Date.now() + ms;
    const queue = load();
    queue.push({ at, channelId: ctx.channelId, content: m[2] });
    save(queue);
    ctx.reply(`Scheduled for ${new Date(at).toLocaleString()} (${queue.length} queued). /scheduled lists them.`);
  },
});

phoenix.commands.register({
  name: "scheduled",
  description: "List scheduled messages",
  execute(_args, ctx) {
    const queue = load();
    ctx.reply(
      queue.length
        ? queue.map((e, i) => `${i + 1}. ${new Date(e.at).toLocaleString()} - ${e.content.slice(0, 60)}`).join("\n")
        : "Nothing scheduled.",
    );
  },
});

phoenix.commands.register({
  name: "unschedule",
  description: "Drop a scheduled message by its number",
  execute(args, ctx) {
    const queue = load();
    const i = Number(args.trim()) - 1;
    if (!(i >= 0 && i < queue.length)) {
      ctx.reply("No such number. /scheduled lists them.");
      return;
    }
    queue.splice(i, 1);
    save(queue);
    ctx.reply("Dropped.");
  },
});

// Every 15 s send whatever is due. Anything missed while Discord was closed goes out on the next start.
(async () => {
  while (running) {
    const queue = load();
    const now = Date.now();
    const due = queue.filter((e) => e.at <= now);
    if (due.length) {
      save(queue.filter((e) => e.at > now));
      for (const e of due) {
        try {
          const res = await phoenix.discord.post(`/channels/${e.channelId}/messages`, { content: e.content });
          if (!res.ok) phoenix.log.warn(`scheduled send failed: HTTP ${res.status}`);
        } catch (err) {
          phoenix.log.warn(`scheduled send failed: ${err}`);
        }
      }
    }
    await phoenix.sleep(15000);
  }
})();
