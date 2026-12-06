//! `ui.add-completions`: plugins' rows in the message box's `:` autocomplete.

use std::sync::atomic::{
   AtomicU64,
   Ordering,
};

use wasmtime::component::Resource;

use crate::{
   Completion,
   WasmCompletions,
   wasm::{
      Guest,
      bindings::sunbird::plugin::ui,
      imports::refusal,
   },
};

/// A plugin's autocomplete rows, which it takes down when dropped.
pub struct Completions(WasmCompletions);

impl Drop for Completions {
   fn drop(&mut self) {
      if let Some(platform) = crate::platform() {
         platform.completions_removed(&self.0);
      }
   }
}

impl ui::HostCompletions for Guest {
   fn drop(&mut self, completions: Resource<Completions>) -> wasmtime::Result<()> {
      self.table.delete(completions)?;
      Ok(())
   }
}

impl Guest {
   pub(crate) fn add_completions(
      &mut self,
      rows: Vec<ui::Completion>,
   ) -> Result<Resource<Completions>, ui::UiError> {
      static NEXT: AtomicU64 = AtomicU64::new(1);
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      let completions = WasmCompletions {
         id:     NEXT.fetch_add(1, Ordering::Relaxed),
         plugin: self.plugin.name.clone(),
         rows:   rows
            .into_iter()
            .map(|row| {
               Completion {
                  name:   row.name,
                  insert: row.insert,
               }
            })
            .collect(),
      };
      platform.completions_added(&completions).map_err(refusal)?;
      self
         .table
         .push(Completions(completions))
         .map_err(|_| ui::UiError::Failed)
   }
}
