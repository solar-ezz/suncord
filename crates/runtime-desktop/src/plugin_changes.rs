use std::{
   collections::{BTreeMap, BTreeSet},
   fs,
   io::{self, Read},
   path::Path,
   sync::{
      Arc,
      atomic::{AtomicBool, AtomicU64, Ordering},
   },
};

use phoenix_runtime::{PluginInfo, PluginState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::modal::{self, ModalButton, ModalSection, PageModalSpec};

pub const PLUGIN: &str = "new-plugins-manager";
static OPEN: AtomicBool = AtomicBool::new(false);

#[derive(Default, Deserialize, Serialize)]
struct Entry {
   hash:     [u8; 32],
   settings: BTreeSet<String>,
}

type Snapshot = BTreeMap<String, Entry>;

fn fingerprint(path: &Path) -> io::Result<[u8; 32]> {
   let mut file = fs::File::open(path)?;
   let mut digest = Sha256::new();
   let mut chunk = vec![0; 32 * 1024];
   loop {
      let read = file.read(&mut chunk)?;
      if read == 0 {
         return Ok(digest.finalize().into());
      }
      digest.update(&chunk[..read]);
   }
}

fn snapshot(plugins: &[PluginInfo], dir: &Path) -> Snapshot {
   plugins.iter().filter_map(|plugin| {
      let name = &plugin.name;
      if name == PLUGIN || !plugin.installed {
         return None;
      }
      let hash = fingerprint(&dir.join(format!("{name}.wasm")))
         .or_else(|_| fingerprint(&dir.join(format!("{name}.js")))).ok()?;
      Some((name.clone(), Entry {
         hash,
         settings: plugin.settings.iter().map(|setting| setting.key.clone()).collect(),
      }))
   }).collect()
}

fn changed(old: &Snapshot, current: &Snapshot, plugins: &[PluginInfo]) -> Vec<(String, String)> {
   plugins.iter().filter_map(|plugin| {
      let entry = current.get(&plugin.name)?;
      let summary = match old.get(&plugin.name) {
         None => "New plugin".to_owned(),
         Some(previous) => {
            let keys = entry.settings.difference(&previous.settings).cloned().collect::<Vec<_>>();
            match (previous.hash != entry.hash, keys.is_empty()) {
               (false, true) => return None,
               (true, true) => "Updated plugin".to_owned(),
               (updated, false) => {
                  let prefix = if updated { "Updated plugin · New settings" } else { "New settings" };
                  format!("{prefix}: {}", keys.join(", "))
               },
            }
         },
      };
      let description = plugin.header.description.as_deref().unwrap_or_default();
      let description = if description.is_empty() { summary } else { format!("{summary}\n{description}") };
      Some((plugin.name.clone(), description))
   }).collect()
}

fn acknowledge(path: &Path, current: &Snapshot) -> io::Result<()> {
   if let Some(dir) = path.parent() {
      fs::create_dir_all(dir)?;
   }
   let data = serde_json::to_vec(current).map_err(io::Error::other)?;
   let temp = path.with_extension("tmp");
   fs::write(&temp, data)?;
   fs::rename(temp, path)
}

struct Review {
   id:       AtomicU64,
   changes:  Vec<(String, String)>,
   seen:     Snapshot,
}

impl Review {
   fn page(self: &Arc<Self>, plugins: &[PluginInfo]) -> PageModalSpec {
      let mut sections = self.changes.iter().filter_map(|(name, info)| {
         let plugin = plugins.iter().find(|plugin| plugin.name == *name)?;
         if matches!(plugin.state, PluginState::Unsupported { .. }) {
            return Some(ModalSection::Text { title: Some(name.clone()), text: info.clone() });
         }
         let review = Arc::clone(self);
         let id = name.clone();
         Some(ModalSection::Switch {
            id: name.clone(),
            label: name.clone(),
            description: Some(info.clone()),
            checked: matches!(plugin.state, PluginState::On),
            on_toggle: Arc::new(move |enabled| {
               phoenix_runtime::set_enabled(&id, enabled);
               let plugins = phoenix_runtime::plugins();
               modal::replace_page(review.id.load(Ordering::Acquire), review.page(&plugins));
            }),
         })
      }).collect::<Vec<_>>();
      let review = Arc::clone(self);
      sections.push(ModalSection::Footer(vec![
         ModalButton {
            label: "Don't show this again".to_owned(),
            danger: false,
            primary: false,
            on_press: Arc::new(move || {
               phoenix_runtime::set_enabled(PLUGIN, false);
               modal::close_page(review.id.load(Ordering::Acquire));
            }),
         },
         ModalButton {
            label: "Continue".to_owned(),
            danger: false,
            primary: true,
            on_press: {
               let review = Arc::clone(self);
               Arc::new(move || review.continue_review())
            },
         },
      ]));
      PageModalSpec { title: format!("New Plugins and Settings ({})", self.changes.len()), sections }
   }

   fn continue_review(&self) {
      let Some(state) = phoenix_runtime::state() else { return };
      match acknowledge(&state.storage_path("new-plugins-manager-seen"), &self.seen) {
         Ok(()) => modal::close_page(self.id.load(Ordering::Acquire)),
         Err(err) => phoenix_ui_desktop::toast(&format!("Couldn't save plugin changes: {err}")),
      }
   }
}

fn show() -> bool {
   let Some(state) = phoenix_runtime::state() else { return false };
   let plugins = phoenix_runtime::plugins();
   if !plugins.iter().any(|plugin| plugin.name == PLUGIN && matches!(plugin.state, PluginState::On)) {
      return false;
   }
   let mut current = snapshot(&plugins, &state.plugins_dir());
   let path = state.storage_path("new-plugins-manager-seen");
   let previous = match fs::read(&path) {
      Ok(data) => match serde_json::from_slice(&data) {
         Ok(snapshot) => snapshot,
         Err(err) => {
            log::warn!("plugin changes: {err}");
            return false;
         },
      },
      Err(err) if err.kind() == io::ErrorKind::NotFound => {
         if let Err(err) = acknowledge(&path, &current) {
            log::warn!("plugin changes: {err}");
         }
         return false;
      },
      Err(err) => {
         log::warn!("plugin changes: {err}");
         return false;
      },
   };
   let changes = changed(&previous, &current, &plugins);
   if changes.is_empty() {
      return false;
   }
   for (name, entry) in &mut current {
      if let Some(known) = previous.get(name) {
         entry.settings.extend(known.settings.iter().cloned());
      }
   }
   let review = Arc::new(Review { id: AtomicU64::new(0), changes, seen: current });
   let id = modal::open_page_closing(review.page(&plugins), Some(Arc::new(|| {
      OPEN.store(false, Ordering::Release);
   })));
   review.id.store(id, Ordering::Release);
   true
}

pub fn review() {
   if OPEN.swap(true, Ordering::AcqRel) {
      return;
   }
   let worker = std::thread::Builder::new().name("suncord-plugin-changes".to_owned()).spawn(|| {
      if !show() {
         OPEN.store(false, Ordering::Release);
      }
   });
   if let Err(err) = worker {
      OPEN.store(false, Ordering::Release);
      log::warn!("plugin changes: {err}");
   }
}
