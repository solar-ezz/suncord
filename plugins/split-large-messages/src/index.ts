const LIMIT = 2000;
const NITRO_LIMIT = 4000;
const SLOWMODE_BUFFER_MS = 250;

type SplitMode = "characters" | "spaces" | "newlines";

const settings = phoenix.settings.define({
  sendDelay: {
    type: "number",
    title: "Delay between parts (seconds)",
    description: "Minimum delay between each chunk in seconds, from 0.5 to 10.",
    default: 1,
  },
  splitMode: {
    type: "select",
    title: "Split at",
    description: "Prefer this boundary when splitting a message.",
    options: [
      { value: "newlines", label: "Newlines" },
      { value: "spaces", label: "Spaces" },
      { value: "characters", label: "Strict character limit" },
    ],
    default: "newlines",
  },
  splitInSlowmode: {
    type: "switch",
    title: "Split in slowmode",
    description: "Allow splitting in slowmode when its delay is within the configured maximum.",
    default: false,
  },
  slowmodeMax: {
    type: "number",
    title: "Maximum slowmode (seconds)",
    description: "Maximum slowmode duration allowed when splitting messages, from 1 to 30.",
    default: 5,
  },
});

function findSplitIndex(content: string, limit: number, mode: SplitMode): number {
  if (mode === "characters") return limit;
  const boundary = mode === "newlines" ? "\n" : " ";
  const preferred = content.lastIndexOf(boundary, limit - 1);
  if (preferred > 0) return preferred + boundary.length;
  if (mode === "newlines") {
    const space = content.lastIndexOf(" ", limit - 1);
    if (space > 0) return space + 1;
  }
  return limit;
}

// Each chunk is at most `limit` UTF-16 code units, which is how Discord counts the limit.
function splitMessage(content: string, limit: number, mode: SplitMode): string[] {
  if (limit < 1) return [];
  const chunks: string[] = [];
  let remaining = content;
  while (remaining.length > limit) {
    const index = findSplitIndex(remaining, limit, mode);
    chunks.push(remaining.slice(0, index));
    remaining = remaining.slice(index);
  }
  if (remaining) chunks.push(remaining);
  return chunks;
}

let premium = 0;
const refresh = () => phoenix.discord.me().then(user => { premium = user?.premium_type ?? 0; }, () => {});
refresh();
phoenix.onAccountSwitch(() => { refresh(); });

async function slowmode(channelId: string): Promise<number> {
  const [row] = await phoenix.stores.sql<{ rate: number | null }>(
    "SELECT json_extract(CAST(v AS TEXT), '$.rate_limit_per_user') AS rate FROM channels WHERE k LIKE ? LIMIT 1",
    `%:${channelId.padStart(20, "0")}`,
  );
  return row?.rate ?? 0;
}

async function sendChunks(channelId: string, chunks: string[], delay: number): Promise<number> {
  let sent = 0;
  try {
    for (const [index, chunk] of chunks.entries()) {
      const response = await phoenix.discord.post(`/channels/${channelId}/messages`, { content: chunk });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      sent++;
      if (index < chunks.length - 1) await phoenix.sleep(delay);
    }
  } catch (error) {
    phoenix.log.error(`Failed after sending ${sent}/${chunks.length} message parts.`, String(error));
  }
  return sent;
}

phoenix.messages.onSend((text, ctx) => {
  const limit = premium === 2 ? NITRO_LIMIT : LIMIT;
  const channelId = ctx.channelId;
  if (text.length <= limit || !channelId) return;
  const mode = settings.splitMode as SplitMode;
  const chunks = splitMessage(text, limit, mode);
  void (async () => {
    const wait = await slowmode(channelId).catch(() => 0);
    if (wait > 0 && (!settings.splitInSlowmode || wait > Math.min(30, Math.max(1, settings.slowmodeMax)))) {
      phoenix.ui.toast("Cannot split this message because of the channel's slowmode.");
      return;
    }
    const configured = Math.min(10, Math.max(0.5, settings.sendDelay)) * 1000;
    const delay = wait > 0 ? Math.max(configured, wait * 1000 + SLOWMODE_BUFFER_MS) : configured;
    const sent = await sendChunks(channelId, chunks, delay);
    if (sent !== chunks.length) {
      const unsent = chunks.slice(sent).join("");
      phoenix.ui.copy(unsent);
      phoenix.ui.toast(`Only ${sent}/${chunks.length} message parts were sent. The rest was copied to the clipboard.`);
    }
  })();
  return false;
});
