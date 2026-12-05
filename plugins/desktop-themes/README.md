# desktop-themes

Applies a `.theme.css` file from Sunbird's themes folder to Desktop Phoenix,
either as a palette of Discord Mana tokens or as element layout rules.

## Theme format

A theme starts with header tags in a comment, then selector blocks holding
custom properties:

```css
/**
 * @name Nord
 * @author sunbird
 * @mode dark
 */
:root {
  --bg-primary: #2e3440;
  --accent-color: #88c0d0;
}
```

Tokens may be scoped to `.theme-dark` or `.theme-light`, or nested in
`@media (prefers-color-scheme: dark)` / `(prefers-color-scheme: light)`. A
`.theme.json` file may carry the same tokens in a `tokens` object (plus
`dark_tokens` and `light_tokens`).

## Element layout rules

Instead of affecting colours, a rule can target one of Discord's GPUI elements
by its element id and set layout properties. The selector must be either an
exact id or an id prefix, both valid CSS:

```css
#member-list {
  background: var(--bg-primary);
  border-radius: 24px;
}

#friends-active-now {
  display: none;
}

#member,
#friend {
  border-radius: 12px;
}
```

A comma list applies one block to several ids. Rules may sit at the top level
or nest inside `.theme-dark`, `.theme-light`, and
`@media (prefers-color-scheme: ...)` blocks like tokens do, and a rule scoped
to a mode only applies in that mode. Later rules for the same element override
earlier ones one property at a time, so an overlay or quick CSS can adjust a
single property.

### Properties

| Property | Values |
|---|---|
| `display` | `none`, `flex`, `block`, `grid` |
| `width`, `height`, `min-width`, `min-height`, `max-width`, `max-height` | length or `auto` |
| `padding` | 1 to 4 pixel lengths |
| `padding-top`, `padding-right`, `padding-bottom`, `padding-left` | one pixel length |
| `gap` | one or two pixel lengths |
| `row-gap`, `column-gap` | one pixel length |
| `position` | `relative`, `absolute` |
| `inset` | length or `auto` (1 to 4 values) |
| `top`, `right`, `bottom`, `left` | length or `auto` |
| `flex-direction` | `row`, `row-reverse`, `column`, `column-reverse` |
| `flex-wrap` | `nowrap`, `wrap`, `wrap-reverse` |
| `flex-grow`, `flex-shrink` | non-negative number |
| `align-items` | `flex-start`, `flex-end`, `center`, `baseline`, `stretch` |
| `justify-content` | `flex-start`, `flex-end`, `center`, `space-between`, `space-around`, `space-evenly` |
| `opacity` | number or percentage from 0 to 1 |
| `border-width` | 1 to 4 pixel lengths |
| `border-top-width`, `border-right-width`, `border-bottom-width`, `border-left-width` | one pixel length |
| `border-color` | colour |
| `border-radius` | 1 to 4 pixel lengths |
| `border-top-left-radius`, `border-top-right-radius`, `border-bottom-right-radius`, `border-bottom-left-radius` | one pixel length |
| `background`, `background-color` | colour |
| `overflow` | one or two of `visible`, `hidden`, `scroll` |
| `overflow-x`, `overflow-y` | `visible`, `hidden`, `scroll` |

A length is `px`, `%`, `rem` (counted as 16px), or a bare `0`. A colour is any
colour the token parser understands, or `var(--token)` resolved against the
theme's tokens. `!important` is accepted and ignored. Shorthands expand to
their longhands; each longhand takes one value.

### Limits

Selectors other than `#id` and `[id^="prefix"]` are ignored, and the parser
records a warning: classes, combinators, pseudo-classes, and other attribute
operators are not supported. A comma inside `:is(...)` or an attribute value is
not a selector separator, so `:is(.a, #member)` warns and targets nothing while
`#member, #friend` still makes two rules. `margin` and `cursor` are not
supported by GPUI's style fields, so they are warned about and skipped. `order`
has no GPUI layout field and is skipped with a warning. `flex-direction` and
`flex-grow` are written when the build's `StyleRefinement` has them (they are
read by name at startup); a build without them logs once and skips the
property. Percentage padding, gaps, borders, and radii are rejected because
GPUI stores those as pixels. A percentage width, height, inset, min or max size
becomes a fraction of the parent, GPUI's only relative length.

Only `@media (prefers-color-scheme: dark)` and `(prefers-color-scheme: light)`,
optionally behind `screen and`, scope layout rules. A print-only or size-based
query never activates them. A mode block scopes the rules inside it, so
`.theme-dark { #rail { ... } }` only applies in dark; in
`.theme-dark, #rail { ... }` the two selectors are alternatives and the rule
applies in both modes.

An unscoped `var(--token)` keeps the colour each mode defines for the token. A
token only dark defines stays unresolved in light, and that declaration is
skipped there rather than painting the dark colour, unless the token is on
`:root` or the `var()` has a fallback. A later unresolved declaration does not
clear a colour an earlier rule set in the mode it cannot resolve.

A rule's warnings are logged through the theme log (`mana theme: layout: ...`).
`GET /themes/elements` on the debug shell lists the element ids it captured,
with how often each laid out and whether the active rules match it now, which is
how to find an id to target. Capture is off by default, and opening DevTools or
the debug shell never installs the hooks that record: `POST /themes/elements`
with `{"record": true}` starts a capture (add `"reset": true` to clear earlier
counts), and `{"record": false}` stops it and discards what it recorded.
Stopping the debug shell also ends a capture and discards its counts, so a
restarted shell reports nothing from the old one and needs a new `POST` to
record again. The reply reports `plain` and `stateful` for the two Div entries
the runtime hooks. Ids are read through the stateful one, so `supported` follows
it: when it is `true`, rules reach elements by id and a capture can record them.
`degraded` means only one entry is hooked; with only the plain one, ids carry
no rules.

Layout rules and capture currently need an x86-64 build and a successful
locator result: the locator only decodes x86-64 `StyleRefinement` layouts, so on
ARM64, or on a Discord build whose entry it cannot find, no hook is installed.
On such a build, or when the stateful entry could not be hooked, `supported`
is `false`, a capture start answers `recording: false` with an empty
`elements` list because there is nothing to record through, and layout rules
apply to nothing. That is different from a
running capture that has not seen an id yet, which reports `recording: true`
with `elements: []`. Ids are Discord's own and can change with a Discord
update. Some ids print as a template such as `active-now-voice-{}-{}`: Discord
gives those elements a name plus a number, and the name is what a rule matches,
so target them with a prefix such as `[id^="active-now-voice-"]`.

`.theme.json` themes can carry the same rules as a `layout` array, each entry
holding a `selector` (`{ "exact": "id" }` or `{ "prefix": "member-" }`), an
optional `mode` (`dark` or `light`), and a `style` object. The `style` keys are
the Rust field names, not the CSS properties: `background` (not
`background-color`), `padding` with nested `top`, `right`, `bottom` and `left`,
`gap` with nested `row` and `column`, `border-width`, `border-radius` with
nested `top-left` and the other corners, `min-width`, and so on. A length is
`{ "unit": "px" | "percent" | "auto", "value": number }` (`value` is omitted
for `auto`), and a colour is `{ "fixed": { "r", "g", "b", "a" } }` or
`{ "themed": { "dark": ..., "light": ... } }` with either side optional:

```json
{
  "name": "Layout JSON",
  "layout": [
    {
      "selector": { "exact": "member-list" },
      "style": {
        "width": { "unit": "px", "value": 200.0 },
        "padding": { "top": { "unit": "px", "value": 4.0 } },
        "background": { "fixed": { "r": 32, "g": 34, "b": 40, "a": 255 } }
      }
    }
  ]
}
```

JSON layout rules are validated like the CSS parser validates its declarations:
pixels only for padding, gap, border widths, and corner radii, a finite
non-negative length for sizes (`width`, `height`, and their `min-`/`max-`
forms) and those pixel fields, any finite length for `inset` offsets (so
`{ "unit": "px", "value": -3 }` on `left` pulls an element 3 px left, as
`left: -3px` does in CSS), opacity from 0 to 1, and a non-negative flex grow or
shrink. A value that fails is dropped from that
declaration and logged as a layout warning, the remaining declarations in the
entry still apply, and valid pixel values are unchanged. Both formats share one
budget of 4096 layout rules per effective theme, overlays included.

A `var()` colour in a CSS layout rule resolves against the effective theme, so
Quick CSS that redefines a token such as `--bg-primary` also recolours the
installed theme's rules that use it, and a Quick CSS rule can use a token only
the installed theme defines.
