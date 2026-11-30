type Loose = Record<string, any>;

interface Progress {
  value?: number;
}

interface UserStatus {
  enrolledAt?: string;
  enrolled_at?: string;
  completedAt?: string | null;
  completed_at?: string | null;
  progress?: Record<string, Progress>;
}

interface TaskConfig {
  tasks?: Record<string, { target: number }>;
}

interface QuestConfig {
  expiresAt?: string;
  taskConfig?: TaskConfig;
  taskConfigV2?: TaskConfig;
  messages?: { questName?: string };
}

interface Quest {
  id: string;
  config: QuestConfig | null;
  userStatus: UserStatus;
}

interface ProgressBody {
  completed_at?: string | null;
  completed?: boolean;
  progress?: Record<string, Progress>;
}

const VIDEO_TASKS = ["WATCH_VIDEO", "WATCH_VIDEO_ON_MOBILE"];
const HEARTBEAT_TASKS = ["PLAY_ACTIVITY", "PLAY_ON_DESKTOP", "STREAM_ON_DESKTOP"];
const FARMABLE = [...VIDEO_TASKS, ...HEARTBEAT_TASKS];

const QUEST_EVENTS = ["userQuestsUpdate", "userQuestEnroll", "questsUpdate", "userQuestUpdate"];

const GENERIC_CAP_MS = 3 * 60 * 60 * 1000;

function safe(label: string, fn: () => void) {
  try {
    fn();
  } catch (err) {
    phoenix.log.error(`[quest-farmer] ${label}:`, err);
  }
}

const state: {
  running: boolean;
  stopped: boolean;
  pending: boolean;
  quests: Record<string, Quest>;
  failed: Record<string, string>;
} = { running: false, stopped: false, pending: false, quests: {}, failed: {} };

function taskConfigOf(quest: Quest) {
  return (quest.config && (quest.config.taskConfig ?? quest.config.taskConfigV2)) ?? null;
}

function taskOf(quest: Quest) {
  const tc = taskConfigOf(quest);
  if (!tc || !tc.tasks) return null;
  const tasks = tc.tasks;
  const name = FARMABLE.find((x) => tasks[x] != null);
  return name ? { name, data: tasks[name] } : null;
}

function isComplete(quest: Quest) {
  const us = quest.userStatus;
  return !!(us && (us.completedAt || us.completed_at));
}

function questFarmable(quest: Quest) {
  const us = quest.userStatus;
  if (!us || isComplete(quest)) return false;
  if (!quest.config) return !!us.enrolledAt && !state.failed[quest.id];
  const cfg = quest.config;
  if (cfg.expiresAt && new Date(cfg.expiresAt).getTime() <= Date.now()) return false;
  return taskOf(quest) != null;
}

function farmableQuests(mode: "manual" | "auto") {
  if (mode === "auto" && !settings.enabled) return [];
  return Object.values(state.quests).filter(questFarmable);
}

function questLabel(quest: Quest) {
  return quest.config?.messages?.questName ?? `quest ${quest.id}`;
}

function markQuestComplete(quest: Quest) {
  quest.userStatus.completedAt = quest.userStatus.completedAt ?? new Date().toISOString();
  quest.userStatus.completed_at = quest.userStatus.completed_at ?? quest.userStatus.completedAt;
  phoenix.ui.toast(`Quest completed: ${questLabel(quest)}`);
}

async function sleep(seconds: number) {
  let left = seconds;
  while (left > 0 && !state.stopped) {
    const step = Math.min(10, left);
    await phoenix.sleep(step * 1000);
    left -= step;
  }
}

function progressFromHeartbeat(body: ProgressBody | null, taskName: string | null) {
  const progress = body && body.progress;
  if (!progress || typeof progress !== "object") return 0;
  const direct = taskName ? progress[taskName] : undefined;
  if (direct && typeof direct.value === "number") return direct.value;
  let max = 0;
  for (const v of Object.values(progress)) {
    if (v && typeof v.value === "number" && v.value > max) max = v.value;
  }
  return max;
}

async function pickChannel() {
  const override = (settings.channelId ?? "").trim();
  if (override) return override;
  const queries = [
    "SELECT id FROM channels WHERE type = 1 LIMIT 1",
    "SELECT channel_id AS id FROM channels WHERE type = 1 LIMIT 1",
    "SELECT id FROM channel WHERE type = 1 LIMIT 1",
    "SELECT id FROM dms LIMIT 1",
  ];
  for (const q of queries) {
    try {
      const rows = await phoenix.stores.sql(q);
      if (rows && rows.length && rows[0] && rows[0].id != null) return String(rows[0].id);
    } catch (err) {
      phoenix.log.debug(`[quest-farmer] channel query failed (${q}): ${err}`);
    }
  }
  return null;
}

async function farmQuest(quest: Quest) {
  const t = taskOf(quest);
  if (!t) return farmGeneric(quest);
  const questName = questLabel(quest);
  const target = t.data.target;
  let done = quest.userStatus?.progress?.[t.name]?.value ?? 0;

  if (VIDEO_TASKS.includes(t.name)) {
    phoenix.ui.toast(`Farming video quest: ${questName}`);
    let completed = false;
    while (!state.stopped && done < target) {
      const step = Math.min(7, target - done);
      await sleep(step);
      if (state.stopped) return;
      const res = await phoenix.discord.post(`/quests/${quest.id}/video-progress`, {
        timestamp: Math.min(target, done + 7 + Math.random()),
      });
      if (!res.ok) throw new Error(`video-progress failed (${res.status}): ${res.text()}`);
      const body = res.json<ProgressBody>();
      completed = body.completed_at != null;
      done = Math.min(target, done + 7);
      phoenix.log.info(`[quest-farmer] ${questName}: ${done}/${target}`);
    }
    if (!state.stopped && !completed) {
      const res = await phoenix.discord.post(`/quests/${quest.id}/video-progress`, { timestamp: target });
      if (!res.ok) throw new Error(`video-progress finish failed (${res.status}): ${res.text()}`);
    }
    if (!state.stopped) markQuestComplete(quest);
    return;
  }

  const channelId = await pickChannel();
  const streamKey = `call:${channelId ?? quest.id}:1`;
  phoenix.ui.toast(`Farming heartbeat quest: ${questName}`);
  while (!state.stopped) {
    const res = await phoenix.discord.post(`/quests/${quest.id}/heartbeat`, {
      stream_key: streamKey,
      terminal: false,
    });
    if (!res.ok) throw new Error(`heartbeat failed (${res.status}): ${res.text()}`);
    const body = res.json<ProgressBody>();
    const progress = progressFromHeartbeat(body, t.name);
    phoenix.log.info(`[quest-farmer] ${questName}: ${progress}/${target}`);
    if (progress >= target || body.completed_at != null) {
      await phoenix.discord.post(`/quests/${quest.id}/heartbeat`, { stream_key: streamKey, terminal: true });
      if (!state.stopped) markQuestComplete(quest);
      break;
    }
    await sleep(30);
  }
}

async function farmGeneric(quest: Quest) {
  const questId = quest.id;
  const enrolledAtMs = new Date(quest.userStatus.enrolledAt ?? Date.now()).getTime();
  const startedAt = Date.now();
  phoenix.ui.toast(`Farming quest (task auto-detect): ${questId}`);
  let mode: "video" | "heartbeat" | null = null;
  let lastProgress = -1;
  let unchanged = 0;
  let videoCycles = 0;

  const fail = (why: string) => {
    state.failed[questId] = why;
    phoenix.log.error(`[quest-farmer] quest ${questId}: ${why}`);
    phoenix.ui.toast("Quest farm failed, see plugin log");
  };
  const complete = async (withTerminal: boolean) => {
    if (withTerminal) {
      await phoenix.discord.post(`/quests/${questId}/heartbeat`, { stream_key: `call:${questId}:1`, terminal: true });
    }
    markQuestComplete(quest);
  };

  while (!state.stopped) {
    if (Date.now() - startedAt > GENERIC_CAP_MS) {
      fail("3h cap reached without completing");
      return;
    }
    const elapsed = Math.floor((Date.now() - enrolledAtMs) / 1000);

    if (mode !== "heartbeat") {
      const res = await phoenix.discord.post(`/quests/${questId}/video-progress`, { timestamp: elapsed });
      if (res.ok) {
        mode = "video";
        const body = res.json<ProgressBody>();
        if (body.completed_at != null) {
          await complete(false);
          return;
        }
        videoCycles++;
        if (videoCycles % 6 === 0) {
          const hb = await phoenix.discord.post(`/quests/${questId}/heartbeat`, {
            stream_key: `call:${questId}:1`,
            terminal: false,
          });
          if (hb.ok) {
            const p = progressFromHeartbeat(hb.json<ProgressBody>(), null);
            if (p > 0) {
              phoenix.log.info(`[quest-farmer] quest ${questId}: actually a heartbeat task (progress ${p})`);
              mode = "heartbeat";
              lastProgress = p;
            }
          }
        }
        await sleep(25);
        continue;
      }
    }

    const res = await phoenix.discord.post(`/quests/${questId}/heartbeat`, {
      stream_key: `call:${questId}:1`,
      terminal: false,
    });
    if (res.ok) {
      if (mode === null) phoenix.log.info(`[quest-farmer] quest ${questId}: heartbeat task detected`);
      mode = "heartbeat";
      const body = res.json<ProgressBody>();
      const progress = progressFromHeartbeat(body, null);
      const completed = body.completed_at != null || body.completed === true;
      phoenix.log.info(`[quest-farmer] quest ${questId}: heartbeat progress ${progress}`);
      if (completed) {
        await complete(true);
        return;
      }
      if (progress > 0 && progress === lastProgress) {
        unchanged++;
        if (unchanged >= 3) {
          await complete(true);
          return;
        }
      } else {
        unchanged = 0;
      }
      lastProgress = progress;
    } else if (mode === null) {
      fail(`neither endpoint accepted this quest (heartbeat ${res.status})`);
      return;
    }
    await sleep(30);
  }
}

async function runFarm(mode: "manual" | "auto"): Promise<void> {
  if (state.running) {
    phoenix.ui.toast("Farm already running");
    return;
  }
  const quests = farmableQuests(mode);
  if (!quests.length) {
    phoenix.ui.toast(mode === "manual" ? "No farmable quests enrolled" : "Nothing to auto-farm");
    return;
  }
  state.stopped = false;
  state.pending = false;
  state.running = true;
  phoenix.ui.toast(`Farming ${quests.length} quest${quests.length === 1 ? "" : "s"}`);
  try {
    for (const quest of quests) {
      if (state.stopped) return;
      try {
        await farmQuest(quest);
      } catch (err) {
        phoenix.log.error(`[quest-farmer] quest ${quest.id} failed`, err);
        phoenix.ui.toast("A quest failed, see plugin log");
      }
    }
  } finally {
    state.running = false;
    if (state.pending && !state.stopped && farmableQuests("auto").length) {
      state.pending = false;
      runFarm("auto");
    }
  }
}

function maybeAutoRun(quest: Quest) {
  if (settings.enabled && questFarmable(quest)) {
    if (state.running) state.pending = true;
    else runFarm("auto");
  }
}

function sniffJson(value: unknown): unknown {
  if (typeof value !== "string") return null;
  const v = value.trim();
  if (!v.startsWith("{") && !v.startsWith("[")) return null;
  try {
    return JSON.parse(v);
  } catch (err) {
    return null;
  }
}

function normalizeStatus(raw: unknown): UserStatus | null {
  if (!raw || typeof raw !== "object") return null;
  const out: Loose = {};
  for (const [k, v] of Object.entries(raw)) out[k.replace(/_([a-z0-9])/g, (m, c: string) => c.toUpperCase())] = v;
  return out;
}

function ingestQuestItem(item: unknown, source: string) {
  if (!item || typeof item !== "object") return false;
  const it = item as Loose;
  const id = String(it.id ?? it.quest_id ?? it.questId ?? "");
  if (!/^\d+$/.test(id)) return false;
  let config = it.config ?? it.quest_config ?? it.questConfig ?? null;
  if (typeof config === "string") config = sniffJson(config);
  const hasConfig = !!(config && typeof config === "object");
  const status = normalizeStatus(it.user_status ?? it.userStatus ?? (hasConfig ? {} : it));
  if (!hasConfig && !(status && status.enrolledAt)) return false;
  const existing = state.quests[id];
  if (existing) {
    existing.userStatus = { ...existing.userStatus, ...(status ?? {}) };
    if (!existing.config && hasConfig) existing.config = config;
    return questFarmable(existing);
  }
  const quest: Quest = {
    id,
    config: hasConfig ? config : null,
    userStatus: status ?? { enrolledAt: new Date().toISOString(), progress: {} },
  };
  state.quests[id] = quest;
  return questFarmable(quest);
}

function ingestBackfillRows(table: string, rows: Loose[]) {
  let farmable = 0;
  for (const row of rows ?? []) {
    try {
      if (!row || typeof row !== "object") continue;
      const candidates: unknown[] = [row];
      for (const value of Object.values(row)) {
        const parsed = sniffJson(value);
        if (!parsed || typeof parsed !== "object") continue;
        candidates.push(parsed);
        if (!Array.isArray(parsed)) candidates.push({ ...row, ...parsed });
        else for (const item of parsed) candidates.push(item);
      }
      for (const candidate of candidates) {
        const items = Array.isArray(candidate) ? candidate : [candidate];
        for (const item of items) {
          if (ingestQuestItem(item, table)) farmable++;
        }
      }
    } catch (err) {
      phoenix.log.debug(`[quest-farmer] backfill row skipped (${table}): ${err}`);
    }
  }
  return farmable;
}

async function backfillFromCache() {
  let tables: string[] | null = null;
  try {
    const rows = await phoenix.stores.sql("SELECT name FROM sqlite_master WHERE type='table'");
    tables = rows
      .map((r) => r.name ?? r.Name ?? null)
      .filter((n): n is string => typeof n === "string" && /^[A-Za-z0-9_]+$/.test(n));
  } catch (err) {
    phoenix.log.debug(`[quest-farmer] sqlite_master unavailable: ${err}`);
  }
  const candidates = tables
    ? tables.filter((t) => /quest/i.test(t))
    : ["quests", "user_quests", "quest", "user_quest_status"];
  let farmable = 0;
  for (const table of candidates) {
    try {
      const rows = await phoenix.stores.sql(`SELECT * FROM ${table} LIMIT 50`);
      farmable += ingestBackfillRows(table, rows);
    } catch (err) {
      phoenix.log.debug(`[quest-farmer] backfill read failed (${table}): ${err}`);
    }
  }
  phoenix.log.info(`[quest-farmer] cache backfill: ${farmable} farmable quest entries (tables: ${candidates.join(", ") || "none"})`);
  return farmable;
}

const settings = phoenix.settings.define({
  enabled: {
    type: "switch",
    title: "Enable farming",
    description: "Automatically completes enrolled video, play and stream quests. Real-time paced, so a 10-minute video quest still takes ~10 minutes.",
    default: true,
  },
  channelId: {
    type: "text",
    title: "Channel ID for activity quests",
    description: "A DM or voice channel ID to use in the activity heartbeat stream_key. Leave empty to auto-detect one from the cache.",
    default: "",
  },
  run: {
    type: "button",
    title: "Run farm now",
    onPress() {
      runFarm("manual");
    },
  },
  scan: {
    type: "button",
    title: "Scan cache for quests",
    description: "Reads Phoenix's cache database for quest rows. This picks up quests you enrolled before the plugin was running.",
    onPress() {
      backfillFromCache().then((found) => {
        phoenix.ui.toast(found ? `Cache scan: ${found} farmable quest(s) found` : "No farmable quests in cache");
        if (found) {
          if (state.running) state.pending = true;
          else runFarm("auto");
        }
      });
    },
  },
  stop: {
    type: "button",
    title: "Stop farm",
    onPress() {
      state.stopped = true;
      phoenix.ui.toast("Farm stopping after the current step");
    },
  },
  list: {
    type: "button",
    title: "Show known quests",
    onPress() {
      const quests = Object.values(state.quests);
      const sections: Phoenix.PageSection[] = quests.length
        ? quests.map((q) => {
            const t = taskOf(q);
            const us = q.userStatus ?? {};
            const done = us.progress?.[t?.name ?? ""]?.value;
            const status = [
              t ? `${t.name} ${done != null ? `${done}/${t.data.target}` : "not started"}` : q.config ? "unsupported task" : "task auto-detect",
              isComplete(q) ? "completed" : us.enrolledAt || us.enrolled_at ? "enrolled" : "not enrolled",
              state.failed[q.id] ? `failed: ${state.failed[q.id]}` : "",
            ].filter(Boolean).join(" • ");
            return { type: "text", title: questLabel(q), text: status };
          })
        : [
            {
              type: "text",
              title: "No quests seen yet",
              text: "Quests are discovered when you enroll (the moment the client POSTs the enrollment) or from gateway events if this build exposes them. Enroll a quest in the Quests page, then come back.",
            },
          ];
      phoenix.ui.openPage({ title: "Quests", sections });
    },
  },
});

safe("quest gateway", () => {
  const sig = QUEST_EVENTS.map((name) => phoenix.gateway[name]).find((candidate) => candidate);
  if (!sig) {
    phoenix.log.warn("[quest-farmer] no quest gateway event exposed by this build, relying on enrollment hooks");
    return;
  }
  phoenix.on(sig, (payload) => {
    try {
      const p = (payload ?? {}) as Loose;
      const quests: Quest[] = Array.isArray(p.quests) ? p.quests : p.quest ? [p.quest] : p.id && p.config ? [p as Quest] : [];
      let farmable = false;
      for (const q of quests) {
        if (!q || !q.id) continue;
        state.quests[q.id] = q;
        if (questFarmable(q)) farmable = true;
      }
      if (farmable && settings.enabled) {
        if (state.running) state.pending = true;
        else runFarm("auto");
      }
    } catch (err) {
      phoenix.log.error("[quest-farmer] quest event handling failed", err);
    }
  });
});

safe("enroll hooks", () => {
  const filter = { method: "POST", pathSuffix: "/enroll" };

  phoenix.discord.onRequest(filter, (req) => {
    phoenix.log.info("[quest-farmer] quest enrollment detected:", req.path);
  });

  phoenix.discord.onResponse(filter, async (res) => {
    try {
      if (res.status >= 300) return;
      const body = res.json<Loose>();
      const questId: string | undefined = body?.quest_id ?? body?.questId ?? (res.path.match(/\/quests\/(\d+)\/enroll/) ?? [])[1];
      if (!questId) return;
      const existing = state.quests[questId];
      const quest: Quest = existing && existing.config
        ? existing
        : {
            id: questId,
            config: null,
            userStatus: {
              enrolledAt: body?.enrolled_at ?? body?.enrolledAt ?? new Date().toISOString(),
              completedAt: body?.completed_at ?? body?.completedAt ?? null,
              progress: body?.progress ?? {},
            },
          };
      state.quests[questId] = quest;
      phoenix.log.info("[quest-farmer] quest captured from enrollment:", questId, quest.config ? "(full config)" : "(configless, task auto-detect)");
      maybeAutoRun(quest);
    } catch (err) {
      phoenix.log.error("[quest-farmer] enroll response handling failed", err);
    }
  });
});

safe("cache backfill", () => {
  backfillFromCache()
    .then((found) => {
      if (found && farmableQuests("auto").length) {
        if (state.running) state.pending = true;
        else runFarm("auto");
      }
    })
    .catch((err) => phoenix.log.error("[quest-farmer] backfill failed", err));
});

phoenix.onUnload(() => {
  state.stopped = true;
});
