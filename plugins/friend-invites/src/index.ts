import { createInvite, inviteUrl, listInvites, revokeInvites, type Invite } from "./api";

function inviteLine(invite: Invite, showUsage: boolean) {
  const expiration = invite.expires_at ? Date.parse(invite.expires_at) : NaN;
  const expiry = Number.isFinite(expiration) ? ` · Expires <t:${Math.floor(expiration / 1000)}:R>` : "";
  const limit = invite.max_uses === 0 ? "unlimited" : invite.max_uses;
  const usage = showUsage && typeof invite.uses === "number" ? ` · Uses ${invite.uses}` : "";
  const maxUses = limit === undefined ? "" : ` · Max uses ${limit}`;
  return `${inviteUrl(invite)}${expiry}${usage}${maxUses}`;
}

phoenix.commands.register({
  name: "friend-invites",
  description: "Manage your personal friend invites.",
  subcommands: [
    { name: "create", description: "Generate a new friend invite." },
    { name: "view", description: "View your active friend invites." },
    { name: "revoke", description: "Revoke all your active friend invites." },
  ],
  async execute(_args, ctx) {
    const operation = ctx.subcommand?.[0];
    try {
      if (operation === "create") {
        ctx.reply(inviteLine(await createInvite(), false));
      } else if (operation === "view") {
        const invites = await listInvites();
        ctx.reply(invites.map(invite => inviteLine(invite, true)).join("\n") || "You have no active friend invites.");
      } else if (operation === "revoke") {
        await revokeInvites();
        ctx.reply("All friend invites have been revoked.");
      }
    } catch (error) {
      ctx.reply(error instanceof Error ? error.message : "Could not manage your friend invites.");
    }
  },
});
