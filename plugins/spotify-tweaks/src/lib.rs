#[derive(sunbird_sdk::Settings)]
#[expect(dead_code, reason = "the host reads these switches itself")]
struct Options {
   #[setting(
      key = "freeListenAlong",
      title = "Free listen along",
      description = "Listen along with other Spotify listeners without Spotify Premium",
      default = false,
      tweak = SpotifyFreeListenAlong
   )]
   free_listen_along:       bool,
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
}

struct SpotifyTweaks;

#[sunbird_sdk::plugin(
   platform: "desktop",
   settings: Options,
   grants: [],
   description: "Keeps Spotify playing in voice, keeps activity while idle, and allows listening along without Spotify Premium",
   version: "0.3.0",
   author: "spikers",
)]
impl Plugin for SpotifyTweaks {}
