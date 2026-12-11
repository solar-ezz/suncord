const voiceMessageFlag = 1 << 13;

function voiceUrl(message: Phoenix.Message | undefined) {
  if (!message || !(message.flags & voiceMessageFlag)) return;
  const attachments = message.attachments.filter(attachment =>
    /^https:\/\/(?:cdn\.discordapp\.com|media\.discordapp\.net)\/attachments\//.test(attachment.url)
  );
  return attachments.find(attachment => attachment.duration_secs != null || attachment.waveform != null)?.url
    ?? attachments.find(attachment => attachment.content_type?.startsWith("audio/"))?.url
    ?? (message.attachments.length === 1 ? attachments[0]?.url : undefined);
}

phoenix.ui.addMessageAction({
  label: "Download Voice Message",
  visible: ({ message }) => Boolean(voiceUrl(message)),
  onPress: ({ message }) => {
    const url = voiceUrl(message);
    if (url) phoenix.ui.openUrl?.(url);
  },
});
