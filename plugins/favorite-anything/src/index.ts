const URL_RE = /^https?:\/\//i;
const IMAGE_RE = /^image\//i;
const VIDEO_RE = /^video\//i;
const VIDEO_EXT_RE = /\.(mp4|webm|mov|m4v|gifv|mkv|avi)(\?|$)/i;

const FORMAT_IMAGE = 1;
const FORMAT_VIDEO = 2;

const SETTINGS_PATH = "/users/@me/settings-proto/2";

interface Media {
  url: string;
  kind: "image" | "video";
  name: string;
  width?: number | null;
  height?: number | null;
}

interface Field {
  num: number;
  wt: number;
  tagStart: number;
  dataStart: number;
  end: number;
}

interface FavoriteGif {
  format: number;
  src: string;
  width: number;
  height: number;
  order: number;
}

interface Entry {
  key: string;
  raw: Uint8Array;
  gif: FavoriteGif | null;
}

interface Parsed {
  topFields: Uint8Array[];
  entries: Entry[];
  otherSubFields: Uint8Array[];
  maxOrder: number;
}

interface Capture {
  time: string;
  path: string;
  body: string;
}

function safe(label: string, fn: () => void) {
  try {
    fn();
  } catch (err) {
    phoenix.log.error(`[favorite-anything] ${label}:`, err);
  }
}

const B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

function base64ToBytes(input: string) {
  const s = (input || "").replace(/[\s=]/g, "");
  const out = new Uint8Array(Math.floor((s.length * 3) / 4));
  let n = 0;
  let acc = 0;
  let bits = 0;
  for (let i = 0; i < s.length; i++) {
    const idx = B64.indexOf(s[i]);
    if (idx < 0) continue;
    acc = acc * 64 + idx;
    bits += 6;
    if (bits >= 8) {
      out[n++] = Math.floor(acc / Math.pow(2, bits - 8)) & 0xff;
      bits -= 8;
      acc = acc % Math.pow(2, bits);
    }
  }
  return out.subarray(0, n);
}

function bytesToBase64(bytes: Uint8Array) {
  let out = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const b0 = bytes[i];
    const b1 = i + 1 < bytes.length ? bytes[i + 1] : undefined;
    const b2 = i + 2 < bytes.length ? bytes[i + 2] : undefined;
    out += B64[b0 >> 2];
    out += B64[((b0 & 3) << 4) | (b1 === undefined ? 0 : b1 >> 4)];
    out += b1 === undefined ? "=" : B64[((b1 & 15) << 2) | (b2 === undefined ? 0 : b2 >> 6)];
    out += b2 === undefined ? "=" : B64[b2 & 63];
  }
  return out;
}

function utf8Encode(str: string) {
  const out: number[] = [];
  for (let i = 0; i < str.length; i++) {
    let c = str.charCodeAt(i);
    if (c >= 0xd800 && c <= 0xdbff && i + 1 < str.length) {
      const c2 = str.charCodeAt(i + 1);
      if (c2 >= 0xdc00 && c2 <= 0xdfff) {
        c = (c - 0xd800) * 0x400 + (c2 - 0xdc00) + 0x10000;
        i++;
      }
    }
    if (c < 0x80) out.push(c);
    else if (c < 0x800) out.push(0xc0 | (c >> 6), 0x80 | (c & 63));
    else if (c < 0x10000) out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
    else out.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 63), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
  }
  return new Uint8Array(out);
}

function utf8Decode(bytes: Uint8Array) {
  let out = "";
  let i = 0;
  while (i < bytes.length) {
    const b = bytes[i];
    let c: number;
    if (b < 0x80) {
      c = b;
      i += 1;
    } else if (b < 0xe0) {
      c = ((b & 31) << 6) | (bytes[i + 1] & 63);
      i += 2;
    } else if (b < 0xf0) {
      c = ((b & 15) << 12) | ((bytes[i + 1] & 63) << 6) | (bytes[i + 2] & 63);
      i += 3;
    } else {
      c = ((b & 7) << 18) | ((bytes[i + 1] & 63) << 12) | ((bytes[i + 2] & 63) << 6) | (bytes[i + 3] & 63);
      i += 4;
    }
    if (c >= 0x10000) {
      c -= 0x10000;
      out += String.fromCharCode(0xd800 + (c >> 10), 0xdc00 + (c & 0x3ff));
    } else {
      out += String.fromCharCode(c);
    }
  }
  return out;
}

function pushVarint(arr: number[], value: number) {
  let v = value;
  do {
    let b = v % 128;
    v = Math.floor(v / 128);
    if (v > 0) b |= 0x80;
    arr.push(b);
  } while (v > 0);
}

function readVarint(bytes: Uint8Array, pos: number): [number, number] {
  let acc = 0;
  let shift = 0;
  let p = pos;
  for (;;) {
    const b = bytes[p++];
    acc += (b & 0x7f) * Math.pow(2, shift);
    if ((b & 0x80) === 0) break;
    shift += 7;
    if (shift > 63) throw new Error("varint too long");
  }
  return [acc, p];
}

function parseFields(bytes: Uint8Array) {
  const fields: Field[] = [];
  let i = 0;
  while (i < bytes.length) {
    const tagStart = i;
    let tag: number;
    [tag, i] = readVarint(bytes, i);
    const num = Math.floor(tag / 8);
    const wt = tag % 8;
    let dataStart = i;
    if (wt === 0) {
      [, i] = readVarint(bytes, i);
    } else if (wt === 1) {
      i += 8;
    } else if (wt === 2) {
      let len: number;
      [len, i] = readVarint(bytes, i);
      dataStart = i;
      i += len;
    } else if (wt === 5) {
      i += 4;
    } else {
      throw new Error("unsupported wiretype " + wt);
    }
    if (i > bytes.length) throw new Error("truncated field");
    fields.push({ num, wt, tagStart, dataStart, end: i });
  }
  return fields;
}

function appendVarintField(arr: number[], num: number, value: number) {
  pushVarint(arr, num * 8 + 0);
  pushVarint(arr, value);
}

function appendBytesField(arr: number[], num: number, payload: ArrayLike<number>) {
  pushVarint(arr, num * 8 + 2);
  pushVarint(arr, payload.length);
  for (let k = 0; k < payload.length; k++) arr.push(payload[k]);
}

function appendStringField(arr: number[], num: number, str: string) {
  appendBytesField(arr, num, utf8Encode(str));
}

function readFavoriteGif(bytes: Uint8Array) {
  const gif: FavoriteGif = { format: 0, src: "", width: 0, height: 0, order: 0 };
  let i = 0;
  while (i < bytes.length) {
    let tag: number;
    [tag, i] = readVarint(bytes, i);
    const num = Math.floor(tag / 8);
    const wt = tag % 8;
    if (wt === 0) {
      let v: number;
      [v, i] = readVarint(bytes, i);
      if (num === 1) gif.format = v;
      else if (num === 3) gif.width = v;
      else if (num === 4) gif.height = v;
      else if (num === 5) gif.order = v;
    } else if (wt === 2) {
      let len: number;
      [len, i] = readVarint(bytes, i);
      if (num === 2 && gif.src === "") gif.src = utf8Decode(bytes.subarray(i, i + len));
      i += len;
    } else if (wt === 1) i += 8;
    else if (wt === 5) i += 4;
    else throw new Error("unsupported wiretype " + wt);
  }
  return gif;
}

function parseSettings(raw: Uint8Array) {
  const parsed: Parsed = { topFields: [], entries: [], otherSubFields: [], maxOrder: 0 };
  let fields: Field[];
  try {
    fields = parseFields(raw);
  } catch (err) {
    phoenix.log.error("[favorite-anything] settings proto unreadable", err);
    return parsed;
  }
  for (const f of fields) {
    if (f.num === 2 && f.wt === 2) {
      try {
        const inner = raw.subarray(f.dataStart, f.end);
        for (const sf of parseFields(inner)) {
          if (sf.num === 1 && sf.wt === 2) {
            const entryInner = inner.subarray(sf.dataStart, sf.end);
            const entry: Entry = { key: "", raw: entryInner, gif: null };
            try {
              for (const ef of parseFields(entryInner)) {
                if (ef.num === 1 && ef.wt === 2) entry.key = utf8Decode(entryInner.subarray(ef.dataStart, ef.end));
                else if (ef.num === 2 && ef.wt === 2) entry.gif = readFavoriteGif(entryInner.subarray(ef.dataStart, ef.end));
              }
            } catch (err) {
              phoenix.log.error("[favorite-anything] map entry parse failed", err);
            }
            parsed.entries.push(entry);
            if (entry.gif && entry.gif.order > parsed.maxOrder) parsed.maxOrder = entry.gif.order;
          } else {
            parsed.otherSubFields.push(inner.subarray(sf.tagStart, sf.end));
          }
        }
      } catch (err) {
        phoenix.log.error("[favorite-anything] favorite_gifs parse failed", err);
      }
    } else {
      parsed.topFields.push(raw.subarray(f.tagStart, f.end));
    }
  }
  return parsed;
}

function rebuildSettings(parsed: Parsed, addEntry: { key: string; gif: Uint8Array } | null, removeKey: string | null) {
  const favArr: number[] = [];
  for (const e of parsed.entries) {
    if (removeKey && e.key === removeKey) continue;
    appendBytesField(favArr, 1, e.raw);
  }
  if (addEntry) {
    const entryArr: number[] = [];
    appendStringField(entryArr, 1, addEntry.key);
    appendBytesField(entryArr, 2, addEntry.gif);
    appendBytesField(favArr, 1, entryArr);
  }
  for (const raw of parsed.otherSubFields) {
    for (let k = 0; k < raw.length; k++) favArr.push(raw[k]);
  }

  const out: number[] = [];
  for (const raw of parsed.topFields) {
    for (let k = 0; k < raw.length; k++) out.push(raw[k]);
  }
  appendBytesField(out, 2, favArr);
  return new Uint8Array(out);
}

function buildFavoriteGif(format: number, src: string, width: number, height: number, order: number) {
  const arr: number[] = [];
  appendVarintField(arr, 1, format);
  appendStringField(arr, 2, src);
  if (width) appendVarintField(arr, 3, width);
  if (height) appendVarintField(arr, 4, height);
  appendVarintField(arr, 5, order);
  return new Uint8Array(arr);
}

async function toggleFavoriteMedia(media: Media) {
  try {
    const res = await phoenix.discord.get(SETTINGS_PATH);
    if (!res.ok) throw new Error(`GET settings-proto failed (${res.status}): ${res.text()}`);
    const body = res.json<{ settings: string }>();
    const raw = base64ToBytes(body.settings);
    const parsed = parseSettings(raw);
    const existing = parsed.entries.find((e) => e.key === media.url);

    let out: Phoenix.FetchResponse;
    if (existing) {
      const rebuilt = rebuildSettings(parsed, null, media.url);
      out = await phoenix.discord.patch(SETTINGS_PATH, { settings: bytesToBase64(rebuilt) });
      if (!out.ok) throw new Error(`unfavorite PATCH failed (${out.status}): ${out.text()}`);
      phoenix.ui.toast("Removed from GIF favorites");
    } else {
      const order = parsed.maxOrder + 1;
      const format = media.kind === "video" ? FORMAT_VIDEO : FORMAT_IMAGE;
      const gif = buildFavoriteGif(format, media.url, media.width || 0, media.height || 0, order);
      const rebuilt = rebuildSettings(parsed, { key: media.url, gif }, null);
      out = await phoenix.discord.patch(SETTINGS_PATH, { settings: bytesToBase64(rebuilt) });
      if (!out.ok) throw new Error(`favorite PATCH failed (${out.status}): ${out.text()}`);
      phoenix.ui.toast("Added to GIF favorites");
    }
    const resp = out.json<{ out_of_date?: boolean } | null>();
    if (resp && resp.out_of_date) phoenix.log.warn("[favorite-anything] server reports out_of_date; refetching next time");
  } catch (err) {
    phoenix.log.error("[favorite-anything] favorites sync failed", err);
    phoenix.ui.toast("Favorites sync failed, see plugin log");
  }
}

function mediaOf(message: Phoenix.Message | undefined) {
  if (!message) return [];
  const out: Media[] = [];
  for (const a of message.attachments ?? []) {
    const kind = a.content_type && IMAGE_RE.test(a.content_type)
      ? "image"
      : a.content_type && VIDEO_RE.test(a.content_type)
        ? "video"
        : VIDEO_EXT_RE.test(a.url)
          ? "video"
          : null;
    if (kind) out.push({ url: a.proxy_url || a.url, kind, name: a.filename || "attachment", width: a.width, height: a.height });
  }
  for (const e of message.embeds ?? []) {
    if (e.video && e.video.url) {
      out.push({ url: e.video.proxy_url || e.video.url, kind: "video", name: e.title || "embedded video", width: e.video.width, height: e.video.height });
    } else if (e.image && e.image.url) {
      out.push({ url: e.image.proxy_url || e.image.url, kind: "image", name: e.title || "embedded image", width: e.image.width, height: e.image.height });
    }
  }
  const seen = new Set<string>();
  return out.filter((m) => m.url && URL_RE.test(m.url) && !seen.has(m.url) && seen.add(m.url));
}

safe("message action", () => {
  phoenix.ui.addMessageAction({
    label: "Favorite / unfavorite media",
    priority: 10,
    visible: (ctx) => mediaOf(ctx.message).length > 0,
    onPress: (ctx) => {
      const media = mediaOf(ctx.message);
      if (!media.length) return;
      if (media.length === 1) {
        toggleFavoriteMedia(media[0]);
        return;
      }
      phoenix.ui
        .choose({
          title: "Favorite which?",
          options: media.map((m) => `${m.kind === "video" ? "[video] " : ""}${m.name}`),
        })
        .then((i) => {
          if (i >= 0) toggleFavoriteMedia(media[i]);
        });
    },
  });
});

let captureRemover: Phoenix.Remover | null = null;

function armCapture() {
  if (captureRemover) return;
  captureRemover = phoenix.discord.onRequest({ method: "PATCH", pathIncludes: "settings-proto" }, (req) => {
    try {
      const caps = phoenix.storage.get<Capture[]>("captures") ?? [];
      caps.unshift({ time: new Date().toISOString(), path: req.path, body: req.body });
      phoenix.storage.set("captures", caps.slice(0, 5));
      phoenix.log.info("[favorite-anything] captured", req.path, `${req.body.length} bytes`);
    } catch (err) {
      phoenix.log.error("[favorite-anything] capture failed", err);
    }
  });
}

function disarmCapture() {
  if (!captureRemover) return;
  captureRemover();
  captureRemover = null;
}

safe("settings", () => {
  const settings = phoenix.settings.define({
    capture: {
      type: "switch",
      title: "Log favorites requests (debug)",
      description: "Captures what Discord sends to /users/@me/settings-proto when you favorite a GIF natively. For debugging the favorites writer.",
      default: false,
      onChange(value) {
        if (value) armCapture();
        else disarmCapture();
      },
    },
    view: {
      type: "button",
      title: "View last capture",
      onPress() {
        const caps = phoenix.storage.get<Capture[]>("captures") ?? [];
        phoenix.ui.showSheet({
          title: "Captured requests",
          text: caps.length
            ? JSON.stringify(caps, null, 2)
            : "Nothing captured yet. Toggle the switch above, then favorite a GIF in the GIF picker.",
          monospace: true,
        });
      },
    },
    clear: {
      type: "button",
      title: "Clear captures",
      onPress() {
        phoenix.storage.set("captures", []);
        phoenix.ui.toast("Cleared");
      },
    },
  });

  if (settings.capture) armCapture();
});
