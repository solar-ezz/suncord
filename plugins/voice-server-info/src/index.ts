interface VoiceServer {
  endpoint?: string | null;
  guild_id?: string | null;
}

const sig = (phoenix.gateway.voiceServerUpdate ?? phoenix.gateway.VOICE_SERVER_UPDATE) as
  | Phoenix.Sig<VoiceServer>
  | undefined;
let last: { endpoint: string; at: number } | null = null;

// Endpoints look like "c-lhr10-1a2b.discord.media:443": the airport code is the region.
const AIRPORTS: Record<string, string> = {
  lhr: "London", ams: "Amsterdam", fra: "Frankfurt", cdg: "Paris", mad: "Madrid", mil: "Milan", waw: "Warsaw",
  arn: "Stockholm", hel: "Helsinki", iad: "Washington DC", atl: "Atlanta", ord: "Chicago", dfw: "Dallas",
  sea: "Seattle", sjc: "San Jose", lax: "Los Angeles", mia: "Miami", nyc: "New York", gru: "São Paulo",
  sin: "Singapore", hkg: "Hong Kong", nrt: "Tokyo", syd: "Sydney", bom: "Mumbai", dxb: "Dubai", jnb: "Johannesburg",
};

if (sig) {
  phoenix.on(sig, (p) => {
    if (p?.endpoint) last = { endpoint: p.endpoint, at: Date.now() };
  });
} else {
  phoenix.log.warn("VOICE_SERVER_UPDATE is not in this Phoenix build; /voiceserver can't see servers");
}

phoenix.commands.register({
  name: "voiceserver",
  description: "Show the voice server of your current call",
  execute(_args, ctx) {
    if (!sig) {
      ctx.reply("This Phoenix build doesn't report voice servers to plugins.");
      return;
    }
    if (!last) {
      ctx.reply("No voice server seen yet. Join a call, then try again.");
      return;
    }
    const host = last.endpoint.split(":")[0];
    const code = host.match(/^c-([a-z]{3})\d*/i)?.[1]?.toLowerCase();
    const region = code ? (AIRPORTS[code] ?? code.toUpperCase()) : "unknown";
    ctx.reply(`Voice server: ${host}\nRegion: ${region}\nSince: ${new Date(last.at).toLocaleTimeString()}`);
  },
});
