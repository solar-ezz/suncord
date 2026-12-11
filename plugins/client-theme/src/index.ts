const themes = phoenix.themes;
if (!themes?.supported()) throw new Error("Native themes are unavailable on this Phoenix build.");

const defaultColor = "313338";
const presets = [
  "1e1514", "172019", "13171b", "1c1c28", "402d2d", "3a483d", "344242",
  "313d4b", "2d2f47", "322b42", "3c2e42", "422938", "b6908f", "bfa088",
  "d3c77d", "86ac86", "88aab3", "8693b5", "8a89ba", "ad94bb",
];

function luminance(rgb: number[]) {
  const [red, green, blue] = rgb.map(value => {
    const channel = value / 255;
    return channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4;
  });
  return red * 0.2126 + green * 0.7152 + blue * 0.0722;
}

function blend(rgb: number[], target: number, amount: number) {
  return rgb.map(channel => Math.round(channel + (target - channel) * amount));
}

function mix(rgb: number[], target: number, amount: number) {
  const channels = blend(rgb, target, amount);
  return `#${channels.map(channel => channel.toString(16).padStart(2, "0")).join("")}`;
}

function apply(value: string = settings.customColor, preset: string = settings.color, mode: string = settings.mode): void {
  const color = (preset === "custom" ? value : preset).trim().replace(/^#/, "");
  if (!/^[\da-f]{6}$/i.test(color)) {
    phoenix.ui.toast("Enter a six-digit hex color, such as #313338.");
    return;
  }
  const rgb = [0, 2, 4].map(index => Number.parseInt(color.slice(index, index + 2), 16));
  const light = mode === "light" || (mode === "auto" && luminance(rgb) >= 0.179);
  const background = light ? 255 : 0;
  let base = rgb;
  for (let step = 1; light ? luminance(base) < 0.42 : luminance(base) > 0.11; step++) {
    base = blend(rgb, background, step / 20);
  }
  const target = light ? 0 : 255;
  const palette = {
    "bg-primary": mix(base, background, 0),
    "bg-secondary": mix(base, 0, 0.12),
    "bg-tertiary": mix(base, 0, 0.22),
    "bg-elevated": mix(base, 255, 0.10),
    "text-normal": light ? "#111214" : "#ffffff",
    "text-muted": mix(base, target, 0.83),
    "ui-border-color": mix(base, target, 0.24),
  };
  if (!themes?.setCss(`${light ? "/* @mode light */ " : ""}:root {
    ${Object.entries(palette).map(([name, value]) => `--${name}: ${value};`).join("\n")}
  }`)) {
    phoenix.ui.toast("Phoenix could not apply the client color.");
  }
}

const settings = phoenix.settings.define({
  color: {
    type: "select",
    title: "Theme color",
    default: defaultColor,
    options: [
      { value: defaultColor, label: "Default (#313338)" },
      { value: "custom", label: "Custom color" },
      ...presets.map(value => ({ value, label: `#${value.toUpperCase()}` })),
    ],
    onChange: changeColor,
  },
  customColor: {
    type: "text",
    title: "Custom hex color",
    description: "Used when Theme color is set to Custom color.",
    default: "#313338",
    onChange: changeCustomColor,
  },
  mode: {
    type: "select",
    title: "Text contrast",
    default: "auto",
    options: [
      { value: "auto", label: "Automatic" },
      { value: "dark", label: "Light text" },
      { value: "light", label: "Dark text" },
    ],
    onChange: changeMode,
  },
  resetColor: {
    type: "button",
    title: "Reset theme color",
    onPress: resetColor,
  },
});

apply();

function changeColor(value: string): void {
  apply(settings.customColor, value);
}

function changeCustomColor(value: string): void {
  apply(value);
}

function changeMode(value: string): void {
  apply(settings.customColor, settings.color, value);
}

function resetColor(): void {
  settings.color = defaultColor;
  settings.mode = "auto";
  apply();
}
