const engines: { name: string; description: string; url: (query: string) => string }[] = [
  { name: "google", description: "Google it", url: (q) => `https://www.google.com/search?q=${q}` },
  { name: "ddg", description: "DuckDuckGo it", url: (q) => `https://duckduckgo.com/?q=${q}` },
  { name: "lmgtfy", description: "Let me Google that for you", url: (q) => `https://letmegooglethat.com/?q=${q}` },
];

for (const engine of engines) {
  phoenix.commands.register({
    name: engine.name,
    description: engine.description,
    execute(args) {
      const query = args.trim();
      if (query) return engine.url(encodeURIComponent(query));
    },
  });
}
