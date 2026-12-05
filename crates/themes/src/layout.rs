//! Element layout rules in `.theme.css`, keyed by GPUI element id.
//!
//! Discord's desktop client builds its interface from `gpui::Div`s, and every
//! Div may carry an `ElementId`. A theme targets one with a plain CSS id
//! selector (`#member-list-rows`) or an id prefix (`[id^="member-"]`), and the
//! declarations in that block become a [`LayoutRule`] the runtime writes into
//! GPUI's `StyleRefinement`.
//!
//! Rules may sit at the top level or nest inside `.theme-dark`,
//! `.theme-light`, and `@media (prefers-color-scheme: ...)` blocks the same
//! way colour tokens do. Any other selector form (classes, combinators,
//! pseudo-classes, other attribute operators) is ignored with a warning so
//! the rest of a theme's stylesheet keeps working.

use std::{
   collections::{
      BTreeMap,
      HashMap,
   },
   fmt,
};

use serde::{
   Deserialize,
   Serialize,
};

use crate::{
   color::{
      Color,
      parse_css_color,
      parse_number,
   },
   css::{
      Scope,
      ThemeMode,
      classify_single_selector,
      resolve_all_vars,
      split_top_level_comma,
      strip_important,
   },
};

/// A stylesheet large enough to be hostile still gets parsed: depth, rule, and
/// warning budgets keep untrusted input from exhausting anything.
const MAX_LAYOUT_DEPTH: usize = 8;
/// The one rule budget every source shares: CSS parsing, JSON manifests, and
/// merged overlays, so the lookup can never index more than this.
pub(crate) const MAX_LAYOUT_RULES: usize = 4096;
const MAX_LAYOUT_WARNINGS: usize = 64;
const RULE_LIMIT_WARNING: &str = "layout: rule limit reached, the rest were ignored";

/// Prefix lists `style_for` merges from the stack. A stylesheet with more
/// overlapping prefixes falls back to a heap list so the cascade stays in
/// stylesheet order.
const INLINE_PREFIX_LISTS: usize = 8;

/// A simple selector naming GPUI elements: `#id` or `[id^="prefix"]`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ElementSelector {
   /// Matches one element id exactly.
   Exact(String),
   /// Matches every element id that starts with this value.
   Prefix(String),
}

impl ElementSelector {
   /// Whether `id` is this selector's element.
   #[must_use]
   pub fn matches(&self, id: &str) -> bool {
      match self {
         Self::Exact(exact) => exact == id,
         Self::Prefix(prefix) => id.starts_with(prefix.as_str()),
      }
   }
}

impl fmt::Display for ElementSelector {
   fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      match self {
         Self::Exact(exact) => write!(formatter, "#{exact}"),
         Self::Prefix(prefix) => write!(formatter, "[id^=\"{prefix}\"]"),
      }
   }
}

/// One layout rule: which elements it targets, the mode it applies in, and the
/// declarations it sets. Later rules win per property when several match an
/// element, so order is meaningful.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LayoutRule {
   pub selector: ElementSelector,
   /// `None` applies in both dark and light mode.
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub mode:     Option<ThemeMode>,
   #[serde(default)]
   pub style:    LayoutStyle,
}

impl LayoutRule {
   /// Whether this rule targets `id`, ignoring its mode.
   #[must_use]
   pub fn matches(&self, id: &str) -> bool {
      self.selector.matches(id)
   }

   /// Whether this rule applies when the client is in `mode`.
   #[must_use]
   pub const fn applies_to(&self, mode: ThemeMode) -> bool {
      match self.mode {
         None => true,
         Some(scoped) => matches!(
            (scoped, mode),
            (ThemeMode::Dark, ThemeMode::Dark) | (ThemeMode::Light, ThemeMode::Light)
         ),
      }
   }
}

/// GPUI's `Display` values a theme can set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Display {
   None,
   Flex,
   Block,
   Grid,
}

/// GPUI's `Position` values a theme can set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Position {
   Relative,
   Absolute,
}

/// `flex-direction`, parsed ahead of the runtime being able to write it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FlexDirection {
   Row,
   RowReverse,
   Column,
   ColumnReverse,
}

/// `flex-wrap`, which maps to GPUI's `FlexWrap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FlexWrap {
   #[serde(rename = "nowrap")]
   NoWrap,
   Wrap,
   WrapReverse,
}

/// `align-items`, which maps to GPUI's `AlignItems`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AlignItems {
   FlexStart,
   FlexEnd,
   Center,
   Baseline,
   Stretch,
}

/// `justify-content`, which maps to GPUI's `JustifyContent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JustifyContent {
   FlexStart,
   FlexEnd,
   Center,
   SpaceBetween,
   SpaceAround,
   SpaceEvenly,
}

/// `overflow-x` and `overflow-y` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Overflow {
   Visible,
   Hidden,
   Scroll,
}

/// A length: pixels, percent of the parent, or `auto`. `rem` is converted to
/// pixels at 16 per rem while parsing, so the runtime only sees these two
/// units.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "unit", content = "value", rename_all = "lowercase")]
pub enum Length {
   Px(f32),
   Percent(f32),
   Auto,
}

impl Length {
   /// A pixel length.
   #[must_use]
   pub const fn px(value: f32) -> Self {
      Self::Px(value)
   }

   /// Whether this is a literal `0`.
   #[must_use]
   pub const fn is_zero(self) -> bool {
      matches!(self, Self::Px(value) if value == 0.0)
   }
}

/// Top, right, bottom and left values, each optional so a later rule can
/// override a single side without touching the others.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Sides {
   #[serde(skip_serializing_if = "Option::is_none")]
   pub top:    Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub right:  Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub bottom: Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub left:   Option<Length>,
}

impl Sides {
   #[must_use]
   pub const fn is_empty(&self) -> bool {
      self.top.is_none() && self.right.is_none() && self.bottom.is_none() && self.left.is_none()
   }

   fn merge(&mut self, later: Self) {
      self.top = later.top.or(self.top);
      self.right = later.right.or(self.right);
      self.bottom = later.bottom.or(self.bottom);
      self.left = later.left.or(self.left);
   }
}

/// The four rounded corners, each optional like [`Sides`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Corners {
   #[serde(skip_serializing_if = "Option::is_none")]
   pub top_left:     Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub top_right:    Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub bottom_right: Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub bottom_left:  Option<Length>,
}

impl Corners {
   #[must_use]
   pub const fn is_empty(&self) -> bool {
      self.top_left.is_none()
         && self.top_right.is_none()
         && self.bottom_right.is_none()
         && self.bottom_left.is_none()
   }

   fn merge(&mut self, later: Self) {
      self.top_left = later.top_left.or(self.top_left);
      self.top_right = later.top_right.or(self.top_right);
      self.bottom_right = later.bottom_right.or(self.bottom_right);
      self.bottom_left = later.bottom_left.or(self.bottom_left);
   }
}

/// A `gap` pair: `row-gap` first, then `column-gap`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct GapSize {
   #[serde(skip_serializing_if = "Option::is_none")]
   pub row:    Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub column: Option<Length>,
}

impl GapSize {
   #[must_use]
   pub const fn is_empty(&self) -> bool {
      self.row.is_none() && self.column.is_none()
   }

   fn merge(&mut self, later: Self) {
      self.row = later.row.or(self.row);
      self.column = later.column.or(self.column);
   }
}

/// A colour a declaration resolved to.
///
/// `var(--token)` is resolved from the theme's own variables while parsing,
/// once per mode, so a token only one mode defines stays unresolved in the
/// other instead of reusing its colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorValue {
   /// The same colour in both modes.
   Fixed(Color),
   /// A token whose dark and light values differ, or that only one mode
   /// defines. A missing side is skipped in that mode.
   Themed {
      #[serde(default, skip_serializing_if = "Option::is_none")]
      dark:  Option<Color>,
      #[serde(default, skip_serializing_if = "Option::is_none")]
      light: Option<Color>,
   },
}

impl ColorValue {
   /// The colour to paint in `mode`, or `None` when the declaration has no
   /// value for that mode.
   #[must_use]
   pub const fn resolve(self, mode: ThemeMode) -> Option<Color> {
      match self {
         Self::Fixed(color) => Some(color),
         Self::Themed {
            dark,
            light,
         } => match mode {
            ThemeMode::Dark => dark,
            ThemeMode::Light => light,
         },
      }
   }

   /// Both mode colours, so merging can work per mode.
   const fn pair(self) -> (Option<Color>, Option<Color>) {
      match self {
         Self::Fixed(color) => (Some(color), Some(color)),
         Self::Themed {
            dark,
            light,
         } => (dark, light),
      }
   }

   /// Layers `later` over `earlier` per mode: a declaration that has no colour
   /// for a mode keeps the one an earlier rule set there, so an unresolved
   /// value never clears a valid background.
   fn merge(later: Option<Self>, earlier: Option<Self>) -> Option<Self> {
      let (later_dark, later_light) = later.map_or((None, None), Self::pair);
      let (earlier_dark, earlier_light) = earlier.map_or((None, None), Self::pair);
      let dark = later_dark.or(earlier_dark);
      let light = later_light.or(earlier_light);
      match (dark, light) {
         (None, None) => None,
         (Some(dark), Some(light)) if dark == light => Some(Self::Fixed(dark)),
         (dark, light) => Some(Self::Themed {
            dark,
            light,
         }),
      }
   }
}

/// The typed `StyleRefinement` fields a layout rule can set. Every field is
/// optional so matching rules merge by property, later ones winning.
///
/// `flex-direction` and `flex-grow` are parsed but not applied until the
/// runtime can write those fields; `flex-shrink` is applied today.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct LayoutStyle {
   #[serde(skip_serializing_if = "Option::is_none")]
   pub display:         Option<Display>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub width:           Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub height:          Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub min_width:       Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub min_height:      Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub max_width:       Option<Length>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub max_height:      Option<Length>,
   #[serde(skip_serializing_if = "Sides::is_empty")]
   pub padding:         Sides,
   #[serde(skip_serializing_if = "GapSize::is_empty")]
   pub gap:             GapSize,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub position:        Option<Position>,
   #[serde(skip_serializing_if = "Sides::is_empty")]
   pub inset:           Sides,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub flex_direction:  Option<FlexDirection>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub flex_wrap:       Option<FlexWrap>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub flex_grow:       Option<f32>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub flex_shrink:     Option<f32>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub align_items:     Option<AlignItems>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub justify_content: Option<JustifyContent>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub opacity:         Option<f32>,
   #[serde(skip_serializing_if = "Sides::is_empty")]
   pub border_width:    Sides,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub border_color:    Option<ColorValue>,
   #[serde(skip_serializing_if = "Corners::is_empty")]
   pub border_radius:   Corners,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub background:      Option<ColorValue>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub overflow_x:      Option<Overflow>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub overflow_y:      Option<Overflow>,
}

impl LayoutStyle {
   /// Whether no property is set.
   #[must_use]
   pub const fn is_empty(&self) -> bool {
      self.display.is_none()
         && self.width.is_none()
         && self.height.is_none()
         && self.min_width.is_none()
         && self.min_height.is_none()
         && self.max_width.is_none()
         && self.max_height.is_none()
         && self.padding.is_empty()
         && self.gap.is_empty()
         && self.position.is_none()
         && self.inset.is_empty()
         && self.flex_direction.is_none()
         && self.flex_wrap.is_none()
         && self.flex_grow.is_none()
         && self.flex_shrink.is_none()
         && self.align_items.is_none()
         && self.justify_content.is_none()
         && self.opacity.is_none()
         && self.border_width.is_empty()
         && self.border_color.is_none()
         && self.border_radius.is_empty()
         && self.background.is_none()
         && self.overflow_x.is_none()
         && self.overflow_y.is_none()
   }

   /// Layers `later` over `self`, one property at a time.
   pub fn merge(&mut self, later: &Self) {
      self.display = later.display.or(self.display);
      self.width = later.width.or(self.width);
      self.height = later.height.or(self.height);
      self.min_width = later.min_width.or(self.min_width);
      self.min_height = later.min_height.or(self.min_height);
      self.max_width = later.max_width.or(self.max_width);
      self.max_height = later.max_height.or(self.max_height);
      self.padding.merge(later.padding);
      self.gap.merge(later.gap);
      self.position = later.position.or(self.position);
      self.inset.merge(later.inset);
      self.flex_direction = later.flex_direction.or(self.flex_direction);
      self.flex_wrap = later.flex_wrap.or(self.flex_wrap);
      self.flex_grow = later.flex_grow.or(self.flex_grow);
      self.flex_shrink = later.flex_shrink.or(self.flex_shrink);
      self.align_items = later.align_items.or(self.align_items);
      self.justify_content = later.justify_content.or(self.justify_content);
      self.opacity = later.opacity.or(self.opacity);
      self.border_width.merge(later.border_width);
      self.border_color = ColorValue::merge(later.border_color, self.border_color);
      self.border_radius.merge(later.border_radius);
      self.background = ColorValue::merge(later.background, self.background);
      self.overflow_x = later.overflow_x.or(self.overflow_x);
      self.overflow_y = later.overflow_y.or(self.overflow_y);
   }

   /// Removes colour fields with no value in `mode`. `apply` skips an
   /// unresolved colour, so a style left holding only those would report a
   /// match for an element the theme never styles in this mode. Merging keeps
   /// an earlier rule's colour per mode, so this drops only a colour that no
   /// matching rule resolved.
   fn drop_unresolved_colours(&mut self, mode: ThemeMode) {
      if self
         .background
         .is_some_and(|value| value.resolve(mode).is_none())
      {
         self.background = None;
      }
      if self
         .border_color
         .is_some_and(|value| value.resolve(mode).is_none())
      {
         self.border_color = None;
      }
   }
}

/// Rules indexed for per-element lookup: exact ids in a map, prefix selectors
/// in a short scan list. Building it once keeps per-element work to a hash
/// lookup and a few `starts_with` checks.
#[derive(Clone, Debug, Default)]
pub struct LayoutLookup {
   rules:    Vec<LayoutRule>,
   exact:    HashMap<String, Vec<usize>>,
   prefixes: Vec<(String, Vec<usize>)>,
}

impl LayoutLookup {
   /// Indexes `rules`, keeping their order for the cascade. Rules with no
   /// declarations are dropped here, so an empty rule never makes a theme look
   /// active or reach `style_for`, and the rule budget bounds the index.
   #[must_use]
   pub fn new(rules: &[LayoutRule]) -> Self {
      let mut lookup = Self::default();
      for rule in rules.iter().filter(|rule| !rule.style.is_empty()) {
         if lookup.rules.len() >= MAX_LAYOUT_RULES {
            break;
         }
         let index = lookup.rules.len();
         lookup.rules.push(rule.clone());
         match &rule.selector {
            ElementSelector::Exact(id) => lookup.exact.entry(id.clone()).or_default().push(index),
            ElementSelector::Prefix(prefix) => {
               if let Some((_, indices)) = lookup
                  .prefixes
                  .iter_mut()
                  .find(|(seen, _)| seen == prefix)
               {
                  indices.push(index);
               } else {
                  lookup.prefixes.push((prefix.clone(), vec![index]));
               }
            },
         }
      }
      lookup
   }

   /// Whether no rule is indexed.
   #[must_use]
   pub const fn is_empty(&self) -> bool {
      self.rules.is_empty()
   }

   /// How many rules are indexed.
   #[must_use]
   pub const fn len(&self) -> usize {
      self.rules.len()
   }

   /// Merges every rule that targets `id` in `mode`, in stylesheet order, and
   /// returns the result. `None` when nothing matches or nothing was set.
   #[must_use]
   pub fn style_for(&self, id: &str, mode: ThemeMode) -> Option<LayoutStyle> {
      let mut style = LayoutStyle::default();
      let exact = self.exact.get(id).map_or(&[][..], Vec::as_slice);
      if self.prefixes.is_empty() {
         for &index in exact {
            let rule = &self.rules[index];
            if rule.applies_to(mode) {
               style.merge(&rule.style);
            }
         }
      } else {
         // This runs for every element with an id on every layout, so each prefix
         // is tested once per lookup instead of once per matching rule. Only the
         // lists that matched are then merged, each already in stylesheet order.
         let mut inline: [&[usize]; INLINE_PREFIX_LISTS] = [&[]; INLINE_PREFIX_LISTS];
         let mut matched = 0usize;
         let mut overflow: Vec<&[usize]> = Vec::new();
         for (prefix, indices) in &self.prefixes {
            if !id.starts_with(prefix.as_str()) {
               continue;
            }
            if let Some(slot) = inline.get_mut(matched) {
               *slot = indices;
               matched += 1;
            } else {
               overflow.push(indices);
            }
         }
         if overflow.is_empty() {
            self.merge_in_order(exact, &inline[..matched], mode, &mut style);
         } else {
            let mut lists = Vec::with_capacity(matched + overflow.len());
            lists.extend_from_slice(&inline[..matched]);
            lists.extend(overflow);
            self.merge_in_order(exact, &lists, mode, &mut style);
         }
      }
      style.drop_unresolved_colours(mode);
      (!style.is_empty()).then_some(style)
   }

   fn merge_in_order(
      &self,
      exact: &[usize],
      prefixes: &[&[usize]],
      mode: ThemeMode,
      style: &mut LayoutStyle,
   ) {
      let mut after = None;
      while let Some(index) = next_hit(exact, prefixes, after) {
         let rule = &self.rules[index];
         if rule.applies_to(mode) {
            style.merge(&rule.style);
         }
         after = Some(index);
      }
   }
}

/// The lowest rule index past `after` among the exact list and the matching
/// prefix lists.
fn next_hit(exact: &[usize], prefixes: &[&[usize]], after: Option<usize>) -> Option<usize> {
   let first_past = |indices: &[usize]| {
      let start = after.map_or(0, |after| indices.partition_point(|&index| index <= after));
      indices.get(start).copied()
   };
   prefixes
      .iter()
      .filter_map(|indices| first_past(indices))
      .chain(first_past(exact))
      .min()
}

const DISPLAY: [(&str, Display); 4] = [
   ("none", Display::None),
   ("flex", Display::Flex),
   ("block", Display::Block),
   ("grid", Display::Grid),
];

const POSITION: [(&str, Position); 2] = [
   ("relative", Position::Relative),
   ("absolute", Position::Absolute),
];

const FLEX_DIRECTION: [(&str, FlexDirection); 4] = [
   ("row", FlexDirection::Row),
   ("row-reverse", FlexDirection::RowReverse),
   ("column", FlexDirection::Column),
   ("column-reverse", FlexDirection::ColumnReverse),
];

const FLEX_WRAP: [(&str, FlexWrap); 3] = [
   ("nowrap", FlexWrap::NoWrap),
   ("wrap", FlexWrap::Wrap),
   ("wrap-reverse", FlexWrap::WrapReverse),
];

const ALIGN_ITEMS: [(&str, AlignItems); 5] = [
   ("flex-start", AlignItems::FlexStart),
   ("flex-end", AlignItems::FlexEnd),
   ("center", AlignItems::Center),
   ("baseline", AlignItems::Baseline),
   ("stretch", AlignItems::Stretch),
];

const JUSTIFY_CONTENT: [(&str, JustifyContent); 6] = [
   ("flex-start", JustifyContent::FlexStart),
   ("flex-end", JustifyContent::FlexEnd),
   ("center", JustifyContent::Center),
   ("space-between", JustifyContent::SpaceBetween),
   ("space-around", JustifyContent::SpaceAround),
   ("space-evenly", JustifyContent::SpaceEvenly),
];

const OVERFLOW: [(&str, Overflow); 3] = [
   ("visible", Overflow::Visible),
   ("hidden", Overflow::Hidden),
   ("scroll", Overflow::Scroll),
];

fn keyword<T: Copy>(value: &str, table: &[(&str, T)]) -> Result<T, &'static str> {
   let value = value.trim();
   table
      .iter()
      .find(|(name, _)| value.eq_ignore_ascii_case(name))
      .map(|&(_, keyword)| keyword)
      .ok_or("unsupported value")
}

/// Parses `px`, `%`, `rem` (converted at 16px per rem), a bare `0`, and
/// `auto` when the property accepts it. Negative values are kept and rejected
/// by the callers that do not allow them.
fn length(value: &str, allow_auto: bool) -> Result<Length, &'static str> {
   let value = value.trim();
   if value.eq_ignore_ascii_case("auto") {
      return allow_auto.then_some(Length::Auto).ok_or("auto is not supported here");
   }
   let (number, unit) = parse_number(value).ok_or("not a length")?;
   let unit = unit.trim().to_ascii_lowercase();
   let length = match unit.as_str() {
      "" if number == 0.0 => Length::Px(0.0),
      "" => return Err("a length needs a unit"),
      "px" => Length::Px(number),
      "%" => Length::Percent(number),
      "rem" => Length::Px(number * 16.0),
      _ => return Err("unsupported length unit"),
   };
   // A huge `rem` overflows to infinity once converted, and JSON rules
   // already refuse non-finite lengths, so CSS refuses them too.
   match length {
      Length::Px(number) | Length::Percent(number) if !number.is_finite() => {
         Err("length is out of range")
      },
      other => Ok(other),
   }
}

/// A size or inset that cannot be negative.
fn size(value: &str) -> Result<Length, &'static str> {
   let length = length(value, true)?;
   match length {
      Length::Px(number) | Length::Percent(number) if number < 0.0 => {
         Err("value must not be negative")
      },
      other => Ok(other),
   }
}

/// A pixel length for fields GPUI stores as `Pixels`, so percent and `auto`
/// are refused rather than silently misapplied.
fn px_length(value: &str) -> Result<Length, &'static str> {
   match length(value, false)? {
      Length::Px(number) if number >= 0.0 => Ok(Length::Px(number)),
      Length::Px(_) => Err("value must not be negative"),
      _ => Err("percentage is not supported here"),
   }
}

fn edges(
   value: &str,
   parse: impl Fn(&str) -> Result<Length, &'static str>,
) -> Result<[Length; 4], &'static str> {
   let parts = split_values(value);
   let lengths = parts
      .iter()
      .map(|part| parse(part))
      .collect::<Result<Vec<_>, _>>()?;
   match lengths.as_slice() {
      [all] => Ok([*all, *all, *all, *all]),
      [vertical, horizontal] => Ok([*vertical, *horizontal, *vertical, *horizontal]),
      [top, horizontal, bottom] => Ok([*top, *horizontal, *bottom, *horizontal]),
      [top, right, bottom, left] => Ok([*top, *right, *bottom, *left]),
      _ => Err("expected one to four values"),
   }
}

fn sides(
   value: &str,
   parse: impl Fn(&str) -> Result<Length, &'static str>,
) -> Result<Sides, &'static str> {
   let [top, right, bottom, left] = edges(value, parse)?;
   Ok(Sides {
      top: Some(top),
      right: Some(right),
      bottom: Some(bottom),
      left: Some(left),
   })
}

fn corners(
   value: &str,
   parse: impl Fn(&str) -> Result<Length, &'static str>,
) -> Result<Corners, &'static str> {
   let [top_left, top_right, bottom_right, bottom_left] = edges(value, parse)?;
   Ok(Corners {
      top_left: Some(top_left),
      top_right: Some(top_right),
      bottom_right: Some(bottom_right),
      bottom_left: Some(bottom_left),
   })
}

fn gap(value: &str) -> Result<GapSize, &'static str> {
   let parts = split_values(value);
   let lengths = parts
      .iter()
      .map(|part| px_length(part))
      .collect::<Result<Vec<_>, _>>()?;
   match lengths.as_slice() {
      [all] => Ok(GapSize {
         row:    Some(*all),
         column: Some(*all),
      }),
      [row, column] => Ok(GapSize {
         row:    Some(*row),
         column: Some(*column),
      }),
      _ => Err("expected one or two values"),
   }
}

fn ratio(value: &str) -> Result<f32, &'static str> {
   let (number, unit) = parse_number(value.trim()).ok_or("not a number")?;
   if !unit.trim().is_empty() {
      return Err("expected a unitless number");
   }
   (number >= 0.0).then_some(number).ok_or("expected a non-negative number")
}

fn opacity(value: &str) -> Result<f32, &'static str> {
   let (number, unit) = parse_number(value.trim()).ok_or("not a number")?;
   let number = match unit.trim().to_ascii_lowercase().as_str() {
      "" => number,
      "%" => number / 100.0,
      _ => return Err("expected a number or percentage"),
   };
   (0.0..=1.0).contains(&number).then_some(number).ok_or("expected 0 to 1")
}

fn overflow_pair(value: &str) -> Result<(Overflow, Overflow), &'static str> {
   let parts = split_values(value);
   match parts.as_slice() {
      [both] => keyword(both, &OVERFLOW).map(|overflow| (overflow, overflow)),
      [x, y] => Ok((keyword(x, &OVERFLOW)?, keyword(y, &OVERFLOW)?)),
      _ => Err("expected one or two values"),
   }
}

/// Splits a value into whitespace-separated parts, ignoring whitespace inside
/// parentheses and quotes so `rgb(1 2 3)` and `var(--x, #fff)` stay whole.
fn split_values(value: &str) -> Vec<&str> {
   let bytes = value.as_bytes();
   let mut parts = Vec::new();
   let mut start = 0usize;
   let mut paren = 0usize;
   let mut quote: Option<u8> = None;
   for (index, &byte) in bytes.iter().enumerate() {
      if let Some(open) = quote {
         if byte == open {
            quote = None;
         }
         continue;
      }
      match byte {
         b'"' | b'\'' => quote = Some(byte),
         b'(' => paren += 1,
         b')' => paren = paren.saturating_sub(1),
         b' ' | b'\t' | b'\r' | b'\n' if paren == 0 => {
            let part = value[start..index].trim();
            if !part.is_empty() {
               parts.push(part);
            }
            start = index + 1;
         },
         _ => {},
      }
   }
   let last = value[start.min(value.len())..].trim();
   if !last.is_empty() {
      parts.push(last);
   }
   parts
}

/// Splits a selector list on top-level commas only, so a comma inside
/// `:is(.a, #member)` or `[id^="a,b"]` stays part of its selector instead of
/// turning into a separate, accidentally valid element selector.
fn split_selectors(selector: &str) -> Vec<&str> {
   let bytes = selector.as_bytes();
   let mut parts = Vec::new();
   let mut start = 0usize;
   let mut quote: Option<u8> = None;
   let mut paren = 0usize;
   let mut bracket = 0usize;
   let mut escaped = false;
   for (index, &byte) in bytes.iter().enumerate() {
      // An escaped character is part of the identifier it sits in, so `#a\,`
      // keeps its comma instead of ending the selector there.
      if quote.is_none() {
         if escaped {
            escaped = false;
            continue;
         }
         if byte == b'\\' {
            escaped = true;
            continue;
         }
      }
      if let Some(open) = quote {
         // `\"` inside a string is a character, not its end, as the block
         // scanner treats it; ending early would let a quoted comma split
         // the list.
         if escaped {
            escaped = false;
         } else if byte == b'\\' {
            escaped = true;
         } else if byte == open {
            quote = None;
         }
         continue;
      }
      match byte {
         b'"' | b'\'' => quote = Some(byte),
         b'(' => paren += 1,
         b')' => paren = paren.saturating_sub(1),
         b'[' => bracket += 1,
         b']' => bracket = bracket.saturating_sub(1),
         b',' if paren == 0 && bracket == 0 => {
            let part = selector[start..index].trim();
            if !part.is_empty() {
               parts.push(part);
            }
            start = index + 1;
         },
         _ => {},
      }
   }
   let last = selector[start.min(selector.len())..].trim();
   if !last.is_empty() {
      parts.push(last);
   }
   parts
}

/// Whether a selector part is trying to name a GPUI element, so that malformed
/// attempts get a warning while ordinary class or attribute rules stay quiet.
/// Combinators and scope prefixes still count, since `#a .b` and
/// `.theme-dark #a` were meant to reach an element.
fn looks_like_element(part: &str) -> bool {
   part.split_ascii_whitespace().any(|token| {
      token.contains('#') || token.get(..3).is_some_and(|head| head.eq_ignore_ascii_case("[id"))
   })
}

/// Reads one `#id` or `[id^="prefix"]` selector.
fn element_selector(part: &str) -> Result<ElementSelector, &'static str> {
   let part = part.trim();
   if let Some(id) = part.strip_prefix('#') {
      if id.is_empty() {
         return Err("empty id");
      }
      if !id
         .bytes()
         .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
      {
         return Err("ids may only hold letters, digits, - and _");
      }
      return Ok(ElementSelector::Exact(id.to_owned()));
   }
   let inner = part
      .strip_prefix('[')
      .and_then(|rest| rest.strip_suffix(']'))
      .ok_or("expected [id^=\"prefix\"]")?
      .trim();
   let lower = inner.to_ascii_lowercase();
   if !lower.starts_with("id") {
      return Err("only the id attribute can be targeted");
   }
   let rest = inner[2..].trim_start();
   let rest = rest
      .strip_prefix("^=")
      .ok_or("only the ^= prefix operator is supported")?
      .trim();
   let value = unquote(rest).ok_or("the prefix must be quoted")?;
   if value.is_empty() {
      return Err("empty prefix");
   }
   Ok(ElementSelector::Prefix(value.to_owned()))
}

fn unquote(value: &str) -> Option<&str> {
   ['"', '\'']
      .into_iter()
      .find_map(|quote| value.strip_prefix(quote)?.strip_suffix(quote))
}

/// The mode a selector's scope narrows an outer mode to, or the contradiction
/// that drops the block like the token parser does.
fn combine_mode(outer: Option<ThemeMode>, inner: ThemeMode) -> Option<ThemeMode> {
   match outer {
      None => Some(inner),
      Some(mode) if mode == inner => Some(mode),
      Some(_) => None,
   }
}

const fn scope_mode(scope: Scope) -> Option<ThemeMode> {
   match scope {
      Scope::Both => None,
      Scope::Dark => Some(ThemeMode::Dark),
      Scope::Light => Some(ThemeMode::Light),
   }
}

/// The mode a block's own selector list narrows it to.
///
/// Splitting at top-level commas keeps a pseudo-class's inner list opaque: in
/// `:is(.a, .theme-dark, .b)` the class is one alternative inside a selector,
/// not a scope for the block.
fn selector_scope(selector_list: &str) -> Option<Scope> {
   let mut dark = false;
   let mut light = false;
   for part in split_selectors(selector_list) {
      match classify_single_selector(part) {
         Some(Scope::Both) => {
            dark = true;
            light = true;
         },
         Some(Scope::Dark) => dark = true,
         Some(Scope::Light) => light = true,
         None => {},
      }
   }
   match (dark, light) {
      (true, true) => Some(Scope::Both),
      (true, false) => Some(Scope::Dark),
      (false, true) => Some(Scope::Light),
      (false, false) => None,
   }
}

/// The warning for a selector list that names something other than an element
/// while another part of the list does, so ordinary class rules stay quiet.
fn only_elements_warning(part: &str) -> String {
   format!("layout: ignored selector '{part}': only #id and [id^=\"prefix\"] target elements")
}

/// CSS whitespace: space, tab, and the three line breaks.
const fn is_css_whitespace(c: char) -> bool {
   matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c')
}

/// The mode a layout `@media` prelude applies in. Only the two colour scheme
/// features GPUI can follow are supported, optionally behind `screen`, so a
/// print-only or size-based query never styles the running client.
fn layout_media(prelude: &str) -> Option<ThemeMode> {
   let lower = prelude.trim().to_ascii_lowercase();
   let mut rest = lower.strip_prefix("@media")?.trim();
   if let Some(after_type) = rest.strip_prefix("screen") {
      // Any CSS whitespace may separate the media type from `and`, so a
      // query split across lines keeps its rules.
      if !after_type.starts_with(is_css_whitespace) {
         return None;
      }
      rest = after_type.trim_start().strip_prefix("and")?.trim_start();
   }
   let feature = rest.strip_prefix('(')?.strip_suffix(')')?;
   let (name, value) = feature.split_once(':')?;
   if !name.trim().eq_ignore_ascii_case("prefers-color-scheme") {
      return None;
   }
   match value.trim() {
      "dark" => Some(ThemeMode::Dark),
      "light" => Some(ThemeMode::Light),
      _ => None,
   }
}

/// Whether a block holds a declaration that is not a custom property, which
/// marks its selector as a layout attempt even when it cannot target an
/// element. Token-only blocks stay silent, so ordinary theme CSS keeps
/// parsing without warnings.
fn has_layout_declaration(body: &str) -> bool {
   let bytes = body.as_bytes();
   let mut pos = 0usize;
   while pos < bytes.len() {
      while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\r' | b'\n' | b';') {
         pos += 1;
      }
      if pos >= bytes.len() {
         return false;
      }
      let start = pos;
      let mut paren = 0usize;
      let mut quote: Option<u8> = None;
      let mut colon = None;
      while pos < bytes.len() {
         let byte = bytes[pos];
         if let Some(open) = quote {
            if byte == b'\\' && pos + 1 < bytes.len() {
               pos += 2;
               continue;
            }
            if byte == open {
               quote = None;
            }
         } else {
            match byte {
               b'"' | b'\'' => quote = Some(byte),
               b'(' => paren += 1,
               b')' => paren = paren.saturating_sub(1),
               b':' if paren == 0 && colon.is_none() => colon = Some(pos),
               b';' if paren == 0 => break,
               b'{' if paren == 0 => {
                  pos = skip_block(body, pos);
                  colon = None;
                  break;
               },
               _ => {},
            }
         }
         pos += 1;
      }
      if let Some(colon) = colon {
         let name = body[start..colon].trim();
         if !name.is_empty() && !name.starts_with("--") {
            return true;
         }
      }
      if pos < bytes.len() && bytes[pos] == b';' {
         pos += 1;
      }
   }
   false
}

struct Parser<'a> {
   dark:     &'a BTreeMap<String, String>,
   light:    &'a BTreeMap<String, String>,
   rules:    Vec<LayoutRule>,
   warnings: Vec<String>,
}

/// Parses every layout rule in `css`, resolving `var()` colours against the
/// theme's already-parsed token maps. Returns the rules in stylesheet order
/// and up to [`MAX_LAYOUT_WARNINGS`] deduplicated warnings.
pub(crate) fn parse(
   css: &str,
   root: &BTreeMap<String, String>,
   dark: &BTreeMap<String, String>,
   light: &BTreeMap<String, String>,
) -> (Vec<LayoutRule>, Vec<String>) {
   let dark_vars = merged_vars(root, dark);
   let light_vars = merged_vars(root, light);
   let mut parser = Parser {
      dark: &dark_vars,
      light: &light_vars,
      rules: Vec::new(),
      warnings: Vec::new(),
   };
   parser.blocks(css, 0, None);
   (parser.rules, parser.warnings)
}

fn merged_vars(
   root: &BTreeMap<String, String>,
   scoped: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
   let mut vars = root.clone();
   vars.extend(scoped.iter().map(|(name, value)| (name.clone(), value.clone())));
   resolve_all_vars(&vars)
}

pub(crate) fn push_warning(warnings: &mut Vec<String>, message: String) {
   if warnings.len() < MAX_LAYOUT_WARNINGS && !warnings.contains(&message) {
      warnings.push(message);
   }
}

/// Drops rules past [`MAX_LAYOUT_RULES`] and records the same warning the CSS
/// parser emits, so JSON manifests and merged overlays share its budget.
pub(crate) fn enforce_rule_budget(rules: &mut Vec<LayoutRule>, warnings: &mut Vec<String>) {
   if rules.len() > MAX_LAYOUT_RULES {
      rules.truncate(MAX_LAYOUT_RULES);
      push_warning(warnings, RULE_LIMIT_WARNING.to_owned());
   }
}

/// Keeps an overlay's rules when the merged list passes the shared budget.
///
/// The base theme is trimmed from its front, because later rules win per
/// property and the base rules nearest the overlay are the ones the overlay
/// was written against. The overlay itself is never truncated: it is the
/// operator's own correction, and cutting its tail would silently undo it.
pub(crate) fn enforce_merge_budget(
   rules: &mut Vec<LayoutRule>,
   base_len: usize,
   warnings: &mut Vec<String>,
) {
   if rules.len() <= MAX_LAYOUT_RULES {
      return;
   }
   let dropped = (rules.len() - MAX_LAYOUT_RULES).min(base_len);
   if dropped > 0 {
      rules.drain(..dropped);
      push_warning(
         warnings,
         format!("layout: dropped {dropped} base rules to keep the overlay within the rule limit"),
      );
   }
   // Only a caller that skipped its own cap can leave the overlay over budget.
   enforce_rule_budget(rules, warnings);
}

/// Why `length` cannot be written to a GPUI `Pixels` field, matching the CSS
/// parser's `px_length`.
fn px_reason(length: Length) -> Option<&'static str> {
   match length {
      Length::Px(px) if !px.is_finite() => Some("value must be finite"),
      Length::Px(px) if px < 0.0 => Some("value must not be negative"),
      Length::Px(_) => None,
      Length::Percent(_) => Some("percentage is not supported here"),
      Length::Auto => Some("auto is not supported here"),
   }
}

/// Why `length` cannot be written as a size or inset, matching the CSS
/// parser's `size`: percent and `auto` are allowed, negative values are not.
fn size_reason(length: Length) -> Option<&'static str> {
   match length {
      Length::Px(value) if !value.is_finite() => Some("value must be finite"),
      Length::Percent(value) if !value.is_finite() => Some("value must be finite"),
      Length::Px(value) | Length::Percent(value) if value < 0.0 => {
         Some("value must not be negative")
      },
      Length::Px(_) | Length::Percent(_) | Length::Auto => None,
   }
}

/// Why `length` cannot be written as an inset. GPUI accepts negative offsets
/// (CSS `left: -3px`), so only non-finite values are refused.
const fn inset_reason(length: Length) -> Option<&'static str> {
   match length {
      Length::Px(value) if !value.is_finite() => Some("value must be finite"),
      Length::Percent(value) if !value.is_finite() => Some("value must be finite"),
      Length::Px(_) | Length::Percent(_) | Length::Auto => None,
   }
}

fn check_length(
   slot: &mut Option<Length>,
   property: &str,
   selector: &ElementSelector,
   reason: fn(Length) -> Option<&'static str>,
   warnings: &mut Vec<String>,
) {
   let Some(length) = *slot else {
      return;
   };
   let Some(reason) = reason(length) else {
      return;
   };
   *slot = None;
   push_warning(
      warnings,
      format!("layout: {reason} in '{selector}' (property {property})"),
   );
}

fn check_sides(
   sides: &mut Sides,
   names: [&'static str; 4],
   selector: &ElementSelector,
   reason: fn(Length) -> Option<&'static str>,
   warnings: &mut Vec<String>,
) {
   let fields = [
      &mut sides.top,
      &mut sides.right,
      &mut sides.bottom,
      &mut sides.left,
   ];
   for (slot, name) in fields.into_iter().zip(names) {
      check_length(slot, name, selector, reason, warnings);
   }
}

fn check_corners(
   corners: &mut Corners,
   selector: &ElementSelector,
   warnings: &mut Vec<String>,
) {
   let fields = [
      &mut corners.top_left,
      &mut corners.top_right,
      &mut corners.bottom_right,
      &mut corners.bottom_left,
   ];
   let names = [
      "border-top-left-radius",
      "border-top-right-radius",
      "border-bottom-right-radius",
      "border-bottom-left-radius",
   ];
   for (slot, name) in fields.into_iter().zip(names) {
      check_length(slot, name, selector, px_reason, warnings);
   }
}

/// Validates a JSON rule's declarations with the same constraints the CSS
/// parser applies to each destination property, dropping every value it would
/// have rejected and returning a warning for each drop.
pub(crate) fn validate_style(style: &mut LayoutStyle, selector: &ElementSelector) -> Vec<String> {
   let mut warnings = Vec::new();
   for (slot, property) in [
      (&mut style.width, "width"),
      (&mut style.height, "height"),
      (&mut style.min_width, "min-width"),
      (&mut style.min_height, "min-height"),
      (&mut style.max_width, "max-width"),
      (&mut style.max_height, "max-height"),
   ] {
      check_length(slot, property, selector, size_reason, &mut warnings);
   }
   check_sides(
      &mut style.padding,
      [
         "padding-top",
         "padding-right",
         "padding-bottom",
         "padding-left",
      ],
      selector,
      px_reason,
      &mut warnings,
   );
   check_sides(
      &mut style.inset,
      ["top", "right", "bottom", "left"],
      selector,
      inset_reason,
      &mut warnings,
   );
   check_sides(
      &mut style.border_width,
      [
         "border-top-width",
         "border-right-width",
         "border-bottom-width",
         "border-left-width",
      ],
      selector,
      px_reason,
      &mut warnings,
   );
   check_length(&mut style.gap.row, "row-gap", selector, px_reason, &mut warnings);
   check_length(
      &mut style.gap.column,
      "column-gap",
      selector,
      px_reason,
      &mut warnings,
   );
   check_corners(&mut style.border_radius, selector, &mut warnings);
   for (slot, property) in [
      (&mut style.flex_grow, "flex-grow"),
      (&mut style.flex_shrink, "flex-shrink"),
   ] {
      if slot.is_some_and(|value| !value.is_finite() || value < 0.0) {
         *slot = None;
         push_warning(
            &mut warnings,
            format!(
               "layout: expected a non-negative number in '{selector}' (property {property})"
            ),
         );
      }
   }
   if style.opacity.is_some_and(|value| !(0.0..=1.0).contains(&value)) {
      style.opacity = None;
      push_warning(
         &mut warnings,
         format!("layout: expected 0 to 1 in '{selector}' (property opacity)"),
      );
   }
   warnings
}

impl Parser<'_> {
   fn warn(&mut self, message: String) {
      push_warning(&mut self.warnings, message);
   }

   fn blocks(&mut self, css: &str, depth: usize, outer: Option<ThemeMode>) {
      if depth > MAX_LAYOUT_DEPTH {
         return;
      }
      let bytes = css.as_bytes();
      let mut pos = 0usize;
      let mut selector_start = 0usize;
      while pos < bytes.len() {
         let mut paren = 0usize;
         let mut quote: Option<u8> = None;
         while pos < bytes.len() {
            let byte = bytes[pos];
            if let Some(open) = quote {
               if byte == b'\\' && pos + 1 < bytes.len() {
                  pos += 2;
                  continue;
               }
               if byte == open {
                  quote = None;
               }
            } else {
               match byte {
                  b'"' | b'\'' => quote = Some(byte),
                  b'(' => paren += 1,
                  b')' => paren = paren.saturating_sub(1),
                  b';' if paren == 0 => selector_start = pos + 1,
                  b'{' => break,
                  _ => {},
               }
            }
            pos += 1;
         }
         if pos >= bytes.len() {
            break;
         }
         let selector = css[selector_start.min(pos)..pos].trim();
         let body_start = pos + 1;
         pos += 1;
         let mut braces = 1usize;
         let mut quote: Option<u8> = None;
         while pos < bytes.len() && braces > 0 {
            let byte = bytes[pos];
            if let Some(open) = quote {
               if byte == b'\\' && pos + 1 < bytes.len() {
                  pos += 2;
                  continue;
               }
               if byte == open {
                  quote = None;
               }
            } else {
               match byte {
                  b'"' | b'\'' => quote = Some(byte),
                  b'{' => braces += 1,
                  b'}' => braces -= 1,
                  _ => {},
               }
            }
            pos += 1;
         }
         let body_end = if braces == 0 { pos - 1 } else { pos };
         self.block(selector, &css[body_start..body_end], depth, outer);
         selector_start = pos;
      }
   }

   fn block(
      &mut self,
      selector: &str,
      body: &str,
      depth: usize,
      outer: Option<ThemeMode>,
   ) {
      if selector.is_empty() {
         return;
      }
      if selector.starts_with('@') {
         let Some(media) = layout_media(selector) else {
            return;
         };
         let Some(mode) = combine_mode(outer, media) else {
            return;
         };
         if depth < MAX_LAYOUT_DEPTH && body.contains('{') {
            self.blocks(body, depth + 1, Some(mode));
         }
         return;
      }

      let scope = selector_scope(selector);
      // `Some(mode)` is the mode nested rules apply in, `Some(None)` meaning
      // both. `.theme-dark, .theme-light` admits both modes, so it keeps the
      // enclosing restriction; an unrecognised or contradicting scope wraps no
      // rules.
      let nested_mode = match scope {
         None => None,
         Some(Scope::Both) => Some(outer),
         Some(scope) => scope_mode(scope)
            .and_then(|inner| combine_mode(outer, inner))
            .map(Some),
      };

      let (elements, attempted) = self.elements(selector);
      if !elements.is_empty() {
         // Element rules take their mode from the enclosing blocks only: in
         // `.theme-light { .theme-dark, #rail { ... } }` the two selectors are
         // alternatives, so the conflicting scope says nothing about `#rail`.
         let style = self.declarations(body, selector.trim(), outer);
         if !style.is_empty() {
            for selector in elements {
               if self.rules.len() >= MAX_LAYOUT_RULES {
                  self.warn(RULE_LIMIT_WARNING.to_owned());
                  break;
               }
               self.rules.push(LayoutRule {
                  selector,
                  mode: outer,
                  style: style.clone(),
               });
            }
         }
      } else if scope.is_none() && !attempted && has_layout_declaration(body) {
         self.warn(only_elements_warning(selector));
      }

      // A scope whose mode contradicts the enclosing one wraps no rules, so
      // only the recursion is skipped; its element selectors were still parsed
      // against the enclosing mode above.
      if let Some(nested_mode) = nested_mode
         && depth < MAX_LAYOUT_DEPTH
         && body.contains('{')
      {
         self.blocks(body, depth + 1, nested_mode);
      }
   }

   fn elements(&mut self, selector: &str) -> (Vec<ElementSelector>, bool) {
      let parts = split_selectors(selector);
      let mut elements = Vec::new();
      let targets = parts.iter().any(|part| {
         looks_like_element(part) && classify_single_selector(part).is_none()
      });
      for part in parts {
         match element_selector(part) {
            Ok(element) => elements.push(element),
            Err(reason) => {
               // A global scope such as `:root` or `#app-mount.theme-dark`
               // only wraps tokens, so it is not a layout attempt; `#app-mount`
               // itself parses above and keeps working as an element selector.
               if classify_single_selector(part).is_some() {
                  continue;
               }
               if looks_like_element(part) {
                  self.warn(format!("layout: ignored selector '{part}': {reason}"));
               } else if targets {
                  self.warn(only_elements_warning(part));
               }
            },
         }
      }
      (elements, targets)
   }

   fn declarations(
      &mut self,
      body: &str,
      selector: &str,
      mode: Option<ThemeMode>,
   ) -> LayoutStyle {
      let mut style = LayoutStyle::default();
      let bytes = body.as_bytes();
      let mut pos = 0usize;
      while pos < bytes.len() {
         while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\r' | b'\n' | b';') {
            pos += 1;
         }
         if pos >= bytes.len() {
            break;
         }
         let start = pos;
         let mut paren = 0usize;
         let mut quote: Option<u8> = None;
         let mut colon = None;
         let mut nested = false;
         while pos < bytes.len() {
            let byte = bytes[pos];
            if let Some(open) = quote {
               if byte == b'\\' && pos + 1 < bytes.len() {
                  pos += 2;
                  continue;
               }
               if byte == open {
                  quote = None;
               }
            } else {
               match byte {
                  b'"' | b'\'' => quote = Some(byte),
                  b'(' => paren += 1,
                  b')' => paren = paren.saturating_sub(1),
                  b':' if paren == 0 && colon.is_none() => colon = Some(pos),
                  b';' if paren == 0 => break,
                  b'{' if paren == 0 => {
                     nested = true;
                     break;
                  },
                  _ => {},
               }
            }
            pos += 1;
         }
         if nested {
            self.warn(format!("layout: nested rule inside '{selector}' was ignored"));
            pos = skip_block(body, pos);
            continue;
         }
         let end = pos.min(bytes.len());
         if end < bytes.len() && bytes[end] == b';' {
            pos += 1;
         }
         let Some(colon) = colon else {
            continue;
         };
         let name = body[start..colon].trim().to_ascii_lowercase();
         let value = strip_important(body[colon + 1..end].trim()).trim();
         if name.is_empty() || value.is_empty() {
            continue;
         }
         if name.starts_with("--") {
            // Custom properties are tokens and the token parser already read
            // them, so an element block that only sets tokens is not a layout
            // attempt and stays quiet.
            continue;
         }
         self.apply(&mut style, &name, value, mode, selector);
      }
      style
   }

   fn apply(
      &mut self,
      style: &mut LayoutStyle,
      name: &str,
      value: &str,
      mode: Option<ThemeMode>,
      selector: &str,
   ) {
      let result = match name {
         "display" => keyword(value, &DISPLAY).map(|value| style.display = Some(value)),
         "position" => keyword(value, &POSITION).map(|value| style.position = Some(value)),
         "width" => size(value).map(|value| style.width = Some(value)),
         "height" => size(value).map(|value| style.height = Some(value)),
         "min-width" => size(value).map(|value| style.min_width = Some(value)),
         "min-height" => size(value).map(|value| style.min_height = Some(value)),
         "max-width" => size(value).map(|value| style.max_width = Some(value)),
         "max-height" => size(value).map(|value| style.max_height = Some(value)),
         "padding" => sides(value, px_length).map(|value| style.padding = value),
         "padding-top" => px_length(value).map(|value| style.padding.top = Some(value)),
         "padding-right" => px_length(value).map(|value| style.padding.right = Some(value)),
         "padding-bottom" => px_length(value).map(|value| style.padding.bottom = Some(value)),
         "padding-left" => px_length(value).map(|value| style.padding.left = Some(value)),
         "gap" => gap(value).map(|value| style.gap = value),
         "row-gap" => px_length(value).map(|value| style.gap.row = Some(value)),
         "column-gap" => px_length(value).map(|value| style.gap.column = Some(value)),
         "inset" => sides(value, |value| length(value, true)).map(|value| style.inset = value),
         "top" => length(value, true).map(|value| style.inset.top = Some(value)),
         "right" => length(value, true).map(|value| style.inset.right = Some(value)),
         "bottom" => length(value, true).map(|value| style.inset.bottom = Some(value)),
         "left" => length(value, true).map(|value| style.inset.left = Some(value)),
         "flex-direction" => {
            keyword(value, &FLEX_DIRECTION).map(|value| style.flex_direction = Some(value))
         },
         "flex-wrap" => keyword(value, &FLEX_WRAP).map(|value| style.flex_wrap = Some(value)),
         "flex-grow" => ratio(value).map(|value| style.flex_grow = Some(value)),
         "flex-shrink" => ratio(value).map(|value| style.flex_shrink = Some(value)),
         "align-items" => keyword(value, &ALIGN_ITEMS).map(|value| style.align_items = Some(value)),
         "justify-content" => {
            keyword(value, &JUSTIFY_CONTENT).map(|value| style.justify_content = Some(value))
         },
         "border-width" => sides(value, px_length).map(|value| style.border_width = value),
         "border-top-width" => {
            px_length(value).map(|value| style.border_width.top = Some(value))
         },
         "border-right-width" => {
            px_length(value).map(|value| style.border_width.right = Some(value))
         },
         "border-bottom-width" => {
            px_length(value).map(|value| style.border_width.bottom = Some(value))
         },
         "border-left-width" => {
            px_length(value).map(|value| style.border_width.left = Some(value))
         },
         "border-radius" => corners(value, px_length).map(|value| style.border_radius = value),
         "border-top-left-radius" => {
            px_length(value).map(|value| style.border_radius.top_left = Some(value))
         },
         "border-top-right-radius" => {
            px_length(value).map(|value| style.border_radius.top_right = Some(value))
         },
         "border-bottom-right-radius" => {
            px_length(value).map(|value| style.border_radius.bottom_right = Some(value))
         },
         "border-bottom-left-radius" => {
            px_length(value).map(|value| style.border_radius.bottom_left = Some(value))
         },
         "border-color" => self.color(value, mode).map(|value| {
            style.border_color = ColorValue::merge(Some(value), style.border_color);
         }),
         "background" | "background-color" => self.color(value, mode).map(|value| {
            style.background = ColorValue::merge(Some(value), style.background);
         }),
         "opacity" => opacity(value).map(|value| style.opacity = Some(value)),
         "overflow" => overflow_pair(value).map(|(x, y)| {
            style.overflow_x = Some(x);
            style.overflow_y = Some(y);
         }),
         "overflow-x" => keyword(value, &OVERFLOW).map(|value| style.overflow_x = Some(value)),
         "overflow-y" => keyword(value, &OVERFLOW).map(|value| style.overflow_y = Some(value)),
         "order" => Err("order is not supported by GPUI"),
         "margin" | "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
            Err("margin is not supported by GPUI")
         },
         "cursor" => Err("cursor is not supported"),
         _ => {
            self.warn(format!("layout: unknown property '{name}' in '{selector}'"));
            return;
         },
      };
      if let Err(reason) = result {
         self.warn(format!("layout: {reason} in '{selector}' (property {name})"));
      }
   }

   fn color(
      &self,
      value: &str,
      mode: Option<ThemeMode>,
   ) -> Result<ColorValue, &'static str> {
      let value = value.trim();
      let Some(inner) = var_body(value) else {
         return parse_css_color(value)
            .map(ColorValue::Fixed)
            .ok_or("unsupported colour");
      };
      let (name, fallback) = split_top_level_comma(inner);
      let name = name.trim();
      let name = name
         .strip_prefix("--")
         .ok_or("var() needs a custom property name")?
         .trim();
      if name.is_empty() {
         return Err("var() needs a custom property name");
      }
      let key = format!("--{}", name.to_ascii_lowercase());
      let fallback = fallback.and_then(|fallback| parse_css_color(fallback.trim()));
      // Root tokens live in both maps, so they resolve to the same colour in
      // both modes. A token only one mode defines stays unresolved in the
      // other instead of borrowing that mode's colour.
      let dark = self.dark.get(&key).and_then(|raw| parse_css_color(raw)).or(fallback);
      let light = self.light.get(&key).and_then(|raw| parse_css_color(raw)).or(fallback);
      match mode {
         Some(ThemeMode::Dark) => dark.map(ColorValue::Fixed).ok_or("unknown colour token"),
         Some(ThemeMode::Light) => light.map(ColorValue::Fixed).ok_or("unknown colour token"),
         None => match (dark, light) {
            (None, None) => Err("unknown colour token"),
            (Some(dark), Some(light)) if dark == light => Ok(ColorValue::Fixed(dark)),
            (dark, light) => Ok(ColorValue::Themed {
               dark,
               light,
            }),
         },
      }
   }
}

/// The inside of a `var(...)` call, case-insensitively.
fn var_body(value: &str) -> Option<&str> {
   let head = value.get(..4)?;
   if !head.eq_ignore_ascii_case("var(") {
      return None;
   }
   let inner = value.strip_suffix(')')?;
   Some(&inner[4..])
}

/// Returns the index just past the `}` matching the `{` at `open`.
const fn skip_block(body: &str, open: usize) -> usize {
   let bytes = body.as_bytes();
   let mut depth = 0usize;
   let mut pos = open;
   let mut quote: Option<u8> = None;
   while pos < bytes.len() {
      let byte = bytes[pos];
      if let Some(mark) = quote {
         if byte == b'\\' && pos + 1 < bytes.len() {
            pos += 2;
            continue;
         }
         if byte == mark {
            quote = None;
         }
      } else {
         match byte {
            b'"' | b'\'' => quote = Some(byte),
            b'{' => depth += 1,
            b'}' => {
               depth = depth.saturating_sub(1);
               if depth == 0 {
                  return pos + 1;
               }
            },
            _ => {},
         }
      }
      pos += 1;
   }
   bytes.len()
}

#[cfg(test)]
mod tests {
   use std::time::Instant;

   use super::*;
   use crate::ThemeSpec;

   fn spec(css: &str) -> ThemeSpec {
      ThemeSpec::parse_css(css)
   }

   fn style_of(css: &str) -> LayoutStyle {
      let spec = spec(css);
      assert_eq!(spec.layout.len(), 1, "expected one rule in {css:?}");
      spec.layout[0].style.clone()
   }

   #[test]
   fn parses_exact_prefix_and_comma_selectors() {
      let spec = spec(
         "#member-list-rows { width: 200px; }\n\
          [id^=\"member-\"] { height: 24px; }\n\
          #a, #b { padding: 4px 8px; }",
      );
      assert_eq!(spec.layout.len(), 4);
      assert_eq!(
         spec.layout[0].selector,
         ElementSelector::Exact("member-list-rows".to_owned())
      );
      assert_eq!(
         spec.layout[1].selector,
         ElementSelector::Prefix("member-".to_owned())
      );
      assert_eq!(
         spec.layout[2].selector,
         ElementSelector::Exact("a".to_owned())
      );
      assert_eq!(
         spec.layout[3].selector,
         ElementSelector::Exact("b".to_owned())
      );
      assert_eq!(spec.layout[2].style, spec.layout[3].style);
      assert!(spec.layout_warnings.is_empty(), "{:?}", spec.layout_warnings);
   }

   #[test]
   fn expands_box_shorthands_and_longhands() {
      let style = style_of(
         "#a { padding: 1px 2px 3px 4px; gap: 4px 6px; inset: 1px auto; \
          border-width: 2px 0; border-radius: 1px 2px 3px 4px; }",
      );
      assert_eq!(style.padding.top, Some(Length::Px(1.0)));
      assert_eq!(style.padding.right, Some(Length::Px(2.0)));
      assert_eq!(style.padding.bottom, Some(Length::Px(3.0)));
      assert_eq!(style.padding.left, Some(Length::Px(4.0)));
      assert_eq!(style.gap.row, Some(Length::Px(4.0)));
      assert_eq!(style.gap.column, Some(Length::Px(6.0)));
      assert_eq!(style.inset.top, Some(Length::Px(1.0)));
      assert_eq!(style.inset.right, Some(Length::Auto));
      assert_eq!(style.border_width.top, Some(Length::Px(2.0)));
      assert_eq!(style.border_width.right, Some(Length::Px(0.0)));
      assert_eq!(style.border_radius.top_left, Some(Length::Px(1.0)));
      assert_eq!(style.border_radius.top_right, Some(Length::Px(2.0)));
      assert_eq!(style.border_radius.bottom_right, Some(Length::Px(3.0)));
      assert_eq!(style.border_radius.bottom_left, Some(Length::Px(4.0)));

      let two = style_of("#a { padding: 1px 2px; border-radius: 4px 8px; }");
      assert_eq!(two.padding.top, Some(Length::Px(1.0)));
      assert_eq!(two.padding.right, Some(Length::Px(2.0)));
      assert_eq!(two.padding.bottom, Some(Length::Px(1.0)));
      assert_eq!(two.padding.left, Some(Length::Px(2.0)));
      assert_eq!(two.border_radius.top_left, Some(Length::Px(4.0)));
      assert_eq!(two.border_radius.top_right, Some(Length::Px(8.0)));
      assert_eq!(two.border_radius.bottom_right, Some(Length::Px(4.0)));
      assert_eq!(two.border_radius.bottom_left, Some(Length::Px(8.0)));
   }

   #[test]
   fn longhand_sides_override_shorthands() {
      let style = style_of(
         "#a { padding: 4px; padding-left: 9px; border-radius: 2px; \
          border-top-right-radius: 7px; border-width: 1px 2px; }",
      );
      assert_eq!(style.padding.top, Some(Length::Px(4.0)));
      assert_eq!(style.padding.left, Some(Length::Px(9.0)));
      assert_eq!(style.border_radius.top_left, Some(Length::Px(2.0)));
      assert_eq!(style.border_radius.top_right, Some(Length::Px(7.0)));
      assert_eq!(style.border_width.top, Some(Length::Px(1.0)));
      assert_eq!(style.border_width.right, Some(Length::Px(2.0)));
      assert_eq!(style.border_width.bottom, Some(Length::Px(1.0)));
      assert_eq!(style.border_width.left, Some(Length::Px(2.0)));
   }

   #[test]
   fn parses_layout_properties() {
      let spec = spec(
         ":root { --panel: #445566; }\n\
          #a { display: flex; position: absolute; width: 10px; min-height: 50%; \
          max-width: 4rem; flex-direction: column-reverse; flex-wrap: nowrap; \
          flex-grow: 2; flex-shrink: 0; align-items: center; \
          justify-content: space-between; order: -1; opacity: 50%; \
          overflow: hidden scroll; border-color: #112233; background: var(--panel); }",
      );
      assert_eq!(spec.layout.len(), 1);
      let style = &spec.layout[0].style;
      assert_eq!(style.display, Some(Display::Flex));
      assert_eq!(style.position, Some(Position::Absolute));
      assert_eq!(style.width, Some(Length::Px(10.0)));
      assert_eq!(style.min_height, Some(Length::Percent(50.0)));
      assert_eq!(style.max_width, Some(Length::Px(64.0)));
      assert_eq!(style.flex_direction, Some(FlexDirection::ColumnReverse));
      assert_eq!(style.flex_wrap, Some(FlexWrap::NoWrap));
      assert_eq!(style.flex_grow, Some(2.0));
      assert_eq!(style.flex_shrink, Some(0.0));
      assert_eq!(style.align_items, Some(AlignItems::Center));
      assert_eq!(style.justify_content, Some(JustifyContent::SpaceBetween));
      assert_eq!(style.opacity, Some(0.5));
      assert_eq!(style.overflow_x, Some(Overflow::Hidden));
      assert_eq!(style.overflow_y, Some(Overflow::Scroll));
      assert_eq!(
         style.border_color,
         Some(ColorValue::Fixed(Color::rgb(0x11, 0x22, 0x33)))
      );
      assert_eq!(
         style.background,
         Some(ColorValue::Fixed(Color::rgb(0x44, 0x55, 0x66)))
      );
      assert!(
         spec.layout_warnings
            .iter()
            .any(|warning| warning.contains("order")),
         "{:?}",
         spec.layout_warnings
      );
   }

   #[test]
   fn warns_and_skips_order() {
      let only = spec("#rail { order: -1; }");
      assert!(only.layout.is_empty(), "{:?}", only.layout);
      assert!(
         only.layout_warnings
            .iter()
            .any(|warning| warning.contains("order")),
         "{:?}",
         only.layout_warnings
      );

      let mixed = spec("#rail { order: 2; width: 7px; }");
      assert_eq!(mixed.layout.len(), 1);
      assert_eq!(mixed.layout[0].style.width, Some(Length::Px(7.0)));
   }

   #[test]
   fn converts_units_and_rejects_bad_ones() {
      let style =
         style_of("#a { width: 2rem; height: 50%; min-width: auto; max-width: 0; left: -3px; }");
      assert_eq!(style.width, Some(Length::Px(32.0)));
      assert_eq!(style.height, Some(Length::Percent(50.0)));
      assert_eq!(style.min_width, Some(Length::Auto));
      assert_eq!(style.max_width, Some(Length::Px(0.0)));
      assert_eq!(style.inset.left, Some(Length::Px(-3.0)));

      let bad = spec("#a { width: 10; height: 2em; padding: 50%; margin-left: -1px; }");
      assert_eq!(bad.layout, Vec::new());
      for needle in ["width", "height", "padding", "margin-left"] {
         assert!(
            bad.layout_warnings.iter().any(|warning| warning.contains(needle)),
            "missing {needle}: {:?}",
            bad.layout_warnings
         );
      }
   }

   #[test]
   fn scopes_rules_by_mode_and_media() {
      let spec = spec(
         ".theme-dark { #a { width: 1px; } }\n\
          .theme-light { #b { width: 2px; } }\n\
          @media (prefers-color-scheme: dark) { #c { width: 3px; } }\n\
          @media (prefers-color-scheme: light) { .theme-dark { #d { width: 4px; } } }",
      );
      assert_eq!(spec.layout.len(), 3);
      assert_eq!(spec.layout[0].mode, Some(ThemeMode::Dark));
      assert_eq!(spec.layout[1].mode, Some(ThemeMode::Light));
      assert_eq!(spec.layout[2].mode, Some(ThemeMode::Dark));
      assert!(spec.layout.iter().all(|rule| !rule.matches("d")));
   }

   #[test]
   fn only_supported_media_queries_activate_layout() {
      let spec = spec(
         "@media print and (prefers-color-scheme: dark) { #a { width: 1px; } }\n\
          @media (min-width: 600px) { #b { width: 2px; } }\n\
          @media not screen and (prefers-color-scheme: dark) { #c { width: 3px; } }\n\
          @media (prefers-color-scheme: light) { #d { width: 4px; } }\n\
          @media screen and (prefers-color-scheme: dark) { #e { width: 5px; } }\n\
          @media (prefers-color-scheme: dark), (prefers-color-scheme: light) \
          { #f { width: 6px; } }",
      );
      assert_eq!(spec.layout.len(), 2, "{:?}", spec.layout);
      assert_eq!(
         spec.layout[0].selector,
         ElementSelector::Exact("d".to_owned())
      );
      assert_eq!(spec.layout[0].mode, Some(ThemeMode::Light));
      assert_eq!(
         spec.layout[1].selector,
         ElementSelector::Exact("e".to_owned())
      );
      assert_eq!(spec.layout[1].mode, Some(ThemeMode::Dark));
      assert!(spec.layout_warnings.is_empty(), "{:?}", spec.layout_warnings);
   }

   #[test]
   fn comma_list_scope_does_not_narrow_an_element_rule() {
      let spec = spec(
         ".theme-dark, #rail { width: 200px; }\n\
          .theme-light { #member { width: 1px; } }",
      );
      assert_eq!(spec.layout[0].mode, None);
      let lookup = spec.layout_lookup();
      assert_eq!(
         lookup.style_for("rail", ThemeMode::Light).and_then(|style| style.width),
         Some(Length::Px(200.0))
      );
      assert_eq!(
         lookup
            .style_for("member", ThemeMode::Dark)
            .and_then(|style| style.width),
         None
      );
      assert_eq!(
         lookup
            .style_for("member", ThemeMode::Light)
            .and_then(|style| style.width),
         Some(Length::Px(1.0))
      );
   }

   #[test]
   fn pseudo_class_commas_do_not_scope_a_layout_block() {
      let nested = spec(":is(.a, .theme-dark, .b) { #rail { width: 200px; } }");
      // The wrapper is an unsupported selector, so the inner rule is ignored
      // instead of being scoped to dark by the `.theme-dark` alternative.
      assert!(nested.layout.is_empty(), "{:?}", nested.layout);

      let scoped = spec(".theme-dark { #rail { width: 200px; } }");
      assert_eq!(scoped.layout.len(), 1);
      assert_eq!(scoped.layout[0].mode, Some(ThemeMode::Dark));
   }

   #[test]
   fn sibling_scope_conflict_keeps_the_element_rule() {
      let spec = spec(".theme-light { .theme-dark, #rail { width: 200px; } }");
      assert_eq!(spec.layout.len(), 1);
      assert_eq!(
         spec.layout[0].selector,
         ElementSelector::Exact("rail".to_owned())
      );
      assert_eq!(spec.layout[0].mode, Some(ThemeMode::Light));
      let lookup = spec.layout_lookup();
      assert_eq!(
         lookup
            .style_for("rail", ThemeMode::Light)
            .and_then(|style| style.width),
         Some(Length::Px(200.0))
      );
      assert!(lookup.style_for("rail", ThemeMode::Dark).is_none());
   }

   #[test]
   fn quoted_escapes_and_comment_markers_stay_inside_their_selector() {
      let escaped = spec(r#"[id^="a\"], #rail, end"] { display: none; }"#);
      assert!(
         escaped
            .layout
            .iter()
            .all(|rule| rule.selector != ElementSelector::Exact("rail".to_owned())),
         "{:?}",
         escaped.layout
      );
      assert_eq!(split_selectors("#rail, #friend"), ["#rail", "#friend"]);

      let commented = spec(r#"/* x */ [id^="room/*old*/"] { width: 1px; }"#);
      assert_eq!(commented.layout.len(), 1, "{:?}", commented.layout_warnings);
      assert_eq!(
         commented.layout[0].selector,
         ElementSelector::Prefix("room/*old*/".to_owned())
      );
   }

   #[test]
   fn escaped_commas_and_overflowing_lengths_are_not_rules() {
      let escaped = spec(r"#name\, #rail { display: none; }");
      assert!(
         escaped
            .layout
            .iter()
            .all(|rule| rule.selector != ElementSelector::Exact("rail".to_owned())),
         "{:?}",
         escaped.layout
      );
      assert_eq!(split_selectors("#name, #rail"), ["#name", "#rail"]);

      let huge = spec("#rail { width: 100000000000000000000000000000000000000rem; }");
      assert!(huge.layout.is_empty(), "{:?}", huge.layout);
      assert!(huge.layout_warnings.iter().any(|w| w.contains("out of range")));
      let two = spec("#rail { width: 2rem; }");
      assert_eq!(two.layout[0].style.width, Some(Length::Px(32.0)));
   }

   #[test]
   fn a_scope_list_admitting_both_modes_keeps_its_rules() {
      let both = spec(".theme-dark, .theme-light { #rail { width: 20px; } }");
      assert_eq!(both.layout.len(), 1, "{:?}", both.layout_warnings);
      assert_eq!(both.layout[0].mode, None);

      // Inside a dark block the same list still only admits dark.
      let dark = spec(".theme-dark { .theme-dark, .theme-light { #rail { width: 20px; } } }");
      assert_eq!(dark.layout.len(), 1, "{:?}", dark.layout_warnings);
      assert_eq!(dark.layout[0].mode, Some(ThemeMode::Dark));
   }

   #[test]
   fn media_queries_may_break_lines_after_the_media_type() {
      let split = spec("@media screen\n  and (prefers-color-scheme: dark) { #rail { width: 2px; } }");
      assert_eq!(split.layout.len(), 1, "{:?}", split.layout_warnings);
      assert_eq!(split.layout[0].mode, Some(ThemeMode::Dark));
      let glued = spec("@media screenx and (prefers-color-scheme: dark) { #rail { width: 2px; } }");
      assert!(glued.layout.is_empty(), "{:?}", glued.layout);
   }

   #[test]
   fn app_mount_gets_layout_rules_without_token_noise() {
      let spec = spec(
         "#app-mount { width: 200px; }\n\
          #app-mount { --bg-primary: #123456; }",
      );
      assert_eq!(spec.layout.len(), 1, "{:?}", spec.layout);
      assert_eq!(
         spec.layout[0].selector,
         ElementSelector::Exact("app-mount".to_owned())
      );
      assert_eq!(spec.layout[0].style.width, Some(Length::Px(200.0)));
      assert!(
         spec.layout_warnings.is_empty(),
         "{:?}",
         spec.layout_warnings
      );
   }

   #[test]
   fn splits_selector_lists_only_at_top_level_commas() {
      let spec = spec(
         ":is(.left, #member, .right) { width: 1px; }\n\
          :not(#a, #b) { width: 1px; }\n\
          #member, #friend { height: 2px; }\n\
          [id^=\"a,b\"] { width: 3px; }",
      );
      assert_eq!(spec.layout.len(), 3, "{:?}", spec.layout);
      assert_eq!(
         spec.layout[0].selector,
         ElementSelector::Exact("member".to_owned())
      );
      assert_eq!(
         spec.layout[1].selector,
         ElementSelector::Exact("friend".to_owned())
      );
      assert_eq!(
         spec.layout[2].selector,
         ElementSelector::Prefix("a,b".to_owned())
      );
      assert!(
         spec.layout_warnings
            .iter()
            .any(|warning| warning.contains(":is(")),
         "{:?}",
         spec.layout_warnings
      );
   }

   #[test]
   fn resolves_token_colours_per_mode() {
      let spec = spec(
         ":root { --accent: #ff0000; --panel: #101010; }\n\
          .theme-dark { --panel: #202020; }\n\
          #a { border-color: var(--accent); background: var(--panel); }\n\
          #b { background: var(--missing, #123456); }",
      );
      assert_eq!(
         spec.layout[0].style.border_color,
         Some(ColorValue::Fixed(Color::rgb(0xff, 0, 0)))
      );
      assert_eq!(
         spec.layout[0].style.background,
         Some(ColorValue::Themed {
            dark:  Some(Color::rgb(0x20, 0x20, 0x20)),
            light: Some(Color::rgb(0x10, 0x10, 0x10)),
         })
      );
      assert_eq!(
         spec.layout[1].style.background,
         Some(ColorValue::Fixed(Color::rgb(0x12, 0x34, 0x56)))
      );
   }

   #[test]
   fn a_dark_only_token_stays_unresolved_in_light() {
      let spec = spec(
         ".theme-dark { --panel: #202020; }\n\
          #a { background: var(--panel); }\n\
          #b { background: #ffffff; background: var(--panel); }",
      );
      let background = spec.layout[0].style.background.expect("background");
      assert_eq!(
         background,
         ColorValue::Themed {
            dark:  Some(Color::rgb(0x20, 0x20, 0x20)),
            light: None,
         }
      );
      assert_eq!(
         background.resolve(ThemeMode::Dark).map(Color::to_hex),
         Some("#202020".to_owned())
      );
      assert_eq!(background.resolve(ThemeMode::Light), None);

      // The unresolved declaration must not clear the colour light already had.
      let ordered = spec.layout[1].style.background.expect("background");
      assert_eq!(
         ordered.resolve(ThemeMode::Light).map(Color::to_hex),
         Some("#ffffff".to_owned())
      );
      assert_eq!(
         ordered.resolve(ThemeMode::Dark).map(Color::to_hex),
         Some("#202020".to_owned())
      );
   }

   #[test]
   fn style_for_skips_colours_that_do_not_resolve_in_the_requested_mode() {
      let spec = spec(
         ".theme-dark { --panel: #202020; }\n\
          #rail { background: var(--panel); }\n\
          #rail-bordered { border-color: var(--panel); }\n\
          #rail-sized { background: var(--panel); width: 5px; }\n\
          #rail-kept { background: #ffffff; background: var(--panel); }",
      );
      let lookup = spec.layout_lookup();
      // Light has no `--panel`, so these elements carry no style at all there.
      assert!(lookup.style_for("rail", ThemeMode::Light).is_none());
      assert!(lookup.style_for("rail-bordered", ThemeMode::Light).is_none());
      assert_eq!(
         lookup
            .style_for("rail", ThemeMode::Dark)
            .and_then(|style| style.background)
            .and_then(|value| value.resolve(ThemeMode::Dark)),
         Some(Color::rgb(0x20, 0x20, 0x20))
      );

      // A property that does apply in the mode keeps the style alive without
      // the unresolved colour.
      let sized = lookup.style_for("rail-sized", ThemeMode::Light).expect("light");
      assert_eq!(sized.width, Some(Length::Px(5.0)));
      assert_eq!(sized.background, None);

      // A colour an earlier rule resolved in this mode survives.
      let kept = lookup.style_for("rail-kept", ThemeMode::Light).expect("light");
      assert_eq!(
         kept.background
            .and_then(|value| value.resolve(ThemeMode::Light)),
         Some(Color::rgb(0xff, 0xff, 0xff))
      );
   }

   #[test]
   fn lookup_merges_matching_rules_in_order() {
      let spec = spec(
         "#a { width: 100px; height: 10px; }\n\
          [id^=\"a\"] { width: 200px; opacity: 0.25; }\n\
          #a { width: 300px; }\n\
          .theme-dark { #a { width: 400px; } }\n\
          #ab { height: 20px; }",
      );
      let lookup = spec.layout_lookup();
      let dark = lookup.style_for("a", ThemeMode::Dark).expect("a dark");
      assert_eq!(dark.width, Some(Length::Px(400.0)));
      assert_eq!(dark.height, Some(Length::Px(10.0)));
      assert_eq!(dark.opacity, Some(0.25));
      let light = lookup.style_for("a", ThemeMode::Light).expect("a light");
      assert_eq!(light.width, Some(Length::Px(300.0)));
      let ab = lookup.style_for("ab", ThemeMode::Light).expect("ab");
      assert_eq!(ab.width, Some(Length::Px(200.0)));
      assert_eq!(ab.height, Some(Length::Px(20.0)));
      assert!(lookup.style_for("zzz", ThemeMode::Dark).is_none());
   }

   #[test]
   fn merges_every_matching_prefix_in_stylesheet_order() {
      let spec = spec(
         "[id^=\"a\"] { width: 1px; }\n\
          #abc { height: 2px; }\n\
          [id^=\"ab\"] { width: 3px; opacity: 0.5; }\n\
          [id^=\"abcd\"] { width: 4px; }\n\
          [id^=\"z\"] { width: 9px; }",
      );
      let lookup = spec.layout_lookup();
      let style = lookup.style_for("abc", ThemeMode::Dark).expect("abc");
      assert_eq!(style.width, Some(Length::Px(3.0)));
      assert_eq!(style.height, Some(Length::Px(2.0)));
      assert_eq!(style.opacity, Some(0.5));
      assert!(lookup.style_for("qq", ThemeMode::Dark).is_none());
   }

   #[test]
   fn merges_more_prefixes_than_the_stack_holds() {
      use std::fmt::Write as _;

      let mut css = String::new();
      for count in 1..=12 {
         let _ = writeln!(
            css,
            "[id^=\"{}\"] {{ width: {count}px; }}",
            "a".repeat(count)
         );
      }
      let lookup = spec(&css).layout_lookup();
      let style = lookup
         .style_for(&"a".repeat(12), ThemeMode::Dark)
         .expect("style");
      assert_eq!(style.width, Some(Length::Px(12.0)));
   }

   #[test]
   fn selectors_match_ids() {
      let exact = ElementSelector::Exact("a".to_owned());
      assert!(exact.matches("a"));
      assert!(!exact.matches("ab"));
      let prefix = ElementSelector::Prefix("member-".to_owned());
      assert!(prefix.matches("member-list"));
      assert!(!prefix.matches("members"));
      assert_eq!(prefix.to_string(), "[id^=\"member-\"]");
   }

   #[test]
   fn ignores_unsupported_selectors_with_warnings() {
      let quiet = spec(
         ".sidebar { --bg-primary: #fff; }\n\
          html body { --accent: #f00; }",
      );
      assert_eq!(quiet.layout, Vec::new());
      assert!(
         quiet.layout_warnings.is_empty(),
         "{:?}",
         quiet.layout_warnings
      );

      let noisy = spec(
         "#a:hover { width: 1px; }\n\
          #a .b { width: 1px; }\n\
          .theme-dark #c { width: 1px; }\n\
          [id=\"x\"] { width: 1px; }\n\
          div#d { width: 1px; }\n\
          .sidebar { width: 1px; }\n\
          [data-id=\"x\"] { width: 1px; }\n\
          #a, .b { height: 1px; }",
      );
      assert_eq!(noisy.layout.len(), 1);
      assert_eq!(
         noisy.layout[0].selector,
         ElementSelector::Exact("a".to_owned())
      );
      for needle in [
         "#a:hover",
         "#a .b",
         ".theme-dark #c",
         "[id=\"x\"]",
         "div#d",
         ".sidebar",
         "[data-id=\"x\"]",
         ".b",
      ] {
         assert!(
            noisy.layout_warnings.iter().any(|warning| warning.contains(needle)),
            "missing {needle}: {:?}",
            noisy.layout_warnings
         );
      }
   }

   #[test]
   fn accepts_important_and_warns_on_unsupported_properties() {
      let spec = spec("#a { width: 10px !important; margin: 4px; cursor: pointer; flimflam: 1; }");
      assert_eq!(spec.layout.len(), 1);
      assert_eq!(spec.layout[0].style.width, Some(Length::Px(10.0)));
      for needle in ["margin", "cursor", "flimflam"] {
         assert!(
            spec.layout_warnings.iter().any(|warning| warning.contains(needle)),
            "missing {needle}: {:?}",
            spec.layout_warnings
         );
      }
   }

   #[test]
   fn invalid_values_warn_without_panicking() {
      let spec = spec(
         "#a { width: nope; opacity: 2; flex-grow: -1; border-radius: 1px / 2px; \
          background: linear-gradient(#fff, #000); }",
      );
      assert_eq!(spec.layout, Vec::new());
      assert!(spec.layout_warnings.len() >= 5, "{:?}", spec.layout_warnings);
   }

   #[test]
   fn token_parsing_is_unaffected() {
      let spec = spec(
         ":root { --bg-primary: #101010; }\n\
          #a { width: 1px; }\n\
          .theme-dark { --bg-primary: #202020; }",
      );
      assert_eq!(
         spec.root.get("--bg-primary").map(String::as_str),
         Some("#101010")
      );
      assert_eq!(
         spec.dark.get("--bg-primary").map(String::as_str),
         Some("#202020")
      );
      assert_eq!(spec.layout.len(), 1);
      assert!(
         spec.resolve(ThemeMode::Dark)
            .tokens
            .contains_key("background-base-low")
      );
   }

   #[test]
   fn json_layout_and_cached_specs_deserialize() {
      let json = r##"{
         "name": "Layout JSON",
         "tokens": { "bg-primary": "#101010" },
         "layout": [
            {
               "selector": { "exact": "a" },
               "style": {
                  "width": { "unit": "px", "value": 200.0 },
                  "display": "flex"
               }
            },
            {
               "selector": { "prefix": "member-" },
               "mode": "dark",
               "style": { "padding": { "top": { "unit": "px", "value": 4.0 } } }
            }
         ]
      }"##;
      let spec = ThemeSpec::parse_json(json).expect("json theme");
      assert_eq!(spec.layout.len(), 2);
      assert_eq!(spec.layout[0].style.width, Some(Length::Px(200.0)));
      assert_eq!(spec.layout[0].style.display, Some(Display::Flex));
      assert_eq!(spec.layout[1].mode, Some(ThemeMode::Dark));
      assert_eq!(spec.layout[1].style.padding.top, Some(Length::Px(4.0)));

      let cached = serde_json::to_string(&spec).expect("serialize");
      let back: ThemeSpec = serde_json::from_str(&cached).expect("deserialize");
      assert_eq!(back, spec);

      let older: ThemeSpec =
         serde_json::from_str(r##"{ "meta": { "name": "Old" }, "root": { "--x": "#fff" } }"##)
            .expect("older cache");
      assert_eq!(older.meta.name, "Old");
      assert_eq!(older.layout, Vec::new());
   }

   #[test]
   fn json_layout_values_are_validated_like_css() {
      let json = r#"{
         "name": "Bad Values",
         "layout": [
            {
               "selector": { "exact": "rail" },
               "style": {
                  "padding": {
                     "top": { "unit": "percent", "value": 50.0 },
                     "left": { "unit": "px", "value": 4.0 }
                  },
                  "gap": {
                     "row": { "unit": "auto" },
                     "column": { "unit": "px", "value": 2.0 }
                  },
                  "border-radius": { "top-left": { "unit": "percent", "value": 10.0 } },
                  "width": { "unit": "percent", "value": 40.0 },
                  "opacity": 2.0,
                  "flex-grow": -1.0
               }
            }
         ]
      }"#;
      let spec = ThemeSpec::parse_json(json).expect("json theme");
      let style = &spec.layout[0].style;
      assert_eq!(style.padding.top, None);
      assert_eq!(style.padding.left, Some(Length::Px(4.0)));
      assert_eq!(style.gap.row, None);
      assert_eq!(style.gap.column, Some(Length::Px(2.0)));
      assert!(style.border_radius.is_empty());
      assert_eq!(style.width, Some(Length::Percent(40.0)));
      assert_eq!(style.opacity, None);
      assert_eq!(style.flex_grow, None);
      for needle in [
         "padding-top",
         "row-gap",
         "border-top-left-radius",
         "opacity",
         "flex-grow",
      ] {
         assert!(
            spec.layout_warnings.iter().any(|warning| warning.contains(needle)),
            "missing {needle}: {:?}",
            spec.layout_warnings
         );
      }
   }

   #[test]
   fn json_insets_accept_negative_offsets() {
      let json = r#"{
         "name": "Negative Insets",
         "layout": [{
            "selector": { "exact": "rail" },
            "style": {
               "inset": {
                  "top": { "unit": "px", "value": -12.0 },
                  "left": { "unit": "px", "value": -3.0 }
               },
               "width": { "unit": "px", "value": -1.0 }
            }
         }]
      }"#;
      let spec = ThemeSpec::parse_json(json).expect("json theme");
      let style = &spec.layout[0].style;
      assert_eq!(style.inset.top, Some(Length::Px(-12.0)));
      assert_eq!(style.inset.left, Some(Length::Px(-3.0)));
      // Sizes keep rejecting negative values.
      assert_eq!(style.width, None);
      assert!(
         spec.layout_warnings
            .iter()
            .any(|warning| warning.contains("(property width)")),
         "{:?}",
         spec.layout_warnings
      );
      assert_eq!(
         inset_reason(Length::Px(f32::INFINITY)),
         Some("value must be finite")
      );
      assert_eq!(
         inset_reason(Length::Percent(f32::NEG_INFINITY)),
         Some("value must be finite")
      );
      assert_eq!(inset_reason(Length::px(-3.0)), None);
   }

   #[test]
   fn json_empty_selectors_are_dropped_before_indexing() {
      let json = r#"{
         "name": "Empty Selectors",
         "layout": [
            { "selector": { "prefix": "" }, "style": { "display": "none" } },
            { "selector": { "exact": "" }, "style": { "display": "none" } },
            {
               "selector": { "prefix": "rail" },
               "style": { "width": { "unit": "px", "value": 1.0 } }
            }
         ]
      }"#;
      let spec = ThemeSpec::parse_json(json).expect("json theme");
      assert_eq!(spec.layout.len(), 1);
      assert_eq!(
         spec.layout[0].selector,
         ElementSelector::Prefix("rail".to_owned())
      );
      let lookup = spec.layout_lookup();
      // The empty prefix would otherwise match every decoded id.
      assert!(lookup.style_for("anything", ThemeMode::Dark).is_none());
      assert_eq!(
         lookup
            .style_for("rail-x", ThemeMode::Dark)
            .and_then(|style| style.width),
         Some(Length::Px(1.0))
      );
      for needle in ["empty prefix", "empty id"] {
         assert!(
            spec.layout_warnings
               .iter()
               .any(|warning| warning.contains(needle)),
            "missing {needle}: {:?}",
            spec.layout_warnings
         );
      }
   }

   #[test]
   fn json_layout_respects_the_rule_budget() {
      let rules: Vec<LayoutRule> = (0..(MAX_LAYOUT_RULES + 5))
         .map(|index| LayoutRule {
            selector: ElementSelector::Exact(format!("id{index}")),
            mode: None,
            style: LayoutStyle {
               width: Some(Length::Px(1.0)),
               ..LayoutStyle::default()
            },
         })
         .collect();
      let json = format!(
         r#"{{"name":"Many","layout":{}}}"#,
         serde_json::to_string(&rules).expect("serialize")
      );
      let spec = ThemeSpec::parse_json(&json).expect("json theme");
      assert_eq!(spec.layout.len(), MAX_LAYOUT_RULES);
      assert!(
         spec.layout_warnings
            .iter()
            .any(|warning| warning.contains("rule limit")),
         "{:?}",
         spec.layout_warnings
      );
   }

   #[test]
   fn layout_colours_follow_tokens_an_overlay_redefines() {
      let base = spec(
         ":root { --bg-primary: #101010; }\n\
          #rail { background: var(--bg-primary); }",
      );
      let merged = base.merge(&spec(":root { --bg-primary: #202020; }"));
      let background = |spec: &ThemeSpec| {
         spec.layout_lookup()
            .style_for("rail", ThemeMode::Dark)
            .and_then(|style| style.background)
            .and_then(|color| color.resolve(ThemeMode::Dark))
            .map(Color::to_hex)
      };
      assert_eq!(background(&base).as_deref(), Some("#101010"));
      assert_eq!(background(&merged).as_deref(), Some("#202020"));

      // An overlay rule may use a token only the base theme defines.
      let quick = spec("#rail { background: var(--bg-primary); width: 3px; }");
      assert!(quick.layout_warnings.iter().any(|w| w.contains("unknown colour token")));
      let merged = base.merge(&quick);
      assert_eq!(background(&merged).as_deref(), Some("#101010"));
      assert!(merged.layout_warnings.is_empty(), "{:?}", merged.layout_warnings);

      // Literal colours and JSON rules are unaffected by token changes.
      let literal = spec("#rail { background: #303030; }").merge(&spec(":root { --x: #fff; }"));
      assert_eq!(background(&literal).as_deref(), Some("#303030"));
   }

   #[test]
   fn layout_sources_survive_a_round_trip() {
      let base = spec(
         ":root { --panel: #101010; }\n\
          #rail { background: var(--panel); }",
      );
      let saved = serde_json::to_string(&base).expect("serialize");
      let loaded: ThemeSpec = serde_json::from_str(&saved).expect("deserialize");
      assert_eq!(loaded, base);
      let merged = loaded.merge(&spec(":root { --panel: #202020; }"));
      assert_eq!(
         merged
            .layout_lookup()
            .style_for("rail", ThemeMode::Dark)
            .and_then(|style| style.background)
            .and_then(|color| color.resolve(ThemeMode::Dark))
            .map(Color::to_hex)
            .as_deref(),
         Some("#202020")
      );
   }

   #[test]
   fn empty_overlay_rules_do_not_evict_base_rules() {
      let base = spec("#rail { width: 12px; }");
      let empty: Vec<LayoutRule> = (0..MAX_LAYOUT_RULES)
         .map(|index| LayoutRule {
            selector: ElementSelector::Exact(format!("id{index}")),
            mode:     None,
            style:    LayoutStyle::default(),
         })
         .collect();
      let json = format!(
         r#"{{"name":"Empty","layout":{}}}"#,
         serde_json::to_string(&empty).expect("serialize")
      );
      let overlay = ThemeSpec::parse_json(&json).expect("json theme");
      let merged = base.merge(&overlay);
      assert_eq!(
         merged
            .layout_lookup()
            .style_for("rail", ThemeMode::Dark)
            .and_then(|style| style.width),
         Some(Length::Px(12.0))
      );
   }

   #[test]
   fn overlays_survive_the_shared_rule_budget() {
      let base = ThemeSpec {
         layout: (0..MAX_LAYOUT_RULES)
            .map(|index| LayoutRule {
               selector: ElementSelector::Exact(format!("id{index}")),
               mode: None,
               style: LayoutStyle {
                  width: Some(Length::Px(1.0)),
                  ..LayoutStyle::default()
               },
            })
            .collect(),
         ..ThemeSpec::default()
      };
      let merged = base.merge(&spec("#overlay { width: 2px; }"));
      assert_eq!(merged.layout.len(), MAX_LAYOUT_RULES);
      assert!(
         merged
            .layout_warnings
            .iter()
            .any(|warning| warning.contains("dropped 1 base rule")),
         "{:?}",
         merged.layout_warnings
      );
      let lookup = merged.layout_lookup();
      // The earliest base rule gave way, so the overlay still applies.
      assert!(lookup.style_for("id0", ThemeMode::Dark).is_none());
      assert!(lookup.style_for("id1", ThemeMode::Dark).is_some());
      assert_eq!(
         lookup
            .style_for("overlay", ThemeMode::Dark)
            .and_then(|style| style.width),
         Some(Length::Px(2.0))
      );

      let many = base.merge(&spec(
         "#a { width: 1px; } #b { width: 1px; } #c { width: 1px; }",
      ));
      assert_eq!(many.layout.len(), MAX_LAYOUT_RULES);
      assert!(
         many.layout_warnings
            .iter()
            .any(|warning| warning.contains("dropped 3 base rules")),
         "{:?}",
         many.layout_warnings
      );
      assert!(many.layout_lookup().style_for("id0", ThemeMode::Dark).is_none());
      assert!(many.layout_lookup().style_for("c", ThemeMode::Dark).is_some());
   }

   #[test]
   fn empty_style_rules_are_not_an_active_layout() {
      let spec = ThemeSpec::parse_json(
         r#"{"name":"Empty","layout":[{"selector":{"exact":"rail"}}]}"#,
      )
      .expect("json theme");
      assert!(!spec.is_active());
      assert!(spec.layout_lookup().is_empty());
      assert!(spec.layout_lookup().style_for("rail", ThemeMode::Dark).is_none());
   }

   #[test]
   fn themed_colour_serde_keeps_a_missing_mode() {
      let value = ColorValue::Themed {
         dark:  Some(Color::rgb(1, 2, 3)),
         light: None,
      };
      let json = serde_json::to_string(&value).expect("serialize");
      assert_eq!(
         serde_json::from_str::<ColorValue>(&json).expect("deserialize"),
         value
      );

      // A cache written before the split still carries both colours.
      let older: ColorValue = serde_json::from_str(
         r#"{"themed":{"dark":{"r":1,"g":2,"b":3,"a":255},"light":{"r":4,"g":5,"b":6,"a":255}}}"#,
      )
      .expect("older cache");
      assert_eq!(
         older.resolve(ThemeMode::Light).map(Color::to_hex),
         Some("#040506".to_owned())
      );
   }

   #[test]
   fn layout_only_themes_are_active_and_overlays_append() {
      let base = spec("#a { width: 10px; }");
      assert!(base.is_active());
      assert!(base.resolve(ThemeMode::Dark).tokens.is_empty());
      let merged = base.merge(&spec("#a { width: 20px; }"));
      assert_eq!(merged.layout.len(), 2);
      assert_eq!(
         merged
            .layout_lookup()
            .style_for("a", ThemeMode::Dark)
            .expect("style")
            .width,
         Some(Length::Px(20.0))
      );
   }

   #[test]
   fn caps_rule_count() {
      use std::fmt::Write as _;

      let mut css = String::new();
      for index in 0..(MAX_LAYOUT_RULES + 10) {
         let _ = writeln!(css, "#a{index} {{ width: 1px; }}");
      }
      let parsed = spec(&css);
      assert_eq!(parsed.layout.len(), MAX_LAYOUT_RULES);
      assert!(
         parsed
            .layout_warnings
            .iter()
            .any(|warning| warning.contains("rule limit"))
      );
   }

   #[test]
   fn garbage_input_never_panics() {
      let inputs = [
         "",
         "}",
         "{",
         "#",
         "#a{",
         "[id^=",
         "[id^=\"\"]",
         "#a { width: }",
         "#a { : 1px; }",
         "@media (prefers-color-scheme: dark) {",
         "#a { padding: 1px 2px 3px 4px 5px }",
         "#a { background: var(--x",
         "#a { color: \"unterminated }",
         "é { width: 1px }",
         "#a { width: 1px } } {",
         "[id^=\"a\"]",
         "#- { width: 1px }",
         "#a { background: url(data:image/png;base64,AAA=); }",
      ];
      for input in inputs {
         let _ = spec(input);
      }

      let alphabet = *b"#[]{}();:,!\"'@ .-abc0123%\n";
      let mut state = 0x9E37_79B9_7F4A_7C15_u64;
      for _ in 0..200 {
         let mut text = String::new();
         for _ in 0..120 {
            state = state
               .wrapping_mul(6_364_136_223_846_793_005)
               .wrapping_add(1_442_695_040_888_963_407);
            text.push(char::from(
               alphabet[usize::from(state.to_le_bytes()[0]) % alphabet.len()],
            ));
         }
         let parsed = spec(&text);
         assert!(parsed.layout.len() <= MAX_LAYOUT_RULES);
         assert!(parsed.layout_warnings.len() <= MAX_LAYOUT_WARNINGS);
      }

      let mut nested = String::new();
      for _ in 0..2000 {
         nested.push_str(".theme-dark { ");
      }
      nested.push_str("#a { width: 1px; }");
      for _ in 0..2000 {
         nested.push('}');
      }
      let start = Instant::now();
      let _ = spec(&nested);
      assert!(start.elapsed().as_millis() < 500);
   }
}
