import { languages, tokiWords } from "./languages";

const settings = phoenix.settings.define({
  target: { type: "text", title: "Target language code", default: "en" },
  toki: { type: "switch", title: "Translate Toki Pona", default: true },
  sitelen: { type: "switch", title: "Translate Sitelen Pona", default: true },
  shavian: { type: "switch", title: "Translate Shavian", default: true },
});

type Translation = { source: string; text: string };
type Saved = Translation & { original: string; target: string };
type Dictionary = Record<string, string>;

const shavianUrl = "https://raw.githubusercontent.com/ForkPrince/TranslatePlus/322199d5fdb1a9506591c9f4a2826338b5d67e38/shavian.json";
const sitelenUrl = "https://raw.githubusercontent.com/ForkPrince/TranslatePlus/5ca152b134ea11433971f21b2ef8d556d4306717/sitelen-pona.json";
const dictionaries = new Map<string, Promise<Dictionary>>();
const saved = new Map<string, Saved>();
const pending = new Map<string, object>();
const sitelenGlyph = /[\u{F1900}-\u{F1988}\u{F1990}-\u{F199D}\u{F19A0}-\u{F19A3}]/u;
const shavianWord = /[\u{10450}-\u{1047F}]+/gu;

async function json<T>(url: string, options?: Phoenix.FetchInit): Promise<T> {
  const response = await phoenix.fetch(url, options);
  if (!response.ok) throw new Error(`Translation service returned HTTP ${response.status}.`);
  return response.json<T>();
}

function dictionary(url: string): Promise<Dictionary> {
  const cached = dictionaries.get(url);
  if (cached) return cached;
  const request = json<Dictionary>(url).catch(error => {
    dictionaries.delete(url);
    throw error;
  });
  dictionaries.set(url, request);
  return request;
}

function isToki(text: string): boolean {
  const words = text.toLowerCase().match(/[a-z]+/g) ?? [];
  return words.length > 0 && words.filter(word => tokiWords.has(word)).length * 2 >= words.length;
}

function targetLanguage(): string {
  const target = settings.target.trim();
  if (target === "auto" || !Object.hasOwn(languages, target)) {
    throw new Error("Enter a supported target language code in Translate+ settings.");
  }
  return target;
}

async function google(text: string, target: string, source = "auto"): Promise<Translation> {
  const url = "https://translate.googleapis.com/translate_a/single?client=gtx&dt=t&dj=1"
    + `&sl=${encodeURIComponent(source)}&tl=${encodeURIComponent(target)}&q=${encodeURIComponent(text)}`;
  const result = await json<{ src?: string; sentences?: { trans?: string }[] }>(url);
  const translated = result.sentences?.map(sentence => sentence.trans).filter(Boolean).join("\n");
  if (!translated) throw new Error("Google Translate returned no translation.");
  return { source: result.src ?? source, text: translated };
}

async function translate(text: string, target: string): Promise<Translation> {
  const hasSitelen = sitelenGlyph.test(text);
  if ((hasSitelen && settings.sitelen) || (!hasSitelen && settings.toki && isToki(text))) {
    const words = hasSitelen ? await dictionary(sitelenUrl) : undefined;
    const toki = words ? Array.from(text, char => words[char] ?? char).join(" ") : text;
    const result = await json<{ translation?: string[] }>("https://aiapi.serversmp.xyz/toki", {
      method: "POST",
      headers: { Accept: "application/json", "Content-Type": "application/json" },
      body: { text: toki, src: "tl", target: "en" },
    });
    const english = result.translation?.[0];
    if (!english) throw new Error("The Toki Pona service returned no translation.");
    return {
      source: hasSitelen ? "Sitelen Pona" : "Toki Pona",
      text: target === "en" ? english : (await google(english, target, "en")).text,
    };
  }
  if (settings.shavian && /[\u{10450}-\u{1047F}]/u.test(text)) {
    const words = await dictionary(shavianUrl);
    const english = text.replace(shavianWord, word => words[word] ?? word);
    return { source: "Shavian", text: target === "en" ? english : (await google(english, target, "en")).text };
  }
  const result = await google(text, target);
  return { ...result, source: languages[result.source as keyof typeof languages] ?? result.source };
}

function displayed({ messageId, message }: Phoenix.MessageContext): Saved | undefined {
  const entry = saved.get(messageId);
  if (entry?.original === message?.content && entry?.target === settings.target.trim()) return entry;
}

const accessory = phoenix.ui.addMessageAccessory({
  render(ctx) {
    const entry = displayed(ctx);
    if (entry) return { text: `${entry.text}\nTranslated from ${entry.source}`, markup: false };
  },
});

phoenix.ui.addMessageAction({
  label: "Translate+",
  visible: ({ message }) => Boolean(message?.content.trim()),
  async onPress({ messageId, message }) {
    const original = message?.content;
    if (!original?.trim()) return;
    const token = {};
    pending.set(messageId, token);
    try {
      const target = targetLanguage();
      const translation = await translate(original, target);
      if (pending.get(messageId) !== token) return;
      saved.delete(messageId);
      saved.set(messageId, { ...translation, target, original });
      if (saved.size > 256) {
        const oldest = saved.keys().next().value;
        if (oldest !== undefined) {
          saved.delete(oldest);
          accessory.update?.(oldest);
        }
      }
      accessory.update?.(messageId);
    } catch (error) {
      if (pending.get(messageId) === token) {
        phoenix.ui.toast(error instanceof Error ? error.message : "Translation failed.");
      }
    } finally {
      if (pending.get(messageId) === token) pending.delete(messageId);
    }
  },
});

phoenix.ui.addMessageAction({
  label: "Dismiss Translate+ translation",
  visible: ctx => Boolean(displayed(ctx)),
  onPress({ messageId }) {
    pending.delete(messageId);
    saved.delete(messageId);
    accessory.update?.(messageId);
  },
});
