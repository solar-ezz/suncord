const settings = phoenix.settings.define({
  greeting: { type: "text", title: "Greeting", description: "The message shown when the test command runs", default: "PatchCord is alive!" },
  showToast: { type: "switch", title: "Show toast", description: "Also show a toast notification when the command runs", default: true },
});

phoenix.commands.register({
  name: "patchtest",
  description: "Runs a quick PatchCord test",
  execute(_args, ctx) {
    if (settings.showToast) phoenix.ui.toast(settings.greeting);
    ctx.reply(settings.greeting);
  },
});
