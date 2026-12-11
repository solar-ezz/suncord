function stickerUrl({ id, format_type }: Phoenix.StickerItem): string | undefined {
  if (!/^\d{1,20}$/.test(id)) return;
  switch (format_type) {
    case 1:
    case 2:
      return `https://cdn.discordapp.com/stickers/${id}.png?size=512&lossless=true`;
    case 3:
      return `https://cdn.discordapp.com/stickers/${id}.json?size=512&lossless=true`;
    case 4:
      return `https://media.discordapp.net/stickers/${id}.gif?size=512&lossless=true`;
  }
}

function links(message?: Phoenix.Message) {
  return (message?.sticker_items ?? []).flatMap(sticker => {
    const url = stickerUrl(sticker);
    return url ? [{ name: sticker.name, url }] : [];
  });
}

const actions = {
  "Copy Link": (url: string) => {
    phoenix.ui.copy(url);
    phoenix.ui.toast("Sticker link copied");
  },
  "Open Link": (url: string) => phoenix.ui.openUrl?.(url),
};

phoenix.ui.addMessageAction({
  label: "Sticker Links",
  visible: ({ message }) => links(message).length > 0,
  onPress: ({ message }) => {
    const stickers = links(message);
    if (!stickers.length) return;
    phoenix.ui.openPage({
      title: "Sticker Links",
      sections: stickers.map(({ name, url }) => ({
        type: "buttons",
        title: name,
        buttons: Object.entries(actions).map(([label, run]) => ({
          label,
          onPress: () => run(url),
        })),
      })),
    });
  },
});
