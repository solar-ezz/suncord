phoenix.ui.addMenuAction?.({
  target: "user",
  label: "Copy User Mention",
  onPress: ({ id }) => phoenix.ui.copy(`<@${id}>`),
});
