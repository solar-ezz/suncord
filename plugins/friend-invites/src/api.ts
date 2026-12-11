export interface Invite {
  code: string;
  expires_at?: string | null;
  max_uses?: number;
  uses?: number;
}

export function inviteUrl(invite: Invite) {
  return `https://discord.gg/${encodeURIComponent(invite.code)}`;
}

async function request(method: "GET" | "POST" | "DELETE") {
  const response = await phoenix.discord.request("/users/@me/invites", {
    method,
    ...(method === "POST" ? { body: {} } : {}),
  });
  if (!response.ok) throw new Error(`Discord returned ${response.status}.`);
  return response;
}

export async function listInvites() {
  return (await request("GET")).json<Invite[]>();
}

export async function createInvite() {
  return (await request("POST")).json<Invite>();
}

export async function revokeInvites() {
  await request("DELETE");
}
