const MESSAGE_LIMIT = 2000;
const NITRO_MESSAGE_LIMIT = 4000;
const SLOWMODE_BUFFER_MS = 250;

type SplitMode = "characters" | "spaces" | "newlines";

const settings = phoenix.settings.define({
  sendDelay: {
    type: "number",
    title: "Delay between parts (seconds)",
    description: "The least time between each part, from 0.5 to 10",
    default: 1,
  },
  splitMode: {
    type: "select",
    title: "Split at",
    description: "The boundary to prefer when splitting a message",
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
    description: "Allow splitting where slowmode is within the maximum below",
    default: false,
  },
  slowmodeMax: {
    type: "number",
    title: "Slowmode maximum (seconds)",
    description: "The longest slowmode to split in, from 1 to 30",
    default: 5,
  },
});

// On Desktop a paste over 4000 characters becomes a file before the box sees it. Holding this
// keeps it text, so it can be split here. It does nothing on a phone.
phoenix.ui.allowLongMessages?.();

let premium = false;
phoenix.on(phoenix.gateway.ready, (ready) => {
  premium = ready.user.premium_type === 2;
});
phoenix.discord
  .me()
  .then((user) => {
    premium ||= user?.premium_type === 2;
  })
  .catch(() => {});

const clamp = (value: number, min: number, max: number) => Math.min(max, Math.max(min, value));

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

// Each chunk is at most `limit` UTF-16 code units, which is how Discord counts.
function splitMessage(content: string, limit: number, mode: SplitMode): string[] {
  const chunks: string[] = [];
  let remaining = content;
  while (remaining.length > limit) {
    const at = findSplitIndex(remaining, limit, mode);
    chunks.push(remaining.slice(0, at));
    remaining = remaining.slice(at);
  }
  if (remaining) chunks.push(remaining);
  return chunks;
}

async function slowmodeOf(channelId: string): Promise<number> {
  const res = await phoenix.discord.get(`/channels/${channelId}`);
  if (!res.ok) return 0;
  const channel = res.json<unknown>() as { rate_limit_per_user?: unknown } | null;
  const seconds = channel?.rate_limit_per_user;
  return typeof seconds === "number" && Number.isFinite(seconds) ? seconds : 0;
}

/** Retries after a 429, up to this many times for one part. */
const RETRIES = 3;
/** The longest a 429 may make one part wait, in seconds. */
const MAX_RETRY_SECONDS = 30;

/** Sends one part, waiting out a rate limit. Returns whether Discord took it. */
async function sendPart(channelId: string, content: string): Promise<boolean> {
  for (let attempt = 0; attempt <= RETRIES; attempt++) {
    const res = await phoenix.discord.post(`/channels/${channelId}/messages`, { content });
    if (res.ok) return true;
    if (res.status !== 429) return false;
    const body = res.json<unknown>() as { retry_after?: unknown } | null;
    const wait = typeof body?.retry_after === "number" ? body.retry_after : 1;
    if (wait > MAX_RETRY_SECONDS) return false;
    await phoenix.sleep(wait * 1000);
  }
  return false;
}

/**
 * Sends `rest` after the first part, which Phoenix sends itself. Returns how many of them went.
 * Each waits `delayMs` first, which also keeps them behind Phoenix's own request.
 */
async function sendRest(channelId: string, rest: string[], delayMs: number): Promise<number> {
  let sent = 0;
  try {
    for (const content of rest) {
      await phoenix.sleep(delayMs);
      if (!(await sendPart(channelId, content))) throw new Error("Discord refused a part");
      sent++;
    }
  } catch (error) {
    phoenix.log.error(`Failed after sending ${sent + 1}/${rest.length + 1} message parts.`, error);
  }
  return sent;
}

async function finish(channelId: string, rest: string[]) {
  // Phoenix is already sending the first part, so the slowmode can only be read now. Equicord
  // skips the wait for members who can manage messages, but plugins cannot read permissions, so
  // everyone waits out the slowmode.
  const slowmode = await slowmodeOf(channelId);
  if (slowmode > 0 && (!settings.splitInSlowmode || slowmode > clamp(settings.slowmodeMax, 1, 30))) {
    phoenix.ui.toast("Sent the first part only: the channel's slowmode is too long to split. The rest is copied.");
    phoenix.ui.copy(rest.join(""));
    return;
  }
  const delayMs = Math.max(clamp(settings.sendDelay, 0.5, 10) * 1000, slowmode * 1000 + (slowmode ? SLOWMODE_BUFFER_MS : 0));
  const sent = await sendRest(channelId, rest, delayMs);
  if (sent !== rest.length) {
    // The message box is already cleared and cannot be written to, so the rest goes to the clipboard.
    phoenix.ui.copy(rest.slice(sent).join(""));
    phoenix.ui.toast(`Only ${sent + 1}/${rest.length + 1} message parts were sent, the rest is copied.`);
  }
}

// The first part goes out as the message itself, so Phoenix has nothing left to mark as failed.
// Cancelling the send and posting every part here left a failed copy of the whole text behind.
phoenix.messages.onSend((text, ctx) => {
  const limit = premium ? NITRO_MESSAGE_LIMIT : MESSAGE_LIMIT;
  if (text.length <= limit || !ctx.channelId) return;
  const [first, ...rest] = splitMessage(text, limit, settings.splitMode as SplitMode);
  finish(ctx.channelId, rest).catch((error) => phoenix.log.error("split failed", error));
  return first;
});
