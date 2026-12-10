const houses: Record<string, number> = { bravery: 1, brilliance: 2, balance: 3 };

phoenix.commands.register({
  name: "hypesquad",
  description: "Switch HypeSquad house: bravery, brilliance, balance or leave",
  execute(args, ctx) {
    const pick = args.trim().toLowerCase();
    if (pick === "leave") {
      return phoenix.discord
        .delete("/hypesquad/online")
        .then((res) => ctx.reply(res.ok ? "Left HypeSquad" : `Failed (HTTP ${res.status})`));
    }
    const id = houses[pick];
    if (!id) {
      ctx.reply("Usage: /hypesquad bravery | brilliance | balance | leave");
      return;
    }
    return phoenix.discord
      .post("/hypesquad/online", { house_id: id })
      .then((res) => ctx.reply(res.ok ? `Joined ${pick}` : `Failed (HTTP ${res.status})`));
  },
});
