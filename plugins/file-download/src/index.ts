const isAudio = (a: Phoenix.Attachment) =>
  (a.content_type ?? "").startsWith("audio/") || /\.(ogg|mp3|m4a|wav)$/i.test(a.filename);
// Flag 8192 marks a voice message.
const isVoice = (m: Phoenix.Message) => (m.flags & 8192) !== 0 || (m.attachments ?? []).some(isAudio);

function grab(urls: string[]) {
  if (!urls.length) return;
  if (phoenix.ui.openUrl) {
    for (const url of urls) phoenix.ui.openUrl(url);
    return;
  }
  phoenix.ui.copy(urls.join("\n"));
  phoenix.ui.toast(urls.length > 1 ? `${urls.length} links copied` : "Link copied, paste it in your browser");
}

phoenix.ui.addMessageAction({
  label: "Download voice message",
  visible: (ctx) => !!ctx.message && isVoice(ctx.message),
  onPress: (ctx) => grab((ctx.message?.attachments ?? []).filter(isAudio).map((a) => a.url)),
});

phoenix.ui.addMessageAction({
  label: "Download attachments",
  visible: (ctx) => !!ctx.message?.attachments?.length && !isVoice(ctx.message),
  onPress: (ctx) => grab((ctx.message?.attachments ?? []).map((a) => a.url)),
});
