type LoopTarget = "video" | "voiceMessages";

const held = new Map<LoopTarget, Phoenix.Remover>();

const sync = (target: LoopTarget, on: boolean) => {
  const stop = held.get(target);
  if (on && !stop && phoenix.ui.loopMedia) {
    held.set(target, phoenix.ui.loopMedia(target));
  } else if (!on && stop) {
    stop();
    held.delete(target);
  }
};

const settings = phoenix.settings.define({
  video: {
    type: "switch",
    title: "Loop video attachments",
    description: "Restart videos from the beginning instead of stopping at the end",
    default: true,
    onChange: (on) => sync("video", on),
  },
  voiceMessages: {
    type: "switch",
    title: "Loop voice messages",
    description: "Replay voice messages continuously until paused",
    default: true,
    onChange: (on) => sync("voiceMessages", on),
  },
});

if (!phoenix.ui.loopMedia) phoenix.log.warn("media loop needs Desktop Phoenix");
sync("video", settings.video);
sync("voiceMessages", settings.voiceMessages);
