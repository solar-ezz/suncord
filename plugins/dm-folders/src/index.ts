// DM folders compatible with Equicord's PinDMs categories. Where the runtime has
// `phoenix.ui.setDmListSections`, folders are collapsible sections in the DM list, followed by a
// section for every other DM; elsewhere a panel above the account row lists them. A DM menu (header
// button, message menu) and /folder manage them.
//
// Storage, per account: `categories:<userId>` holds the folders in PinDMs' shape, so the lists move
// between clients unchanged, and `rest:<userId>` holds `{ collapsed }` for the section of other DMs.
import {
  PRESET_COLORS,
  argb,
  assignChannel,
  colorName,
  createFolder,
  deleteFolder,
  findFolder,
  folderOf,
  moveFolder,
  normalizeFolders,
  parseColor,
  recolorFolder,
  renameFolder,
  setCollapsed,
  unassignChannel,
  type Folder,
} from "./folders";
import {
  COMMAND_HELP,
  REST_ID,
  compareIds,
  dmName,
  dmSections,
  entryLabel,
  findDm,
  folderEntries,
  panelLayout,
  parseCommand,
  summarize,
  summaryLabel,
  toDm,
  truncate,
  unclaimed,
  type Dm,
  type DmRow,
  type User,
} from "./view";

// Phoenix's cache keys DM channels as "<20 zeros>:<20-digit channel id>" and read states, users
// and settings by 20-digit ids; values are JSON. The key range keeps the scan on DMs only.
const DMS_SQL = `SELECT ltrim(substr(c.k, 22), '0') AS id,
    json_extract(CAST(c.v AS TEXT), '$.type') AS type,
    json_extract(CAST(c.v AS TEXT), '$.name') AS name,
    json_extract(CAST(c.v AS TEXT), '$.recipient_ids') AS recipients,
    json_extract(CAST(c.v AS TEXT), '$.last_message_id') AS last,
    r.k IS NOT NULL AS hasRead,
    json_extract(CAST(r.v AS TEXT), '$.last_message_id') AS readLast,
    json_extract(CAST(r.v AS TEXT), '$.ack_message_id') AS ack,
    json_extract(CAST(r.v AS TEXT), '$.mention_count') AS mentions,
    m.muted AS muted, m.until AS mutedUntil
FROM channels c
LEFT JOIN read_states r ON r.k = substr(c.k, 22)
LEFT JOIN (SELECT json_extract(o.value, '$.channel_id') AS cid, json_extract(o.value, '$.muted') AS muted,
        json_extract(o.value, '$.mute_config.end_time') AS until
    FROM user_guild_settings g, json_each(CAST(g.v AS TEXT), '$.channel_overrides') o
    WHERE g.k = '00000000000000000000') m ON m.cid = ltrim(substr(c.k, 22), '0')
WHERE c.k > '00000000000000000000:' AND c.k < '00000000000000000000;'
    AND json_extract(CAST(c.v AS TEXT), '$.type') IN (1, 3)`;
const USERS_SQL = `SELECT ltrim(k, '0') AS id, json_extract(CAST(v AS TEXT), '$.global_name') AS globalName,
    json_extract(CAST(v AS TEXT), '$.username') AS username
FROM users WHERE k IN (SELECT printf('%020d', CAST(j.value AS INTEGER))
    FROM channels c, json_each(CAST(c.v AS TEXT), '$.recipient_ids') j
    WHERE c.k > '00000000000000000000:' AND c.k < '00000000000000000000;')`;
const ME_SQL = "SELECT json_extract(CAST(v AS TEXT), '$.id') AS id FROM meta WHERE k = 'me'";

// Catches what gateway events miss (reads on this client, account switches).
const IDLE_REFRESH_MS = 15_000;
// Lets Phoenix write an event to its cache before reading it back.
const EVENT_DELAY_MS = 1500;
const EVENT_MAX_WAIT_MS = 5000;
const PAGE = 24;

const MORE_SVG =
  '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="5" cy="12" r="2.2"/><circle cx="12" cy="12" r="2.2"/><circle cx="19" cy="12" r="2.2"/></svg>';
const DOT_SVG =
  '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="7"/></svg>';
const FOLDER_ICON = "res://ic_mana_folder";

const NATIVE_SECTIONS = typeof phoenix.ui.setDmListSections === "function";
const DEFAULT_REST_TITLE = "Friends";

const categoriesKey = (userId: string) => `categories:${userId}`;
const restKey = (userId: string) => `rest:${userId}`;

interface Tag {
  name: string;
  color: number;
}

const state = {
  alive: true,
  // The account Phoenix shows, from its cache.
  userId: null as string | null,
  // Every DM and group DM in the cache, by channel id.
  dms: new Map<string, Dm>(),
  // DM recipients, by user id.
  users: new Map<string, User>(),
  askedUsers: new Set<string>(),
  // The folder each 1:1 DM's recipient is tagged with, by user id.
  tags: new Map<string, Tag>(),
  panelKey: null as string | null,
  sectionsKey: null as string | null,
  actionKey: null as string | null,
  // The panel as last drawn, for /folder status.
  panel: null as Phoenix.UserPanel | null,
  lastUrl: null as string | null,
};
const cache = new Map<string, Folder[]>();

const settings = phoenix.settings.define({
  panel: {
    type: "switch",
    title: "Folder panel",
    description: NATIVE_SECTIONS
      ? "Also show a panel above your account with a button per folder (folders are already sections in the DM list)."
      : "A panel above your account with a button per folder. Folders with unread DMs are highlighted.",
    default: !NATIVE_SECTIONS,
    onChange: () => drawPanel(true),
  },
  // The section of other DMs only exists in the DM list.
  ...(NATIVE_SECTIONS && {
    restSection: {
      type: "switch",
      title: "Section for other DMs",
      description:
        "A collapsible section after your folders holding every DM that isn't in one. Collapsed, it only shows DMs with unread messages.",
      default: true,
      onChange: () => drawSections(),
    },
    restTitle: {
      type: "text",
      title: "Name of that section",
      description: `Press Enter to apply. Empty means "${DEFAULT_REST_TITLE}".`,
      default: DEFAULT_REST_TITLE,
      onChange: () => drawSections(),
    },
  }),
  panelWidth: {
    type: "number",
    title: "Panel width",
    description:
      "Room for folder buttons, in characters. Lower it if the last button gets cut off, raise it if your channel list is wide. Folders that don't fit are under ⋯.",
    default: 26,
    onChange: () => drawPanel(true),
  },
  tags: {
    type: "select",
    title: "Folder tags",
    description:
      "Shown after the name of each 1:1 DM that is in a folder. Phoenix keys them by person, so they show in server member lists too.",
    options: [
      { value: "off", label: "Off" },
      { value: "name", label: "Folder name" },
      { value: "dot", label: "Colored dot" },
    ],
    default: "off",
    onChange: () => drawTags(true),
  },
  newFolder: {
    type: "text",
    title: "Add a folder",
    description:
      "Type a name and press Enter. Rename, recolor, reorder and fill folders from /folder or the folder menus.",
    onChange: (name: string) => {
      if (name.trim()) run(() => newFolder(state.userId, name));
    },
  },
  command: {
    type: "text",
    title: "Folder command",
    description:
      "Any /folder command without the slash, like rename 2 = Besties, color 2 = pink, move 3 = 1 or add Friends = <DM name>, then Enter. help lists them.",
    onChange: (text: string) => {
      if (text.trim()) run(() => command(text, null));
    },
  },
  manage: { type: "button", title: "Manage folders", onPress: () => run(() => showOverview(state.userId)) },
  help: { type: "button", title: "/folder commands", onPress: () => run(showHelp) },
});

// Data

/** The errors a user caused, shown as a toast and kept out of the log. */
class UserError extends Error {}

const NOT_LOADED = "Phoenix hasn't loaded your account yet.";

function folders(userId: string | null): Folder[] {
  if (!userId) return [];
  let list = cache.get(userId);
  if (!list) {
    list = normalizeFolders(phoenix.storage.get(categoriesKey(userId)));
    cache.set(userId, list);
  }
  return list;
}

function change(userId: string, edit: (list: Folder[]) => Folder[]) {
  const list = edit(folders(userId));
  phoenix.storage.set(categoriesKey(userId), list);
  cache.set(userId, list);
  if (userId === state.userId) redraw(false);
}

const restTitle = () => String(settings.restTitle ?? "").trim() || DEFAULT_REST_TITLE;
const restCollapsed = (userId: string | null) =>
  !!userId && phoenix.storage.get<{ collapsed?: boolean }>(restKey(userId))?.collapsed === true;
const restShown = () => NATIVE_SECTIONS && settings.restSection === true;

function setRestCollapsed(userId: string, collapsed: boolean) {
  phoenix.storage.set(restKey(userId), { collapsed });
  if (userId === state.userId) drawSections();
}

/** The account a UI callback acts for. */
function who(ctx?: { currentUserId?: string | null } | null): string {
  const id = ctx?.currentUserId || state.userId;
  if (ctx?.currentUserId && ctx.currentUserId !== state.userId) scheduleRefresh(0);
  if (!id) throw new UserError(NOT_LOADED);
  return id;
}

async function refresh() {
  const [me] = await phoenix.stores.sql<{ id: string | null }>(ME_SQL);
  const userId = me?.id ? String(me.id) : null;
  const now = Date.now();
  const dms = new Map<string, Dm>();
  for (const row of await phoenix.stores.sql<DmRow>(DMS_SQL)) {
    const dm = toDm(row, now);
    dms.set(dm.id, dm);
  }
  const unseen = [...dms.values()].flatMap((dm) => dm.recipients).filter((id) => !state.askedUsers.has(id));
  if (unseen.length) {
    unseen.forEach((id) => state.askedUsers.add(id));
    for (const user of await phoenix.stores.sql<User & { id: string }>(USERS_SQL)) {
      state.users.set(String(user.id), { globalName: user.globalName, username: user.username });
    }
  }
  const switched = userId !== state.userId;
  state.userId = userId;
  state.dms = dms;
  redraw(switched);
}

let running: Promise<void> | null = null;
let again = false;
let lastError = "";

function refreshNow(): Promise<void> {
  if (running) {
    again = true;
    return running;
  }
  running = (async () => {
    do {
      again = false;
      try {
        await refresh();
        lastError = "";
      } catch (err) {
        // Before the first login syncs there is no cache to read: say so once, not every 15 s.
        const message = String((err as Error)?.message ?? err);
        if (message !== lastError) phoenix.log.warn("reading Phoenix's cache:", message);
        lastError = message;
      }
    } while (again && state.alive);
    running = null;
  })();
  return running;
}

let due = 0;
let firstDue = 0;
let waiting = false;

/** Refreshes once events stop arriving for a moment, and at most EVENT_MAX_WAIT_MS after the first. */
function scheduleRefresh(delay = EVENT_DELAY_MS) {
  const now = Date.now();
  if (!waiting) firstDue = now;
  due = Math.min(now + delay, firstDue + EVENT_MAX_WAIT_MS);
  if (waiting) return;
  waiting = true;
  (async () => {
    while (state.alive && Date.now() < due) await phoenix.sleep(Math.max(20, due - Date.now()));
    waiting = false;
    if (state.alive) await refreshNow();
  })();
}

// Drawing

function redraw(full: boolean) {
  drawSections();
  drawPanel(full);
  drawTags(full);
  drawActions();
}

let sections: Phoenix.DmListSectionsHandle | undefined;

function drawSections() {
  if (!NATIVE_SECTIONS) return;
  const rest = restShown() ? { title: restTitle(), collapsed: restCollapsed(state.userId) } : null;
  const next = state.userId ? dmSections(folders(state.userId), state.dms, rest) : [];
  const key = JSON.stringify(next);
  if (key === state.sectionsKey) return;
  state.sectionsKey = key;
  if (sections) sections.update(next);
  else
    sections = phoenix.ui.setDmListSections?.({ sections: next, onToggle: (id) => run(() => toggleSection(id)) });
}

function toggleSection(id: string) {
  const userId = who();
  if (id === REST_ID) return setRestCollapsed(userId, !restCollapsed(userId));
  change(userId, (list) => setCollapsed(list, id, !folderIn(userId, id).collapsed));
}

/**
 * Whether `query` names the section of other DMs: its title, or "rest". A folder of exactly that
 * name wins, but the title beats a folder it's only the start of ("Friends" vs "Friends 💖").
 */
function isRest(userId: string, query: string | undefined) {
  const text = String(query ?? "")
    .trim()
    .toLowerCase();
  if (!restShown() || !text || folders(userId).some((folder) => folder.name.toLowerCase() === text)) return false;
  return text === restTitle().toLowerCase() || text === "rest";
}

let panel: Phoenix.UserPanelHandle | undefined;

function drawPanel(force: boolean) {
  const userId = state.userId;
  const width = Math.max(8, Number(settings.panelWidth) || 26);
  const layout = settings.panel && userId ? panelLayout(summarize(folders(userId), state.dms), width) : null;
  const key = JSON.stringify(layout);
  if (!force && key === state.panelKey) return;
  state.panelKey = key;
  if (!layout || !userId) {
    state.panel = null;
    panel?.update(null);
    return;
  }
  const spec: Phoenix.UserPanel = {
    title: layout.title,
    subtitle: layout.subtitle,
    buttons: layout.buttons.map((button) =>
      button.more
        ? { label: button.label, icon: MORE_SVG, onPress: () => run(() => showOverview(userId)) }
        : {
            label: button.label,
            active: button.active,
            onPress: () => run(() => openFolder(userId, button.folderId!)),
          },
    ),
  };
  state.panel = spec;
  if (panel) panel.update(spec);
  else panel = phoenix.ui.addUserPanel(spec);
}

// Runtimes before member decorations have no such call.
const tagRemover = phoenix.ui.addMemberDecoration?.({
  render({ userId }) {
    const tag = settings.tags !== "off" && state.tags.get(userId);
    if (!tag) return null;
    const color = argb(tag.color);
    if (settings.tags === "dot") return { text: "●", color, icons: [{ svg: DOT_SVG, color }] };
    return { text: truncate(tag.name, 16), color };
  },
});

function drawTags(force: boolean) {
  const next = new Map<string, Tag>();
  for (const folder of folders(state.userId)) {
    for (const channelId of folder.channels) {
      const dm = state.dms.get(channelId);
      if (dm?.type !== 1) continue;
      const user = dm.recipients.find((id) => id !== state.userId) ?? dm.recipients[0];
      if (user) next.set(user, { name: folder.name, color: folder.color });
    }
  }
  const changed = new Set<string>();
  next.forEach((tag, user) => {
    const old = state.tags.get(user);
    if (!old || old.name !== tag.name || old.color !== tag.color) changed.add(user);
  });
  state.tags.forEach((_, user) => next.has(user) || changed.add(user));
  state.tags = next;
  if (!tagRemover?.update) return;
  if (force || changed.size > 24) tagRemover.update();
  else changed.forEach((user) => tagRemover.update!(user));
}

let action: Phoenix.Remover | undefined;

/** The message menu's "DM folder" submenu in DMs, drawn again when the folders change. */
function drawActions() {
  const list = folders(state.userId);
  const key = JSON.stringify([state.userId, list.map((folder) => [folder.id, folder.name])]);
  if (key === state.actionKey) return;
  state.actionKey = key;
  action?.();
  action = phoenix.ui.addMessageAction({
    label: "DM folder",
    icon: FOLDER_ICON,
    visible: (ctx) => !!ctx.channelId && state.dms.has(ctx.channelId),
    children: [
      ...list.map((folder) => ({
        label: folder.name,
        onPress: (ctx: Phoenix.MessageContext) => run(() => toggleIn(ctx, folder.id)),
      })),
      { label: "Take out of its folder", onPress: (ctx) => run(() => takeOutOf(who(ctx), dmChannel(ctx))) },
      { label: "New folder…", onPress: () => run(() => explainNew()) },
    ],
  });
}

// Actions

function run(task: () => unknown) {
  Promise.resolve()
    .then(task)
    .catch((err) => {
      phoenix.ui.toast(String(err?.message ?? err));
      if (!(err instanceof UserError)) phoenix.log.warn(String(err?.stack ?? err));
    });
}

function openDm(channelId: string) {
  if (!phoenix.ui.openUrl) throw new UserError("This Phoenix can't open links from plugins.");
  const url = `discord://-/channels/@me/${channelId}`;
  state.lastUrl = url;
  phoenix.ui.openUrl(url);
  // Opening it reads it.
  scheduleRefresh(4000);
}

function folderIn(userId: string, folderId: string): Folder {
  const folder = folders(userId).find((f) => f.id === folderId);
  if (!folder) throw new UserError("That folder no longer exists.");
  return folder;
}

function newFolder(userId: string | null, name: string): Folder {
  const id = who({ currentUserId: userId });
  if (folders(id).some((f) => f.name.toLowerCase() === name.trim().toLowerCase())) {
    throw new UserError(`There's already a folder called ${name.trim()}.`);
  }
  let made: Folder | undefined;
  change(id, (list) => {
    const result = createFolder(list, name);
    made = result.folder;
    return result.list;
  });
  phoenix.ui.toast(`Added the folder ${made!.name}`);
  return made!;
}

const nameOf = (channelId: string, userId: string) => dmName(state.dms.get(channelId), state.users, userId);

function dmChannel(ctx: { channelId?: string | null } | null): string {
  if (!ctx?.channelId || !state.dms.has(ctx.channelId)) throw new UserError("Open a DM first.");
  return ctx.channelId;
}

function assign(userId: string, channelId: string, folderId: string) {
  change(userId, (list) => assignChannel(list, channelId, folderId));
  phoenix.ui.toast(`Moved ${nameOf(channelId, userId)} to ${folderIn(userId, folderId).name}`);
}

function takeOutOf(userId: string, channelId: string) {
  const folder = folderOf(folders(userId), channelId);
  if (!folder) throw new UserError(`${nameOf(channelId, userId)} isn't in a folder.`);
  change(userId, (list) => unassignChannel(list, channelId));
  phoenix.ui.toast(`Took ${nameOf(channelId, userId)} out of ${folder.name}`);
}

function toggleIn(ctx: Phoenix.MessageContext, folderId: string) {
  const userId = who(ctx);
  const channelId = dmChannel(ctx);
  if (folderOf(folders(userId), channelId)?.id === folderId) takeOutOf(userId, channelId);
  else assign(userId, channelId, folderId);
}

async function explainNew(prefill = "/folder new ") {
  const picked = await phoenix.ui.choose({
    title: "New folder",
    message:
      "Phoenix plugins can't ask for text in a dialog. Type /folder add <name> in a DM's message box to make a folder with that DM in it, /folder new <name> anywhere, or use Add a folder in this plugin's settings.",
    options: ["Copy command", "OK"],
  });
  if (picked === 0) phoenix.ui.copy(prefill);
}

async function showHelp() {
  await phoenix.ui.choose({ title: "/folder", message: COMMAND_HELP, options: ["OK"] });
}

/** Every folder with its unread count; pick one to list its DMs. */
async function showOverview(userId: string | null): Promise<unknown> {
  const id = who({ currentUserId: userId });
  const summaries = summarize(folders(id), state.dms);
  const options = [...summaries.map(summaryLabel), "New folder…", "/folder commands"];
  const picked = await phoenix.ui.choose({ title: "DM folders", options });
  if (picked < 0) return;
  if (picked < summaries.length) return openFolder(id, summaries[picked].folder.id);
  if (picked === summaries.length) return explainNew();
  return showHelp();
}

/** A folder's DMs, unread first; picking one opens it. */
async function openFolder(userId: string, folderId: string): Promise<unknown> {
  const folder = folderIn(userId, folderId);
  const entries = folderEntries(folder, state.dms, state.users, userId);
  const unread = entries.filter((entry) => entry.unread).length;
  const picked = await phoenix.ui.choose({
    title: unread ? `${folder.name} · ${unread} unread` : folder.name,
    options: [...entries.map(entryLabel), "Add DMs…", "Edit folder…"],
  });
  if (picked < 0) return;
  if (picked < entries.length) return openDm(entries[picked].channelId);
  if (picked === entries.length) return addDms(userId, folderId, 0);
  return editFolder(userId, folderId);
}

/** Recent DMs outside this folder, a page at a time; each pick adds one and asks again. */
async function addDms(userId: string, folderId: string, page: number): Promise<unknown> {
  const folder = folderIn(userId, folderId);
  const list = folders(userId);
  const candidates = [...state.dms.values()]
    .filter((dm) => !folder.channels.includes(dm.id))
    .sort((a, b) => compareIds(b.last, a.last));
  const shown = candidates.slice(page * PAGE, (page + 1) * PAGE);
  if (!shown.length) throw new UserError("No other DMs to add.");
  const options = shown.map((dm) => {
    const other = folderOf(list, dm.id);
    return `${nameOf(dm.id, userId)}${other ? ` (in ${other.name})` : ""}`;
  });
  if (candidates.length > (page + 1) * PAGE) options.push("Older DMs…");
  const picked = await phoenix.ui.choose({ title: `Add to ${folder.name}`, options });
  if (picked < 0) return;
  if (picked === shown.length) return addDms(userId, folderId, page + 1);
  assign(userId, shown[picked].id, folderId);
  return addDms(userId, folderId, page);
}

async function removeDms(userId: string, folderId: string): Promise<unknown> {
  const folder = folderIn(userId, folderId);
  const entries = folderEntries(folder, state.dms, state.users, userId);
  if (!entries.length) throw new UserError(`${folder.name} is empty.`);
  const picked = await phoenix.ui.choose({
    title: `Take out of ${folder.name}`,
    options: entries.map((entry) => entry.name),
  });
  if (picked < 0) return;
  takeOutOf(userId, entries[picked].channelId);
  if (entries.length > 1) return removeDms(userId, folderId);
}

async function editFolder(userId: string, folderId: string): Promise<unknown> {
  const folder = folderIn(userId, folderId);
  const position = folders(userId).indexOf(folder) + 1;
  const picked = await phoenix.ui.choose({
    title: `${position}. ${folder.name}`,
    options: [
      "Rename…",
      `Color (${colorName(folder.color)})…`,
      "Move up",
      "Move down",
      "Take DMs out…",
      { label: "Delete folder", danger: true },
    ],
  });
  switch (picked) {
    case 0: {
      const copy = await phoenix.ui.choose({
        title: `Rename ${folder.name}`,
        message: `Phoenix plugins can't ask for text in a dialog. Type /folder rename ${position} = <new name> in any message box.`,
        options: ["Copy command", "OK"],
      });
      if (copy === 0) phoenix.ui.copy(`/folder rename ${position} = `);
      return;
    }
    case 1: {
      const color = await phoenix.ui.choose({
        title: `Color of ${folder.name}`,
        options: PRESET_COLORS.map((entry) => (entry.color === folder.color ? `✓ ${entry.name}` : entry.name)),
      });
      if (color >= 0) change(userId, (list) => recolorFolder(list, folderId, PRESET_COLORS[color].color));
      return editFolder(userId, folderId);
    }
    case 2:
    case 3:
      change(userId, (list) => moveFolder(list, folderId, position - 1 + (picked === 2 ? -1 : 1)));
      return editFolder(userId, folderId);
    case 4:
      return removeDms(userId, folderId);
    case 5:
      return confirmDelete(userId, folderId);
  }
}

async function confirmDelete(userId: string, folderId: string) {
  const folder = folderIn(userId, folderId);
  const picked = await phoenix.ui.choose({
    title: `Delete ${folder.name}?`,
    message: `Its ${folder.channels.length} DMs stay in your DM list.`,
    options: [{ label: "Delete", danger: true }, "Cancel"],
  });
  if (picked !== 0) return;
  change(userId, (list) => deleteFolder(list, folderId));
  phoenix.ui.toast(`Deleted ${folder.name}`);
}

/** The DM's own menu: which folder it's in, and where it can go. */
async function dmMenu(ctx: { channelId?: string | null; currentUserId?: string | null } | null): Promise<unknown> {
  const userId = who(ctx);
  const channelId = dmChannel(ctx);
  const list = folders(userId);
  const current = folderOf(list, channelId);
  const options = list.map((folder) =>
    folder === current ? `✓ ${folder.name}` : `${current ? "Move" : "Add"} to ${folder.name}`,
  );
  if (current) options.push(`Take out of ${current.name}`);
  options.push("New folder…", "All folders…");
  const picked = await phoenix.ui.choose({ title: nameOf(channelId, userId), options });
  if (picked < 0) return;
  if (picked < list.length) {
    if (list[picked] !== current) assign(userId, channelId, list[picked].id);
    return;
  }
  const extra = picked - list.length - (current ? 1 : 0);
  if (extra < 0) return takeOutOf(userId, channelId);
  if (extra === 0) return explainNew("/folder add ");
  return showOverview(userId);
}

function folderArg(userId: string, query: string | undefined): Folder {
  const folder = findFolder(folders(userId), query);
  if (!folder) {
    throw new UserError(
      query ? `No folder matches "${query}". /folder lists them.` : "Say which folder: its number or name.",
    );
  }
  return folder;
}

function dmArg(userId: string, query: string): string {
  const channelId = findDm(state.dms, state.users, userId, query);
  if (!channelId) throw new UserError(`No single DM matches "${query}".`);
  return channelId;
}

/** Counts and folder names, never DM names: shown as a toast and written to the plugin's log. */
function logStatus() {
  const summaries = summarize(folders(state.userId), state.dms);
  const others = unclaimed(folders(state.userId), state.dms);
  const status = {
    userId: state.userId,
    dms: state.dms.size,
    unreadDms: [...state.dms.values()].filter((dm) => dm.unread).length,
    tagged: state.tags.size,
    nativeSections: NATIVE_SECTIONS,
    rest: restShown() && {
      title: restTitle(),
      collapsed: restCollapsed(state.userId),
      dms: others.length,
      unread: others.filter((id) => state.dms.get(id)?.unread).length,
    },
    folders: summaries.map((s) => ({
      name: s.folder.name,
      color: s.folder.color,
      dms: s.total,
      unread: s.unread,
      collapsed: s.folder.collapsed,
    })),
    panel: state.panel && {
      title: state.panel.title,
      subtitle: state.panel.subtitle,
      buttons: state.panel.buttons?.map((button) => button.label),
    },
    lastUrl: state.lastUrl,
  };
  phoenix.log.info("status", JSON.stringify(status));
  phoenix.ui.toast(
    `${summaries.length} folders, ${summaries.reduce((n, s) => n + s.unread, 0)} unread DMs in them`,
  );
}

async function command(args: string, ctx: Phoenix.UiContext | null): Promise<unknown> {
  const userId = who(ctx);
  const cmd = parseCommand(args);
  switch (cmd.op) {
    case "list":
      return showOverview(userId);
    case "new":
      if (!cmd.value) throw new UserError("/folder new <name>");
      newFolder(userId, cmd.value);
      return;
    case "add": {
      const channelId = cmd.value ? dmArg(userId, cmd.value) : dmChannel(ctx);
      if (!cmd.folder) return dmMenu({ currentUserId: userId, channelId });
      const folder = findFolder(folders(userId), cmd.folder) ?? newFolder(userId, cmd.folder);
      return assign(userId, channelId, folder.id);
    }
    case "remove":
      return takeOutOf(userId, cmd.value ? dmArg(userId, cmd.value) : dmChannel(ctx));
    case "open": {
      if (!cmd.folder) return showOverview(userId);
      const folder = folderArg(userId, cmd.folder);
      if (!cmd.value) return openFolder(userId, folder.id);
      const entry = folderEntries(folder, state.dms, state.users, userId)[Number(cmd.value) - 1];
      if (!entry) throw new UserError(`${folder.name} has no DM number ${cmd.value}.`);
      return openDm(entry.channelId);
    }
    case "rename": {
      const folder = folderArg(userId, cmd.folder);
      if (!cmd.value) throw new UserError("/folder rename <folder> = <new name>");
      change(userId, (list) => renameFolder(list, folder.id, cmd.value!));
      return phoenix.ui.toast(`Renamed ${folder.name} to ${folderIn(userId, folder.id).name}`);
    }
    case "color": {
      const folder = folderArg(userId, cmd.folder);
      const color = parseColor(cmd.value);
      if (color === null)
        throw new UserError("Colors: #rrggbb, or " + PRESET_COLORS.map((c) => c.name).join(", "));
      change(userId, (list) => recolorFolder(list, folder.id, color));
      return phoenix.ui.toast(`${folder.name} is ${colorName(color)} now`);
    }
    case "move": {
      const folder = folderArg(userId, cmd.folder);
      const to = Number(cmd.value);
      if (!Number.isInteger(to) || to < 1) throw new UserError("/folder move <folder> = <position>");
      change(userId, (list) => moveFolder(list, folder.id, to - 1));
      const position = folders(userId).findIndex((f) => f.id === folder.id) + 1;
      return phoenix.ui.toast(`Moved ${folder.name} to position ${position}`);
    }
    case "delete": {
      // Typing the folder's name or number is the confirmation; the menu asks instead.
      const folder = folderArg(userId, cmd.folder);
      change(userId, (list) => deleteFolder(list, folder.id));
      return phoenix.ui.toast(`Deleted ${folder.name} (its DMs stay in your DM list)`);
    }
    case "collapse":
    case "expand": {
      const collapse = cmd.op === "collapse";
      const verb = collapse ? "Collapsed" : "Expanded";
      if (isRest(userId, cmd.folder)) {
        setRestCollapsed(userId, collapse);
        return phoenix.ui.toast(`${verb} ${restTitle()}`);
      }
      const folder = folderArg(userId, cmd.folder);
      change(userId, (list) => setCollapsed(list, folder.id, collapse));
      return phoenix.ui.toast(`${verb} ${folder.name}`);
    }
    case "status":
      return logStatus();
    default:
      return showHelp();
  }
}

phoenix.commands.register({
  name: "folder",
  description: "DM folders: /folder help",
  // Nothing is sent: the command only acts here.
  execute(args, ctx) {
    run(() => command(args, ctx));
  },
});

phoenix.ui.addHeaderButton({
  icon: FOLDER_ICON,
  label: "DM folders",
  onPress: (ctx) =>
    run(() => (ctx.channelId && state.dms.has(ctx.channelId) ? dmMenu(ctx) : showOverview(who(ctx)))),
});

// Events

type Payload = { guild_id?: unknown; channel_id?: unknown };

function watch(event: string, relevant?: (payload: Payload) => boolean) {
  const sig = phoenix.gateway[event];
  if (!sig) return;
  phoenix.on(sig, (payload) => {
    if (!relevant || relevant((payload ?? {}) as Payload)) scheduleRefresh();
  });
}
const inDm = (payload: Payload) => !payload.guild_id;
watch("messageCreate", inDm);
watch("messageDelete", inDm);
watch("messageAck", (payload) => state.dms.has(String(payload.channel_id)));
watch("channelCreate", inDm);
watch("channelUpdate", inDm);
watch("channelDelete", inDm);
watch("channelRecipientAdd");
watch("channelRecipientRemove");
watch("userGuildSettingsUpdate", inDm);
watch("ready");

phoenix.onUnload(() => {
  state.alive = false;
  sections?.();
});

(async () => {
  while (state.alive) {
    await refreshNow();
    await phoenix.sleep(IDLE_REFRESH_MS);
  }
})();
