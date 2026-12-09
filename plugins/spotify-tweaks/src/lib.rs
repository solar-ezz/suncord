#[derive(sunbird_sdk::Settings)]
#[expect(dead_code, reason = "the host reads these switches itself")]
struct Options {
   #[setting(
      key = "keepPlayingInVoice",
      title = "No auto-pause",
      description = "Keep Spotify playing after 30 seconds of talking in voice",
      default = true,
      tweak = SpotifyKeepPlayingInVoice
   )]
   keep_playing_in_voice:   bool,
   #[setting(
      key = "keepActivityWhenIdle",
      title = "Keep activity while idle",
      description = "Keep showing what you listen to when you go idle",
      default = true,
      tweak = SpotifyKeepActivityWhenIdle
   )]
   keep_activity_when_idle: bool,
   #[setting(
      key = "freeListenAlong",
      title = "Free Listen Along",
      description = "Read your Spotify account as premium so Listen Along shows up without it. \
                     Reconnect Spotify in Connections to apply it",
      default = false,
      tweak = SpotifyFreeListenAlong
   )]
   free_listen_along:       bool,
}

struct SpotifyTweaks;

#[sunbird_sdk::plugin(
   platform: "desktop",
   settings: Options,
   grants: [],
   description: "Keeps Spotify playing while you talk in voice, keeps its activity while you are idle, and shows Listen Along without Premium",
   version: "0.3.0",
   author: "spikers",
)]
impl Plugin for SpotifyTweaks {}
