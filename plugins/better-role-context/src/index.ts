const settings = phoenix.settings.define({
  roleIconFileFormat: {
    type: "select",
    title: "Role icon file format",
    description: "File format to use when viewing role icons",
    options: [
      { value: "png", label: "png" },
      { value: "webp", label: "webp" },
      { value: "jpg", label: "jpg" },
    ],
    default: "png",
  },
});

interface RoleRow {
  color: number | null;
  icon: string | null;
}

async function role(guildId: string | undefined, roleId: string | undefined): Promise<RoleRow | null> {
  if (!guildId || !roleId || !/^\d{1,20}$/.test(guildId) || !/^\d{1,20}$/.test(roleId)) return null;
  const [row] = await phoenix.stores.sql<RoleRow>(
    `SELECT json_extract(r.value, '$.color') AS color, json_extract(r.value, '$.icon') AS icon
     FROM guilds AS g, json_each(CAST(g.v AS TEXT), '$.roles') AS r
     WHERE g.k = ? AND r.type = 'object' AND CAST(json_extract(r.value, '$.id') AS TEXT) = ? LIMIT 1`,
    guildId.padStart(20, "0"),
    roleId,
  );
  return row ?? null;
}

phoenix.ui.addMenuAction?.({
  target: "role",
  label: "Copy Role Color",
  onPress(ctx) {
    void role(ctx.guildId, ctx.roleId ?? ctx.id).then(row => {
      if (!row || !row.color) {
        phoenix.ui.toast("This role has no color.");
        return;
      }
      phoenix.ui.copy(`#${row.color.toString(16).padStart(6, "0")}`);
    }, () => phoenix.ui.toast("Could not read this role."));
  },
});

phoenix.ui.addMenuAction?.({
  target: "role",
  label: "View Role Icon",
  onPress(ctx) {
    const roleId = ctx.roleId ?? ctx.id;
    void role(ctx.guildId, roleId).then(row => {
      if (!row?.icon || !/^[a-z0-9_]+$/i.test(row.icon)) {
        phoenix.ui.toast("This role has no icon.");
        return;
      }
      const url = `https://cdn.discordapp.com/role-icons/${roleId}/${row.icon}.${settings.roleIconFileFormat}?size=128`;
      if (phoenix.ui.openUrl) phoenix.ui.openUrl(url);
      else phoenix.ui.copy(url);
    }, () => phoenix.ui.toast("Could not read this role."));
  },
});
