const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

function decode(token: string): string | undefined {
  const encoded = token.replace(/=+$/, "").replace(/-/g, "+").replace(/_/g, "/");
  if (encoded.length % 4 === 1 || (token.includes("=") && token.length % 4 !== 0)) return;
  let bits = 0;
  let pending = 0;
  let percentEncoded = "";
  for (const char of encoded) {
    bits = (bits << 6) | alphabet.indexOf(char);
    pending += 6;
    if (pending >= 8) {
      pending -= 8;
      percentEncoded += "%" + ((bits >> pending) & 255).toString(16).padStart(2, "0");
    }
  }
  if ((bits & ((1 << pending) - 1)) !== 0) return;
  try {
    const decoded = decodeURIComponent(percentEncoded);
    if (decoded && !/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/.test(decoded)) return decoded;
  } catch {
    return;
  }
}

function decodedText(message?: Phoenix.Message): string {
  const values = new Set<string>();
  for (const match of (message?.content ?? "").matchAll(/(?<![\w+/-])[A-Za-z0-9+/_-]{4,}={0,2}(?![\w+/=-])/g)) {
    const value = decode(match[0]);
    if (value) values.add(value);
  }
  return [...values].join("\n\n");
}

function copy(text: string) {
  if (!text) return;
  phoenix.ui.copy(text);
  phoenix.ui.toast("Decoded text copied.");
}

phoenix.ui.addMessageAction({
  label: "Decode Base64",
  visible: ({ message }) => Boolean(decodedText(message)),
  children: [
    {
      label: "Preview decoded text",
      async onPress({ message }) {
        const text = decodedText(message);
        if (text && await phoenix.ui.showSheet({
          title: "Decoded Base64",
          text,
          monospace: true,
          options: ["Copy"],
        }) === 0) copy(text);
      },
    },
    {
      label: "Copy decoded text",
      onPress: ({ message }) => copy(decodedText(message)),
    },
  ],
});
