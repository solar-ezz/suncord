//! Optional JSON theme manifest format convertible to [`ThemeSpec`].

use std::collections::BTreeMap;

use serde::{
   Deserialize,
   Serialize,
};

use crate::{
   css::{
      ThemeMeta,
      ThemeMode,
   },
   layout::{
      ElementSelector,
      LayoutRule,
      enforce_rule_budget,
      push_warning,
      validate_style,
   },
   spec::ThemeSpec,
};

/// JSON representation of a Sunbird theme (`.theme.json`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ThemeManifest {
   #[serde(default)]
   pub name:         String,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub description:  Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub author:       Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub version:      Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub source:       Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub mode:         Option<ThemeMode>,
   /// Base variables applied in both dark and light modes (with or without
   /// leading `--`).
   #[serde(default)]
   pub tokens:       BTreeMap<String, String>,
   #[serde(default)]
   pub dark_tokens:  BTreeMap<String, String>,
   #[serde(default)]
   pub light_tokens: BTreeMap<String, String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub radius_scale: Option<f32>,
   /// Element layout rules, same shape the runtime applies from `.theme.css`.
   #[serde(default)]
   pub layout:       Vec<LayoutRule>,
}

fn normalize_map(input: BTreeMap<String, String>) -> BTreeMap<String, String> {
   input
      .into_iter()
      .map(|(k, v)| {
         let lower = k.trim().to_ascii_lowercase();
         let key = if lower.starts_with("--") {
            lower
         } else {
            format!("--{lower}")
         };
         (key, v.trim().to_owned())
      })
      .collect()
}

impl From<ThemeManifest> for ThemeSpec {
   fn from(manifest: ThemeManifest) -> Self {
      // JSON rules come in already typed, so each value is checked against the
      // property it would be written to with the CSS parser's constraints; a
      // value GPUI cannot encode is dropped with a warning instead of reaching
      // `StyleRefinement`.
      let mut layout = manifest.layout;
      let mut layout_warnings = Vec::new();
      // `LayoutLookup` matches an empty prefix against every id, and CSS
      // rejects the same selectors, so they never reach the index.
      layout.retain(|rule| match &rule.selector {
         ElementSelector::Exact(id) if id.is_empty() => {
            push_warning(
               &mut layout_warnings,
               format!("layout: ignored selector '{}': empty id", rule.selector),
            );
            false
         },
         ElementSelector::Prefix(prefix) if prefix.is_empty() => {
            push_warning(
               &mut layout_warnings,
               format!(
                  "layout: ignored selector '{}': empty prefix",
                  rule.selector
               ),
            );
            false
         },
         _ => true,
      });
      enforce_rule_budget(&mut layout, &mut layout_warnings);
      for rule in &mut layout {
         for warning in validate_style(&mut rule.style, &rule.selector) {
            push_warning(&mut layout_warnings, warning);
         }
      }
      Self {
         meta:            ThemeMeta {
            name:        manifest.name,
            description: manifest.description,
            author:      manifest.author,
            version:     manifest.version,
            source:      manifest.source,
            mode:        manifest.mode,
         },
         root:            normalize_map(manifest.tokens),
         dark:            normalize_map(manifest.dark_tokens),
         light:           normalize_map(manifest.light_tokens),
         radius_scale:    manifest.radius_scale.filter(|v| (0.0..=2.5).contains(v)),
         layout,
         layout_warnings,
         // Typed rules carry literal colours, so there is nothing to parse
         // again when a merge changes the tokens.
         layout_sources:  Vec::new(),
      }
   }
}
