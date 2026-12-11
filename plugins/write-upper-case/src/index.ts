const settings = phoenix.settings.define({
  blockedWords: {
    type: "text",
    title: "Exceptions",
    description: "Comma-separated prefixes to leave as typed.",
    default: "http, https, ok",
  },
});

phoenix.messages.onSend(text => {
  const exceptions = settings.blockedWords.split(",").map(word => word.trim().toLowerCase()).filter(Boolean);
  return text.replace(/(^|[.!?]+['"\)\]]*\s+)(\p{L}[^\s.!?]*)/gu, (sentence, boundary: string, word: string) => {
    if (exceptions.some(exception => word.toLowerCase().startsWith(exception))) return sentence;
    const first = String.fromCodePoint(word.codePointAt(0)!);
    return boundary + first.toUpperCase() + word.slice(first.length);
  });
});
