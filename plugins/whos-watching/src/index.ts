interface StreamEvent {
  stream_key?: string;
  viewer_ids?: string[];
}

const settings = phoenix.settings.define({
  alerts: { type: "switch", title: "Alert when viewers join or leave", default: true },
});

const sigs = ["streamCreate", "streamUpdate", "STREAM_CREATE", "STREAM_UPDATE"]
  .map((n) => phoenix.gateway[n] as Phoenix.Sig<StreamEvent> | undefined)
  .filter((s): s is Phoenix.Sig<StreamEvent> => !!s);
const deleteSig = (phoenix.gateway.streamDelete ?? phoenix.gateway.STREAM_DELETE) as
  | Phoenix.Sig<StreamEvent>
  | undefined;

let viewers: string[] = [];
let myId: string | null = null;
const names = new Map<string, string>();
phoenix.discord
  .me()
  .then((u) => {
    myId = u?.id ?? null;
  })
  .catch(() => {});

async function nameOf(id: string): Promise<string> {
  const known = names.get(id);
  if (known) return known;
  const res = await phoenix.discord.get(`/users/${id}`);
  const user = res.ok ? res.json<Phoenix.User>() : null;
  const name = user?.global_name || user?.username || id;
  names.set(id, name);
  return name;
}

// Stream keys end with the streamer's id: "guild:<g>:<c>:<user>" or "call:<c>:<user>".
const isMine = (key?: string) => !!myId && typeof key === "string" && key.endsWith(`:${myId}`);

for (const sig of sigs) {
  phoenix.on(sig, async (p) => {
    if (!isMine(p?.stream_key) || !Array.isArray(p.viewer_ids)) return;
    const next = p.viewer_ids.filter((id) => id !== myId);
    if (settings.alerts) {
      for (const id of next.filter((v) => !viewers.includes(v))) {
        phoenix.ui.notify({ title: "Watching your stream", body: await nameOf(id) });
      }
      for (const id of viewers.filter((v) => !next.includes(v))) {
        phoenix.ui.notify({ title: "Stopped watching", body: await nameOf(id), durationMs: 3000 });
      }
    }
    viewers = next;
  });
}
if (deleteSig) {
  phoenix.on(deleteSig, (p) => {
    if (isMine(p?.stream_key)) viewers = [];
  });
}
if (!sigs.length) phoenix.log.warn("STREAM_CREATE/UPDATE are not in this Phoenix build; whos-watching stays idle");

phoenix.commands.register({
  name: "watching",
  description: "Who is watching your stream",
  execute(_args, ctx) {
    if (!sigs.length) {
      ctx.reply("This Phoenix build doesn't report stream viewers to plugins.");
      return;
    }
    if (!viewers.length) {
      ctx.reply("Nobody is watching, or you aren't streaming.");
      return;
    }
    return Promise.all(viewers.map(nameOf)).then((list) => ctx.reply(`Watching (${list.length}): ${list.join(", ")}`));
  },
});
