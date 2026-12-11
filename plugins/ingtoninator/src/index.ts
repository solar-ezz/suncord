const icon = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill="none" stroke="currentColor" stroke-linecap="round" stroke-width="2" d="M12 4v16M8 4h8M8 20h8M19 8v6m-3-3h6"/></svg>';
let button: Phoenix.ButtonRemover | undefined;

const settings = phoenix.settings.define({
  showIcon: {
    type: "switch",
    title: "Show composer toggle",
    default: true,
    onChange: () => syncButton(),
  },
  mode: {
    type: "select",
    title: "Message transformation",
    options: [{ value: "on", label: "On" }, { value: "off", label: "Off" }],
    default: "on",
    onChange: () => syncButton(),
  },
});

function syncButton() {
  if (!settings.showIcon) {
    button?.();
    button = undefined;
    return;
  }
  const active = settings.mode === "on";
  const label = active ? "Disable Ingtoninator" : "Enable Ingtoninator";
  if (button) {
    button.update({ label, tint: active ? 0xff23a55a : null });
    return;
  }
  button = phoenix.ui.addComposerButton({
    icon,
    label,
    tint: active ? 0xff23a55a : undefined,
    onPress() {
      settings.mode = settings.mode === "on" ? "off" : "on";
      syncButton();
    },
  });
}

syncButton();

const suffix = "ington";
phoenix.messages.onSend(text => {
  if (settings.mode !== "on") return;
  const words = Array.from(text.matchAll(/https?:\/\/[^\s<>]+|<a?:[^:>]+:\d+>|[\p{L}]+/giu))
    .filter(([word]) => /^\p{L}+$/u.test(word) && !/^(?:i)$/i.test(word) && !/[aeouy]$/i.test(word));
  const match = words[Math.floor(Math.random() * words.length)];
  if (!match || match.index === undefined) return;
  const word = match[0];
  const lower = word.toLowerCase();
  let overlap = suffix.length;
  while (overlap > 0 && !lower.endsWith(suffix.slice(0, overlap))) overlap--;
  const ending = suffix.slice(overlap);
  const at = match.index + word.length;
  return text.slice(0, at) + (word === word.toUpperCase() ? ending.toUpperCase() : ending) + text.slice(at);
});
