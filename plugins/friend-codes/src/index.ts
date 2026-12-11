import { createInvite, inviteUrl, listInvites, revokeInvites, type Invite } from "../../friend-invites/src/api";

function inviteDetails(invite: Invite) {
  const expiration = invite.expires_at ? Date.parse(invite.expires_at) : NaN;
  const expires = Number.isFinite(expiration) ? `Expires ${new Date(expiration).toLocaleString()}` : "No expiration";
  const limit = invite.max_uses || "unlimited";
  return `${expires} · ${invite.uses ?? 0} uses · Limit ${limit}`;
}

function openFriendCodes() {
  const title = "Your Friend Codes";
  const page = phoenix.ui.openPage({
    title,
    sections: [{ type: "text", text: "Loading friend codes…" }],
  });
  let invites: Invite[] | undefined;
  let busy = false;
  let error = "";

  function render() {
    const controls: Phoenix.PageButton[] = [
      { label: "Refresh Friend Codes", onPress: () => void run(() => listInvites()) },
    ];
    if (invites) {
      controls.unshift({
        label: "Create Friend Code",
        onPress: () => void run(async current => [...current, await createInvite()]),
      });
      if (invites.length) controls.push({
        label: "Revoke All Friend Codes",
        danger: true,
        onPress: () => void run(async current => {
          const choice = await phoenix.ui.choose({
            title: "Revoke all friend codes?",
            message: "Your existing friend invitation links will expire immediately.",
            options: [{ label: "Revoke All", danger: true }, "Cancel"],
          });
          if (choice !== 0) return current;
          await revokeInvites();
          return [];
        }),
      });
    }
    const sections: Phoenix.PageSection[] = [];
    if (error) sections.push({ type: "text", text: error });
    if (invites) {
      sections.push({
        type: "text",
        text: invites.length ? `Active friend codes: ${invites.length}` : "You have no active friend codes.",
      });
    }
    sections.push({ type: "buttons", buttons: controls });
    for (const invite of invites ?? []) {
      sections.push(
        { type: "text", title: invite.code, text: inviteDetails(invite) },
        {
          type: "buttons",
          buttons: [{
            label: `Copy ${invite.code}`,
            onPress() {
              phoenix.ui.copy(inviteUrl(invite));
              phoenix.ui.toast("Friend invitation copied.");
            },
          }],
        },
      );
    }
    page.replace?.({ title, sections });
  }

  async function run(operation: (current: Invite[]) => Promise<Invite[]>) {
    if (busy) return;
    busy = true;
    try {
      invites = await operation(invites ?? []);
      error = "";
    } catch (failure) {
      error = failure instanceof Error ? failure.message : "Could not manage your friend codes.";
    } finally {
      busy = false;
      render();
    }
  }

  if (page.replace) {
    void run(() => listInvites());
  } else {
    page.close();
    phoenix.ui.toast("Friend Codes requires a Suncord loader with native page updates.");
  }
}

phoenix.settings.define({
  manage: {
    type: "button",
    title: "Manage Friend Codes",
    onPress: openFriendCodes,
  },
});
