//! Normalized [`ThemeSpec`] and mode-resolved [`ResolvedPalette`].

use std::collections::BTreeMap;

use serde::{
   Deserialize,
   Serialize,
};

use crate::{
   aliases::build_token_map,
   color::{
      Color,
      parse_number,
   },
   css::{
      ThemeMeta,
      ThemeMode,
      parse_css,
      resolve_all_vars,
   },
   layout::{
      LayoutLookup,
      LayoutRule,
      enforce_merge_budget,
      push_warning,
   },
   manifest::ThemeManifest,
};

/// Platform-agnostic theme specification before resolving against Discord's
/// current dark/light mode.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeSpec {
   pub meta:            ThemeMeta,
   pub root:            BTreeMap<String, String>,
   pub dark:            BTreeMap<String, String>,
   pub light:           BTreeMap<String, String>,
   pub radius_scale:    Option<f32>,
   /// Element layout rules in stylesheet order, later rules winning per
   /// property.
   pub layout:          Vec<LayoutRule>,
   /// Selectors and properties the layout parser ignored, for the theme
   /// editor to surface.
   pub layout_warnings: Vec<String>,
   /// Where `layout` came from, layer by layer. A `var()` colour resolves
   /// against the tokens in effect, and an overlay can redefine a base token,
   /// so a merge parses every stylesheet layer again against the merged maps.
   ///
   /// Serialized with the spec, so a saved and reloaded theme still resolves
   /// its CSS rules against whatever tokens a later overlay sets.
   #[serde(default, skip_serializing_if = "Vec::is_empty")]
   pub(crate) layout_sources: Vec<LayoutSource>,
}

/// One layer of a theme's layout rules.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LayoutSource {
   /// A comment-free stylesheet, parsed against the effective token maps.
   Css(String),
   /// Rules that arrived typed, from a JSON manifest or a deserialized spec,
   /// with the warnings their validation produced.
   Rules {
      rules:    Vec<LayoutRule>,
      warnings: Vec<String>,
   },
}

/// Fully resolved token table and controls for a concrete [`ThemeMode`].
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedPalette {
   pub mode:         ThemeMode,
   pub tokens:       BTreeMap<String, Color>,
   pub radius_scale: Option<f32>,
}

impl ResolvedPalette {
   #[must_use]
   #[allow(clippy::missing_const_for_fn)] // BTreeMap::is_empty is not const on stable
   pub fn is_active(&self) -> bool {
      !self.tokens.is_empty() || self.radius_scale.is_some()
   }
}

fn parse_float(raw: Option<&str>, range: std::ops::RangeInclusive<f32>) -> Option<f32> {
   let (v, unit) = parse_number(raw?.trim())?;
   let v = if unit.starts_with('%') { v / 100.0 } else { v };
   range.contains(&v).then_some(v)
}

fn extract_radius_scale(vars: &BTreeMap<String, String>) -> Option<f32> {
   parse_float(vars.get("--radius-scale").map(String::as_str), 0.0..=2.5)
}

impl ThemeSpec {
   /// Parses a `.theme.css` stylesheet.
   #[must_use]
   pub fn parse_css(css: &str) -> Self {
      let parsed = parse_css(css);
      let radius_scale = extract_radius_scale(&parsed.root);
      Self {
         meta: parsed.meta,
         root: parsed.root,
         dark: parsed.dark,
         light: parsed.light,
         radius_scale,
         layout: parsed.layout,
         layout_warnings: parsed.layout_warnings,
         layout_sources: parsed.layout_source.map(LayoutSource::Css).into_iter().collect(),
      }
   }

   /// Parses a `.theme.json` manifest.
   pub fn parse_json(json: &str) -> Result<Self, serde_json::Error> {
      let manifest: ThemeManifest = serde_json::from_str(json)?;
      Ok(Self::from(manifest))
   }

   /// Parses either `.theme.json` or `.theme.css` based on file extension.
   pub fn parse_file(file_name: &str, content: &str) -> Result<Self, String> {
      if file_name.to_ascii_lowercase().ends_with(".theme.json") {
         Self::parse_json(content).map_err(|err| format!("invalid theme json: {err}"))
      } else {
         Ok(Self::parse_css(content))
      }
   }

   /// Layers `overlay` (such as user quick-css) on top of `self`.
   #[must_use]
   pub fn merge(&self, overlay: &Self) -> Self {
      let mut out = self.clone();
      if !overlay.meta.name.is_empty() && out.meta.name.is_empty() {
         out.meta.name.clone_from(&overlay.meta.name);
      }
      if overlay.meta.mode.is_some() {
         out.meta.mode = overlay.meta.mode;
      }
      out.root.extend(
         overlay
            .root
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
      );
      out.dark.extend(
         overlay
            .dark
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
      );
      out.light.extend(
         overlay
            .light
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
      );
      if overlay.radius_scale.is_some() {
         out.radius_scale = overlay.radius_scale;
      }
      let mut sources = self.sources();
      let overlay_from = sources.len();
      sources.extend(overlay.sources());
      out.layout_sources = sources;
      out.rebuild_layout(overlay_from);
      out
   }

   /// This spec's layout layers, treating rules with no recorded source as
   /// one typed layer.
   fn sources(&self) -> Vec<LayoutSource> {
      if !self.layout_sources.is_empty() {
         return self.layout_sources.clone();
      }
      if self.layout.is_empty() && self.layout_warnings.is_empty() {
         return Vec::new();
      }
      vec![LayoutSource::Rules {
         rules:    self.layout.clone(),
         warnings: self.layout_warnings.clone(),
      }]
   }

   /// Rebuilds `layout` from its layers against this spec's token maps.
   /// Layers from `overlay_from` on are the newest overlay.
   fn rebuild_layout(&mut self, overlay_from: usize) {
      let mut layout = Vec::new();
      let mut warnings = Vec::new();
      let mut base_len = 0;
      for (index, source) in self.layout_sources.iter().enumerate() {
         if index == overlay_from {
            base_len = layout.len();
         }
         let (rules, found) = match source {
            LayoutSource::Css(css) => {
               crate::layout::parse(css, &self.root, &self.dark, &self.light)
            },
            LayoutSource::Rules {
               rules,
               warnings,
            } => (rules.clone(), warnings.clone()),
         };
         // A rule that sets nothing is dropped by the lookup anyway, so it
         // must not count against the budget and push out base rules that
         // do; the layer's warnings still say why it was empty.
         layout.extend(rules.into_iter().filter(|rule| !rule.style.is_empty()));
         for warning in found {
            push_warning(&mut warnings, warning);
         }
      }
      if overlay_from >= self.layout_sources.len() {
         base_len = layout.len();
      }
      // The merged result is what the renderer indexes, so the base theme and
      // its overlays share the parser's budget. The overlay wins a tie: it is
      // the operator's own correction, so base rules give way instead of the
      // overlay's tail.
      enforce_merge_budget(&mut layout, base_len, &mut warnings);
      self.layout = layout;
      self.layout_warnings = warnings;
   }

   /// Indexes this theme's layout rules for per-element style lookup.
   #[must_use]
   pub fn layout_lookup(&self) -> LayoutLookup {
      LayoutLookup::new(&self.layout)
   }

   /// Resolves variables, aliases, and control flags for Discord's current
   /// `base_mode` (overridden by `@mode` when explicitly declared).
   #[must_use]
   pub fn resolve(&self, base_mode: ThemeMode) -> ResolvedPalette {
      let mode = self.meta.mode.unwrap_or(base_mode);
      let mut raw = self.root.clone();
      let scoped = match mode {
         ThemeMode::Dark => &self.dark,
         ThemeMode::Light => &self.light,
      };
      raw.extend(scoped.iter().map(|(k, v)| (k.clone(), v.clone())));

      let resolved_vars = resolve_all_vars(&raw);
      let radius_scale = extract_radius_scale(&resolved_vars).or(self.radius_scale);
      let tokens = build_token_map(&resolved_vars, mode);
      ResolvedPalette {
         mode,
         tokens,
         radius_scale,
      }
   }

   /// Whether this theme produces any active override in dark or light mode,
   /// or sets any element layout. A rule with no declarations is not an active
   /// layout, matching what `style_for` can return.
   #[must_use]
   pub fn is_active(&self) -> bool {
      self.layout.iter().any(|rule| !rule.style.is_empty())
         || self.resolve(ThemeMode::Dark).is_active()
         || self.resolve(ThemeMode::Light).is_active()
   }
}
