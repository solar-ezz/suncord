// Folder operations on a list in Equicord PinDMs' category shape, so the same lists move between
// clients. Every function returns a new list and leaves its input alone. A DM is in at most one folder.

export interface Folder {
  id: string;
  name: string;
  /** 24-bit RGB, as PinDMs stores it. */
  color: number;
  channels: string[];
  collapsed: boolean;
}

export const MAX_NAME = 100;
export const DEFAULT_COLOR = 10070709;

/** Discord's role color presets. */
export const PRESET_COLORS = [
  { name: "Grey", color: DEFAULT_COLOR },
  { name: "Teal", color: 1752220 },
  { name: "Green", color: 3066993 },
  { name: "Blue", color: 3447003 },
  { name: "Purple", color: 10181046 },
  { name: "Pink", color: 15277667 },
  { name: "Gold", color: 15844367 },
  { name: "Orange", color: 15105570 },
  { name: "Red", color: 15158332 },
  { name: "Slate", color: 6323595 },
];

const SNOWFLAKE = /^\d{15,25}$/;

export function newId(): string {
  return "xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx".replace(/[xy]/g, (c) => {
    const r = (Math.random() * 16) | 0;
    return (c === "x" ? r : (r & 0x3) | 0x8).toString(16);
  });
}

/** A stored category, with what PinDMs would fill in for missing fields. null for anything else. */
export function normalizeFolder(raw: unknown): Folder | null {
  if (!raw || typeof raw !== "object") return null;
  const value = raw as Record<string, unknown>;
  if (typeof value.name !== "string") return null;
  const channels = Array.isArray(value.channels)
    ? value.channels.filter((id): id is string => typeof id === "string" && SNOWFLAKE.test(id))
    : [];
  const color = value.color;
  return {
    id: typeof value.id === "string" && value.id ? value.id : newId(),
    name: value.name.slice(0, MAX_NAME),
    color:
      typeof color === "number" && Number.isInteger(color) && color >= 0 && color <= 0xffffff
        ? color
        : DEFAULT_COLOR,
    channels: [...new Set(channels)],
    collapsed: value.collapsed === true,
  };
}

/** Cleans what storage held: anything that isn't a category is dropped. */
export function normalizeFolders(raw: unknown): Folder[] {
  return Array.isArray(raw) ? raw.map(normalizeFolder).filter((folder): folder is Folder => folder !== null) : [];
}

export function cleanName(name: unknown): string {
  return String(name ?? "")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, MAX_NAME);
}

export function createFolder(
  list: Folder[],
  name: string,
  color = DEFAULT_COLOR,
): { list: Folder[]; folder: Folder } {
  const folder = { id: newId(), name: cleanName(name), color, channels: [], collapsed: false };
  if (!folder.name) throw new Error("A folder needs a name.");
  return { list: [...list, folder], folder };
}

function patch(list: Folder[], id: string, change: Partial<Folder>): Folder[] {
  if (!list.some((folder) => folder.id === id)) throw new Error("That folder no longer exists.");
  return list.map((folder) => (folder.id === id ? { ...folder, ...change } : folder));
}

export function renameFolder(list: Folder[], id: string, name: string): Folder[] {
  const clean = cleanName(name);
  if (!clean) throw new Error("A folder needs a name.");
  return patch(list, id, { name: clean });
}

export function recolorFolder(list: Folder[], id: string, color: number): Folder[] {
  if (!Number.isInteger(color) || color < 0 || color > 0xffffff) throw new Error("Not a color.");
  return patch(list, id, { color });
}

/** PinDMs' `collapsed`, which the DM list's sections follow. */
export function setCollapsed(list: Folder[], id: string, collapsed: boolean): Folder[] {
  return patch(list, id, { collapsed });
}

/** Moves folder `id` to position `to` (clamped), shifting the others. */
export function moveFolder(list: Folder[], id: string, to: number): Folder[] {
  const from = list.findIndex((folder) => folder.id === id);
  if (from < 0) throw new Error("That folder no longer exists.");
  const target = Math.max(0, Math.min(list.length - 1, to));
  const next = list.filter((folder) => folder.id !== id);
  next.splice(target, 0, list[from]);
  return next;
}

export function deleteFolder(list: Folder[], id: string): Folder[] {
  if (!list.some((folder) => folder.id === id)) throw new Error("That folder no longer exists.");
  return list.filter((folder) => folder.id !== id);
}

/** Puts DM `channelId` in folder `id`, taking it out of any other. */
export function assignChannel(list: Folder[], channelId: string, id: string): Folder[] {
  if (!list.some((folder) => folder.id === id)) throw new Error("That folder no longer exists.");
  return list.map((folder) => {
    const channels = folder.channels.filter((channel) => channel !== channelId);
    if (folder.id === id) channels.push(channelId);
    return channels.length === folder.channels.length && folder.id !== id ? folder : { ...folder, channels };
  });
}

export function unassignChannel(list: Folder[], channelId: string): Folder[] {
  return list.map((folder) =>
    folder.channels.includes(channelId)
      ? { ...folder, channels: folder.channels.filter((channel) => channel !== channelId) }
      : folder,
  );
}

export function folderOf(list: Folder[], channelId: string): Folder | null {
  return list.find((folder) => folder.channels.includes(channelId)) ?? null;
}

/**
 * A folder by its 1-based position ("2") or its name (exact, else the only one starting with it),
 * case-insensitive. null when nothing or several match.
 */
export function findFolder(list: Folder[], query: string | undefined): Folder | null {
  const text = cleanName(query).toLowerCase();
  if (!text) return null;
  if (/^\d+$/.test(text)) return list[Number(text) - 1] ?? null;
  const exact = list.find((folder) => folder.name.toLowerCase() === text);
  if (exact) return exact;
  const prefixed = list.filter((folder) => folder.name.toLowerCase().startsWith(text));
  return prefixed.length === 1 ? prefixed[0] : null;
}

/** `#rgb`, `#rrggbb` (the `#` optional) or a preset's name, as a 24-bit color. null otherwise. */
export function parseColor(text: string | undefined): number | null {
  const value = String(text ?? "")
    .trim()
    .toLowerCase();
  const preset = PRESET_COLORS.find((entry) => entry.name.toLowerCase() === value);
  if (preset) return preset.color;
  const hex = value.replace(/^#/, "");
  if (/^[0-9a-f]{3}$/.test(hex))
    return parseInt(
      hex.replace(/./g, (c) => c + c),
      16,
    );
  if (/^[0-9a-f]{6}$/.test(hex)) return parseInt(hex, 16);
  return null;
}

export const hex = (color: number) => "#" + color.toString(16).padStart(6, "0");

export function colorName(color: number): string {
  return PRESET_COLORS.find((entry) => entry.color === color)?.name ?? hex(color);
}

/** A 24-bit color as the opaque 32-bit ARGB number Sunbird draws. */
export const argb = (color: number) => 0xff000000 + (color & 0xffffff);
