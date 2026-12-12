const settings = phoenix.settings.define({
  inviteDuration: {
    type: "select",
    title: "Invite duration",
    options: [
      { value: "1800", label: "30 minutes" },
      { value: "3600", label: "1 hour" },
      { value: "21600", label: "6 hours" },
      { value: "43200", label: "12 hours" },
      { value: "86400", label: "1 day" },
      { value: "604800", label: "7 days" },
      { value: "0", label: "Forever" },
    ],
    default: "0",
  },
  maxUses: {
    type: "select",
    title: "Invite use count",
    options: [
      { value: "0", label: "Infinite" },
      { value: "1", label: "1" },
      { value: "5", label: "5" },
      { value: "10", label: "10" },
      { value: "25", label: "25" },
      { value: "50", label: "50" },
      { value: "100", label: "100" },
    ],
    default: "0",
  },
  temporaryMembership: { type: "switch", title: "Temporary membership", default: false },
});

interface InviteBody {
  max_age?: number;
  max_uses?: number;
  temporary?: boolean;
  [key: string]: unknown;
}

// Discord's own form starts at these values. A request carrying anything else was edited by the
// user in the invite dialog, so it is left alone and only untouched requests take the defaults.
const clientDefaults = { max_age: 604800, max_uses: 0, temporary: false };

phoenix.discord.onRequest({ method: "POST", pathPrefix: "/channels/", pathSuffix: "/invites" }, request => {
  const body = request.json<InviteBody>();
  if (!body) return;
  const untouched =
    (body.max_age ?? clientDefaults.max_age) === clientDefaults.max_age &&
    (body.max_uses ?? clientDefaults.max_uses) === clientDefaults.max_uses &&
    (body.temporary ?? clientDefaults.temporary) === clientDefaults.temporary;
  if (!untouched) return;
  return {
    body: {
      ...body,
      max_age: Number(settings.inviteDuration),
      max_uses: Number(settings.maxUses),
      temporary: settings.temporaryMembership,
    },
  };
});
