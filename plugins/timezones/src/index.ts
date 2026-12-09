// Offsets are kept in minutes from UTC, keyed by user id.
const KEY = "zones";
const load = (): Record<string, number> => phoenix.storage.get<Record<string, number>>(KEY) ?? {};

function parseOffset(s: string): number | null {
  const m = s.match(/^(?:utc|gmt)?\s*([+-])(\d{1,2})(?::?(\d{2}))?$/i);
  if (!m) return null;
  const mins = (Number(m[2]) * 60 + Number(m[3] ?? 0)) * (m[1] === "-" ? -1 : 1);
  return Math.abs(mins) <= 14 * 60 ? mins : null;
}

function fmtOffset(mins: number): string {
  const abs = Math.abs(mins);
  const rest = abs % 60 ? `:${String(abs % 60).padStart(2, "0")}` : "";
  return `UTC${mins < 0 ? "-" : "+"}${Math.floor(abs / 60)}${rest}`;
}

function localTime(mins: number, now = Date.now()): string {
  const d = new Date(now + mins * 60e3);
  return `${String(d.getUTCHours()).padStart(2, "0")}:${String(d.getUTCMinutes()).padStart(2, "0")}`;
}

phoenix.ui.addProfileSection({
  title: "Local time",
  render(ctx) {
    const off = ctx.userId ? load()[ctx.userId] : undefined;
    return off === undefined ? null : `${localTime(off)} (${fmtOffset(off)})`;
  },
});

phoenix.commands.register({
  name: "tz",
  description: "/tz set @user +1, /tz @user, /tz clear @user, /tz list",
  execute(args, ctx) {
    const zones = load();
    const id = args.match(/\d{15,21}/)?.[0];
    const words = args.trim().split(/\s+/);
    if (words[0] === "list") {
      const rows = Object.entries(zones).map(([u, o]) => `<@${u}>: ${localTime(o)} (${fmtOffset(o)})`);
      ctx.reply(rows.length ? rows.join("\n") : "No timezones saved.");
      return;
    }
    if (words[0] === "set" && id) {
      const off = parseOffset(words[words.length - 1]);
      if (off === null) {
        ctx.reply("Offset like +1, -5, +5:30");
        return;
      }
      zones[id] = off;
      phoenix.storage.set(KEY, zones);
      ctx.reply(`Saved ${fmtOffset(off)}: their time is ${localTime(off)}`);
      return;
    }
    if (words[0] === "clear" && id) {
      delete zones[id];
      phoenix.storage.set(KEY, zones);
      ctx.reply("Cleared.");
      return;
    }
    if (id) {
      const off = zones[id];
      ctx.reply(
        off === undefined ? "No timezone saved for them. /tz set @user +1" : `Their time: ${localTime(off)} (${fmtOffset(off)})`,
      );
      return;
    }
    ctx.reply("Usage: /tz set @user +1, /tz @user, /tz clear @user, /tz list");
  },
});
