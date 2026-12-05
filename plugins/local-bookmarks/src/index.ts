export {};

interface Bookmark {
  id: string;
  channelId: string;
  channelName?: string;
  guildId: string;
  authorId: string;
  authorName: string;
  content: string;
  savedAt: number;
  timestamp?: string;
  tag: string;
  note: string;
}

const STORAGE_KEY = "bookmarks";
const MAX_PREVIEW_CHARS = 240;
const MAX_PAGE_ITEMS = 25;
const BADGE_COLOR = 0xfff0b232;

const settings = phoenix.settings.define({
  openBookmarks: {
    type: "button",
    title: "Open saved bookmarks",
    description: "Browse, search, and jump to your locally saved messages",
    onPress: () => {
      void openBookmarksPage();
    },
  },
  searchQuery: {
    type: "text",
    title: "Search / filter",
    description: "Filter bookmarks by message text, author, note, or #tag",
    default: "",
  },
  quickTags: {
    type: "text",
    title: "Quick tags",
    description: "Comma-separated tags shown when tagging a bookmark",
    default: "todo, reference, idea, important",
  },
  defaultTag: {
    type: "text",
    title: "Default tag",
    description: "Optional tag applied automatically to newly bookmarked messages",
    default: "",
  },
  showBadge: {
    type: "switch",
    title: "Show bookmark badge",
    description: "Marks bookmarked messages under their content",
    default: true,
    onChange: () => {
      accessory.update?.();
    },
  },
  clearAll: {
    type: "button",
    title: "Clear all bookmarks",
    description: "Delete every locally saved bookmark",
    onPress: () => {
      void confirmClearAll();
    },
  },
});

let bookmarkCache: Bookmark[] | null = null;
let bookmarkIndex = new Map<string, Bookmark>();

function rebuildIndex(bookmarks: Bookmark[]): void {
  bookmarkIndex = new Map(bookmarks.map((b) => [b.id, b]));
}

function loadBookmarks(): Bookmark[] {
  if (bookmarkCache !== null) return bookmarkCache;
  const raw = phoenix.storage.get<unknown>(STORAGE_KEY);
  const parsed = Array.isArray(raw)
    ? raw.filter((item): item is Bookmark => {
        return (
          typeof item === "object" &&
          item !== null &&
          typeof (item as Bookmark).id === "string" &&
          typeof (item as Bookmark).channelId === "string"
        );
      })
    : [];
  bookmarkCache = parsed;
  rebuildIndex(parsed);
  return parsed;
}

function saveBookmarks(bookmarks: Bookmark[]): void {
  phoenix.storage.set(STORAGE_KEY, bookmarks);
  bookmarkCache = bookmarks;
  rebuildIndex(bookmarks);
}

function findBookmark(id: string): Bookmark | undefined {
  return bookmarkIndex.get(id);
}

function parseQuickTags(): string[] {
  const tags = settings.quickTags
    .split(",")
    .map((t) => t.trim().replace(/^#/, ""))
    .filter(Boolean);
  return [...new Set(tags)];
}

function formatDate(ms: number): string {
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function truncate(text: string, max: number): string {
  const clean = text.replace(/\s+/g, " ").trim();
  if (clean.length <= max) return clean;
  return `${clean.slice(0, max - 1)}…`;
}

function jumpUrl(b: Bookmark, scheme: "discord" | "https"): string {
  const path = `${b.guildId || "@me"}/${b.channelId}/${b.id}`;
  return scheme === "discord"
    ? `discord://-/channels/${path}`
    : `https://discord.com/channels/${path}`;
}

async function jumpToBookmark(b: Bookmark): Promise<void> {
  let target = b;
  if (!target.guildId) {
    const resolved = await resolveChannelMeta(target.channelId);
    if (!resolved.guildId) {
      phoenix.ui.toast("Channel is not cached yet; open the channel first");
      return;
    }
    const next = loadBookmarks().map((item) =>
      item.id === target.id
        ? { ...item, guildId: resolved.guildId, channelName: resolved.channelName ?? item.channelName }
        : item
    );
    try {
      saveBookmarks(next);
    } catch (err) {
      phoenix.log.warn(`failed to persist resolved channel metadata: ${String(err)}`);
    }
    target = { ...target, guildId: resolved.guildId, channelName: resolved.channelName ?? target.channelName };
  }
  if (phoenix.ui.openUrl) {
    try {
      phoenix.ui.openUrl(jumpUrl(target, "discord"));
      return;
    } catch {
      // Fall back to copying the web URL when deep-link opening is unavailable.
    }
  }
  phoenix.ui.copy(jumpUrl(target, "https"));
  phoenix.ui.toast("Message link copied");
}

function summarizeMessage(ctx: Phoenix.MessageContext): string {
  const msg = ctx.message;
  if (!msg) return "(message content unavailable)";
  const content = msg.content.trim();
  if (content) return content;
  if (msg.attachments && msg.attachments.length > 0) {
    return `[${msg.attachments.length} attachment${msg.attachments.length > 1 ? "s" : ""}]`;
  }
  if (msg.embeds && msg.embeds.length > 0) {
    return `[${msg.embeds.length} embed${msg.embeds.length > 1 ? "s" : ""}]`;
  }
  return "(empty message)";
}

function authorDisplayName(ctx: Phoenix.MessageContext): string {
  const author = ctx.message?.author;
  if (!author) return "Unknown user";
  return author.global_name || author.username || "Unknown user";
}

async function resolveChannelMeta(
  channelId: string,
  fallbackGuildId?: string
): Promise<{ guildId: string; channelName?: string }> {
  if (!channelId) return { guildId: fallbackGuildId ?? "@me" };
  try {
    const padded = channelId.padStart(20, "0");
    const rows = await phoenix.stores.sql<{ k: string; name: string | null }>(
      "SELECT k, json_extract(CAST(v AS TEXT), '$.name') AS name FROM channels WHERE k LIKE ? LIMIT 1",
      `%:${padded}`
    );
    const row = rows[0];
    if (row) {
      const rawGuild = (row.k.split(":")[0] ?? "").replace(/^0+/, "");
      const guildId = rawGuild && rawGuild !== "0" ? rawGuild : "@me";
      const channelName = typeof row.name === "string" && row.name ? row.name : undefined;
      return { guildId, channelName };
    }
  } catch {
    // Fall back when the channel is not yet in Phoenix's SQLite cache.
  }
  return { guildId: fallbackGuildId ?? "" };
}

async function upsertBookmarkFromContext(ctx: Phoenix.MessageContext): Promise<Bookmark> {
  const channelId = ctx.channelId ?? ctx.message?.channel_id ?? "";
  const ref = ctx.message?.message_reference;
  const fallbackGuildId = ref && ref.type !== 1 ? ref.guild_id : undefined;
  const { guildId, channelName } = await resolveChannelMeta(channelId, fallbackGuildId);
  const entry: Bookmark = {
    id: ctx.messageId,
    channelId,
    channelName,
    guildId,
    authorId: ctx.message?.author.id ?? "",
    authorName: authorDisplayName(ctx),
    content: summarizeMessage(ctx),
    savedAt: Date.now(),
    timestamp: ctx.message?.timestamp,
    tag: settings.defaultTag.trim().replace(/^#/, ""),
    note: "",
  };
  const next = [entry, ...loadBookmarks().filter((b) => b.id !== entry.id)];
  saveBookmarks(next);
  accessory.update?.(entry.id);
  return entry;
}

function removeBookmark(id: string): boolean {
  const current = loadBookmarks();
  const next = current.filter((b) => b.id !== id);
  if (next.length === current.length) return false;
  saveBookmarks(next);
  accessory.update?.(id);
  return true;
}

function updateBookmark(id: string, patch: Partial<Pick<Bookmark, "tag" | "note">>): boolean {
  const current = loadBookmarks();
  let updated = false;
  const next = current.map((b) => {
    if (b.id !== id) return b;
    updated = true;
    return { ...b, ...patch };
  });
  if (updated) {
    try {
      saveBookmarks(next);
    } catch (err) {
      phoenix.log.warn(`failed to persist resolved channel metadata: ${String(err)}`);
    }
    accessory.update?.(id);
  }
  return updated;
}

async function pickTagForBookmark(id: string): Promise<boolean> {
  const tags = parseQuickTags();
  const options = [...tags.map((t) => `#${t}`), "No tag"];
  const picked = await phoenix.ui.choose({
    title: "Select tag",
    options,
  });
  if (picked < 0) return false;
  const tag = picked < tags.length ? tags[picked] : "";
  updateBookmark(id, { tag });
  phoenix.ui.toast(tag ? `Tagged #${tag}` : "Tag cleared");
  return true;
}

async function handleBookmarkToggle(ctx: Phoenix.MessageContext): Promise<void> {
  const existing = findBookmark(ctx.messageId);
  if (existing) {
    removeBookmark(existing.id);
    phoenix.ui.toast("Bookmark removed");
    return;
  }
  const saved = await upsertBookmarkFromContext(ctx);
  const suffix = saved.tag ? ` (#${saved.tag})` : "";
  phoenix.ui.notify({
    title: `Message bookmarked${suffix}`,
    body: truncate(saved.content, 90),
    icon: "res://ic_mana_bookmark",
    accent: BADGE_COLOR,
    onPress: () => {
      void openBookmarksPage();
    },
  });
}

function matchesQuery(b: Bookmark, query: string): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  if (q.startsWith("#")) {
    const wantedTag = q.slice(1);
    return b.tag.toLowerCase().includes(wantedTag);
  }
  return (
    b.content.toLowerCase().includes(q) ||
    b.authorName.toLowerCase().includes(q) ||
    (b.channelName?.toLowerCase().includes(q) ?? false) ||
    b.tag.toLowerCase().includes(q) ||
    b.note.toLowerCase().includes(q) ||
    b.channelId.includes(q)
  );
}

function formatMarkdownExport(bookmarks: Bookmark[]): string {
  return bookmarks
    .map((b) => {
      const tagPart = b.tag ? ` [#${b.tag}]` : "";
      const notePart = b.note ? `\n  Note: ${b.note}` : "";
      return `- **${b.authorName}** (${formatDate(b.savedAt)})${tagPart}: ${b.content}\n  ${jumpUrl(b, "https")}${notePart}`;
    })
    .join("\n\n");
}

let activePage: Phoenix.PageHandle | null = null;

async function openBookmarksPage(queryOverride?: string, page = 0): Promise<void> {
  activePage?.close();
  activePage = null;

  const all = loadBookmarks();
  const query = (queryOverride ?? settings.searchQuery).trim();
  const filtered = all.filter((b) => matchesQuery(b, query));
  const totalPages = Math.max(1, Math.ceil(filtered.length / MAX_PAGE_ITEMS));
  const currentPage = Math.min(Math.max(0, page), totalPages - 1);
  const start = currentPage * MAX_PAGE_ITEMS;
  const shown = filtered.slice(start, start + MAX_PAGE_ITEMS);

  const sections: Phoenix.PageSection[] = [];

  if (all.length === 0) {
    sections.push({
      type: "text",
      title: "No bookmarks yet",
      text: "Long-press or right-click any message and choose Bookmark to save it locally.",
    });
    activePage = phoenix.ui.openPage({ title: "Local Bookmarks", sections });
    return;
  }

  const filterNote = query ? ` matching "${query}"` : "";
  const pageNote = totalPages > 1 ? ` (page ${currentPage + 1} of ${totalPages})` : "";
  sections.push({
    type: "text",
    title: `${filtered.length} of ${all.length} bookmark${all.length === 1 ? "" : "s"}${filterNote}${pageNote}`,
    text: "Use the Search / filter setting or /bookmarks <query> to narrow results.",
  });

  const topButtons: Phoenix.PageButton[] = [
    {
      label: "Copy as Markdown",
      onPress: () => {
        phoenix.ui.copy(formatMarkdownExport(filtered));
        phoenix.ui.toast(`Copied ${filtered.length} bookmark${filtered.length === 1 ? "" : "s"}`);
      },
    },
  ];

  const tags = [...new Set(all.map((b) => b.tag).filter(Boolean))];
  if (tags.length > 0) {
    topButtons.push({
      label: "Filter by tag",
      onPress: () => {
        void (async () => {
          const picked = await phoenix.ui.choose({
            title: "Filter by tag",
            options: ["All bookmarks", ...tags.map((t) => `#${t}`)],
          });
          if (picked === 0) {
            await openBookmarksPage("");
          } else if (picked > 0) {
            await openBookmarksPage(`#${tags[picked - 1]}`);
          }
        })();
      },
    });
  }

  sections.push({ type: "buttons", buttons: topButtons });

  if (shown.length === 0) {
    sections.push({
      type: "text",
      title: "No matches",
      text: `No saved bookmarks matched "${query}".`,
    });
  }

  for (const b of shown) {
    const tagPrefix = b.tag ? `[#${b.tag}] ` : "";
    const channelPart = b.channelName ? ` · #${b.channelName}` : "";
    const noteLine = b.note ? `\nNote: ${b.note}` : "";
    sections.push({
      type: "text",
      title: `${tagPrefix}${b.authorName}${channelPart} · ${formatDate(b.savedAt)}`,
      text: `${truncate(b.content, MAX_PREVIEW_CHARS)}${noteLine}`,
    });
    sections.push({
      type: "buttons",
      buttons: [
        {
          label: "Jump",
          onPress: () => {
            void jumpToBookmark(b);
          },
        },
        {
          label: "Tag",
          onPress: () => {
            void pickTagForBookmark(b.id).then((changed) => {
              if (changed) void openBookmarksPage(query, currentPage);
            });
          },
        },
        {
          label: "Copy text",
          onPress: () => {
            phoenix.ui.copy(b.content);
            phoenix.ui.toast("Copied message text");
          },
        },
        {
          label: "Remove",
          danger: true,
          onPress: () => {
            removeBookmark(b.id);
            phoenix.ui.toast("Bookmark removed");
            void openBookmarksPage(query, currentPage);
          },
        },
      ],
    });
  }

  if (totalPages > 1) {
    const navButtons: Phoenix.PageButton[] = [];
    if (currentPage > 0) {
      navButtons.push({
        label: "Previous page",
        onPress: () => {
          void openBookmarksPage(query, currentPage - 1);
        },
      });
    }
    if (currentPage + 1 < totalPages) {
      navButtons.push({
        label: "Next page",
        onPress: () => {
          void openBookmarksPage(query, currentPage + 1);
        },
      });
    }
    sections.push({
      type: "buttons",
      title: `Page ${currentPage + 1} of ${totalPages}`,
      buttons: navButtons,
    });
  }

  activePage = phoenix.ui.openPage({ title: "Local Bookmarks", sections });
}

async function confirmClearAll(): Promise<void> {
  const count = loadBookmarks().length;
  if (count === 0) {
    phoenix.ui.toast("No bookmarks to clear");
    return;
  }
  const picked = await phoenix.ui.choose({
    title: "Clear all bookmarks?",
    message: `This will permanently delete all ${count} locally saved bookmark${count === 1 ? "" : "s"}.`,
    options: [
      { label: "Clear all", danger: true },
      { label: "Cancel" },
    ],
  });
  if (picked === 0) {
    saveBookmarks([]);
    accessory.update?.();
    activePage?.close();
    activePage = null;
    phoenix.ui.toast("All bookmarks cleared");
  }
}

loadBookmarks();

const saveAction = phoenix.ui.addMessageAction({
  label: "Bookmark",
  icon: "res://ic_mana_bookmark",
  visible: (ctx) => !findBookmark(ctx.messageId),
  onPress: (ctx) => {
    void handleBookmarkToggle(ctx);
  },
});

const removeAction = phoenix.ui.addMessageAction({
  label: "Remove bookmark",
  icon: "res://ic_mana_bookmark",
  danger: true,
  visible: (ctx) => Boolean(findBookmark(ctx.messageId)),
  onPress: (ctx) => {
    void handleBookmarkToggle(ctx);
  },
});

const headerBtn = phoenix.ui.addHeaderButton({
  icon: "res://ic_mana_bookmark",
  label: "Bookmarks",
  onPress: () => {
    void openBookmarksPage();
  },
});

const accessory = phoenix.ui.addMessageAccessory({
  placement: "content",
  render: (ctx) => {
    if (!settings.showBadge) return null;
    const saved = findBookmark(ctx.messageId);
    if (!saved) return null;
    return {
      text: saved.tag ? `Bookmarked · #${saved.tag}` : "Bookmarked",
      color: BADGE_COLOR,
    };
  },
});

const listCmd = phoenix.commands.register({
  name: "bookmarks",
  description: "Open and search your locally saved message bookmarks",
  execute: (args) => {
    void openBookmarksPage(args);
  },
});

const noteCmd = phoenix.commands.register({
  name: "bookmark-note",
  description: "Attach a note (and optional #tag) to your latest bookmark",
  execute: (args) => {
    const latest = loadBookmarks()[0];
    if (!latest) {
      phoenix.ui.toast("No bookmarks yet");
      return;
    }
    const trimmed = args.trim();
    if (!trimmed) {
      phoenix.ui.toast("Pass a note or #tag after /bookmark-note");
      return;
    }
    const tagMatch = /(?:^|\s)#([a-zA-Z0-9_-]+)/.exec(trimmed);
    const tag = tagMatch ? tagMatch[1] : latest.tag;
    const note = trimmed.replace(/(?:^|\s)#[a-zA-Z0-9_-]+/g, "").trim();
    updateBookmark(latest.id, {
      tag,
      note: note || latest.note,
    });
    phoenix.ui.toast("Updated latest bookmark");
  },
});

phoenix.onUnload(() => {
  activePage?.close();
  activePage = null;
  bookmarkCache = null;
  bookmarkIndex.clear();
  saveAction();
  removeAction();
  headerBtn();
  accessory();
  listCmd();
  noteCmd();
});
