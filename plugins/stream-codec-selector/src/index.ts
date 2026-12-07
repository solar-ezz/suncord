/*
 * Stream Codec Selector (`plugins/stream-codec-selector/src/index.ts`)
 *
 * Intercepts Voice Gateway OP 1 (SelectProtocol) via `phoenix.voiceGateway.onSend(1, ...)`
 * to reorder or force the user's preferred and fallback video/audio codecs.
 */

type VideoCodecChoice = "auto" | "AV1" | "H265" | "H264" | "VP9" | "VP8";
type FallbackVideoCodecChoice = "none" | "AV1" | "H265" | "H264" | "VP9" | "VP8";
type AudioCodecChoice = "auto" | "opus" | "opus-music" | "opus-red" | "G722";

interface StoredPrefs {
  videoCodec: VideoCodecChoice;
  fallbackVideoCodec: FallbackVideoCodecChoice;
  audioCodec: AudioCodecChoice;
  forceCodec: boolean;
}

interface PluginStatus {
  state: string;
  lastAppliedVideo: string;
  lastAppliedAudio: string;
  lastEvent: string;
  lastUpdatedAt: string | null;
  patchedCount: number;
}

interface CodecEntry {
  type?: string;
  name?: string;
  encode?: boolean;
  decode?: boolean;
  priority?: number;
  [key: string]: unknown;
}

const PLUGIN_NAME = "StreamCodecSelector";
const STORAGE_KEYS = {
  PREFS: "prefs",
  STATUS: "status",
} as const;

const DEFAULT_PREFS: StoredPrefs = {
  videoCodec: "auto",
  fallbackVideoCodec: "none",
  audioCodec: "auto",
  forceCodec: true,
};

const AUDIO_CODEC_MAP: Record<AudioCodecChoice, string | null> = {
  auto: null,
  opus: "opus",
  "opus-music": "opus",
  "opus-red": "opus",
  G722: "G722",
};

const removers: Array<() => void> = [];
let unloaded = false;

function logInfo(msg: string, ...args: unknown[]): void {
  phoenix.log.info(`[${PLUGIN_NAME}] ${msg}`, ...args);
}

function logWarn(msg: string, ...args: unknown[]): void {
  phoenix.log.warn(`[${PLUGIN_NAME}] ${msg}`, ...args);
}

function storageGet<T>(key: string, fallback: T): T {
  try {
    const value = phoenix.storage.get<T>(key);
    return value !== undefined ? value : fallback;
  } catch (err) {
    logWarn(`Failed reading storage key "${key}":`, String(err));
    return fallback;
  }
}

function storageSet(key: string, value: unknown): void {
  try {
    phoenix.storage.set(key, value);
  } catch (err) {
    logWarn(`Failed writing storage key "${key}":`, String(err));
  }
}

function getStatus(): PluginStatus {
  return storageGet<PluginStatus>(STORAGE_KEYS.STATUS, {
    state: "Idle (no active stream detected)",
    lastAppliedVideo: "None",
    lastAppliedAudio: "None",
    lastEvent: "None",
    lastUpdatedAt: null,
    patchedCount: 0,
  });
}

function updateStatus(patch: Partial<PluginStatus>): PluginStatus {
  const next: PluginStatus = {
    ...getStatus(),
    ...patch,
    lastUpdatedAt: new Date().toISOString(),
  };
  storageSet(STORAGE_KEYS.STATUS, next);
  return next;
}

function showNotify(title: string, body: string): void {
  try {
    phoenix.ui.notify({ title, body, durationMs: 4500 });
  } catch {
    phoenix.ui.toast(`${title}: ${body}`);
  }
}

function syncPrefsToStorage(partial: Partial<StoredPrefs>): StoredPrefs {
  const current = storageGet<StoredPrefs>(STORAGE_KEYS.PREFS, { ...DEFAULT_PREFS });
  const next: StoredPrefs = { ...current, ...partial };
  storageSet(STORAGE_KEYS.PREFS, next);
  return next;
}

const initialStored = storageGet<StoredPrefs>(STORAGE_KEYS.PREFS, DEFAULT_PREFS);

const settings = phoenix.settings.define({
  videoCodec: {
    type: "select",
    title: "Preferred Video Codec",
    description: "Target video codec for Go Live, screen share, and camera streams.",
    options: [
      { value: "auto", label: "Auto (Discord Default)" },
      { value: "AV1", label: "AV1" },
      { value: "H265", label: "HEVC (H.265)" },
      { value: "H264", label: "H.264 (AVC)" },
      { value: "VP9", label: "VP9" },
      { value: "VP8", label: "VP8" },
    ] as const,
    default: initialStored.videoCodec ?? "auto",
    onChange(value) {
      syncPrefsToStorage({ videoCodec: value as VideoCodecChoice });
      logInfo(`Video codec preference changed to: ${value}`);
      phoenix.ui.toast(`Video codec set to ${value}`);
    },
  },

  fallbackVideoCodec: {
    type: "select",
    title: "Fallback Video Codec",
    description:
      "Secondary video codec kept as a fallback if a viewer or device cannot use your preferred codec.",
    options: [
      { value: "none", label: "None (Strict / No Fallback)" },
      { value: "H265", label: "HEVC (H.265)" },
      { value: "H264", label: "H.264 (AVC)" },
      { value: "VP9", label: "VP9" },
      { value: "VP8", label: "VP8" },
      { value: "AV1", label: "AV1" },
    ] as const,
    default: initialStored.fallbackVideoCodec ?? "none",
    onChange(value) {
      syncPrefsToStorage({ fallbackVideoCodec: value as FallbackVideoCodecChoice });
      logInfo(`Fallback video codec changed to: ${value}`);
      phoenix.ui.toast(`Fallback video codec set to ${value}`);
    },
  },

  audioCodec: {
    type: "select",
    title: "Preferred Audio Codec",
    description: "Target audio codec for stream and voice media negotiation.",
    options: [
      { value: "auto", label: "Auto (Discord Default)" },
      { value: "opus", label: "Opus (Standard)" },
      { value: "opus-music", label: "Opus (High Bitrate / Stereo)" },
      { value: "opus-red", label: "Opus + RED (Loss Recovery)" },
      { value: "G722", label: "G.722 (Wideband Fallback)" },
    ] as const,
    default: initialStored.audioCodec ?? "auto",
    onChange(value) {
      syncPrefsToStorage({ audioCodec: value as AudioCodecChoice });
      logInfo(`Audio codec preference changed to: ${value}`);
      phoenix.ui.toast(`Audio codec set to ${value}`);
    },
  },

  forceCodec: {
    type: "switch",
    title: "Force Preferred Codecs",
    description:
      "When enabled, strips non-matching codecs in OP 1 / SDP payloads (keeping your Fallback Video Codec if set).",
    default: Boolean(initialStored.forceCodec),
    onChange(value) {
      syncPrefsToStorage({ forceCodec: value });
      logInfo(`Force codec mode ${value ? "enabled" : "disabled"}`);
    },
  },

  viewStatus: {
    type: "button",
    title: "Show Current Status",
    description: "Displays current codec selections, stream state, and last applied codecs.",
    onPress() {
      const prefs = getEffectivePrefs();
      const status = getStatus();
      const lines = [
        `Video Preference: ${prefs.videoCodec}`,
        `Fallback Video: ${prefs.fallbackVideoCodec}`,
        `Audio Preference: ${prefs.audioCodec}`,
        `Force Mode: ${prefs.forceCodec ? "ON" : "OFF"}`,
        `Stream State: ${status.state}`,
        `Last Applied Video: ${status.lastAppliedVideo}`,
        `Last Applied Audio: ${status.lastAppliedAudio}`,
        `Last Event: ${status.lastEvent}`,
        `Payloads Patched: ${status.patchedCount}`,
      ].join("\n");

      void phoenix.ui.choose({
        title: "Stream Codec Selector Status",
        message: lines,
        options: ["OK"],
      });
    },
  },

  resetDefaults: {
    type: "button",
    title: "Reset to Default",
    description: "Clears stored preferences and status history back to defaults.",
    onPress() {
      storageSet(STORAGE_KEYS.PREFS, { ...DEFAULT_PREFS });
      updateStatus({
        state: "Reset to defaults",
        lastAppliedVideo: "None",
        lastAppliedAudio: "None",
        lastEvent: "Manual reset",
        patchedCount: 0,
      });
      logInfo("Stored codec preferences and status reset to defaults.");
      showNotify(
        "Preferences Reset",
        "Stored state cleared. Set Video/Audio dropdowns back to Auto if needed."
      );
    },
  },
});

function getEffectivePrefs(): StoredPrefs {
  const stored = storageGet<StoredPrefs>(STORAGE_KEYS.PREFS, DEFAULT_PREFS);
  return {
    videoCodec: (settings.videoCodec as VideoCodecChoice) ?? stored.videoCodec ?? "auto",
    fallbackVideoCodec:
      (settings.fallbackVideoCodec as FallbackVideoCodecChoice) ??
      stored.fallbackVideoCodec ??
      "none",
    audioCodec: (settings.audioCodec as AudioCodecChoice) ?? stored.audioCodec ?? "auto",
    forceCodec:
      typeof settings.forceCodec === "boolean" ? settings.forceCodec : Boolean(stored.forceCodec),
  };
}

syncPrefsToStorage(getEffectivePrefs());

function normalizeTargetNames(targetCodecNames: string | string[]): string[] {
  const raw = Array.isArray(targetCodecNames) ? targetCodecNames : [targetCodecNames];
  const seen = new Set<string>();
  const result: string[] = [];
  for (const name of raw) {
    if (typeof name !== "string" || !name) continue;
    const lower = name.toLowerCase();
    if (seen.has(lower)) continue;
    seen.add(lower);
    result.push(name);
  }
  return result;
}

function isEncodableMatch(entry: CodecEntry | null | undefined, mediaType: "video" | "audio", targetLower: string): boolean {
  if (!entry || entry.type !== mediaType) return false;
  if (String(entry.name ?? "").toLowerCase() !== targetLower) return false;
  return mediaType !== "video" || entry.encode !== false;
}

function reorderCodecEntries(
  entries: CodecEntry[],
  mediaType: "video" | "audio",
  targetCodecNames: string | string[],
  forceCodec: boolean
): string[] | null {
  const targets = normalizeTargetNames(targetCodecNames);
  if (targets.length === 0) return null;

  const targetLowers = targets.map((t) => t.toLowerCase());
  const matched = targets.filter((t, idx) =>
    entries.some((c) => isEncodableMatch(c, mediaType, targetLowers[idx]))
  );
  if (matched.length === 0) return null;

  const rankOf = (entry: CodecEntry): number => {
    const nameLower = String(entry.name ?? "").toLowerCase();
    const idx = targetLowers.indexOf(nameLower);
    if (idx === -1) return targetLowers.length;
    return mediaType === "video" && entry.encode === false ? targetLowers.length : idx;
  };

  const otherEntries = entries.filter((entry) => entry?.type !== mediaType);
  let typedEntries = entries
    .filter((entry): entry is CodecEntry => entry?.type === mediaType)
    .sort((a, b) => rankOf(a) - rankOf(b));

  if (forceCodec) {
    typedEntries = typedEntries.filter((entry) => {
      const nameLower = String(entry.name ?? "").toLowerCase();
      if (mediaType === "video" && nameLower === "rtx") return true;
      return targetLowers.includes(nameLower) && (mediaType !== "video" || entry.encode !== false);
    });
  }

  let nextPriority = 1000;
  typedEntries = typedEntries.map((entry) => {
    if (typeof entry.priority !== "number") return entry;
    const updated = { ...entry, priority: nextPriority };
    nextPriority += 1000;
    return updated;
  });

  entries.splice(0, entries.length, ...otherEntries, ...typedEntries);
  return matched;
}

function buildTargetVideoCodecs(prefs: StoredPrefs): string[] {
  if (!prefs.videoCodec || prefs.videoCodec === "auto") return [];
  const targets: string[] = [prefs.videoCodec];
  if (
    prefs.fallbackVideoCodec &&
    prefs.fallbackVideoCodec !== "none" &&
    prefs.fallbackVideoCodec !== prefs.videoCodec
  ) {
    targets.push(prefs.fallbackVideoCodec);
  }
  return targets;
}

function formatMatchedCodecs(matched: string[], primary: string | null): string | null {
  if (!matched || matched.length === 0) return null;
  if (matched.length === 1) {
    return matched[0] === primary ? matched[0] : `${matched[0]} (fallback)`;
  }
  return `${matched[0]} (fallback: ${matched.slice(1).join(", ")})`;
}

function applyCodecPreferencesToPayload(
  rawPayload: unknown,
  prefs: StoredPrefs
): {
  modified: boolean;
  payload: Record<string, unknown> | null;
  appliedVideo: string | null;
  appliedAudio: string | null;
} {
  if (!rawPayload || typeof rawPayload !== "object") {
    return { modified: false, payload: null, appliedVideo: null, appliedAudio: null };
  }

  const wantedVideos = buildTargetVideoCodecs(prefs);
  const wantedVideo = wantedVideos[0] ?? null;
  const wantedAudio = AUDIO_CODEC_MAP[prefs.audioCodec] ?? null;
  if (wantedVideos.length === 0 && !wantedAudio) {
    return { modified: false, payload: null, appliedVideo: null, appliedAudio: null };
  }

  let modified = false;
  let appliedVideo: string | null = null;
  let appliedAudio: string | null = null;
  const payload = { ...(rawPayload as Record<string, unknown>) };

  if (Array.isArray(payload.codecs)) {
    const updatedCodecs = (payload.codecs as CodecEntry[]).slice();
    let arrayChanged = false;

    if (wantedVideos.length > 0) {
      const matchedVideos = reorderCodecEntries(updatedCodecs, "video", wantedVideos, prefs.forceCodec);
      if (matchedVideos) {
        arrayChanged = true;
        appliedVideo = formatMatchedCodecs(matchedVideos, wantedVideo);
      }
    }
    if (wantedAudio && reorderCodecEntries(updatedCodecs, "audio", wantedAudio, prefs.forceCodec)) {
      arrayChanged = true;
      appliedAudio = prefs.audioCodec;
    }

    if (arrayChanged) {
      payload.codecs = updatedCodecs;
      modified = true;
    }
  }

  return { modified, payload, appliedVideo, appliedAudio };
}

function handleStreamAttempt(
  sourceLabel: string,
  payload: unknown
): { modified: boolean; nextPayload: Record<string, unknown> | null } {
  const prefs = getEffectivePrefs();
  const currentStatus = getStatus();
  const { modified, payload: nextPayload, appliedVideo, appliedAudio } =
    applyCodecPreferencesToPayload(payload, prefs);

  updateStatus({
    state: modified ? "Streaming (codec payload patched)" : "Streaming detected (REST/Gateway)",
    lastAppliedVideo: appliedVideo ?? `${prefs.videoCodec} (native engine controlled)`,
    lastAppliedAudio: appliedAudio ?? `${prefs.audioCodec} (native engine controlled)`,
    lastEvent: sourceLabel,
    patchedCount: modified ? currentStatus.patchedCount + 1 : currentStatus.patchedCount,
  });

  logInfo(
    `Stream activity via ${sourceLabel} | wanted=(video:${prefs.videoCodec}, fallback:${prefs.fallbackVideoCodec}, audio:${prefs.audioCodec}, force:${prefs.forceCodec}) | patched=${modified}`
  );

  if (prefs.videoCodec !== "auto" || prefs.audioCodec !== "auto") {
    if (modified) {
      const videoLabel =
        prefs.fallbackVideoCodec && prefs.fallbackVideoCodec !== "none"
          ? `${prefs.videoCodec} -> ${prefs.fallbackVideoCodec}`
          : prefs.videoCodec;
      phoenix.ui.toast(`Applied codec preference (${videoLabel} / ${prefs.audioCodec})`);
    } else {
      logWarn(
        "No codec/SDP fields were present in this payload; Discord Phoenix's native media engine negotiated codecs internally."
      );
    }
  }

  return { modified, nextPayload };
}

removers.push(
  phoenix.voiceGateway.onSend(1, (payload) => {
    if (unloaded) return;
    const { modified, nextPayload } = handleStreamAttempt(
      "voiceGateway:op1:selectProtocol",
      payload
    );
    if (modified && nextPayload) return nextPayload as typeof payload;
  })
);
logInfo("Registered Voice Gateway OP 1 (SelectProtocol) hook.");

const initialPrefs = getEffectivePrefs();
logInfo(
  `Loaded (video=${initialPrefs.videoCodec}, audio=${initialPrefs.audioCodec}, force=${initialPrefs.forceCodec})`
);

phoenix.onUnload(() => {
  unloaded = true;
  while (removers.length > 0) {
    removers.pop()?.();
  }
  logInfo("Unloaded cleanly.");
});
