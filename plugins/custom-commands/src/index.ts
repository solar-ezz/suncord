type Tag = { name: string; message: string };
const storeKey = "tags";
const tags = new Map<string, { tag: Tag; remove: Phoenix.Remover }>();
const argument = /\{\{\s*([a-z0-9_-]+)\s*(?:=([^{}]*))?\}\}/gi;
const validName = /^[a-z0-9_-]{1,32}$/;

function register(tag: Tag) {
  const fields = new Map<string, string | undefined>();
  for (const [, raw, fallback] of tag.message.matchAll(argument)) {
    const name = raw.toLowerCase();
    if (name === "ephemeral" || !validName.test(name)) {
      throw new Error("Template arguments must be 1–32 characters and cannot be named ephemeral.");
    }
    if (!fields.has(name)) fields.set(name, fallback?.trim());
  }
  if (fields.size > 24) throw new Error("A tag can have at most 24 template arguments.");
  const options: Phoenix.CommandOption[] = [...fields].map(([name, fallback]) => ({
    name,
    description: `Value for ${name}`,
    type: "text",
    required: fallback === undefined,
  }));
  options.sort((left, right) => Number(Boolean(right.required)) - Number(Boolean(left.required)));
  options.push({ name: "ephemeral", description: "Show the response only to you", type: "boolean" });
  return phoenix.commands.register({
    name: tag.name,
    description: `Send the ${tag.name} tag`,
    options,
    execute(_, context) {
      const response = tag.message.replace(argument, (match, raw: string, fallback?: string) => {
        const value = context.options?.[raw.toLowerCase()];
        return typeof value === "string" ? value : fallback?.trim() ?? match;
      }).replaceAll("\\n", "\n");
      if (context.options?.ephemeral) {
        context.reply(response);
        return;
      }
      return response;
    },
  });
}

function save() {
  phoenix.storage.set(storeKey, [...tags.values()].map(({ tag }) => tag));
}

const nameOption: Phoenix.CommandOption = {
  name: "name", description: "The slash command name", type: "text", required: true,
};
const messageOption: Phoenix.CommandOption = {
  name: "message", description: "The response template, with optional {{arguments}}", type: "text", required: true,
};

phoenix.commands.register({
  name: "tags",
  description: "Manage custom slash commands",
  subcommands: [
    { name: "create", description: "Create a reusable command", options: [nameOption, messageOption] },
    { name: "edit", description: "Change a saved command’s response", options: [nameOption, messageOption] },
    { name: "list", description: "List your saved commands" },
    { name: "delete", description: "Remove a saved command", options: [nameOption] },
  ],
  execute(_, context) {
    const action = context.subcommand?.[0];
    if (action === "list") {
      const names = [...tags.keys()].sort();
      context.reply(names.length ? names.map(name => `/${name}`).join("\n") : "No tags yet. Use /tags create.");
      return;
    }
    const name = String(context.options?.name ?? "").trim().toLowerCase();
    if (!validName.test(name) || name === "tags") {
      context.reply("Choose a name containing 1–32 letters, numbers, hyphens or underscores.");
      return;
    }
    const prior = tags.get(name);
    if (action !== "create" && !prior) {
      context.reply(`No saved tag named /${name}.`);
      return;
    }
    if (action === "delete" && prior) {
      tags.delete(name);
      try {
        save();
      } catch {
        tags.set(name, prior);
        context.reply("Could not save the deletion.");
        return;
      }
      prior.remove();
      context.reply(`Deleted /${name}.`);
      return;
    }
    if (action === "create" && (prior || phoenix.commands.list().some(command => command.name === name))) {
      context.reply(`/${name} already exists. Use a different name or edit the saved tag.`);
      return;
    }
    const message = String(context.options?.message ?? "");
    if (!message.trim()) {
      context.reply("Enter a message template.");
      return;
    }
    const tag = { name, message };
    let remove: Phoenix.Remover | undefined;
    try {
      prior?.remove();
      remove = register(tag);
      tags.set(name, { tag, remove });
      save();
    } catch (error) {
      remove?.();
      tags.delete(name);
      if (prior) tags.set(name, { tag: prior.tag, remove: register(prior.tag) });
      context.reply(error instanceof Error ? error.message : "Could not save the tag.");
      return;
    }
    context.reply(`Saved /${name}.`);
  },
});

for (const tag of phoenix.storage.get<Tag[]>(storeKey) ?? []) {
  if (!validName.test(tag.name) || tag.name === "tags" || tags.has(tag.name)) continue;
  if (phoenix.commands.list().some(command => command.name === tag.name)) continue;
  tags.set(tag.name, { tag, remove: register(tag) });
}
