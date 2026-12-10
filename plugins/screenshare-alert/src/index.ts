interface VoiceState {
  user_id?: string;
  channel_id?: string | null;
  self_stream?: boolean;
  self_video?: boolean;
  member?: { nick?: string | null; user?: { username?: string; global_name?: string | null } };
}
type Kind = "stream" | "video";

const settings = phoenix.settings.define({
  stream: { type: "switch", title: "Screen share alerts", default: true },
  video: { type: "switch", title: "Camera alerts", default: true },
  ignoreSelf: { type: "switch", title: "Ignore my own", default: true },
  onlyMyChannel: { type: "switch", title: "Only my voice channel", default: true },
  cooldownS: { type: "number", title: "Seconds before the same person alerts again", default: 30 },
});

const sig = (phoenix.gateway.voiceStateUpdate ?? phoenix.gateway.VOICE_STATE_UPDATE) as Phoenix.Sig<VoiceState> | undefined;
const states = new Map<string, { stream: boolean; video: boolean; channel: string | null }>();
const lastAlert = new Map<string, number>();
let myId: string | null = null;
phoenix.discord
  .me()
  .then((u) => {
    myId = u?.id ?? null;
  })
  .catch(() => {});

const name = (s: VoiceState) =>
  s.member?.nick || s.member?.user?.global_name || s.member?.user?.username || `User ${s.user_id}`;

function alert(s: VoiceState, kind: Kind) {
  const key = `${s.user_id}:${kind}`;
  const now = Date.now();
  if (now - (lastAlert.get(key) ?? 0) < Math.max(0, settings.cooldownS) * 1000) return;
  lastAlert.set(key, now);
  phoenix.ui.notify({
    title: kind === "stream" ? "Screen share started" : "Camera on",
    body: `${name(s)} ${kind === "stream" ? "started sharing their screen" : "turned on their camera"}`,
    accent: kind === "stream" ? 0xff5865f2 : 0xff3ba55c,
  });
}

if (!sig) {
  phoenix.log.warn("VOICE_STATE_UPDATE is not in this Phoenix build; screenshare-alert stays idle");
} else {
  phoenix.on(sig, (s) => {
    if (!s?.user_id) return;
    const before = states.get(s.user_id) ?? { stream: false, video: false, channel: null };
    const now = { stream: !!s.self_stream, video: !!s.self_video, channel: s.channel_id ?? null };
    states.set(s.user_id, now);
    if (!now.channel) return;
    if (s.user_id === myId && settings.ignoreSelf) return;
    const mine = myId ? states.get(myId)?.channel : null;
    if (settings.onlyMyChannel && (!mine || mine !== now.channel)) return;
    if (settings.stream && now.stream && !before.stream) alert(s, "stream");
    if (settings.video && now.video && !before.video) alert(s, "video");
  });
}
