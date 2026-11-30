//! The first-launch modal: how the launcher starts Sunbird, saved to
//! `launcher.conf` however it is closed.

use std::sync::{
   Arc,
   atomic::{
      AtomicU64,
      Ordering,
   },
};

use crate::{
   config::{
      self,
      LauncherConfig,
   },
   modal::{
      self,
      ModalButton,
      ModalSection,
      PageModalSpec,
   },
};

static PAGE: AtomicU64 = AtomicU64::new(0);

/// Queues the modal until Discord's workspace renders it.
pub fn start() {
   open();
}

fn open() {
   let id = modal::open_page_closing(spec(), Some(Arc::new(finish)));
   PAGE.store(id, Ordering::Release);
}

fn spec() -> PageModalSpec {
   let config = config::load();
   let switch =
      |id: &str, label: &str, description: &str, checked, set: fn(&mut LauncherConfig, bool)| {
         ModalSection::Switch {
            id: id.to_owned(),
            label: label.to_owned(),
            description: Some(description.to_owned()),
            checked,
            on_toggle: Arc::new(move |on| toggle(|config| set(config, on))),
         }
      };
   PageModalSpec {
      title:    "Welcome to Sunbird".to_owned(),
      sections: vec![
         ModalSection::Text {
            title: None,
            text:  "Sunbird is running inside Discord. Choose how it starts; you can change this \
                    any time in User Settings -> Sunbird -> General."
               .to_owned(),
         },
         switch(
            "sunbird-onboard-auto-start",
            "Start Sunbird on login",
            "Open Discord with Sunbird when you sign in to your computer.",
            config.auto_start,
            |config, on| config.auto_start = on,
         ),
         switch(
            "sunbird-onboard-auto-update",
            "Auto-update Sunbird on launch",
            "Download the newest Sunbird loader each time the launcher starts Discord.",
            config.auto_update,
            |config, on| config.auto_update = on,
         ),
         ModalSection::Buttons {
            title:   None,
            buttons: vec![ModalButton {
               label:    "Save & Continue".to_owned(),
               danger:   false,
               primary:  true,
               on_press: Arc::new(|| {
                  modal::close_page(PAGE.load(Ordering::Acquire));
                  finish();
               }),
            }],
         },
      ],
   }
}

fn toggle(change: impl FnOnce(&mut LauncherConfig)) {
   config::update(change);
   if !modal::replace_page(PAGE.load(Ordering::Acquire), spec()) {
      modal::close_page(PAGE.load(Ordering::Acquire));
      open();
   }
}

/// Saves the toggles with `onboarded` set, so the modal never returns.
fn finish() {
   config::save_or_report(config::update(|config| config.onboarded = true));
}
