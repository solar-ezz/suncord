//! The browser preference affects Phoenix's macOS web links only.

use std::{
   fs,
   path::{
      Path,
      PathBuf,
   },
   sync::{
      Arc,
      OnceLock,
   },
};

use phoenix_ui_desktop::{
   browser,
   toast,
};

use crate::{
   health::{
      self,
      Kind,
   },
   modal::{
      self,
      ChoiceOption,
      ModalSection,
   },
};

static PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn init(home: &Path) {
   let path = PATH.get_or_init(|| home.join("external-browser"));
   match fs::read_to_string(path) {
      Ok(text) if !text.trim().is_empty() => {
         if install_hook().is_ok() {
            browser::set_preferred(Some(text.trim().to_owned()));
         }
      },
      Ok(_) => {},
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => {},
      Err(err) => log::warn!("external browser preference: {err}"),
   }
}

pub fn choose() {
   let current = browser::preferred();
   let choices = std::iter::once((None, "System Default".to_owned()))
      .chain(
         browser::installed()
            .into_iter()
            .map(|app| (Some(app.id), app.name)),
      )
      .collect::<Vec<_>>();
   let label = choices.iter().find(|(id, _)| id == &current).map_or(
      "System Default (selected browser unavailable)",
      |(_, name)| name.as_str(),
   );
   let options = choices
      .iter()
      .map(|(_, label)| {
         ChoiceOption {
            label:  label.clone(),
            danger: false,
         }
      })
      .collect();
   modal::open_choice_with(
      "Open external links in".to_owned(),
      Some(ModalSection::Text {
         title: None,
         text:  format!("Current browser: {label}"),
      }),
      options,
      Some(Arc::new(move |index| {
         if let Some((id, _)) = choices.get(index)
            && let Err(err) = save(id.clone())
         {
            log::warn!("external browser preference: {err}");
            toast("Could not save your external browser preference.");
         }
      })),
   );
}

fn install_hook() -> Result<(), &'static str> {
   let result = browser::install();
   health::record(
      "external_browser",
      Kind::Feature,
      result.map_err(str::to_owned),
   );
   result
}

fn save(id: Option<String>) -> std::io::Result<()> {
   let path = PATH
      .get()
      .ok_or_else(|| std::io::Error::other("browser settings unavailable"))?;
   if id.is_some() {
      install_hook().map_err(std::io::Error::other)?;
   }
   let tmp = path.with_extension("tmp");
   fs::write(&tmp, id.as_deref().unwrap_or_default()).and_then(|()| fs::rename(&tmp, path))?;
   browser::set_preferred(id);
   Ok(())
}
