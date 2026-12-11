use std::{
   sync::{
      LazyLock,
      OnceLock,
      RwLock,
      atomic::{
         AtomicU8,
         Ordering,
      },
      mpsc,
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_runtime::{
   markup,
   store,
};

use crate::{
   accessories,
   cache::BoundedCache,
   rows,
};

struct Entry {
   updated: Option<Instant>,
   color:   Option<u32>,
}

static SATURATION: AtomicU8 = AtomicU8::new(0);
static COLORS: LazyLock<RwLock<BoundedCache<Entry>>> =
   LazyLock::new(|| RwLock::new(BoundedCache::new(512)));
static WORKER: OnceLock<Option<mpsc::SyncSender<u64>>> = OnceLock::new();

pub fn active() -> bool {
   saturation() != 0
}

pub fn saturation() -> u8 {
   SATURATION.load(Ordering::Relaxed)
}

pub fn ready() -> bool {
   if !accessories::body_tint_available() {
      return false;
   }
   let worker = WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::sync_channel(128);
      std::thread::Builder::new()
         .name("suncord-message-role-color".to_owned())
         .spawn(move || {
            while let Ok(id) = rx.recv() {
               let color = read(id);
               let changed = COLORS.write().is_ok_and(|mut map| {
                  let old = map.insert(id, Entry {
                     updated: Some(Instant::now()),
                     color,
                  });
                  old.and_then(|entry| entry.color) != color
               });
               if active() && changed {
                  accessories::redraw();
               }
            }
         })
         .ok()
         .map(|_| tx)
   });
   worker.is_some()
}

pub fn set_saturation(percent: u8) {
   if SATURATION.swap(percent, Ordering::Relaxed) != percent {
      accessories::redraw();
   }
}

pub fn lookup(id: u64) -> Option<u32> {
   if id == 0 || !active() || rows::json(id).is_none() {
      return None;
   }
   let mut map = COLORS.try_write().ok()?;
   let color = match map.get(id) {
      Some(entry)
         if entry
            .updated
            .is_none_or(|at| at.elapsed() < Duration::from_secs(30)) =>
      {
         return entry.color;
      },
      Some(entry) => entry.color,
      None => None,
   };
   if WORKER.get()?.as_ref()?.try_send(id).is_ok() {
      map.insert(id, Entry {
         updated: None,
         color,
      });
   }
   color
}

fn read(id: u64) -> Option<u32> {
   #[derive(serde::Deserialize)]
   struct Author {
      id: String,
   }
   #[derive(serde::Deserialize)]
   struct Message {
      author:     Author,
      channel_id: String,
      guild_id:   Option<String>,
      webhook_id: Option<String>,
   }
   let json = rows::json(id)?;
   let message: Message = serde_json::from_str(&json).ok()?;
   if message.webhook_id.is_some() {
      return None;
   }
   let database = store::database(&phoenix_runtime::state()?.files_dir()).ok()?;
   let guild = message
      .guild_id
      .and_then(|id| id.parse().ok())
      .or_else(|| markup::channel_guild(&database, message.channel_id.parse().ok()?))?;
   markup::member_role_color(&database, guild, message.author.id.parse().ok()?)
}

pub fn mix(base_rgba: u32, role_rgb: u32, percent: u8) -> u32 {
   let base = base_rgba.to_be_bytes();
   let role = role_rgb.to_be_bytes();
   let weight = u16::from(percent.min(100));
   let mix_channel = |base: u8, role: u8| {
      let mixed = (u16::from(base) * (100 - weight) + u16::from(role) * weight + 50) / 100;
      u8::try_from(mixed).unwrap_or(base)
   };
   u32::from_be_bytes([
      mix_channel(base[0], role[1]),
      mix_channel(base[1], role[2]),
      mix_channel(base[2], role[3]),
      base[3],
   ])
}

#[cfg(test)]
mod tests {
   #[test]
   fn role_color_preserves_text_alpha() {
      assert_eq!(super::mix(0xFF_FF_FF_80, 0x00_00_00, 30), 0xB3_B3_B3_80);
      assert_eq!(super::mix(0x00_00_00_FF, 0xFF_80_00, 30), 0x4D_26_00_FF);
      assert_eq!(super::mix(0x54_32_10_80, 0x12_34_56, 0), 0x54_32_10_80);
      assert_eq!(super::mix(0x54_32_10_80, 0x12_34_56, 100), 0x12_34_56_80);
   }
}
