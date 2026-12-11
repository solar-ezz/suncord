const engines = {
  Google: "https://www.google.com/search?q=",
  Bing: "https://www.bing.com/search?q=",
  Yahoo: "https://search.yahoo.com/search?p=",
  DuckDuckGo: "https://duckduckgo.com/?q=",
  Baidu: "https://www.baidu.com/s?wd=",
  Yandex: "https://yandex.com/search/?text=",
  Ecosia: "https://www.ecosia.org/search?q=",
  Ask: "https://www.ask.com/web?q=",
  AOL: "https://search.aol.com/aol/search?q=",
  LetMeGoogleThatForYou: "https://letmegooglethat.com/?q=",
};

const settings = phoenix.settings.define({
  hyperlink: { type: "switch", title: "Use the search query as link text", default: false },
  embed: { type: "switch", title: "Allow link previews", default: true },
  defaultEngine: {
    type: "select",
    title: "Search engine",
    options: (Object.keys(engines) as (keyof typeof engines)[]).map(value => ({ value, label: value })),
    default: "Google",
  },
  customEngineURL: {
    type: "text",
    title: "Custom search URL",
    description: "An HTTP or HTTPS search URL ending just before the query. Leave empty to use the selected engine.",
    default: "",
  },
});

phoenix.commands.register({
  name: "googlethat",
  description: "Send a link for a web search.",
  options: [{ name: "input", description: "Search query", type: "text", required: true }],
  execute(args, context) {
    const input = context.options?.input;
    const query = (typeof input === "string" ? input : args).trim();
    if (!query) {
      phoenix.ui.toast("Enter a search query.");
      return;
    }
    const base = settings.customEngineURL.trim() || engines[settings.defaultEngine];
    if (!/^https?:\/\/[a-z0-9.-]+(?::\d+)?(?:[/?#][^\s<>]*)?$/i.test(base)) {
      phoenix.ui.toast("Enter a valid HTTP or HTTPS custom search URL.");
      return;
    }
    const url = (base + encodeURIComponent(query)).replace(/[()]/g, char => char === "(" ? "%28" : "%29");
    const destination = settings.embed ? url : `<${url}>`;
    const label = query.replace(/([\\[\]*_`~|])/g, "\\$1").replace(/@/g, "@\u200b");
    return settings.hyperlink ? `[${label}](${destination})` : destination;
  },
});
