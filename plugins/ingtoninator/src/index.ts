// Desktop Phoenix draws a composer button from SVG source, a phone from its own icon set.
const DESKTOP = phoenix.platform === "windows" || phoenix.platform === "linux" || phoenix.platform === "macos";
const SVG =
  '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path transform="translate(351 -153)" d="M-177.7,334.5c6.3-2.3,12.6-5.2,19.8-8.6c31.9-16.4,51.7-41.7,51.7-41.7s-32.5,0.6-64.4,17 c-4,1.7-7.5,4-10.9,5.7c5.7-7.5,12.1-16.4,18.7-25c25-37.1,31.3-77.3,31.3-77.3s-34.8,21-59.2,58.6c-5.2,7.5-9.8,14.9-13.8,22.7 c1.1-10.3,1.1-22.1,1.1-33.6c0-50-19.8-91.1-19.8-91.1s-19.8,40.5-19.8,91.1c0,12.1,0.6,23.3,1.1,33.6c-4-7.5-8.6-14.9-13.8-22.7 c-25-37.1-59.2-58.6-59.2-58.6s6.3,40,31.3,77.3c6.3,9.2,12.1,17.5,18.7,25c-3.4-2.3-7.5-4-10.9-5.7c-31.9-16.4-64.4-17-64.4-17 s19.8,25.6,51.7,41.7c6.9,3.4,13.2,6.3,19.8,8.6c-4,0.6-8,1.1-12.1,2.3c-30.5,6.4-53.2,23.9-53.2,23.9s27.3,7.5,58.6,1.1 c9.8-2.3,19.8-4.6,27.3-7.5c-1.1,1.1,15.8-8.6,21.6-14.4v60.4h8.6v-61.8c6.3,6.3,22.7,16.4,22.1,14.9c8,2.9,17.5,5.2,27.3,7.5 c30.8,6.3,58.6-1.1,58.6-1.1s-22.1-17.5-53.4-23.8C-169.6,335.7-173.7,335.1-177.7,334.5z"/></svg>';
const ICON = DESKTOP ? SVG : "res://ic_mana_puzzle_piece_plus";
const GREEN = 0xff23a55a;
const RED = 0xfff23f43;

interface WordMatch {
  word: string;
  startIndex: number;
}

const settings = phoenix.settings.define({
  showIcon: {
    type: "switch",
    title: "Show composer button",
    description: "A button to toggle the Ingtoninator",
    default: true,
    onChange: () => syncButton(),
  },
  isEnabled: {
    type: "switch",
    title: "Enabled",
    description: "Enable or disable the Ingtoninator",
    default: true,
    onChange(value) {
      setEnabled(value);
    },
  },
});

// The composer button flips this without being able to move the switch, the same split
// spoiler-mode has: the switch seeds the state, then the last one touched wins.
let enabled = phoenix.storage.get<boolean>("enabled") ?? settings.isEnabled;

const setEnabled = (value: boolean) => {
  enabled = value;
  phoenix.storage.set("enabled", value);
  syncButton();
};

const isLegal = (word: string): boolean => {
  if (word === "i" || word === "I") return false;
  return !["a", "e", "o", "u", "y"].includes(word.slice(-1).toLowerCase());
};

const getWords = (text: string): WordMatch[] => {
  const linked = new Set<number>();
  for (const match of text.matchAll(/https?:\/\/[^\s]+\.[^\s]+/g)) {
    const start = match.index ?? 0;
    for (let i = start; i < start + match[0].length; i++) linked.add(i);
  }
  return Array.from(text.matchAll(/\p{L}+/gu), (match) => ({
    word: match[0],
    startIndex: match.index ?? 0,
  })).filter((match) => !linked.has(match.startIndex));
};

const chooseRandomWord = (text: string): WordMatch | null => {
  const words = getWords(text);
  while (words.length > 0) {
    const index = Math.floor(Math.random() * words.length);
    if (isLegal(words[index].word)) return words[index];
    words.splice(index, 1);
  }
  return null;
};

const ington = (word: string): string => {
  if (word.endsWith("INGTON")) return "";
  if (word.endsWith("INGTO")) return "N";
  if (word.endsWith("INGT")) return "ON";
  if (word.endsWith("ING")) return "TON";
  if (word.endsWith("IN")) return "GTON";
  if (word.endsWith("I")) return "NGTON";
  return "INGTON";
};

const label = () => (enabled ? "Ingtoninator Enabled" : "Ingtoninator Disabled");

// Equicord hides the button with showIcon and restarts. Here it is added and removed live.
let button: Phoenix.ButtonRemover | null = null;

const syncButton = () => {
  if (!settings.showIcon) {
    button?.();
    button = null;
    return;
  }
  const patch = { icon: ICON, label: label(), tint: enabled ? GREEN : RED };
  if (button) {
    button.update(patch);
    return;
  }
  button = phoenix.ui.addComposerButton({
    ...patch,
    onPress() {
      setEnabled(!enabled);
      phoenix.ui.toast(label());
    },
  });
};
syncButton();

phoenix.messages.onSend((text) => {
  if (!enabled || !text.trim()) return;
  const match = chooseRandomWord(text);
  if (!match) return;
  const upper = match.word.toUpperCase();
  let insertion = ington(upper);
  if (match.word !== upper) insertion = insertion.toLowerCase();
  const at = match.startIndex + match.word.length;
  return text.slice(0, at) + insertion + text.slice(at);
});
