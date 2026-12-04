// What the plugin shows: DMs from Phoenix's cache, unread state per folder, labels, the folder
// panel's layout, the DM list's sections and the /folder command's arguments.
import { argb, type Folder } from "./folders";

export interface Dm {
  id: string;
  /** 1 for a DM, 3 for a group DM. */
  type: number;
  name: string | null;
  recipients: string[];
  last: string | null;
  unread: boolean;
  mentions: number;
}

export interface User {
  globalName?: string | null;
  username?: string | null;
}

/** One row of the plugin's DM query (see index.ts). */
export interface DmRow {
  id: string;
  type: number;
  name: string | null;
  recipients: string | null;
  last: string | null;
  hasRead: number | boolean;
  readLast: string | null;
  ack: string | null;
  mentions: number | null;
  muted: number | boolean | null;
  mutedUntil: string | null;
}

export interface Summary {
  folder: Folder;
  index: number;
  total: number;
  unread: number;
  mentions: number;
}

/** Snowflakes as decimal strings, compared without BigInt. */
export function compareIds(a: string | null | undefined, b: string | null | undefined): number {
  const x = a ?? "";
  const y = b ?? "";
  return x.length - y.length || (x < y ? -1 : x > y ? 1 : 0);
}

function parseIds(json: string | null): string[] {
  try {
    const ids: unknown = JSON.parse(json ?? "[]");
    return Array.isArray(ids) ? ids.map(String) : [];
  } catch {
    return [];
  }
}

/** Unread means the newest message is past what was read; a muted DM never counts. */
export function toDm(row: DmRow, now = Date.now()): Dm {
  // The read state's last message can be newer than the channel's.
  const last = (compareIds(row.last, row.readLast) >= 0 ? row.last : row.readLast) || null;
  const read = row.hasRead === 1 || row.hasRead === true;
  const unread = !!last && read && (!row.ack || compareIds(last, row.ack) > 0);
  const until = row.mutedUntil ? Date.parse(row.mutedUntil) : NaN;
  const muted = (row.muted === 1 || row.muted === true) && (Number.isNaN(until) || until > now);
  return {
    id: String(row.id),
    type: Number(row.type),
    name: row.name || null,
    recipients: parseIds(row.recipients),
    last,
    unread: unread && !muted,
    mentions: unread && !muted ? Number(row.mentions) || 0 : 0,
  };
}

export function userName(user: User | undefined): string | null {
  return user?.globalName || user?.username || null;
}

/** The name the DM list shows: a group's own name, else its people. */
export function dmName(dm: Dm | null | undefined, users: Map<string, User>, meId: string | null): string {
  if (!dm) return "Closed DM";
  if (dm.name) return dm.name;
  const names = dm.recipients
    .filter((id) => id !== meId)
    .map((id) => userName(users.get(id)))
    .filter(Boolean);
  if (names.length) return names.join(", ");
  return dm.type === 3 ? "Unnamed group" : "Unknown user";
}

/** Per folder: how many of its DMs are unread, and their mentions. */
export function summarize(list: Folder[], dms: Map<string, Dm>): Summary[] {
  return list.map((folder, index) => {
    const unread = folder.channels.map((id) => dms.get(id)).filter((dm) => dm?.unread) as Dm[];
    return {
      folder,
      index,
      total: folder.channels.length,
      unread: unread.length,
      mentions: unread.reduce((sum, dm) => sum + dm.mentions, 0),
    };
  });
}

/** The catch-all section's id, which no folder id (a UUID) can be. */
export const REST_ID = "__rest__";

const newestFirst = (dms: Map<string, Dm>) => (a: string, b: string) =>
  compareIds(dms.get(b)?.last, dms.get(a)?.last);

/** DMs in no folder, newest message first. */
export function unclaimed(list: Folder[], dms: Map<string, Dm>): string[] {
  const claimed = new Set(list.flatMap((folder) => folder.channels));
  return [...dms.keys()].filter((id) => !claimed.has(id)).sort(newestFirst(dms));
}

/**
 * The DM list's sections: the folders in order, then the catch-all (`rest`, or null for none). A DM
 * in two folders (hand-edited data) counts for the first. Expanded, a folder shows all its DMs,
 * newest message first; collapsed, only the unread ones, with their count as the badge. The runtime
 * fills an expanded catch-all itself with every DM no folder claims, so it only gets ids while
 * collapsed.
 */
export function dmSections(
  list: Folder[],
  dms: Map<string, Dm>,
  rest: { title: string; collapsed: boolean } | null = null,
): Phoenix.DmListSection[] {
  const used = new Set<string>();
  const sections = list.map((folder) => {
    const channelIds = folder.channels.filter((id) => !used.has(id));
    channelIds.forEach((id) => used.add(id));
    const newest = [...channelIds].sort(newestFirst(dms));
    const unread = newest.filter((id) => dms.get(id)?.unread);
    const section: Phoenix.DmListSection = {
      id: folder.id,
      title: folder.name,
      color: argb(folder.color),
      collapsed: folder.collapsed,
      channelIds,
      shownIds: folder.collapsed ? unread : newest,
    };
    if (folder.collapsed && unread.length) section.badge = String(unread.length);
    return section;
  });
  if (!rest) return sections;
  const unread = rest.collapsed ? unclaimed(list, dms).filter((id) => dms.get(id)?.unread) : [];
  const catchAll: Phoenix.DmListSection = {
    id: REST_ID,
    title: rest.title,
    collapsed: rest.collapsed,
    rest: true,
    channelIds: [],
    shownIds: unread,
  };
  if (unread.length) catchAll.badge = String(unread.length);
  return [...sections, catchAll];
}

export interface Entry {
  channelId: string;
  dm: Dm | null;
  name: string;
  unread: boolean;
  mentions: number;
}

/** A folder's DMs: unread first, then the rest, newest message first; DMs not in the cache last. */
export function folderEntries(
  folder: Folder,
  dms: Map<string, Dm>,
  users: Map<string, User>,
  meId: string | null,
): Entry[] {
  return folder.channels
    .map((channelId) => {
      const dm = dms.get(channelId) ?? null;
      return { channelId, dm, name: dmName(dm, users, meId), unread: !!dm?.unread, mentions: dm?.mentions ?? 0 };
    })
    .sort(
      (a, b) =>
        Number(b.unread) - Number(a.unread) || Number(!a.dm) - Number(!b.dm) || compareIds(b.dm?.last, a.dm?.last),
    );
}

export function entryLabel(entry: Entry): string {
  if (!entry.unread) return entry.name;
  return `● ${entry.name}${entry.mentions > 1 ? ` (${entry.mentions})` : ""}`;
}

export function summaryLabel(summary: Summary): string {
  const { folder, unread, total } = summary;
  const what = unread ? `${unread} unread` : `${total} DM${total === 1 ? "" : "s"}`;
  return `${summary.index + 1}. ${folder.name} · ${what}`;
}

const ZERO_WIDTH = /[\u200d\ufe0e\ufe0f\u20e3]|[\u{1f3fb}-\u{1f3ff}]/u;
const WIDE =
  /[\p{Extended_Pictographic}\u{1f1e6}-\u{1f1ff}\u1100-\u115f\u2e80-\ua4cf\uac00-\ud7a3\uf900-\ufaff\uff00-\uff60]/u;
const charWidth = (char: string) => (ZERO_WIDTH.test(char) ? 0 : WIDE.test(char) ? 2 : 1);

/** Rough width in average Latin characters: emoji and CJK count two, joiners nothing. */
export function textWidth(text: string): number {
  return Array.from(text).reduce((width, char) => width + charWidth(char), 0);
}

/** `text` cut to `width` units with an ellipsis, never splitting a joined emoji's code points apart. */
export function truncate(text: string, width: number): string {
  if (textWidth(text) <= width) return text;
  let out = "";
  let used = 0;
  for (const char of Array.from(text)) {
    const w = charWidth(char);
    if (used + w > width - 1) break;
    out += char;
    used += w;
  }
  return out.trimEnd() + "…";
}

// A text button's padding, and the more button's icon, in the same units.
const BUTTON_PAD = 1.5;
const MORE_WIDTH = 4;
const MAX_LABEL = 12;

export function folderButtonLabel(summary: Summary): string {
  const name = truncate(summary.folder.name, MAX_LABEL);
  return summary.unread ? `${name} ${summary.unread}` : name;
}

export interface PanelButton {
  folderId?: string;
  label: string;
  active?: boolean;
  more?: true;
}

/**
 * The folder panel: folders that fit in `width` units as buttons (unread ones get first claim on
 * the room, but stay in folder order), then the more button that lists every folder.
 */
export function panelLayout(
  summaries: Summary[],
  width: number,
): { title: string; subtitle: string; buttons: PanelButton[] } {
  const room = Math.max(0, width - MORE_WIDTH);
  const byClaim = [...summaries.filter((s) => s.unread), ...summaries.filter((s) => !s.unread)];
  const shown = new Set<Summary>();
  let used = 0;
  byClaim.forEach((summary) => {
    const cost = textWidth(folderButtonLabel(summary)) + BUTTON_PAD;
    if (used + cost <= room) {
      shown.add(summary);
      used += cost;
    }
  });
  const buttons: PanelButton[] = summaries
    .filter((summary) => shown.has(summary))
    .map((summary) => ({
      folderId: summary.folder.id,
      label: folderButtonLabel(summary),
      active: summary.unread > 0,
    }));
  buttons.push({ label: "All folders", more: true });

  const unread = summaries.filter((s) => s.unread);
  const total = unread.reduce((sum, s) => sum + s.unread, 0);
  const hidden = summaries.length - shown.size;
  let subtitle;
  if (!summaries.length) subtitle = "No folders yet: press ⋯ to add one";
  else if (unread.length) subtitle = unread.map((s) => `${s.folder.name} ${s.unread}`).join(" · ");
  else subtitle = "No unread DMs in folders";
  if (hidden > 0 && summaries.length) subtitle += ` · ${hidden} more under ⋯`;
  return { title: total ? `DM folders · ${total} unread` : "DM folders", subtitle, buttons };
}

/** A DM by channel id, or by its name (exact, else the only one starting with it), case-insensitive. */
export function findDm(
  dms: Map<string, Dm>,
  users: Map<string, User>,
  meId: string | null,
  query: string,
): string | null {
  const text = String(query ?? "").trim();
  if (!text) return null;
  if (dms.has(text)) return text;
  const lower = text.toLowerCase();
  const named = [...dms.values()].map((dm) => [dm.id, dmName(dm, users, meId).toLowerCase()] as const);
  const exact = named.filter(([, name]) => name === lower);
  if (exact.length === 1) return exact[0][0];
  const prefixed = named.filter(([, name]) => name.startsWith(lower));
  return !exact.length && prefixed.length === 1 ? prefixed[0][0] : null;
}

export const COMMAND_HELP = [
  "/folder: list your folders",
  "/folder new <name>: add a folder",
  "/folder add <folder>: put the open DM in a folder (a new name makes the folder)",
  "/folder add <folder> = <dm>: put another DM in it",
  "/folder remove [<dm>]: take the open DM, or <dm>, out of its folder",
  "/folder open <folder> [= <n>]: list a folder's DMs, or open its nth",
  "/folder rename <folder> = <new name>",
  "/folder color <folder> = <#hex or Grey, Teal, Green, Blue, Purple, Pink, Gold, Orange, Red, Slate>",
  "/folder move <folder> = <position>",
  "/folder delete <folder>",
  "/folder collapse|expand <folder>: fold its section in the DM list (unread DMs stay); the other-DMs section by its name",
  "/folder status: folder and unread counts, also written to the plugin's log",
  "<folder> is its number in the list or its name; <dm> is a DM's name as the DM list shows it.",
  "The same commands work without the slash in the plugin's settings.",
].join("\n");

export interface Command {
  op: string;
  folder?: string;
  value?: string;
}

/**
 * `/folder` arguments. `rename`, `color` and `move` take `<folder> = <value>`; without `=`, the
 * value is the last word (color, move) or everything after the first word (rename). `add` and
 * `open` take an optional `= <value>`.
 */
export function parseCommand(args: unknown): Command {
  const text = String(args ?? "").trim();
  const space = text.search(/\s/);
  const op = (space < 0 ? text : text.slice(0, space)).toLowerCase();
  const rest = space < 0 ? "" : text.slice(space + 1).trim();
  const split = (at: number, skip: number) =>
    at < 0
      ? { folder: rest, value: "" }
      : { folder: rest.slice(0, at).trim(), value: rest.slice(at + skip).trim() };
  const pair = (lastWord: boolean) => {
    const eq = rest.indexOf("=");
    if (eq >= 0) return split(eq, 1);
    return split(lastWord ? rest.lastIndexOf(" ") : rest.indexOf(" "), 1);
  };
  const optional = () => split(rest.indexOf("="), 1);
  switch (op) {
    case "":
    case "list":
      return { op: "list" };
    case "new":
    case "create":
      return { op: "new", value: rest };
    case "add":
      return { op: "add", ...optional() };
    case "remove":
      return { op: "remove", value: rest };
    case "open":
      return { op: "open", ...optional() };
    case "status":
      return { op: "status" };
    case "rename":
      return { op: "rename", ...pair(false) };
    case "color":
    case "colour":
      return { op: "color", ...pair(true) };
    case "move":
      return { op: "move", ...pair(true) };
    case "delete":
      return { op: "delete", folder: rest };
    case "collapse":
    case "expand":
      return { op, folder: rest };
    default:
      return { op: "help" };
  }
}
