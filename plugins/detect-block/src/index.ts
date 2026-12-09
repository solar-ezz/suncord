// Discord sends no user_profile to people the user has blocked.
type State = "blocked" | "clear" | "unknown";

const TTL: Record<State, number> = { blocked: 5 * 60e3, clear: 2 * 60e3, unknown: 30e3 };
const cache = new Map<string, { state: State; at: number }>();

async function check(userId: string): Promise<State> {
  const hit = cache.get(userId);
  if (hit && Date.now() - hit.at < TTL[hit.state]) return hit.state;
  let state: State = "unknown";
  try {
    const res = await phoenix.discord.get(
      `/users/${userId}/profile?with_mutual_guilds=false&with_mutual_friends_count=false`,
    );
    if (res.ok) state = res.json<{ user_profile?: unknown }>()?.user_profile == null ? "blocked" : "clear";
  } catch {}
  cache.set(userId, { state, at: Date.now() });
  return state;
}

phoenix.ui.addProfileSection({
  title: "Block check",
  async render(ctx) {
    if (!ctx.userId || ctx.userId === ctx.currentUserId) return null;
    return (await check(ctx.userId)) === "blocked"
      ? { text: "This person has blocked you", color: 0xffed4245 }
      : null;
  },
});

phoenix.ui.addMenuAction?.({
  target: "user",
  label: "Check if blocked",
  onPress(ctx) {
    check(ctx.userId ?? ctx.id).then((state) => {
      phoenix.ui.toast(
        state === "blocked" ? "They have blocked you" : state === "clear" ? "Not blocked" : "Couldn't tell, try again",
      );
    });
  },
});
