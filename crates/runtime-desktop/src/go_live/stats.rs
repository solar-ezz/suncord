//! `phoenix.goLive.stats()`: your own share's sender stats, read from Phoenix's
//! `voice_media_stats` command so plugins don't parse its display labels.
//!
//! The command reports connections of sections of metric groups, each metric with a display
//! label, a `raw` number when it has one and a formatted `value`. Your share is the connection
//! labelled `Go Live ... (you)` with an active encoder; its video sender group is the
//! `video_send` group that counts encoded frames.

use std::collections::HashMap;

use phoenix_runtime::discord::{
   self,
   DiscordError,
};
use serde::{
   Deserialize,
   Serialize,
   de::IgnoredAny,
};

const NAME: &str = "voice_media_stats";

#[derive(Debug, flub::Error)]
enum StatsError {
   #[error("voice_media_stats answered in an unexpected shape")]
   Shape,
   #[error("voice_media_stats lists your share without its video sender")]
   NoSender,
}

/// Your share's video sender, in FPS and bits per second.
#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Stats {
   /// Phoenix encodes nothing until a viewer subscribes.
   idle:           bool,
   #[serde(skip_serializing_if = "Option::is_none")]
   fps:            Option<f64>,
   #[serde(skip_serializing_if = "Option::is_none")]
   bitrate:        Option<f64>,
   #[serde(skip_serializing_if = "Option::is_none")]
   target_bitrate: Option<f64>,
   /// Like `1920x1080`.
   #[serde(skip_serializing_if = "Option::is_none")]
   resolution:     Option<String>,
   /// Like `AV1` or `H264`.
   #[serde(skip_serializing_if = "Option::is_none")]
   codec:          Option<String>,
}

/// A field Phoenix may fill with another type or null, which then reads as absent.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Loose<T> {
   Value(T),
   Other(IgnoredAny),
}

impl<T> Loose<T> {
   fn get(self) -> Option<T> {
      match self {
         Self::Value(value) => Some(value),
         Self::Other(_) => None,
      }
   }
}

#[derive(Debug, Default, Deserialize)]
struct Media {
   #[serde(default)]
   connections: Vec<Connection>,
}

#[derive(Debug, Deserialize)]
struct Connection {
   #[serde(default)]
   label:    String,
   #[serde(default)]
   active:   Active,
   #[serde(default)]
   sections: Vec<Section>,
}

#[derive(Debug, Default, Deserialize)]
struct Active {
   /// The encoder's name while one runs, otherwise null.
   encoder: Option<Loose<String>>,
}

#[derive(Debug, Deserialize)]
struct Section {
   #[serde(default)]
   id:     String,
   #[serde(default)]
   groups: Vec<Group>,
}

#[derive(Debug, Deserialize)]
struct Group {
   #[serde(default)]
   metrics: Vec<Metric>,
}

#[derive(Debug, Deserialize)]
struct Metric {
   #[serde(default)]
   label:     String,
   raw:       Option<Loose<f64>>,
   value:     Option<Loose<String>>,
   available: Option<Loose<bool>>,
}

/// An available metric's number and formatted text.
struct Reading {
   raw:  Option<f64>,
   text: Option<String>,
}

impl Connection {
   fn is_own_share(&self) -> bool {
      let label = self.label.trim_end();
      let encoding = matches!(&self.active.encoder, Some(Loose::Value(name)) if !name.is_empty());
      encoding && label.starts_with("Go Live") && label.ends_with("(you)")
   }
}

/// Your share's stats as JSON (`null` when you aren't sharing), for `phoenix.goLive.stats()`.
pub fn read_json() -> Result<String, DiscordError> {
   // The shared helper turns the command's error reply into an error, not an empty answer.
   let reply = discord::command(NAME, "{}")?;
   let failed = |message: String| {
      DiscordError::Command {
         name: NAME.to_owned(),
         message,
      }
   };
   let stats = parse(&reply).map_err(|err| failed(err.to_string()))?;
   serde_json::to_string(&stats).map_err(|err| failed(err.to_string()))
}

/// Your share's stats from a `voice_media_stats` answer, or `None` when you aren't sharing.
fn parse(reply: &str) -> Result<Option<Stats>, StatsError> {
   // Serde would also read an array as the struct's fields, and an empty one as no connections.
   let object = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(reply)
      .map_err(|_| StatsError::Shape)?;
   let connections = Media::deserialize(serde_json::Value::Object(object))
      .map_err(|_| StatsError::Shape)?
      .connections;
   let Some(share) = connections.into_iter().find(Connection::is_own_share) else {
      return Ok(None);
   };
   let metrics = share
      .sections
      .into_iter()
      .filter(|s| s.id == "video_send")
      .flat_map(|s| s.groups)
      .find(|g| g.metrics.iter().any(|m| m.label == "Frames Encoded"))
      .ok_or(StatsError::NoSender)?
      .metrics;
   let mut by_label = HashMap::new();
   for metric in metrics {
      if metric.available.and_then(Loose::get) != Some(false) {
         by_label.entry(metric.label).or_insert_with(|| {
            Reading {
               raw:  metric.raw.and_then(Loose::get).filter(|v| v.is_finite()),
               text: metric.value.and_then(Loose::get),
            }
         });
      }
   }
   let num = |label: &str| by_label.get(label).and_then(|m| m.raw);
   let text = |label: &str| by_label.get(label).and_then(|m| m.text.clone());
   Ok(Some(Stats {
      idle:           num("Encoder Idle").is_some_and(|v| v != 0.0),
      fps:            num("Frame Rate (Delivered)").or_else(|| num("Frame Rate (Encode)")),
      bitrate:        num("Bitrate"),
      target_bitrate: num("Encoder Target"),
      resolution:     text("Resolution").or_else(|| text("Requested Resolution")),
      codec:          text("Codec").map(|c| codec_name(&c).to_owned()),
   }))
}

/// `AV1 (101)` carries the RTP payload type after the name.
fn codec_name(value: &str) -> &str {
   value
      .trim_end()
      .strip_suffix(')')
      .and_then(|rest| rest.rsplit_once(" ("))
      .filter(|(_, payload)| !payload.is_empty() && payload.bytes().all(|b| b.is_ascii_digit()))
      .map_or(value, |(name, _)| name)
}

#[cfg(test)]
mod tests {
   use super::*;

   fn reply(label: &str, idle: u8) -> String {
      serde_json::json!({ "connections": [
         { "label": "Voice (you)", "active": { "encoder": null }, "sections": [] },
         { "label": label, "active": { "capturer": "wgc", "encoder": "nvenc" }, "sections": [
            { "id": "video_recv", "groups": [] },
            { "id": "video_send", "groups": [{ "metrics": [
               { "label": "Frames Encoded", "raw": 900, "value": "900", "available": true },
               { "label": "Frame Rate (Delivered)", "raw": 143.6, "value": "143.6" },
               { "label": "Bitrate", "raw": 8_640_000, "value": "8.6 Mbps", "available": true },
               { "label": "Encoder Target", "raw": 8_800_000, "value": "8.8 Mbps" },
               { "label": "Resolution", "raw": null, "value": "n/a", "available": false },
               { "label": "Requested Resolution", "raw": null, "value": "1920x1080" },
               { "label": "Codec", "raw": "x", "value": "AV1 (101)", "available": true },
               { "label": "Encoder Idle", "raw": idle, "value": "", "available": true },
            ] }] },
         ] },
      ] })
      .to_string()
   }

   #[test]
   fn reads_own_share() {
      let stats = parse(&reply("Go Live · Screen 1 (you)", 0)).unwrap().unwrap();
      assert_eq!(stats, Stats {
         idle:           false,
         fps:            Some(143.6),
         bitrate:        Some(8_640_000.0),
         target_bitrate: Some(8_800_000.0),
         resolution:     Some("1920x1080".into()),
         codec:          Some("AV1".into()),
      });
      assert!(parse(&reply("Go Live · Screen 1 (you)", 1)).unwrap().unwrap().idle);
   }

   #[test]
   fn ignores_other_connections() {
      assert_eq!(parse(&reply("Go Live · someone", 0)).unwrap(), None);
      assert_eq!(parse(r#"{"connections":[]}"#).unwrap(), None);
      assert!(parse("[]").is_err());
   }

   #[test]
   fn rejects_a_share_without_its_sender() {
      let bare = r#"{"connections":[{"label":"Go Live (you)","active":{"encoder":"nvenc"}}]}"#;
      assert!(matches!(parse(bare), Err(StatsError::NoSender)));
   }

   #[test]
   fn strips_payload_type_only() {
      assert_eq!(codec_name("AV1 (101)"), "AV1");
      assert_eq!(codec_name("H264"), "H264");
      assert_eq!(codec_name("VP9 (beta)"), "VP9 (beta)");
   }
}
