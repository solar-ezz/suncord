const settings = phoenix.settings.define({
  quickDisable: { type: "switch", title: "Pause formatting", default: false },
  blockedWords: { type: "text", title: "Capitalization exceptions (comma separated)", default: "" },
  fixApostrophes: { type: "switch", title: "Restore missing apostrophes", default: true },
  expandContractions: { type: "switch", title: "Expand contractions", default: false },
  fixCapitalization: { type: "switch", title: "Capitalize sentences", default: false },
  fixPunctuation: { type: "switch", title: "Add periods to unpunctuated lines", default: false },
  punctuationFrequency: { type: "number", title: "Punctuation frequency (0–100%)", default: 100 },
});

const contractions = new Map([
  ["wasn't", "was not"], ["can't", "cannot"], ["don't", "do not"], ["won't", "will not"],
  ["isn't", "is not"], ["aren't", "are not"], ["haven't", "have not"], ["hasn't", "has not"],
  ["hadn't", "had not"], ["doesn't", "does not"], ["didn't", "did not"], ["shouldn't", "should not"],
  ["wouldn't", "would not"], ["couldn't", "could not"], ["that's", "that is"], ["what's", "what is"],
  ["there's", "there is"], ["how's", "how is"], ["where's", "where is"], ["when's", "when is"],
  ["who's", "who is"], ["why's", "why is"], ["you'll", "you will"], ["i'll", "I will"],
  ["they'll", "they will"], ["it'll", "it will"], ["i'm", "I am"], ["you're", "you are"],
  ["they're", "they are"], ["he's", "he is"], ["she's", "she is"], ["i've", "I have"],
  ["you've", "you have"], ["we've", "we have"], ["they've", "they have"], ["you'd", "you would"],
  ["he'd", "he would"], ["she'd", "she would"], ["it'd", "it would"], ["we'd", "we would"],
  ["they'd", "they would"], ["y'all", "you all"], ["here's", "here is"],
]);
const unpunctuated = new Map([...contractions.keys()].map(word => [word.replace("'", ""), word]));
const protectedText = /(```[^]*?```|`[^`]*`|(?:https?:\/\/|www\.)[^\s<>]+|<[^>\n]+>)/gi;

function matchCase(source: string, target: string) {
  if (source === source.toUpperCase() && source.length > 1) return target.toUpperCase();
  return source[0] === source[0].toUpperCase() ? target[0].toUpperCase() + target.slice(1) : target;
}

phoenix.messages.onSend(text => {
  if (settings.quickDisable) return;
  const blocked = new Set(settings.blockedWords.split(",").map(word => word.trim().toLowerCase()));
  const punctuate = settings.fixPunctuation && Math.random() * 100 < settings.punctuationFrequency;
  return text.split(protectedText).map((part, index, parts) => {
    if (index % 2 || !part) return part;
    let result = part;
    if (settings.fixApostrophes || settings.expandContractions) {
      result = result.replace(/\b[a-z]+(?:['’][a-z]+)?\b/gi, word => {
        const lower = word.toLowerCase().replace("’", "'");
        const contraction = unpunctuated.get(lower) ?? lower;
        if (settings.expandContractions && contractions.has(contraction)) {
          return matchCase(word, contractions.get(contraction)!);
        }
        return contraction !== lower ? matchCase(word, contraction) : word;
      });
    }
    if (settings.fixCapitalization) {
      result = result.replace(/(^|[.!?]+\s+|\n)([ \t]*)(\p{L}[\p{L}'’-]*)/gu,
        (original, boundary: string, space: string, word: string) => {
          if ((!boundary && index !== 0) || blocked.has(word.toLowerCase())) return original;
          const first = Array.from(word)[0];
          return boundary + space + first.toUpperCase() + word.slice(first.length);
        }).replace(/\bi\b(?=['’\s]|$)/g, blocked.has("i") ? "i" : "I");
    }
    if (punctuate) {
      const lineEnd = index === parts.length - 1 ? /([\p{L}\p{N}])([ \t]*)(?=\r?\n|$)/gu : /([\p{L}\p{N}])([ \t]*)(?=\r?\n)/gu;
      result = result.replace(lineEnd, "$1.$2");
    }
    return result;
  }).join("");
});
