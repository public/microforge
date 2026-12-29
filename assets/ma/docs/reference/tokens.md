# Tokens

This page lists every custom property ma defines or reads: its name, its default value as written
in `src/styles/tokens.css` (with the light and dark values where they differ), and what it controls.
It also lists the media conditions and classes that change token values. To change a token, see
[Configure tokens](../how-to/configure-tokens.md). For why the scale, voices, colours and motion are
as they are, see [Foundation](../explanation/foundation.md),
[Voices and colour](../explanation/voices-and-colour.md) and [Motion](../explanation/motion.md).

All tokens are declared in the `ma.tokens` cascade layer. Every one can be set on `:root` or on any
element, and then applies to that element's subtree.

```html
<section style="--ma-columns: 8">…</section>
```

## Scale and baseline

Two tokens make the whole scale. The series and the baseline are computed from them.

| Token | Default | Controls |
|---|---|---|
| `--ma-unit` | `1rem` | The base step of the scale (`--ma-r3`). |
| `--ma-ratio` | `1.618` | The ratio between neighbouring steps. |

The series. Red steps (`r`) are powers of the ratio times the unit; blue steps (`b`) are double a red
step. The rem values are those at the default unit and ratio, rounded.

| Token | Default (as written) | At the defaults |
|---|---|---|
| `--ma-r1` | `calc(var(--ma-unit) * pow(var(--ma-ratio), -2))` | 0.382rem |
| `--ma-r2` | `calc(var(--ma-unit) / var(--ma-ratio))` | 0.618rem |
| `--ma-r3` | `var(--ma-unit)` | 1rem |
| `--ma-r4` | `calc(var(--ma-unit) * var(--ma-ratio))` | 1.618rem |
| `--ma-r5` | `calc(var(--ma-unit) * pow(var(--ma-ratio), 2))` | 2.618rem |
| `--ma-r6` | `calc(var(--ma-unit) * pow(var(--ma-ratio), 3))` | 4.236rem |
| `--ma-r7` | `calc(var(--ma-unit) * pow(var(--ma-ratio), 4))` | 6.854rem |
| `--ma-b2` | `calc(var(--ma-r1) * 2)` | 0.764rem |
| `--ma-b3` | `calc(var(--ma-r2) * 2)` | 1.236rem |
| `--ma-b4` | `calc(var(--ma-r3) * 2)` | 2rem |
| `--ma-b5` | `calc(var(--ma-r4) * 2)` | 3.236rem |
| `--ma-b6` | `calc(var(--ma-r5) * 2)` | 5.236rem |

The baseline.

| Token | Default | Controls |
|---|---|---|
| `--ma-lh` | `var(--ma-r4)` | The baseline: the line height of body text (1.618rem at the defaults). |
| `--ma-h` | `calc(var(--ma-lh) / 2)` | The half-baseline, the vertical unit. Line heights, gaps, paddings and control heights are whole numbers of it. |

A second font or size set inside a line of text (a mono id in a title, `<code>` in a sentence) takes
`line-height: 1`: with `--ma-lh` its box doesn't sit on the line's baseline, so the line grows by a few
pixels and leaves the rhythm.

### `.ma-scale`

The series and the baseline are declared on `:root, .ma-scale`. A custom property is computed where
it is declared, so a different `--ma-unit` or `--ma-ratio` on part of a page takes effect only where
the element also has the class `ma-scale`. `.ma-scale` redeclares `--ma-r1` to `--ma-r7`,
`--ma-b2` to `--ma-b6`, the text sizes `--ma-size-*`, `--ma-lh` and `--ma-h`. Tokens that `:root` sets from those
(`--ma-margin`, `--ma-gutter`, `--ma-chip`, `--ma-display-*-size`, `--ma-sheet-radius`) are not
redeclared there and keep their `:root` values.

```html
<section class="ma-scale" style="--ma-ratio: 1.5">…</section>
```

## Grid

| Token | Default | Wide (min-width: 56rem) | Controls |
|---|---|---|---|
| `--ma-columns` | `12` | | Number of columns in `.ma-grid`. |
| `--ma-margin` | `var(--ma-r3)` | `var(--ma-r5)` | Width of the outer margin columns of `.ma-grid`. |
| `--ma-gutter` | `var(--ma-r2)` | `var(--ma-r4)` | Gap between columns of `.ma-grid`; also the column gap of `.ma-stats`. |
| `--ma-measure` | `none` | | Maximum width of `.ma-grid`. `none`: the window's width. When it stops growing, the grid is centred. |

## Controls

| Token | Default | Coarse pointer | Controls |
|---|---|---|---|
| `--ma-control` | `3` | `4` | Height of a control in half-baselines (`calc(var(--ma-h) * var(--ma-control))`): buttons, text inputs, selects, the line of a checkbox or radio, `label.ma-choice`, nav links, `<ma-button>`, `<ma-field>`. |
| `--ma-chip` | `var(--ma-lh)` | `calc(var(--ma-h) * 4)` | Height of `button.ma-filter`. |

## Voices

The three font stacks. Their first faces are self-hosted by `src/styles/fonts.css`, which also declares
the stand-ins named after them (see [CSS: fonts](css.md#fonts)).

| Token | Default | Voice |
|---|---|---|
| `--ma-serif` | `"IBM Plex Serif", "ma serif Georgia", "ma serif Times", "ma serif Noto", Georgia, serif` | A person wrote this. Body text, `.ma-quote`, `<ma-headline>`. |
| `--ma-sans` | `"IBM Plex Sans", "ma sans Arial", "ma sans Roboto", system-ui, sans-serif` | You operate this. Controls, labels, parts. |
| `--ma-mono` | `"IBM Plex Mono", "ma mono Menlo", "ma mono Consolas", "ma mono Courier", ui-monospace, monospace` | The machine reports this. Inputs, counts, figures, `.ma-exact`, `.ma-meta-line`. |

## Colour roles

Colour A needs you, colour B informs, live means running. Each role has a base colour, an `-ink`
form for text and marks on a light surface, and (for A and B) a `-light` form for a dark surface.
The surface tokens `--ma-a-text`, `--ma-b-text` and `--ma-live-text` pick the right form for the
current surface (see [Surfaces](#surfaces)).

| Token | Default | Pair `b` | Controls |
|---|---|---|---|
| `--ma-a` | `#ff48b0` | `#ff6c2f` | Colour A: problems, refusals, the focus ring on light. |
| `--ma-a-ink` | `#c2006f` | `#a8380a` | Colour A for text and marks on light. |
| `--ma-a-light` | `#ff7cc8` | `#ff9a66` | Colour A for text and marks on dark. |
| `--ma-b` | `#0078bf` | `#00838a` | Colour B: information, links, passed. |
| `--ma-b-ink` | `#005f99` | `#006a70` | Colour B for text and marks on light. |
| `--ma-b-light` | `#5cb8ff` | `#4fd1c5` | Colour B for text and marks on dark. |
| `--ma-live` | `#ffd23f` | | Live: running. |
| `--ma-live-ink` | `#8a6200` | | Live for text and marks on light. |

### `data-ma-pair`

`[data-ma-pair="b"]` on any element sets the "Pair `b`" values above for its subtree. `b` is the only
pair defined. It does not change the live colours.

```html
<html data-ma-pair="b">
```

## Surfaces

The page follows the system's light or dark setting (`prefers-color-scheme`). The class `ma-light`
or `ma-dark` forces one, on the page or on any part of it; `base.css` also sets `background` and
`color` on those elements. Light values are declared on `:root, .ma-light`; dark values on
`.ma-dark` and, under `prefers-color-scheme: dark`, on `:root:not(.ma-light)`.

| Token | Light | Dark | Controls |
|---|---|---|---|
| `--ma-bg` | `#fafaf7` | `#121217` | Page background. |
| `--ma-fg` | `#1d1b36` | `#e9e6dd` | Main text. |
| `--ma-fg-2` | `#5a566b` | `#9a98a6` | Secondary text: labels, notes, meta. |
| `--ma-rule` | `#dedde3` | `#2c2c36` | Rules and control outlines. |
| `--ma-raised` | `#f0efea` | `#1b1b22` | Raised surfaces: input fills, hovered rows, a chosen `label.ma-choice`. |
| `--ma-act-bg` | `var(--ma-fg)` | `var(--ma-fg)` | Filled button background. |
| `--ma-act-fg` | `var(--ma-bg)` | `var(--ma-bg)` | Filled button text. |
| `--ma-act-hover` | `var(--ma-a-text)` | `var(--ma-live)` | Filled button background on hover. |
| `--ma-a-text` | `var(--ma-a-ink)` | `var(--ma-a-light)` | Colour A for text and marks on the current surface. |
| `--ma-b-text` | `var(--ma-b-ink)` | `var(--ma-b-light)` | Colour B for text and marks on the current surface. |
| `--ma-live-text` | `var(--ma-live-ink)` | `var(--ma-live)` | Live for text and marks on the current surface. |
| `--ma-focus` | `var(--ma-a)` | `var(--ma-a-light)` | Focus ring colour. |
| `--ma-disabled-bg` | `var(--ma-raised)` | `var(--ma-raised)` | Fill of a disabled button and filter. |
| `--ma-disabled-fg` | `var(--ma-fg-2)` | `var(--ma-fg-2)` | Words of a disabled control: at least 4.5:1 on `--ma-disabled-bg` and on the page. |
| `--ma-disabled-edge` | `var(--ma-fg-2)` | `var(--ma-fg-2)` | Outline of a disabled button, filter, checkbox or radio (at least 3:1 on the page), and the fill of a checked one. |
| `--ma-selection-bg` | `var(--ma-fg)` | `var(--ma-fg)` | Background of selected text (`::selection`): filled in ink, as a selected control is. |
| `--ma-selection-fg` | `var(--ma-bg)` | `var(--ma-bg)` | Selected text. |
| `--ma-caret` | `var(--ma-a-text)` | `var(--ma-a-text)` | The text caret (`caret-color`), at least 3:1 on the page. |
| `--ma-accent` | `var(--ma-fg)` | `var(--ma-fg)` | `accent-color` of the native controls ma doesn't draw (range, progress, date pickers). |
| `--ma-scrollbar` | `var(--ma-fg-2)` | `var(--ma-fg-2)` | The scrollbar's thumb (`scrollbar-color`, over a transparent track), at least 3:1 on the page. |
| `--ma-placeholder` | `var(--ma-fg-2)` | `var(--ma-fg-2)` | Placeholder text (`::placeholder`), at least 4.5:1 on the page. |
| `--ma-link` | `var(--ma-b-text)` | `var(--ma-b-text)` | A link's text (`a:any-link`). |
| `--ma-mix-layers` | `block` | `none` | `display` of the two colour layers in `<ma-mix>`: shown on light, hidden on dark. |
| `--ma-mix-src` | `transparent` | `currentColor` | Colour of the source text in `<ma-mix>`: hidden under the layers on light, plain text on dark. |
| `--ma-mark-blend` | `multiply` | `normal` | `mix-blend-mode` of `<ma-mark>`'s band (drawn by the app's ink renderer) and of `<ma-headline organic>`'s grain. |
| `--ma-mark-opacity` | `1` | `.38` | Strength of `<ma-mark>`'s band: it mixes its colour toward `--ma-bg` by the rest. (`<ma-row mark>` draws on the rule, with no text over it, at full strength.) |

Each surface block also sets `color-scheme` (`light` or `dark`), so the browser's own controls and
scrollbars match.

```html
<aside class="ma-dark">…</aside>
```

## Motion

| Token | Default | Reduced motion | Controls |
|---|---|---|---|
| `--ma-settle` | `cubic-bezier(.34, 1.32, .5, 1)` | | Curve for things coming to rest: the jolt, `<ma-mix>` layers. |
| `--ma-glide` | `cubic-bezier(.22, .68, .16, 1)` | | Curve for movement and colour changes: buttons, the sheet, rooms. |
| `--ma-t1` | `.236s` | `1ms` | Shortest duration: a button's press. |
| `--ma-t2` | `.382s` | `1ms` | Hover, focus and state changes. |
| `--ma-t3` | `.618s` | `1ms` | The sheet and its backdrop, `<ma-mix>` layers. |
| `--ma-t4` | `1s` | `1ms` | The jolt (`.ma-jolt`, `<ma-field>`); the pen's clock in `<ma-coachmark>` (one second of its stroke model's time). |
| `--ma-through` | `.7s` | `1ms` | Moving between rooms (`rooms.css`). |
| `--ma-dim` | `brightness(.72) saturate(.85)` | | `filter` on a room as it leaves and as the next one enters. |
| `--ma-spin` | `1.2s` | `0s` | One turn of the running indicator (`<ma-status state="running">`). |
| `--ma-dwell` | `.5s` | | How long scrolling must stop before `Dwell` counts an element as inside. |
| `--ma-leave` | `.3s` | | How long `Dwell` waits before counting an element as left. |

### Motion by frequency

How often a person meets a movement decides which tokens it takes (see
[Motion](../explanation/motion.md#how-often-decides-how-much)). **Productive** motion is for what
happens many times a day: filtering, opening a row, switching a view, a hover. **Expressive** motion
is for rare moments worth noticing: a refusal, a first approval, something settling, a sheet
opening. **Spatial** curves move things (position, size, rotation) and may overshoot; **effects**
curves change opacity and colour and never overshoot.

| Token | Default | Reduced motion | Use it for |
|---|---|---|---|
| `--ma-productive` | `var(--ma-t1)` (.236s) | `1ms` (follows `--ma-t1`) | Frequent movements and changes. |
| `--ma-expressive` | `var(--ma-t3)` (.618s) | `1ms` (follows `--ma-t3`) | Rare moments. |
| `--ma-productive-spatial` | `var(--ma-glide)` | | Moving something often met: no overshoot. |
| `--ma-productive-effects` | `cubic-bezier(.2, 0, 0, 1)` | | Opacity or colour of something often met. |
| `--ma-expressive-spatial` | `var(--ma-settle)` | | Moving something at a rare moment: overshoots a little and comes to rest. |
| `--ma-expressive-effects` | `cubic-bezier(.3, 0, .1, 1)` | | Opacity or colour at a rare moment. |
| `--ma-afterglow` | `3s` | `3s` (kept) | How long a just-changed thing stays lit as it fades out, so someone who looks back sees what changed. Opacity only. |

```css
.row-detail { transition: grid-template-rows var(--ma-productive) var(--ma-productive-spatial); }
.approved { animation: glow var(--ma-afterglow) var(--ma-productive-effects); }
@keyframes glow { from { background: var(--ma-raised); } }
```

`--ma-productive` and `--ma-expressive` are declared on `:root` from `--ma-t1` and `--ma-t3`, so
setting `--ma-t1` on part of a page does not change `--ma-productive` there; set the frequency token
itself.

### Reduced motion

Under `prefers-reduced-motion: reduce`, `:root` sets `--ma-t1` to `--ma-t4` and `--ma-through` to
`1ms` (and with them `--ma-productive` and `--ma-expressive`), and `--ma-spin` to `0s`, which
stops anything that loops. The curves, `--ma-dim`, `--ma-dwell`, `--ma-leave` and
`--ma-afterglow` do not change. The afterglow is kept on purpose: it fades opacity and moves
nothing, and at `1ms` its cue would be gone before anyone saw it. Use it only for opacity. This is
the only place ma handles reduced motion.

## Placement and size

Components have no breakpoints of their own; they read these tokens.

| Token | Default | Wide (min-width: 56rem) | Read by | Controls |
|---|---|---|---|---|
| `--ma-display-1-size` | `--ma-r5` × `--ma-display-scale` | `--ma-r7` × `--ma-display-scale` | `<ma-headline>` | Font size of a size 1 headline. A value you set is used as it is. |
| `--ma-display-1-lines` | `2` | `4` | `<ma-headline>` | Line height of a size 1 headline, in baselines. |
| `--ma-display-1-spacing` | `-.02em` | `-.02em` | `<ma-headline>` | Letter spacing of a size 1 headline. |
| `--ma-display-2-spacing` | `-.02em` | `-.02em` | `<ma-headline size="2">`, the docs' page titles | Letter spacing of a size 2 headline. |
| `--ma-display-scale` | `.88` | `.88` | the two display size tokens' defaults | The defaults are this times their scale step; line heights don't change. It takes effect where the sizes are defined (`:root`): to change it on part of a page, set the display sizes there too. |
| `--ma-display-weight` | `400` | `400` | `<ma-headline>`, the docs' page titles | Weight of display type. |
| `--ma-weight` | `400` | `400` | every part | Weight of running text and the machine voice. |
| `--ma-weight-medium` | `500` | `500` | controls, labels | Weight of interface labels and controls. |
| `--ma-weight-strong` | `600` | `600` | emphasis, buttons, headings in parts | Weight for emphasis. |
| `--ma-root-size` | `100%` | `112.5%` from 64rem | the page | The root font size: every rem in ma follows it. |
| `--ma-steps` | `8` | same | every size role | How many steps text sizes take per step of the ratio: each role is unit × ratio^(n/steps), so every eighth step is a whole golden step. |
| `--ma-size-body` | `var(--ma-unit)` | same | running text | Size of running text. |
| `--ma-size-lede` | unit × ratio^(4/steps), 1.272 | same | ledes, reading lines | Size of a lede. |
| `--ma-size-large` | unit × ratio^(1/steps), 1.062 | same | headings inside parts, docs text | Size a step above running text. |
| `--ma-size-control` | unit × ratio^(−1/steps), 0.942 | same | inputs, row names, choices | Size of controls' text. |
| `--ma-size-label` | unit × ratio^(−2/steps), 0.887 | same | buttons, labels, notes, tables | Size of labels. |
| `--ma-size-small` | unit × ratio^(−3/steps), 0.835 | same | the machine voice's ids, secondary text, code | Size of secondary text. |
| `--ma-size-micro` | unit × ratio^(−4/steps), 0.786 | same | small machine labels | Size of the smallest labels. |
| `--ma-size-tiny` | unit × ratio^(−6/steps), 0.697 | same | key caps | Size of key caps. |
| `--ma-display-2-size` | `--ma-r5` × `--ma-display-scale` | `--ma-r6` × `--ma-display-scale` | `<ma-headline size="2">` | Font size of a size 2 headline. A value you set is used as it is. |
| `--ma-display-2-lines` | `2` | `3` | `<ma-headline size="2">` | Line height of a size 2 headline, in baselines. |
| `--ma-break-column` | `2 / -2` | `2 / 12` | `<ma-headline break>` in `.ma-grid` | `grid-column` of a headline with `break`: the content columns on phones. |
| `--ma-row-id` | `2 / 4` | `2 / 3` | `<ma-row>` | `grid-column` of the id slot. |
| `--ma-row-main` | `4 / 10` (`4 / 9` under 22.5rem) | `3 / 10` | `<ma-row>` | `grid-column` of the name and the sub line. |
| `--ma-row-end` | `10 / 13` (`9 / 13` under 22.5rem) | | `<ma-row>` | `grid-column` of the end slot and the progress word. |
| `--ma-row-wide` | `4 / -1` | `3 / -1` | `<ma-row>` | `grid-column` of the conflict line. |
| `--ma-list-id` | `2 / 7` | `2 / 3` | `.ma-list` | `grid-column` of a row's id: sharing the first line with its state on phones. |
| `--ma-list-end` | `7 / 13` | `10 / 13` | `.ma-list` | `grid-column` of a row's state or time, at the end. |
| `--ma-list-name` | `2 / -1` | `3 / 10` | `.ma-list` | `grid-column` of a row's name: the width under its id on phones; from the reading edge on wide screens. |
| `--ma-list-sub` | `2 / -1` | `3 / 10` | `.ma-list` | `grid-column` of a row's facts. |
| `--ma-list-actions` | `2 / -1` | `10 / 13` | `.ma-list` | `grid-column` of a row's actions: their own line on phones, beside the facts on wide screens. |
| `--ma-list-actions-justify` | `flex-start` | `flex-end` | `.ma-list` | How a row's actions align in their place. |
| `--ma-h2-size` | `var(--ma-size-lede)` | same | `h2` | Size of a section's heading. |
| `--ma-h3-size` | `var(--ma-size-large)` | same | `h3` | Size of a group's heading in a section. |
| `--ma-h4-size` | `var(--ma-size-body)` | same | `h4` | Size of an item's heading. |
| `--ma-wrap-text` | `pretty` | same | `body` | `text-wrap` of all text: no one-word last line, a calm right edge. It inherits from `body`, so set it on `:root` or `body`. |
| `--ma-wrap-heading` | `balance` | same | `h1`–`h6` | `text-wrap` of headings: their words shared evenly between their lines. |
| `--ma-form-label` | `1 / -1` | `1 / 3` | `.ma-form` | `grid-column` of a `label[for]`: across the form, above its field, on phones; at the section edge on wide screens. |
| `--ma-form-field` | `1 / -1` | `3 / 10` | `.ma-form` | `grid-column` of everything else in the form (controls, `<ma-field>`, a checkbox's label, the actions): from the reading edge on wide screens, where `<ma-row>` names start. |
| `--ma-form-beside` | `0` | `1` | `.ma-form` | `1` where labels sit beside their fields: a `label[for]` is then at least a control tall (`--ma-control` half-baselines), its words centred on the control's. Set it with the two above. |
| `--ma-history-inset` | `calc(100% - var(--ma-lh)) 0 0 0` | `calc(var(--ma-h) * -1) 0 0 0` | `<ma-history>` | `inset` of the history field: a one-line band under the heading, or behind the heading reaching half a line above it. |
| `--ma-history-space` | `var(--ma-lh)` | `0px` | `<ma-history>` | Room left under the heading for the band (`padding-bottom`). |

## Sheet

Read by `dialog.ma-sheet` (see [CSS: the sheet](css.md#the-sheet)).

| Token | Default | Wide (min-width: 56rem) | Controls |
|---|---|---|---|
| `--ma-sheet-inset` | `auto 0 0 0` | `0 calc(100% - 100vw) 0 auto` | `inset` of the sheet: along the bottom, or along the right edge out over the scrollbar's gutter. |
| `--ma-sheet-width` | `100%` | `480px` | Width. |
| `--ma-sheet-height` | `auto` | `100dvh` | Height. |
| `--ma-sheet-max-height` | `85dvh` | `100dvh` | Maximum height. |
| `--ma-sheet-radius` | `var(--ma-r4) var(--ma-r4) 0 0` | `0` | `border-radius`. |
| `--ma-sheet-from` | `0 100%` | `100% 0` | `translate` it opens from: below, or from the right. |
| `--ma-sheet-handle` | `block` | `none` | `display` of the grab handle. |

## Place nav

Read by `nav.ma-nav` (see [CSS: place nav](css.md#place-nav)).

| Token | Default | Wide (min-width: 56rem) | Controls |
|---|---|---|---|
| `--ma-nav-position` | `fixed` | `static` | `position`: a bar fixed to the bottom, or in the flow. |
| `--ma-nav-inset` | `auto 0 0 0` | `auto` | `inset`. |
| `--ma-nav-justify` | `space-around` | `flex-start` | `justify-content` of the links. |
| `--ma-nav-gap` | `0` | `var(--ma-r4)` | The gap between the links: none on a phone, where each link's padding and the shared free space part them. |
| `--ma-nav-pad` | `0` | `var(--ma-r3)` | The bar's left and right padding. |
| `--ma-nav-wrap` | `wrap` | `nowrap` | `flex-wrap`: on a phone, links that don't fit one row go on a second. |

## Component tokens

Tokens read only by components, with no value in `tokens.css`. The default is the component's own.

| Token | Default | Read by | Controls |
|---|---|---|---|
| `--ma-moire-angle` | `60` (degrees) | `<ma-moire>` | Direction of the lines pattern. |
| `--ma-history-pitch` | `calc(var(--ma-r1) / 2)` | `<ma-history>` | Distance between the field's columns (rounded to whole device pixels). |
| `--ma-history-angle` | `22` (degrees) | `<ma-history>` | Lean of the cut at "now", from upright. |
| `--ma-history-ok` | `color-mix(in srgb, var(--ma-b-text) 30%, transparent)` | `<ma-history>` | Colour of an event that did not fail. |
| `--ma-history-failed` | `color-mix(in srgb, var(--ma-a-text) 50%, transparent)` | `<ma-history>` | Colour of a failure. |
| `--ma-tick-rule-ok` | `var(--ma-fg-2)` | `<ma-tick-rule>` | Colour of an event's tick. |
| `--ma-tick-rule-failed` | `var(--ma-a-text)` | `<ma-tick-rule>` | Colour of a failure's tick. |
| `--ma-rail-rows` | `16` (baselines) | `<ma-rail>` | How much of the content is in view. |
| `--ma-rail-width` | `var(--ma-r6)` | `<ma-rail>` | The rail's width. |

Which tokens each component and shared module reads. The `@cssprop` column lists the tokens the
component's source documents with `@cssprop`; the others it reads without documenting.

| Component or module | `@cssprop` | Also reads |
|---|---|---|
| `<ma-band>` | | `--ma-productive`, `--ma-productive-spatial`, `--ma-productive-effects`, `--ma-expressive`, `--ma-expressive-spatial`, `--ma-expressive-effects`, `--ma-b-text`, `--ma-live-text`, `--ma-a-text`, `--ma-fg`, `--ma-fg-2`, `--ma-r1`, `--ma-h`, `--ma-lh`, `--ma-sans`, `--ma-mono` |
| `<ma-button>` | `--ma-control`, `--ma-disabled-bg`, `--ma-disabled-fg`, `--ma-disabled-edge` | `--ma-h`, `--ma-r2`, `--ma-r4`, `--ma-sans`, `--ma-act-bg`, `--ma-act-fg`, `--ma-act-hover`, `--ma-fg`, `--ma-b`, `--ma-t1`, `--ma-t2`, `--ma-glide` |
| `<ma-field>` | | `--ma-control`, `--ma-h`, `--ma-lh`, `--ma-r3`, `--ma-sans`, `--ma-mono`, `--ma-fg`, `--ma-fg-2`, `--ma-raised`, `--ma-rule`, `--ma-a-text`, `--ma-t2`, `--ma-t4`, `--ma-glide`, `--ma-settle` |
| `<ma-history>` | `--ma-history-inset`, `--ma-history-space`, `--ma-history-pitch`, `--ma-history-angle`, `--ma-history-ok`, `--ma-history-failed` | `--ma-h`, `--ma-lh`, `--ma-r1`, `--ma-b-text`, `--ma-a-text`, `--ma-productive`, `--ma-productive-effects` |
| `<ma-headline>` | `--ma-display-1-size`, `--ma-display-1-lines`, `--ma-display-2-size`, `--ma-display-2-lines`, `--ma-break-column` (from `layout.css`), `--ma-mark-blend` | `--ma-lh`, `--ma-serif` |
| `<ma-mark>` | `--ma-a`, `--ma-mark-opacity`, `--ma-bg`, `--ma-mark-blend` | `--ma-a` (fallback `#ff48b0`), `--ma-bg` (fallback `#ffffff`) and `--ma-mark-opacity` (fallback `1`) are read by script when the band is asked for, again when the theme changes on `<html>` or in the system; call `paint()` after they change elsewhere; `--ma-mark-blend` (fallback `multiply`) |
| `<ma-coachmark>` | `--ma-b-text`, `--ma-a-text`, `--ma-h`, `--ma-t4` | `--ma-h` and `--ma-t4` are read by script (through a probe element) when the mark is fitted and revealed |
| `<ma-meta>` | | `--ma-h`, `--ma-lh`, `--ma-r3`, `--ma-mono`, `--ma-fg-2`, `--ma-rule` |
| `<ma-mix>` | | `--ma-a`, `--ma-b`, `--ma-mix-layers`, `--ma-mix-src`, `--ma-t3`, `--ma-settle`, `--ma-off` |
| `<ma-moire>` | `--ma-moire-angle` | `--ma-live`, `--ma-a-light`, `--ma-bg`, `--ma-h`, `--ma-expressive`, `--ma-expressive-spatial`, `--ma-expressive-effects` |
| `<ma-rail>` | `--ma-rail-rows`, `--ma-rail-width` | `--ma-h`, `--ma-lh`, `--ma-control`, `--ma-r1`, `--ma-r2`, `--ma-r3`, `--ma-r6`, `--ma-sans`, `--ma-mono`, `--ma-fg`, `--ma-fg-2`, `--ma-bg`, `--ma-rule`, `--ma-a-text`, `--ma-focus`, `--ma-afterglow`, `--ma-productive-effects` |
| `<ma-ref>`, `<ma-note>` | | `--ma-lh`, `--ma-r2`, `--ma-r3`, `--ma-sans`, `--ma-fg`, `--ma-fg-2`, `--ma-b`, `--ma-b-text`, `--ma-focus`, `--ma-t2`, `--ma-glide` |
| `<ma-row>` | `--ma-row-id`, `--ma-row-main`, `--ma-row-end`, `--ma-row-wide` | `--ma-h`, `--ma-lh`, `--ma-r4`, `--ma-sans`, `--ma-mono`, `--ma-fg`, `--ma-fg-2`, `--ma-raised`, `--ma-rule`, `--ma-a-text`, `--ma-live-text`, `--ma-bg`, `--ma-r1`, `--ma-t2`, `--ma-glide`, `--ma-productive`, `--ma-productive-spatial`, `--ma-expressive`, `--ma-expressive-effects`, `--ma-g` (fallback `--ma-r4`), `--ma-m` (fallback `0px`; the moiré's strip) |
| `<ma-tick-rule>` | `--ma-tick-rule-ok`, `--ma-tick-rule-failed` | `--ma-lh`, `--ma-r3`, `--ma-b2`, `--ma-mono`, `--ma-fg-2`, `--ma-rule`, `--ma-a-text`, `--ma-productive`, `--ma-productive-effects` |
| `<ma-term>` | | `--ma-fg`, `--ma-fg-2`, `--ma-b-text`, `--ma-lh`, `--ma-r3`, `--ma-sans`, `--ma-mono` |
| `<ma-status>` | | `--ma-spin`, `--ma-fg-2`, `--ma-bg`, `--ma-a-text`, `--ma-b-text`, `--ma-live`, `--ma-live-text` |
| `base` fragment (`core/shared.js`) | | `--ma-r1`, `--ma-r3`, `--ma-focus`, `--ma-selection-bg`, `--ma-selection-fg`, `--ma-placeholder` |
| `Dwell` (`core/dwell.js`) | | `--ma-dwell` (fallback 500ms), `--ma-leave` (fallback 300ms) |

## Internal properties

Set and read inside ma. They are not configuration; overriding them is not supported.

| Property | Set by | Read by | Holds |
|---|---|---|---|
| `--ma-m` | `.ma-grid` (`var(--ma-margin)`) | `.ma-grid`, the structure overlay, `<ma-row>` (the moiré's strip) | The grid's margin. |
| `--ma-g` | `.ma-grid` (`var(--ma-gutter)`) | `.ma-grid`, the structure overlay, `<ma-row>` | The grid's gutter. |
| `--ma-tone` | `.ma-stat[data-tone]` | `.ma-stat` | The tone's text colour (`--ma-a-text`, `--ma-live-text` or `--ma-b-text`). |
| `--ma-off` | `<ma-mix>` (`0px`; `3px` with `unsettled`), `SettleController` | `<ma-mix>` | How far apart the two colour layers sit. |
| `--p` | `<ma-row>` (from `progress`, `total` and `progress-kind`) | `<ma-row>` | How much of the rule the progress fills, from 0 to 1. |
| `--grain` | `<ma-headline>` (from `organic`) | `<ma-headline>` | The grain image, or `none`. |
| `--x`, `--step`, `--cell` | `<ma-band>` (from `value`, `total` and the track's size) | `<ma-band>` | The band's offset, a step's width, and the dot pitch across. |
| `--t`, `--move`, `--fade` | `<ma-band>` (from `motion`) | `<ma-band>` | The duration, the curve for moving and the curve for fading. |
| `--at` | `<ma-term>` (from its dates) | `<ma-term>` | Where the bar's point stands, from 0 to 1. |
| `--ink` | `<ma-mark>` (from its ink renderer) | `<ma-mark>` | The renderer's band, as a PNG `url()`, or unset. |
| `--mk-ink` | `<ma-row mark>` (from its ink renderer), on the progress part | `<ma-row>` | The renderer's progress stroke, as a PNG `url()`, or unset. |

## Media conditions

| Condition | Where | Changes |
|---|---|---|
| `width < 22.5rem` | `tokens.css` | The narrowest phones: `--ma-row-main`, `--ma-row-end`, so a list row's end takes a column from its name. |
| `min-width: 56rem` | `tokens.css` | The layout breakpoint: `--ma-margin`, `--ma-gutter`, `--ma-display-*`, `--ma-break-column`, `--ma-row-id`, `--ma-row-main`, `--ma-row-wide`, `--ma-list-*`, `--ma-form-*`, `--ma-history-*`, `--ma-sheet-*`, `--ma-nav-*` (see the Wide columns above). |
| `min-width: 64rem` | `tokens.css` | `--ma-root-size: 112.5%`, which `base.css` sets as `html`'s font size: every rem-based value, and so the whole scale, grows by an eighth. A size step, not a layout one: nothing moves between columns here. |
| `pointer: coarse` | `tokens.css` | `--ma-control: 4`, `--ma-chip: calc(var(--ma-h) * 4)`. |
| `prefers-color-scheme: dark` | `tokens.css` | Dark surface values on `:root:not(.ma-light)`. |
| `prefers-reduced-motion: reduce` | `tokens.css` | Durations to `1ms` (`--ma-afterglow` kept); `--ma-spin` to `0s`. |

The breakpoint and pointer rules set values on `:root` only; setting the same tokens on an element
overrides them for its subtree.
