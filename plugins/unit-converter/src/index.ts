const settings = phoenix.settings.define({
  units: {
    type: "select",
    title: "Convert to",
    options: [{ value: "imperial", label: "Imperial" }, { value: "metric", label: "Metric" }],
    default: "imperial",
  },
});

const rules = {
  metric: [
    [/^°?f$/i, (n: number) => rounded((n - 32) * 5 / 9, "°C")],
    [/^(?:ft|feet|foot|')$/i, (n: number, extra: number) => rounded(n * 0.3048 + extra * 0.0254, "m")],
    [/^(?:in|inch(?:es)?|")$/i, (n: number) => rounded(n * 2.54, "cm")],
    [/^(?:lbs?|pounds?)$/i, (n: number, extra: number) => rounded(n * 0.45359237 + extra * 0.028349523125, "kg")],
    [/^(?:ozs?|ounces?)$/i, (n: number) => rounded(n * 28.349523125, "g")],
    [/^m(?:p|\/)h$/i, (n: number) => rounded(n * 1.609344, "km/h")],
    [/^(?:mi|miles?)$/i, (n: number) => rounded(n * 1.609344, "km")],
  ],
  imperial: [
    [/^°?c$/i, (n: number) => rounded(n * 9 / 5 + 32, "°F")],
    [/^(?:cm|centimet(?:er|re)s?)$/i, (n: number) => rounded(n / 2.54, "in")],
    [/^(?:m|met(?:er|re)s?)$/i, (n: number) => {
      const total = Math.round(Math.abs(n) / 0.0254 * 100) / 100;
      const feet = Math.floor(total / 12);
      return `${n < 0 ? "-" : ""}${feet} ft ${rounded(total - feet * 12, "in")}`;
    }],
    [/^(?:kms?|kilomet(?:er|re)s?)$/i, (n: number) => rounded(n / 1.609344, "mi")],
    [/^(?:g|grams?)$/i, (n: number) => rounded(n / 28.349523125, "oz")],
    [/^(?:kg|kilograms?|kilos?)$/i, (n: number) => rounded(n / 0.45359237, "lb")],
    [/^(?:km\/h|kmph|kph|kilomet(?:er|re)s?\/?h)$/i, (n: number) => rounded(n / 1.609344, "mph")],
  ],
} satisfies Record<string, [RegExp, (n: number, extra: number) => string][]>;

function rounded(n: number, unit: string) {
  return `${Number(n.toFixed(2))} ${unit}`;
}

function convert(text: string) {
  return text.replace(/https?:\/\/[^\s<>]+|(?<![\w.])(-?\d+(?:\.\d+)?)[ \t]*(°?[a-z]+(?:\/[a-z]+)?|['"])(?:[ \t]*(\d+(?:\.\d+)?)[ \t]*(in(?:ch(?:es)?)?|ozs?|ounces?|"))?(?!\w)/gi,
    (original, amount?: string, unit?: string, extra?: string, extraUnit?: string) => {
      if (!amount || !unit || !Number.isFinite(Number(amount))) return original;
      const rule = rules[settings.units].find(([pattern]) => pattern.test(unit));
      if (!rule) return original;
      const compound = extraUnit && (
        /^(?:ft|feet|foot|')$/i.test(unit) && /^(?:in|inch(?:es)?|")$/i.test(extraUnit)
        || /^(?:lbs?|pounds?)$/i.test(unit) && /^(?:ozs?|ounces?)$/i.test(extraUnit)
      );
      if (extra && !compound) return original;
      const remainder = Number(extra ?? 0) * (Number(amount) < 0 ? -1 : 1);
      if (!Number.isFinite(remainder)) return original;
      return rule[1](Number(amount), remainder);
    });
}

phoenix.ui.addMessageAction({
  label: "Convert Units",
  visible: ({ message }) => Boolean(message?.content),
  async onPress({ message }) {
    if (!message) return;
    const converted = convert(message.content);
    if (converted === message.content) {
      phoenix.ui.toast("No measurements to convert.");
      return;
    }
    if (await phoenix.ui.showSheet({
      title: "Converted message",
      text: converted,
      options: ["Copy"],
    }) === 0) phoenix.ui.copy(converted);
  },
});
