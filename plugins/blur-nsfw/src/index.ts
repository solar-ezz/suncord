// @description Blurs images, videos and GIFs in NSFW channels until clicked.
// @version 0.1.8
// @author toxin.zero - user ID: 328064462412316676
// @permissions gateway discord
"use strict";
(() => {
  const { gateway } = phoenix;

  /** @typedef {Record<string, unknown>} JsonRecord */

  const settings = phoenix.settings.define({
    blurImages: {
      type: "switch",
      title: "Blur images",
      description: "Conceal image attachments in NSFW channels until revealed",
      default: true,
    },
    blurVideos: {
      type: "switch",
      title: "Blur videos",
      description: "Conceal video attachments in NSFW channels until revealed",
      default: true,
    },
    blurGifs: {
      type: "switch",
      title: "Blur GIFs",
      description: "Conceal GIF files and GIF embeds in NSFW channels until revealed",
      default: true,
    },
    includeEmbedImages: {
      type: "switch",
      title: "Include embedded images",
      description: "Also conceal image and thumbnail embeds in NSFW channels",
      default: true,
    },
    includeEmbedVideos: {
      type: "switch",
      title: "Include embedded videos",
      description: "Also conceal video embeds and their thumbnails in NSFW channels",
      default: true,
    },
    ignoreOwnMessages: {
      type: "switch",
      title: "Ignore your own messages",
      description: "Do not conceal media sent by your own account",
      default: false,
    },
  });

  const SNOWFLAKE = /^\d+$/;
  const IS_SPOILER = 1 << 3;
  // Matches .gif / .gifv paths or filenames (even with query params/fragments) and common GIF hosts
  const GIF_RE =
    /(?:^|[/?#._-])gif(?:v)?(?:$|[?#&/])|(?:^|\.)gif(?:$|[?#])|(?:tenor|giphy|klipy)\.com\//i;
  const IMAGE_EXT = /\.(png|jpe?g|webp|avif)(?:$|[?#])/i;
  const VIDEO_EXT = /\.(mp4|mov|webm|mkv|m4v|avi)(?:$|[?#])/i;

  /** @type {Set<string>} */
  const nsfwChannels = new Set();
  /** @type {string | null} */
  let selfId = null;

  /**
   * @param {unknown} v
   * @returns {v is JsonRecord}
   */
  const isObj = (v) => typeof v === "object" && v !== null;

  /**
   * @param {unknown} v
   * @returns {string | null}
   */
  const asString = (v) => (typeof v === "string" ? v : null);

  /**
   * @param {unknown} v
   * @returns {((...args: unknown[]) => unknown) | null}
   */
  const asFn = (v) =>
    typeof v === "function"
      ? /** @type {(...args: unknown[]) => unknown} */ (v)
      : null;

  /**
   * @param {unknown} id
   * @returns {string | null}
   */
  const plain = (id) => {
    if (typeof id !== "string" && typeof id !== "number" && typeof id !== "bigint") return null;
    const text = String(id).split(":").pop() ?? "";
    return SNOWFLAKE.test(text) ? BigInt(text).toString() : null;
  };

  /**
   * Collects candidate string fields from a media/attachment/embed object.
   * @param {JsonRecord} obj
   * @returns {string[]}
   */
  const collectMediaStrings = (obj) => {
    /** @type {string[]} */
    const out = [];
    for (const key of ["content_type", "type", "url", "proxy_url", "filename", "title"]) {
      const s = asString(obj[key]);
      if (s !== null) out.push(s);
    }
    for (const nestedKey of ["image", "video", "thumbnail"]) {
      const nested = isObj(obj[nestedKey]) ? obj[nestedKey] : null;
      if (!nested) continue;
      for (const subKey of ["url", "proxy_url"]) {
        const s = asString(nested[subKey]);
        if (s !== null) out.push(s);
      }
    }
    return out;
  };

  /**
   * @param {unknown} obj
   * @returns {boolean}
   */
  const isGif = (obj) => {
    if (!isObj(obj)) return false;
    const contentType = asString(obj.content_type)?.toLowerCase();
    if (contentType === "image/gif") return true;
    const typeField = asString(obj.type)?.toLowerCase();
    if (typeField === "gifv" || typeField === "gif") return true;

    for (const candidate of collectMediaStrings(obj)) {
      if (GIF_RE.test(candidate)) return true;
    }
    return false;
  };

  /**
   * @param {"image" | "video"} kind
   * @param {unknown} att
   * @returns {boolean}
   */
  const hasKind = (kind, att) => {
    if (!isObj(att)) return false;
    // Do not classify GIFs as static images here so blurGifs controls them independently
    if (kind === "image" && isGif(att)) return false;

    const contentType = asString(att.content_type)?.toLowerCase() ?? "";
    if (contentType.startsWith(`${kind}/`)) return true;

    const raw = att.url ?? att.proxy_url ?? att.filename;
    const target = asString(raw) ?? "";
    return (kind === "image" ? IMAGE_EXT : VIDEO_EXT).test(target);
  };

  /**
   * @param {unknown} ch
   * @returns {void}
   */
  const recordChannel = (ch) => {
    if (!isObj(ch)) return;
    const id = plain(ch.id);
    if (!id) return;
    if (ch.nsfw === true) nsfwChannels.add(id);
    else if (ch.nsfw === false) nsfwChannels.delete(id);
  };

  /**
   * Marks an embed or nested media object as a spoiler.
   * @param {unknown} obj
   * @returns {boolean}
   */
  const markSpoiler = (obj) => {
    if (!isObj(obj)) return false;
    let changed = false;
    if (obj.spoiler !== true) {
      obj.spoiler = true;
      changed = true;
    }
    return changed;
  };

  /**
   * Marks an attachment as a spoiler via both flags (1 << 3) and spoiler property.
   * @param {JsonRecord} att
   * @returns {boolean}
   */
  const markAttachmentSpoiler = (att) => {
    let changed = false;
    const flags = typeof att.flags === "number" && Number.isFinite(att.flags) ? att.flags : 0;
    if ((flags & IS_SPOILER) === 0) {
      att.flags = flags | IS_SPOILER;
      changed = true;
    }
    if (att.spoiler !== true) {
      att.spoiler = true;
      changed = true;
    }
    return changed;
  };

  /**
   * @returns {boolean}
   */
  const anyEnabled = () =>
    Boolean(
      settings.blurImages ||
        settings.blurVideos ||
        settings.blurGifs ||
        settings.includeEmbedImages ||
        settings.includeEmbedVideos
    );

  /**
   * @returns {Promise<void>}
   */
  const loadCache = async () => {
    if (!phoenix.stores?.sql) return;
    /** @type {unknown} */
    const rows = await phoenix.stores.sql(
      "SELECT k, json_extract(CAST(v AS TEXT), '$.nsfw') AS nsfw FROM channels"
    );
    if (!Array.isArray(rows)) return;
    for (const row of rows) {
      if (!isObj(row)) continue;
      const id = plain(row.k);
      if (id && (row.nsfw === 1 || row.nsfw === true || row.nsfw === "true")) {
        nsfwChannels.add(id);
      }
    }
  };

  /**
   * @param {unknown} msg
   * @param {string} channelId
   * @param {boolean} skipOwnAuthor
   * @param {{ blurImages: boolean, blurVideos: boolean, blurGifs: boolean, includeEmbedImages: boolean, includeEmbedVideos: boolean }} active
   * @returns {boolean}
   */
  const applyForChannel = (msg, channelId, skipOwnAuthor, active) => {
    if (!isObj(msg)) return false;
    const authorId = isObj(msg.author) ? plain(msg.author.id) : null;
    if (skipOwnAuthor && selfId && authorId === selfId) return false;

    let changed = false;

    if ((active.blurImages || active.blurVideos || active.blurGifs) && Array.isArray(msg.attachments)) {
      for (const att of msg.attachments) {
        if (!isObj(att)) continue;
        const gif = isGif(att);
        const match = gif
          ? active.blurGifs
          : (active.blurImages && hasKind("image", att)) ||
            (active.blurVideos && hasKind("video", att));
        if (match && markAttachmentSpoiler(att)) changed = true;
      }
    }

    if (
      (active.blurGifs || active.includeEmbedImages || active.includeEmbedVideos) &&
      Array.isArray(msg.embeds)
    ) {
      for (const embed of msg.embeds) {
        if (!isObj(embed)) continue;
        const gif = isGif(embed);
        const vidObj = isObj(embed.video) ? embed.video : null;
        const imgObj = isObj(embed.image) ? embed.image : null;
        const thumbObj = isObj(embed.thumbnail) ? embed.thumbnail : null;
        const embedUrl = asString(embed.url) ?? "";

        const isVid =
          !gif &&
          active.includeEmbedVideos &&
          (embed.type === "video" ||
            Boolean(asString(vidObj?.url) || asString(vidObj?.proxy_url)) ||
            VIDEO_EXT.test(embedUrl));
        const isImg =
          !gif &&
          active.includeEmbedImages &&
          Boolean(
            asString(imgObj?.url) ||
              asString(imgObj?.proxy_url) ||
              asString(thumbObj?.url) ||
              asString(thumbObj?.proxy_url)
          );

        if ((gif && active.blurGifs) || isVid || isImg) {
          if (markSpoiler(embed)) changed = true;
          if (markSpoiler(embed.video)) changed = true;
          if (markSpoiler(embed.image)) changed = true;
          if (markSpoiler(embed.thumbnail)) changed = true;
        }
      }
    }

    if (Array.isArray(msg.message_snapshots)) {
      for (const snap of msg.message_snapshots) {
        if (isObj(snap) && applyForChannel(snap.message, channelId, skipOwnAuthor, active)) {
          changed = true;
        }
      }
    }

    return changed;
  };

  /**
   * @param {unknown} msg
   * @returns {boolean}
   */
  const applyMediaSpoiler = (msg) => {
    if (!isObj(msg) || !anyEnabled()) return false;
    const channelId = plain(msg.channel_id);
    if (!channelId || !nsfwChannels.has(channelId)) return false;

    const active = {
      blurImages: Boolean(settings.blurImages),
      blurVideos: Boolean(settings.blurVideos),
      blurGifs: Boolean(settings.blurGifs),
      includeEmbedImages: Boolean(settings.includeEmbedImages),
      includeEmbedVideos: Boolean(settings.includeEmbedVideos),
    };
    const skipOwn = Boolean(settings.ignoreOwnMessages);

    let changed = applyForChannel(msg, channelId, skipOwn, active);
    if (isObj(msg.referenced_message)) {
      const refChannelId = plain(msg.referenced_message.channel_id) ?? channelId;
      if (
        nsfwChannels.has(refChannelId) &&
        applyForChannel(msg.referenced_message, refChannelId, skipOwn, active)
      ) {
        changed = true;
      }
    }
    return changed;
  };

  phoenix.discord
    ?.me?.()
    .then((/** @type {unknown} */ me) => {
      if (isObj(me)) selfId = plain(me.id) ?? selfId;
    })
    .catch(() => {});

  loadCache().catch((/** @type {unknown} */ err) => {
    phoenix.log?.warn?.(`[blur-nsfw-images] reading channel cache: ${String(err)}`);
  });

  if (gateway?.ready) {
    phoenix.on(gateway.ready, (/** @type {unknown} */ payload) => {
      if (!isObj(payload)) return;
      if (isObj(payload.user)) selfId = plain(payload.user.id) ?? selfId;
      if (Array.isArray(payload.guilds)) {
        for (const guild of payload.guilds) {
          if (isObj(guild) && Array.isArray(guild.channels)) {
            for (const ch of guild.channels) recordChannel(ch);
          }
        }
      }
      if (Array.isArray(payload.private_channels)) {
        for (const ch of payload.private_channels) recordChannel(ch);
      }
    });
  }

  if (gateway?.guildCreate) {
    phoenix.on(gateway.guildCreate, (/** @type {unknown} */ guild) => {
      if (isObj(guild) && Array.isArray(guild.channels)) {
        for (const ch of guild.channels) recordChannel(ch);
      }
    });
  }

  for (const ev of ["channelCreate", "channelUpdate"]) {
    const eventName = gateway?.[ev];
    if (eventName) {
      phoenix.on(eventName, (/** @type {unknown} */ ch) => recordChannel(ch));
    }
  }

  if (gateway?.channelDelete) {
    phoenix.on(gateway.channelDelete, (/** @type {unknown} */ ch) => {
      const id = isObj(ch) ? plain(ch.id) : null;
      if (id) nsfwChannels.delete(id);
    });
  }

  for (const ev of [gateway?.messageCreate, gateway?.messageUpdate].filter(Boolean)) {
    phoenix.hook(ev, {
      before(/** @type {unknown} */ msg) {
        applyMediaSpoiler(msg);
      },
    });
  }

  /**
   * @param {unknown} res
   * @returns {{ body: unknown } | undefined}
   */
  const transformMessagesResponse = (res) => {
    if (!isObj(res) || !anyEnabled()) return undefined;
    const status = typeof res.status === "number" ? res.status : 0;
    const jsonFn = asFn(res.json);
    if (status < 200 || status >= 300 || !jsonFn) return undefined;
    /** @type {unknown} */
    const data = jsonFn();
    if (!data) return undefined;

    /** @type {Array<unknown>} */
    let list;
    if (Array.isArray(data)) {
      list = data;
    } else if (isObj(data) && ("items" in data || "messages" in data)) {
      const itemsList = Array.isArray(data.items)
        ? data.items.map((/** @type {unknown} */ entry) => (isObj(entry) ? entry.message : undefined))
        : [];
      const messagesList = Array.isArray(data.messages) ? data.messages.flat() : [];
      list = [...itemsList, ...messagesList];
    } else {
      list = [data];
    }

    let changed = false;
    for (const msg of list) {
      if (applyMediaSpoiler(msg)) changed = true;
    }
    return changed ? { body: data } : undefined;
  };

  /** @type {Array<["GET" | "POST", string, string]>} */
  const endpoints = [
    ["GET", "/channels/", "/messages"],
    ["POST", "/channels/", "/messages"],
    ["GET", "/channels/", "/pins"],
    ["GET", "/channels/", "/messages/search"],
    ["GET", "/guilds/", "/messages/search"],
  ];

  for (const [method, pathPrefix, pathSuffix] of endpoints) {
    phoenix.discord?.onResponse?.({ method, pathPrefix, pathSuffix }, transformMessagesResponse);
  }

  phoenix.discord?.onResponse?.(
    { method: "PATCH", pathPrefix: "/channels/", pathIncludes: "/messages/" },
    transformMessagesResponse
  );
})();
