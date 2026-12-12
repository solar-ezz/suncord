const settings = phoenix.settings.define({
  name: {
    type: "text",
    title: "Signature",
    description: "The signature that will be added to the end of your messages",
    default: "a chronic discord user",
  },
  textHeader: {
    type: "text",
    title: "Header",
    description: "What header to preface text with",
    default: ">",
  },
  showIcon: {
    type: "switch",
    title: "Show composer button",
    description: "Show a button for toggling the signature in the message box (applies when the plugin is reloaded)",
    default: true,
  },
});

const STATE_KEY = "enabled";

const mark =
  "M2 4.621a.5.5 0 0 1 .854-.353l6.01 6.01c.126.126.17.31.15.487a2 2 0 1 0 1.751-1.751a.59.59 0 0 1-.487-.15l-6.01-6.01A.5.5 0 0 1 4.62 2H11a9 9 0 0 1 8.468 12.054l2.24 2.239a1 1 0 0 1 0 1.414l-4 4a1 1 0 0 1-1.415 0l-2.239-2.239A9 9 0 0 1 2 11z";

function icon(active: boolean): string {
  const slash = active ? "" : '<path d="M4 20 20 4" stroke="currentColor" stroke-width="2" stroke-linecap="round" fill="none"/>';
  return `<svg width="20" height="20" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 21.333"><path fill="currentColor" d="${mark}"/>${slash}</svg>`;
}

function enabled(): boolean {
  return phoenix.storage.get<boolean>(STATE_KEY) ?? true;
}

function label(): string {
  return enabled() ? "Disable Signature" : "Enable Signature";
}

let button: Phoenix.ButtonRemover | undefined;

function setEnabled(value: boolean): void {
  phoenix.storage.set(STATE_KEY, value);
  button?.update({ icon: icon(value), label: label() });
}

phoenix.messages.onSend(text => {
  if (!enabled() || !text.trim()) return;
  const header = settings.textHeader ? `${settings.textHeader} ` : "";
  return `${text}\n${header}${settings.name}`;
});

if (settings.showIcon) {
  button = phoenix.ui.addComposerButton({
    icon: icon(enabled()),
    label: label(),
    onPress: () => setEnabled(!enabled()),
  });
}

phoenix.commands.register({
  name: "signature",
  description: "Toggle your signature",
  options: [{ name: "value", description: "Toggle your signature (default is toggle)", type: "boolean" }],
  execute(_args, ctx) {
    const value = ctx.options?.value;
    setEnabled(typeof value === "boolean" ? value : !enabled());
    ctx.reply(enabled() ? "Signature enabled!" : "Signature disabled!");
  },
});
