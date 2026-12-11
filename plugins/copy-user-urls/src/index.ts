phoenix.ui.addMenuAction?.({
  target: "user",
  label: "Copy User URL",
  onPress: ({ id }) => phoenix.ui.copy(`<https://discord.com/users/${id}>`),
});
