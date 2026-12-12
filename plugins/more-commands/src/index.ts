const settings = phoenix.settings.define({
  addFreakyEnding: { type: "switch", title: "Freaky ending", description: "Add 👅 or ❤️ at the end", default: false },
  uwuEveryMessage: { type: "switch", title: "Uwuify every message", description: "Make every single message uwuified", default: false },
});

let myId: string | null = null;
phoenix.discord.me().then(user => { myId = user?.id ?? null; }, () => {});
phoenix.onAccountSwitch(id => { myId = id; });

const rand = (min: number, max: number) => Math.floor(Math.random() * (max - min + 1)) + min;
const pick = <T,>(list: readonly T[]): T => list[Math.floor(Math.random() * list.length)];

const endings = [
    "rawr x3",
    "OwO",
    "UwU",
    "o.O",
    "-.-",
    ">w<",
    "(⑅˘꒳˘)",
    "(ꈍᴗꈍ)",
    "(˘ω˘)",
    "(U ᵕ U❁)",
    "σωσ",
    "òωó",
    "(///ˬ///✿)",
    "(U ﹏ U)",
    "( ͡o ω ͡o )",
    "ʘwʘ",
    ":3",
    ":3", // important enough to have twice
    ":3", // important enough to have thrice
    "XD",
    "nyaa~~",
    "mya",
    ">_<",
    "😳",
    "🥺",
    "😳😳😳",
    "rawr",
    "^^",
    "^^;;",
    "(ˆ ﻌ ˆ)♡",
    "^•ﻌ•^",
    "/(^•ω•^)",
    "(✿oωo)"
];
const replacements: [string, string][] = [
  ["small", "smol"], ["cute", "kawaii"], ["fluff", "floof"], ["love", "luv"],
  ["stupid", "baka"], ["what", "nani"], ["meow", "nya"], ["hello", "hewwo"],
];

function replaceWords(input: string): string | false {
  let replaced = false;
  let out = input;
  for (const [from, to] of replacements) {
    const pattern = new RegExp(`\\b${from}\\b`, "gi");
    if (pattern.test(out)) {
      out = out.replace(new RegExp(`\\b${from}\\b`, "gi"), to);
      replaced = true;
    }
  }
  return replaced ? out : false;
}

function uwuify(message: string): string {
  const words = message.match(/\S+|\s+/g);
  if (!words) return "";
  let answer = "";
  for (const word of words) {
    if (word.split("").every(char => char === word[0]) || word.startsWith("https://")) {
      answer += word;
      continue;
    }
    const replaced = replaceWords(word);
    answer += replaced === false ? word.replace(/n(?=[aeo])/g, "ny").replace(/l|r/g, "w") : replaced;
  }
  return `${answer} ${pick(endings)}`;
}

const mock = (input: string) => input.split("").map((char, index) => (index % 2 ? char.toUpperCase() : char.toLowerCase())).join("");

const charMap: Record<string, string> = {
    q: "𝓺", w: "𝔀", e: "𝓮", r: "𝓻", t: "𝓽", y: "𝔂", u: "𝓾", i: "𝓲", o: "𝓸", p: "𝓹",
    a: "𝓪", s: "𝓼", d: "𝓭", f: "𝓯", g: "𝓰", h: "𝓱", j: "𝓳", k: "𝓴", l: "𝓵", z: "𝔃",
    x: "𝔁", c: "𝓬", v: "𝓿", b: "𝓫", n: "𝓷", m: "𝓶", Q: "𝓠", W: "𝓦", E: "𝓔", R: "𝓡",
    T: "𝓣", Y: "𝓨", U: "𝓤", I: "𝓘", O: "𝓞", P: "𝓟", A: "𝓐", S: "𝓢", D: "𝓓", F: "𝓕",
    G: "𝓖", H: "𝓗", J: "𝓙", K: "𝓚", L: "𝓛", Z: "𝓩", X: "𝓧", C: "𝓒", V: "𝓥", B: "𝓑",
    N: "𝓝", M: "𝓜",
};
function makeFreaky(text: string): string {
  let out = (text.trim() || "freaky").split("").map(char => charMap[char] || char).join("");
  if (settings.addFreakyEnding) out += Math.random() < 0.25 ? " 👅" : " ❤️";
  return out;
}

const morseMap: Record<string, string> = {
  A: ".-", B: "-...", C: "-.-.", D: "-..", E: ".", F: "..-.", G: "--.", H: "....", I: "..", J: ".---",
  K: "-.-", L: ".-..", M: "--", N: "-.", O: "---", P: ".--.", Q: "--.-", R: ".-.", S: "...", T: "-",
  U: "..-", V: "...-", W: ".--", X: "-..-", Y: "-.--", Z: "--..",
  "0": "-----", "1": ".----", "2": "..---", "3": "...--", "4": "....-",
  "5": ".....", "6": "-....", "7": "--...", "8": "---..", "9": "----.", " ": "/",
};
const toMorse = (text: string) => text.toUpperCase().split("").map(char => morseMap[char] ?? "").join(" ");
const fromMorse = (text: string) => {
  const reverse = Object.fromEntries(Object.entries(morseMap).map(([key, value]) => [value, key]));
  const raw = text.split(" ").map(code => reverse[code] ?? "").join("").toLowerCase();
  return raw.charAt(0).toUpperCase() + raw.slice(1);
};
const isMorse = (text: string) => /^[.\-/ ]+$/.test(text);

const text = (ctx: Phoenix.CommandContext, name: string, fallback: string): string => {
  const value = ctx.options?.[name];
  return typeof value === "string" ? value : fallback;
};
const message = (args: string, ctx: Phoenix.CommandContext): string => text(ctx, "message", args);

const messageOption = (required: boolean): Phoenix.CommandOption[] => [{ name: "message", description: "The message", type: "text", required }];

const simple = (name: string, description: string, run: (args: string, ctx: Phoenix.CommandContext) => string, required = false, options: Phoenix.CommandOption[] = messageOption(required)) =>
  phoenix.commands.register({ name, description, options, execute: run });

const send = (channelId: string | null | undefined, content: string) =>
  channelId ? phoenix.discord.post(`/channels/${channelId}/messages`, { content }) : Promise.resolve(null);

simple("getuptime", "Returns the client uptime", () => `> **Client Uptime**: ${Math.floor((Date.now() - startedAt) / 60000)} minutes`, false, []);
const startedAt = Date.now();
simple("gettime", "Returns the current server time", () => `> **Current Time**: ${new Date().toLocaleString()}`, false, []);
simple("choose", "Randomly chooses from provided options", (args, ctx) => {
  const choices = text(ctx, "choices", args).split(",").map(choice => choice.trim());
  return `I choose: ${pick(choices)}`;
}, true, [{ name: "choices", description: "Comma-separated list of choices", type: "text", required: true }]);
simple("rolldice", "Roll a die with the specified number of sides", (args, ctx) => {
  const sides = parseInt(message(args, ctx) || "6", 10);
  return `You rolled a ${Math.floor(Math.random() * sides) + 1}!`;
}, true);
simple("flipcoin", "Flips a coin and returns heads or tails", () => `The coin landed on: ${Math.random() < 0.5 ? "Heads" : "Tails"}`, false, []);
simple("ask", "Ask a yes/no question and get an answer", (args, ctx) => {
  const responses = ["Yes", "No", "Maybe", "Ask again later", "Definitely not", "It is certain"];
  return `${message(args, ctx)} - ${pick(responses)}`;
}, true);
phoenix.commands.register({
  name: "randomnumber",
  description: "Generates a random number between two values",
  options: [
    { name: "min", description: "Minimum value", type: "integer", required: true },
    { name: "max", description: "Maximum value", type: "integer", required: true },
  ],
  execute(_args, ctx) {
    const min = Number(ctx.options?.min ?? 0);
    const max = Number(ctx.options?.max ?? 100);
    return `Random number between ${min} and ${max}: ${rand(min, max)}`;
  },
});
phoenix.commands.register({
  name: "transform",
  description: "Transform your text with the specified option",
  options: [
    { name: "text", description: "TEXT TO UPPERCASE", type: "text", required: true },
    { name: "transformation", description: "transformation to apply to your text", type: "text", required: true,
      choices: ["toLowerCase", "toUpperCase", "toLocaleLowerCase", "toLocaleUpperCase", "same"].map(value => ({ name: value === "same" ? "stay the same" : value, value })) },
    { name: "repeat", description: "how many times to repeat", type: "integer" },
    { name: "reverse", description: "reverse your text", type: "boolean" },
    { name: "normalize", description: "which normalize option to use", type: "text",
      choices: ["NFC", "NFD", "NFKC", "NFKD"].map(value => ({ name: value, value })) },
  ],
  execute(_args, ctx) {
    let value = text(ctx, "text", "");
    const transform = text(ctx, "transformation", "same");
    const repeat = Math.max(1, Math.min(100, Number(ctx.options?.repeat ?? 1)));
    const normalize = text(ctx, "normalize", "");
    if (transform === "toLowerCase") value = value.toLowerCase();
    else if (transform === "toUpperCase") value = value.toUpperCase();
    else if (transform === "toLocaleLowerCase") value = value.toLocaleLowerCase();
    else if (transform === "toLocaleUpperCase") value = value.toLocaleUpperCase();
    if (normalize === "NFC" || normalize === "NFD" || normalize === "NFKC" || normalize === "NFKD") value = value.normalize(normalize);
    if (ctx.options?.reverse) value = value.split("").reverse().join("");
    return value.repeat(repeat);
  },
});
phoenix.commands.register({
  name: "wordcount",
  description: "Counts the number of words in a message",
  options: messageOption(true),
  execute(args, ctx) {
    const input = message(args, ctx).trim();
    ctx.reply(`The message contains ${input ? input.split(/\s+/).length : 0} words.`);
  },
});
phoenix.commands.register({
  name: "countdown",
  description: "Starts a countdown from a specified number",
  options: [{ name: "number", description: "Number to countdown from (max 10)", type: "integer", required: true }],
  async execute(args, ctx) {
    const number = Math.min(Number(ctx.options?.number ?? args), 10);
    if (!Number.isInteger(number) || number < 1) {
      ctx.reply("Please provide a valid number between 1 and 10!");
      return;
    }
    ctx.reply(`Starting countdown from ${number}...`);
    for (let i = number; i >= 0; i--) {
      await phoenix.sleep(1000);
      ctx.reply(i === 0 ? "🎉 Go! 🎉" : `${i}...`);
    }
  },
});
phoenix.commands.register({ name: "ping", description: "Pings the bot to check if it's responding", execute(_args, ctx) { ctx.reply("Pong!"); } });
phoenix.commands.register({ name: "echo", description: "Shows a message only you can see", options: messageOption(false), execute(args, ctx) { ctx.reply(message(args, ctx)); } });
simple("lenny", "Sends a lenny face", (args, ctx) => `${message(args, ctx)} ( ͡° ͜ʖ ͡°)`);
simple("mock", "mOcK PeOpLe", (args, ctx) => mock(message(args, ctx)), true);
simple("slap", "Slap someone/something.", (args, ctx) => `<@${myId ?? ""}> slaps ${text(ctx, "victim", args)} around a bit with a large trout`, true,
  [{ name: "victim", description: "Thing to slap", type: "text", required: true }]);
simple("freaky", "it's freaky.", (args, ctx) => makeFreaky(text(ctx, "message", args)), true,
  [{ name: "message", description: "yoooo freaky", type: "text", required: true }]);
simple("morse", "Translate to or from Morse code", (args, ctx) => {
  const input = text(ctx, "text", args);
  return isMorse(input) ? fromMorse(input) : toMorse(input);
}, true, [{ name: "text", description: "Text to convert", type: "text", required: true }]);
simple("uwuify", "uwuifies your messages", (args, ctx) => uwuify(message(args, ctx)), true);

phoenix.commands.register({
  name: "randomanimal",
  description: "Get a random cat or dog picture",
  options: [{ name: "animal", description: "pick your animal", type: "text", required: true,
    choices: [{ name: "cat", value: "cat" }, { name: "dog", value: "dog" }] }],
  async execute(args, ctx) {
    const animal = text(ctx, "animal", args) === "dog" ? "dog" : "cat";
    try {
      const response = await phoenix.fetch(animal === "cat" ? "https://api.thecatapi.com/v1/images/search" : "https://api.thedogapi.com/v1/images/search");
      if (!response.ok) throw new Error(`Failed to fetch ${animal} image`);
      const data = response.json<{ url?: string }[]>();
      if (!data[0]?.url) throw new Error("no image");
      await send(ctx.channelId, data[0].url);
    } catch {
      ctx.reply(`Sorry, couldn't fetch a ${animal} picture right now 😿`);
    }
  },
});
phoenix.commands.register({
  name: "nekos",
  description: "Send Neko",
  async execute(_args, ctx) {
    try {
      const response = await phoenix.fetch("https://nekos.best/api/v2/neko");
      const url = response.json<{ results?: { url?: string }[] }>().results?.[0]?.url;
      if (!url) throw new Error("no image");
      await send(ctx.channelId, url);
    } catch {
      ctx.reply("Couldn't fetch a neko right now.");
    }
  },
});
phoenix.commands.register({
  name: "anime-boys",
  description: "Send cute anime boys",
  options: [{ name: "cat", description: "If set, this will send exclusively cute anime cat boys", type: "boolean" }],
  async execute(_args, ctx) {
    const sub = ctx.options?.cat ? "animecatboys" : "cuteanimeboys";
    try {
      const response = await phoenix.fetch(`https://www.reddit.com/r/${sub}/top.json?limit=100&t=all`);
      const children = response.json<{ data: { children: { data: { url?: string } }[] } }>().data.children;
      const url = pick(children).data.url;
      if (!url) throw new Error("no image");
      await send(ctx.channelId, url);
    } catch {
      ctx.reply("Couldn't fetch an image right now.");
    }
  },
});

const kaomoji: [string, string, string][] = [
  ["dissatisfaction", "\uff1e\ufe4f\uff1c", " \uff1e\ufe4f\uff1c"],
  ["smug", "\u0ca0_\u0ca0", "\u0ca0_\u0ca0"],
  ["happy", "\u30fd(\u00b4\u25bd`)/", "\u30fd(\u00b4\u25bd`)/"],
  ["crying", "\u0ca5_\u0ca5", "\u0ca5_\u0ca5"],
  ["angry", "\u30fd(\uff40\u0414\u00b4)\uff89", "\u30fd(\uff40\u0414\u00b4)\uff89"],
  ["anger", "\u30fd(\uff4f`\u76bf\u2032\uff4f)\uff89", "\u30fd(\uff4f`\u76bf\u2032\uff4f)\uff89"],
  ["joy", "<(\uffe3\ufe36\uffe3)>", "<(\uffe3\ufe36\uffe3)>"],
  ["blush", "\u0aee \u02f6\u1d54 \u1d55 \u1d54\u02f6 \u10d0", "\u0aee \u02f6\u1d54 \u1d55 \u1d54\u02f6 \u10d0"],
  ["confused", "(\u2022\u0e34_\u2022\u0e34)?", "(\u2022\u0e34_\u2022\u0e34)?"],
  ["sleeping", "(\u1d17_\u1d17)", "(\u1d17_\u1d17)"],
  ["laughing", "o(\u2267\u25bd\u2266)o", "o(\u2267\u25bd\u2266)o"],
  ["giving", "(\uff89\u25d5\u30ee\u25d5)\uff89*:\uff65\uff9f\u2727", "(\uff89\u25d5\u30ee\u25d5)\uff89*:\uff65\uff9f\u2727"],
  ["peace", "\u270c(\u25d5\u203f-)\u270c", "\u270c(\u25d5\u203f-)\u270c"],
  ["ending1", "\u13ea \u08ea\u05b8 \u06f0 \u0359\u22b9", "\u13ea \u08ea\u05b8 \u06f0 \u0359\u22b9"],
  ["uwu", "(>\u2a4a<)", "(>\u2a4a<)"],
  ["comfy", "(\u2500\u203f\u203f\u2500)\u2661", "(\u2500\u203f\u203f\u2500)\u2661"],
  ["lovehappy", "(*\u2267\u03c9\u2266*)", "(*\u2267\u03c9\u2266*)"],
  ["loveee", "(\u2044 \u2044>\u2044 \u25bd \u2044<\u2044 \u2044)", "(\u2044 \u2044>\u2044 \u25bd \u2044<\u2044 \u2044)"],
  ["give", "(\u30ce= \u2a4a = )\u30ce", "(\u30ce= \u2a4a = )\u30ce"],
  ["lovegive", "\u10e6\u309d\u25e1\u2579)\u30ce\u2661", "\u10e6\u309d\u25e1\u2579)\u30ce\u2661"],
  ["music", "(\uffe3\u25bd\uffe3)/\u266b\u2022\u00a8\u2022.\u00b8\u00b8\u266a", "(\uffe3\u25bd\uffe3)/\u266b\u2022\u00a8\u2022.\u00b8\u00b8\u266a"],
  ["stars", ".\ud81a\udd54 \u0741 \u02d6\u0e4b \u08ed \u2b51", ".\ud81a\udd54 \u0741 \u02d6\u0e4b \u08ed \u2b51"],
  ["lovegiving", "\u2e1c(\uff61\u02c3 \u1d55 \u02c2 )\u2e1d\u2661", "\u2e1c(\uff61\u02c3 \u1d55 \u02c2 )\u2e1d\u2661"]
];
for (const [name, description, face] of kaomoji) {
  simple(name, description, (args, ctx) => `${message(args, ctx)} ${face}`);
}

phoenix.messages.onSend(content => (settings.uwuEveryMessage ? uwuify(content) : undefined));
