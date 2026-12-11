const maxBytes = 1024 * 1024;

function textFiles(message?: Phoenix.Message) {
  return (message?.attachments ?? []).filter(file => {
    if (!/^https:\/\/(?:cdn\.discordapp\.com|media\.discordapp\.net)\/attachments\//i.test(file.url)) return false;
    return /^text\//i.test(file.content_type ?? "")
      || /^application\/(?:json|xml|javascript|x-yaml)(?:;|$)/i.test(file.content_type ?? "")
      || /\.(?:txt|md|log|csv|tsv|json|xml|ya?ml|toml|ini|css|js|jsx|ts|tsx|py|rs|html?|sh|sql|diff)$/i.test(file.filename);
  });
}

phoenix.ui.addMessageAction({
  label: "Copy File Contents",
  visible: ({ message }) => textFiles(message).length > 0,
  async onPress({ message }) {
    const files = textFiles(message);
    const choice = files.length === 1 ? 0 : await phoenix.ui.choose({
      title: "Copy File Contents",
      options: files.map(file => file.filename),
    });
    const file = files[choice];
    if (!file) return;
    if (file.size > maxBytes) {
      phoenix.ui.toast("This file exceeds the 1 MB copy limit.");
      return;
    }
    try {
      const response = await phoenix.fetch(file.url);
      if (!response.ok) throw new Error();
      const text = await response.text();
      if (text.includes("\0")) {
        phoenix.ui.toast("This attachment does not contain plain text.");
        return;
      }
      phoenix.ui.copy(text);
      phoenix.ui.toast("File contents copied.");
    } catch {
      phoenix.ui.toast("Could not copy this attachment.");
    }
  },
});
