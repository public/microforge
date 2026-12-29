# CSS

This page lists every class, element selector, data attribute and ARIA attribute that ma's style
sheets style: what each is for, the attributes and variants it takes, and a minimal example. The
tokens these rules read are listed in [Tokens](tokens.md). For what belongs in ma and what stays in
an app, see [What belongs in ma](../explanation/what-belongs-in-ma.md).

## Files and layers

| File | Layer | Contents |
|---|---|---|
| `src/ma.css` | | Declares the layer order and imports the files below, except `rooms.css`. |
| `src/styles/fonts.css` | none | `@font-face` rules. |
| `src/styles/tokens.css` | `ma.tokens` | Custom properties. |
| `src/styles/base.css` | `ma.base` | Box sizing, the page surface, text on the baseline. |
| `src/styles/layout.css` | `ma.layout` | `.ma-grid`, `.ma-sub`, the structure overlay. |
| `src/styles/controls.css` | `ma.controls` | The browser's form controls. |
| `src/styles/parts.css` | `ma.parts` | Classes for parts pages draw again and again. |
| `src/styles/rooms.css` | `ma.rooms` | View transitions between pages. Not imported by `ma.css`. |

`ma.css` declares the layers in this order:

```css
@layer ma.tokens, ma.base, ma.layout, ma.controls, ma.parts, ma.rooms;
```

Import `ma.css` once per page, and `rooms.css` on every page that uses rooms:

```html
<link rel="stylesheet" href="node_modules/ma/src/ma.css">
<link rel="stylesheet" href="node_modules/ma/src/styles/rooms.css">
```

The package exports them as `ma/ma.css` and `ma/styles/rooms.css`, for a bundler or a CSS `@import`
that follows `exports`. Both stylesheet paths are stable: `node_modules/ma/src/ma.css` for a
`<link>` and `ma/ma.css` through the exports name the same file, and `npm run check:package` fails
if either changes.

### Specificity

Styles in a cascade layer lose to styles in no layer, whatever their specificity, so an app's own
unlayered CSS overrides any of ma's rules.

In `controls.css` and `parts.css`, selectors are wrapped in `:where()`, so their base specificity is
zero and any app selector wins even inside a layer of its own. Pseudo-classes and attribute
selectors written after the `:where()` add specificity: for example
`:where(button, .ma-btn):hover:not(:disabled)` and `:where(input, select, textarea)[aria-invalid="true"]`.
`:root:has(dialog.ma-sheet[open])` is not wrapped. `base.css`, `layout.css`, `tokens.css` and
`rooms.css` use plain selectors.

## Fonts

`fonts.css` self-hosts one typeface family in three cuts, one for each voice, all with
`font-display: swap`. The files in `src/fonts` are IBM's own, unaltered, from the `@ibm/plex-serif`,
`@ibm/plex-sans` and `@ibm/plex-mono` npm packages; `scripts/fonts.sh` fetches them. They are under
the SIL Open Font Licence (`src/fonts/IBMPlex-OFL.txt`) with the Reserved Font Name "Plex": a file you
cut or otherwise change must not keep the name.

| `font-family` | Faces (file: `src/fonts/IBMPlex<family>-<name>-Latin1.woff2`) | Also |
|---|---|---|
| `IBM Plex Serif` | 400 `Regular`, 400 italic `Italic`, 700 `Bold` | `IBMPlexSerif-Regular-Pi.woff2` |
| `IBM Plex Sans` | 400 `Regular`, 500 `Medium`, 600 `SemiBold` | `IBMPlexSans-Regular-Pi.woff2` |
| `IBM Plex Mono` | 400 `Regular`, 500 `Medium`, 600 `SemiBold` | `IBMPlexMono-Regular-Pi.woff2` |

A browser fetches a file only for text that needs it (`unicode-range`). "Latin1" is the text. "Pi"
is arrows and other signs; it comes in Regular only and is declared for every weight and style, so an
arrow is never a faked bold or slant. No file has ▸ (U+25B8), which comes from the device, nor
accented letters beyond Latin-1 (Polish, Czech, Vietnamese), which do too. The voices are
`--ma-serif`, `--ma-sans` and `--ma-mono` ([Tokens: voices](tokens.md#voices)).

`fonts.css` also declares stand-ins (`ma serif Georgia`, `ma sans Arial`, `ma mono Menlo` and so on):
fonts a device has, scaled to Plex's width, ascent and descent. The tokens list them after Plex, so
text waiting for a file, or left without one, breaks and sits nearly as it will.

### Serving the fonts

`fonts.css` finds the files at `../fonts/` from itself. Serve `ma/styles/fonts.css` and
`ma/fonts/` (the package exports both) as they are, at fixed paths beside each other, and link
`fonts.css` from every page, including a page bundled on its own. A bundler that renames files by
their content breaks the relative path: keep the font files out of the bundle, or copy them and
`fonts.css` together to one fixed place. The faces are the same on every page that links them, so
the browser downloads them once.

## Base

| Selector | Styles |
|---|---|
| `*, *::before, *::after` | `box-sizing: border-box`. |
| `html` | `-webkit-text-size-adjust: 100%`; `scrollbar-gutter: stable`, so the page does not shift sideways between long and short views. `font-size: var(--ma-root-size)`: 100%, and 112.5% from `min-width: 64rem`. |
| `body` | No margin; `--ma-bg` background, `--ma-fg` text; `var(--ma-weight) var(--ma-size-body) / var(--ma-lh) var(--ma-serif)`; `text-wrap: var(--ma-wrap-text)` (pretty), which every element inherits, into components too. |
| `.ma-dark`, `.ma-light` | `--ma-bg` background and `--ma-fg` text, so a forced surface paints itself. |
| `:where(html, .ma-dark, .ma-light)` | `caret-color: var(--ma-caret)`, `accent-color: var(--ma-accent)`, `scrollbar-color: var(--ma-scrollbar) transparent`, on each surface, so a dark part of a light page has dark ones. |
| `::selection`, `::placeholder` | Selected text in `--ma-selection-bg` and `--ma-selection-fg`; placeholders in `--ma-placeholder` at full opacity. The `base` fragment repeats both inside components. |
| `:where(a:any-link)` | `--ma-link` text, the underline `from-font` thick and `.2em` below the text. A browser's default link blue is under the contrast floor on dark. |
| `:where(h1, h2, h3, h4, p, blockquote, figure)` | `margin: 0`. |
| `:where(h1, h2, h3, h4, h5, h6)` | `text-wrap: var(--ma-wrap-heading)` (balance): a heading's words are shared evenly between its lines. |
| `:where(h2)`, `:where(h3)`, `:where(h4)` | Headings below the page's title (an `<ma-headline>`), in the interface voice, one baseline each: `h2` a section (`--ma-weight-strong`, `--ma-h2-size`), `h3` a group in it (`--ma-weight-strong`, `--ma-h3-size`), `h4` an item (`--ma-weight-medium`, `--ma-h4-size`). A heading never falls back to body text or the machine voice. |
| `:where([hidden]:not([hidden="until-found"]))` | `display: none !important`, so `hidden` hides an element even where a part, `.ma-sub` or a component's `:host` sets `display`. |

`tokens.css` also defines three classes and one attribute that set token values only:
`.ma-light` and `.ma-dark` force a surface, `.ma-scale` recomputes the series where `--ma-unit` or
`--ma-ratio` changes, and `data-ma-pair` swaps the colour pair. See [Tokens](tokens.md).

## Layout

### `.ma-grid`

The page's grid: a margin column, `--ma-columns` columns and a margin column, with `--ma-gutter`
between them. `max-width` is `--ma-measure`; the grid is centred when it stops growing. Children
span the content columns (`grid-column: 2 / -2`) unless they set their own; a child with a `break`
attribute (`<ma-headline break>`) takes `--ma-break-column` instead. It is
`position: relative` and aligns items to the start.

```html
<main class="ma-grid">…</main>
```

### `.ma-sub`

A child that takes its columns from its parent grid (`grid-template-columns: subgrid`). Subgrid
works across shadow roots, so components inside take the page's columns. Give it a `grid-column`.

```html
<div class="ma-sub" style="grid-column: 2 / -2"><ma-row>…</ma-row></div>
```

### `data-ma-structure`

On an ancestor (usually `<html>`), draws an overlay over each `.ma-grid`: its columns (colour A),
its baselines and its half-baselines (colour B). It also outlines every element with
`data-ma-break` in colour A. `<ma-headline break>` sets `data-ma-break` on itself.

```html
<html data-ma-structure>
```

## Controls

ma styles the browser's own controls. There are no new elements; native form behaviour,
accessibility and ids stay. Heights come from `--ma-control`.

### All controls

| Selector | Styles |
|---|---|
| `button`, `input`, `select`, `textarea` | Inherit font and colour; no margin. |
| the same, `:focus-visible` | A 2px `--ma-focus` outline, offset 3px. |
| the same, `:disabled` | Text in `--ma-disabled-fg`; `cursor: not-allowed`. No opacity: the words stay at least 4.5:1 on what they sit on. Inputs, selects and textareas keep their fill and outline. |

### Buttons

`button` and `.ma-btn` (for a link or other element that acts as a button): filled with
`--ma-act-bg`, text `--ma-act-fg`, squircle corners (`border-radius: var(--ma-r3)`, or
`var(--ma-r1)` where `corner-shape` is not supported), a control tall, sans 600 at `--ma-size-label`. Hover
(when not disabled) fills it with `--ma-act-hover`; pressing scales it to 97%. A `.ma-link` takes
neither.

| Variant | Effect |
|---|---|
| `.ma-quiet` | Outlined: transparent with a 1.5px `--ma-fg` inset outline; hover tints it with colour B. |
| `.ma-link` | Looks like a link: no background, `--ma-b-text`, underlined, no padding, auto height, weight 500. |

A disabled `button` (or a `.ma-btn` with `aria-disabled="true"`), filled or quiet, is drawn the
same way: `--ma-disabled-bg`, a 1.5px `--ma-disabled-edge` inset outline, label in
`--ma-disabled-fg`, no hover and no press. The default tokens keep the outline at least 3:1 on the
page and the label at least 4.5:1 on the fill, on light and dark. A disabled `.ma-link` keeps no
fill or outline, only the `--ma-disabled-fg` label.

No button variant takes colour A.

```html
<button>Rerun</button>
<button class="ma-quiet">Cancel</button>
<a class="ma-btn" href="/runs/new">New run</a>
<button class="ma-link">Show all</button>
```

#### A label that may wrap

A button's label is one line. Add `.ma-wrap` (on [`<ma-button>`](components.md#ma-button), the `wrap`
attribute) where it may be longer than a phone is wide, such as a label with a name in it; a shorter
label is the first choice. CSS can't tell how much room a button has, so the app says.

A marked button is at least `8rem` wide and no wider than its container. Its label wraps, centred,
and a word too long for a line breaks; the button is at least a control tall, and two lines are two
baselines (with three or more, the height is rounded up to whole half-baselines where the browser
has `calc-size()`). A label with markup of its own (a name in `code`, a count) goes in one `span`,
or each part wraps as a column of its own. Other content beside it can squeeze it down to `8rem`, so
a label longer than that may wrap while there looks to be room; in a container narrower than `8rem`,
set `min-width: 0` as well. `.ma-wrap` does nothing on a filter, a row action or a `.ma-link`.

### `label.ma-label`

A label around a control: its words on one baseline line in sans 500 at `--ma-size-micro` and `--ma-fg-2`,
the control under it.

```html
<label class="ma-label">Branch <input name="branch"></label>
```

### Text inputs and selects

`input` of any type except `checkbox`, `radio`, `range`, `color`, `file`, `hidden`, `submit`,
`button`, `reset` and `image`, and `select`: a control tall, `--ma-raised` fill with a 1px `--ma-rule` inset outline,
mono 400 at `--ma-size-control`, squircle corners. `:focus` changes the outline to 1.5px `--ma-fg-2`.

`select` also drops the native arrow (`appearance: none`) and draws its own in `--ma-fg-2`.

```html
<input name="commit" placeholder="4e1d0c3">
<select name="branch"><option>main</option></select>
```

### `textarea`

Block, at least two controls tall, resizes vertically. Lines are mono 400 at `--ma-size-small` on the
baseline, with a quarter-baseline of padding above and below. Same fill and outline as inputs;
corners `var(--ma-r2)`.

```html
<textarea name="note"></textarea>
```

### `aria-invalid` and `.ma-jolt`

`aria-invalid="true"` on an `input`, `select` or `textarea` gives it a 1.5px `--ma-a-text` inset
outline. The class `ma-jolt` on any element shakes it sideways once (`ma-jolt` keyframes,
`--ma-t4`, `--ma-settle`). Remove the class on `animationend` so it can run again.

```html
<input name="branch" aria-invalid="true" class="ma-jolt">
```

### Checkboxes and radios

`input[type=checkbox]` and `input[type=radio]` are redrawn at 1.125rem: a checkbox as a squircle box
(filled `--ma-fg` with a tick when checked), a radio as a circle (a dot when checked).

A `label` with a checkbox or radio as a direct child is a control tall, inline-flex, sans 400 at
`--ma-size-control`, so the whole line is the target. Disabled, the box's outline (and a checked box's fill or a
radio's dot) is `--ma-disabled-edge`, and the label's words are `--ma-disabled-fg`.

```html
<label><input type="checkbox" name="notify"> Notify me</label>
```

### `label.ma-choice`

A radio card: a choice with what it means under it. The input sits in the first column; every
other child sits in the second. A `small` inside is the description, in sans 400 at `--ma-size-small` and
`--ma-fg-2`. It has a 1px `--ma-rule` outline; when its input is checked, a 1.5px `--ma-fg` outline
and the `--ma-raised` fill.

```html
<label class="ma-choice"><input type="radio" name="when" value="now"> Now <small>Starts at once.</small></label>
```

## Parts

### The sheet

`dialog.ma-sheet`: a native `<dialog>` opened with `showModal()`. The browser traps focus, closes it
on Escape, makes the page behind inert and returns focus. On narrow screens it is a sheet along the
bottom with rounded top corners, a grab handle, and at most 85% of the viewport high; at
`min-width: 56rem`, a full-height 480px panel at the right. The `--ma-sheet-*` tokens place it
([Tokens: sheet](tokens.md#sheet)).

| Selector | Styles |
|---|---|
| `dialog.ma-sheet` | Fixed, placed by the sheet tokens, `--ma-bg` background, 1px `--ma-rule` outline. Transitions `translate`, `overlay` and `display` over `--ma-t3`. |
| `dialog.ma-sheet[open]` | A grid of three rows: header, body (takes the rest), footer. Opens from `--ma-sheet-from`. |
| `dialog.ma-sheet::before` | The grab handle (`display: var(--ma-sheet-handle)`). |
| `dialog.ma-sheet::backdrop` | Black at 40%, fading in from transparent. |
| `dialog.ma-sheet > header` | Padding: a baseline above, `--ma-r4` at the sides. |
| `.ma-sheet-body` | The body: scrolls, with `overscroll-behavior: contain`. |
| `dialog.ma-sheet > footer` | Stays in view; flex, wrapping, items spread apart; ruled above; keeps clear of the bottom safe area. |
| `:root:has(dialog.ma-sheet[open])` | The page behind does not scroll (`overflow: hidden`). |

```html
<dialog class="ma-sheet">
  <header>…</header>
  <div class="ma-sheet-body">…</div>
  <footer><button class="ma-quiet">Cancel</button><button>Rerun</button></footer>
</dialog>
```

### `.ma-card`

A ruled section of the page: a grid with half-baseline row gaps, a baseline of padding above and
below, ruled above. A direct child `h3` or `.ma-headline` is sans 600 at `--ma-size-large`.

| Attribute | Effect |
|---|---|
| `data-tone="problem"` | Colour A tint. |
| `data-tone="live"` | Live tint. |
| `data-tone="info"` | Colour B tint. |

Any `data-tone` drops the rule and adds side padding and rounded corners.

```html
<article class="ma-card"><h3>Runner pool</h3>…</article>
<article class="ma-card" data-tone="problem"><h3>Deploy failed</h3>…</article>
```

### `.ma-quote`

What a person wrote: serif 400 at `--ma-size-body`, `--ma-fg-2`, upright, between curly quotation marks drawn by
`::before` and `::after`. Do not type the marks.

```html
<p class="ma-quote">Ship the part that matters.</p>
```

### `.ma-meta-line`

A line of metadata: flex, wrapping, `--ma-r3` apart, mono 400 at `--ma-size-micro`, `--ma-fg-2`.

```html
<div class="ma-meta-line"><span>fix/rhythm</span><span>12 min ago</span></div>
```

### `dl.ma-facts` and `.ma-exact`

Label and value lines in two columns: `dt` in sans 500 at `--ma-size-micro` and `--ma-fg-2`, `dd` in sans 400
at `--ma-size-body`. `dd.ma-exact` is a value the machine reports exactly (an id, a hash, a command), in mono 400
at `--ma-size-small`. A label stands on its value's baseline; its own line is half a baseline, so a row is its
value's height and a label is one line. A `div` wrapping a `dt` and its `dd` is `display: contents`, so it does not affect the
columns.

```html
<dl class="ma-facts"><dt>Branch</dt><dd>main</dd><dt>Commit</dt><dd class="ma-exact">4e1d0c3</dd></dl>
```

### `.ma-chip`

A state or a risk, as a word and a shape. One baseline tall, sans 600 at `--ma-size-micro`. With no
tone it is the default state (settled, passed): just its shape and word, no tint, so a tint always
means a state that isn't the default. A tone adds its tint and padding.

| Attribute | Effect |
|---|---|
| `data-tone="problem"` | Colour A tint, `--ma-a-text` text. |
| `data-tone="info"` | Colour B tint, `--ma-b-text` text. |
| `data-tone="live"` | Live tint. |
| `data-shape="circle"` | A filled circle before the word. |
| `data-shape="ring"` | An empty circle. |
| `data-shape="triangle"` | A filled triangle. |
| `data-shape="check"` | A tick. |
| `data-shape` with any other value | A filled square. |

Shapes take the chip's text colour.

A chip is a baseline tall, so in a line of running text it can make the line a few pixels taller and
take what follows off the half-baseline. Give such a chip the class `ma-in-text` (in a paragraph, a
list item, a quote, a callout or a banner, also inside a link, emphasis or another inline wrapper
there): the line stays a baseline and the chip's word sits on the text's baseline. Leave it off a
chip that is a flex or grid item (in a meta line, a section head, a row or a layout of your own):
the class would move it up.

```html
<p>The deploy is <span class="ma-chip ma-in-text" data-tone="problem" data-shape="triangle">Stale</span> since noon.</p>
```

```html
<span class="ma-chip" data-tone="problem" data-shape="triangle">Pushes code</span>
```

On a tinted surface (any `.ma-callout` or `.ma-banner`, and a toned `.ma-card`) a toned chip takes no tint of its own, whatever the two tones: two tints stacked would take the chip's words under their contrast floor. Its shape, word and colour stay; with no tint it takes no padding. There a chip is told by its shape and word, so one that must stand out on a tinted surface takes a `data-shape`.

### `.ma-callout` and `.ma-banner`

A callout is a tinted panel that says what happened and what to do: sans 400 at `--ma-size-label`, a faint
`--ma-fg` tint and a 3px `--ma-fg-2` stripe at the left. A banner is the same across the page, for
the state of the whole page (stale, offline): it is sticky at the top (`z-index: 20`) and ruled
below; untoned it has no stripe. A banner is opaque, its tint mixed into `--ma-bg`, so nothing of the
page that scrolls under it shows; a callout isn't, its tint lets through what it sits on. A tone sets the stripe's colour (`--ma-stripe`), so a toned
banner has its stripe and its rule.

| Attribute | Effect |
|---|---|
| `data-tone="problem"` | Colour A tint and an `--ma-a-text` stripe. |
| `data-tone="live"` | Live tint and an `--ma-live-text` stripe. |
| `data-tone="info"` | Colour B tint and a `--ma-b-text` stripe. |

```html
<div class="ma-callout" data-tone="problem">The runner went offline. Rerun the job.</div>
<div class="ma-banner" data-tone="info">Showing results from 5 minutes ago.</div>
```

### Place nav

`nav.ma-nav`: places with counts. On narrow screens a bar fixed to the bottom; at `min-width: 56rem`
in the flow (in the top bar). The `--ma-nav-*` tokens place it
([Tokens: place nav](tokens.md#place-nav)). It has `z-index: 25`, the `--ma-bg` background, a rule
above, and padding for the bottom safe area.

Keep the bottom bar to what fits one row of a 320px phone. A link takes about 12px, 7.5px a letter
and 32px a count: four links of about seven letters each, at most 27 together, two of them counted,
just fit. Links that don't fit go on a second row, so none is cut off; that also happens to such a full bar in a 320px
window that keeps room for a scrollbar, or in a wider fallback font. The page has to leave the room
under its content: one row is a control tall (about 39px with a fine pointer, 52px with a coarse one),
two rows are twice that (78px, 104px), plus the bottom safe area in each case.

| Selector | Styles |
|---|---|
| `nav.ma-nav a` | A control tall, sans 500 at `--ma-size-label`, `--ma-fg-2`, no underline. |
| `nav.ma-nav a:hover` | `--ma-fg`. |
| `nav.ma-nav a[aria-current]` | `--ma-fg` with a 2px rule below: the current place. |
| `.ma-count` | A count: mono 600 at `--ma-size-tiny`, `--ma-bg` on `--ma-fg`, half a baseline tall, at least a baseline wide. |
| `.ma-count[data-tone="problem"]` | `--ma-a-text` background. `problem` is the only tone. |

```html
<nav class="ma-nav">
  <a href="#runs" aria-current="page">Runs <span class="ma-count">3</span></a>
  <a href="#failed">Failed <span class="ma-count" data-tone="problem">1</span></a>
</nav>
```

### `details.ma-details`

A disclosure on the baseline. The `summary` is at least a baseline tall, sans 500 at `--ma-size-label`,
`--ma-fg-2`, with the native marker replaced by a triangle that turns 90 degrees when open.

```html
<details class="ma-details"><summary>Details</summary><p>…</p></details>
```

A `details.ma-details` with nothing but its summary says so: the summary is plain words followed by
"none", without its marker, and a click does nothing. Better still, don't draw an empty one.

### `.ma-stats`

A strip of figures that flow on the grid: tiles at least 12rem wide, a baseline apart vertically and
`--ma-gutter` apart horizontally. Each tile keeps its own height.

| Selector | Styles |
|---|---|
| `.ma-stat` | One tile, ruled above. |
| `.ma-stat-label` | Its label: sans 600 at `--ma-size-micro`, `--ma-fg-2`. |
| `.ma-stat-figure` | The figure: mono 400 at `--ma-r4`, three half-baselines tall, tabular numbers. A `small` inside is a unit or qualifier in sans 500 at `--ma-size-label`. |
| `.ma-stat-note` | A note: sans 400 at `--ma-size-small`, `--ma-fg-2`. |

| Attribute on `.ma-stat` | Effect |
|---|---|
| `data-tone="problem"` | A 2px `--ma-a-text` rule above, and a triangle before the label. |
| `data-tone="live"` | A 2px `--ma-live-text` rule, and a circle before the label. |
| `data-tone="info"` | A 2px `--ma-b-text` rule, and a circle before the label. |

```html
<div class="ma-stats">
  <div class="ma-stat" data-tone="problem">
    <span class="ma-stat-label">Runners</span>
    <span class="ma-stat-figure">2 <small>of 3 up</small></span>
    <p class="ma-stat-note">One runner has not reported for 10 minutes.</p>
  </div>
</div>
```

### `.ma-filters`

One style for every filter and every choice of one (a time range).

| Selector | Styles |
|---|---|
| `.ma-filters` | A wrapping row, half a baseline apart vertically. Consecutive `.ma-filters` rows are half a baseline apart. |
| `button.ma-filter` | `--ma-chip` tall, sans 500 at `--ma-size-small`, a 1px `--ma-rule` outline, corners `--ma-r1`. Hover fills an unselected chip with `--ma-raised`; a selected chip keeps its fill under the pointer. |
| `button.ma-filter[aria-pressed="true"]`, `button.ma-filter[aria-checked="true"]` | Selected: `--ma-bg` on `--ma-fg`, no outline. |
| `button.ma-filter:disabled` | `--ma-disabled-fg` on `--ma-disabled-bg` with a 1px `--ma-disabled-edge` outline; selected and disabled, `--ma-disabled-bg` on `--ma-disabled-edge`. Its count is at full opacity. |
| `.ma-n` | A count after the word: mono 400 at `--ma-size-micro`, 70% opacity, tabular numbers. |

```html
<div class="ma-filters">
  <button class="ma-filter" aria-pressed="true">Failed <span class="ma-n">3</span></button>
  <button class="ma-filter" aria-pressed="false">Passed <span class="ma-n">41</span></button>
</div>
```

### `.ma-section-head`

What separates one group from the next (a project, a place, a day): its heading, a count, an optional
state chip and its actions.

| Selector | Styles |
|---|---|
| `.ma-section-head` | Across its grid; a wrapping row, one baseline tall at least, a baseline above it and half a baseline of air inside its top, ruled above with 2px of `--ma-fg`: stronger than the rules between rows, so groups read apart. |
| `.ma-section-head > .ma-n` | The count, at `--ma-size-small` in `--ma-fg-2`. |
| `.ma-section-head > .ma-row-actions` | The actions, pushed to the end. |

```html
<header class="ma-section-head"><h2>Builds</h2><span class="ma-n">4</span>
  <span class="ma-chip" data-tone="problem" data-shape="triangle">1 problem</span>
  <div class="ma-row-actions"><button>Pause all</button></div></header>
```

### `.ma-list`

A list of records (builds, keys, files, people) as rows on the page's columns. It is a subgrid: put
it where an `<ma-row>` would go (in `.ma-grid`, or a `.ma-sub` spanning its 12 columns). On wide
screens a row's places are an `<ma-row>`'s, so the two line up; on phones its id and state share the
first line and its name, facts and actions each take the width under them (`--ma-list-*` tokens).

| Selector | Styles |
|---|---|
| `.ma-list` | A subgrid across its container, no bullets. |
| `.ma-list > li` | A row: a subgrid, its cells at the top of their line (each one baseline), half a baseline of air above and below, ruled above with 1px of `--ma-rule`. Cells fill gaps (`grid-auto-flow: row dense`), so the actions sit beside the facts on wide screens. |
| `.ma-list > li[data-tone="problem"]` | A triangle in `--ma-a-text` in the first column, as `<ma-row>` marks one. |
| `.ma-list-id` | `--ma-list-id`; the machine voice at `--ma-size-small` in `--ma-fg-2`, cut with an ellipsis. |
| `.ma-list-name` | `--ma-list-name`; sans 500 at `--ma-size-control`; long words wrap onto the next baseline rather than widen the page. |
| `.ma-list-end` | `--ma-list-end`, at the end; the machine voice at `--ma-size-small` in `--ma-fg-2`, for a state chip or a time. |
| `.ma-list-sub` | `--ma-list-sub`; the row's facts as a wrapping line, sans at `--ma-size-small` in `--ma-fg-2`. |
| `.ma-list > li > .ma-row-actions` | `--ma-list-actions`, aligned by `--ma-list-actions-justify`. |

```html
<ul class="ma-list">
  <li data-tone="problem"><span class="ma-list-id">b-9fx1</span><span class="ma-list-name">Release candidate</span>
    <span class="ma-list-end"><span class="ma-chip" data-tone="problem" data-shape="triangle">Needs you</span></span>
    <span class="ma-list-sub"><span>manual</span><span>12 min</span></span>
    <span class="ma-row-actions"><button>Open</button><button>Stop</button></span></li>
</ul>
```

### `.ma-row-actions`

What can be done to one row (Open, Renew, Revoke): small and quiet, so they never outweigh what the
row says. Removing is an ordinary choice: no action takes colour A for it.

| Selector | Styles |
|---|---|
| `.ma-row-actions` | A wrapping row at the end, half a baseline apart vertically. |
| `.ma-row-actions > button`, `.ma-row-actions > .ma-btn` | `--ma-chip` tall, sans 500 at `--ma-size-small`, no fill, a 1px `--ma-rule` outline, corners `--ma-r1`; `--ma-raised` under the pointer. The same for every action. |

### `.ma-id`

What the machine calls a thing (a run, a commit, a key): short, in the machine voice at the size of
the line it sits in, never a smaller monospace inside larger text. The full id goes in `title`; on a
`<button>` with `data-full`, [`copyIds()`](core.md#ids) copies it on a click.

| Selector | Styles |
|---|---|
| `.ma-id` | `--ma-mono` at the line's own size and weight, in the line's colour; breaks anywhere rather than widen its line. |
| `button.ma-id` | Inline, no fill, no edge, the line's own size; a dotted underline and a copy cursor. |
| `.ma-id[data-ma-copied]` | " copied" after it, in the interface voice; `[data-ma-copied="failed"]`: " not copied". |

```html
<code class="ma-id" title="4e1d0c3b2a19">4e1d0c3</code>
<button type="button" class="ma-id" data-full="b-9fx1c02e77a4" title="b-9fx1c02e77a4">b-9fx1</button>
```

### `.ma-usage`

How much of a limit is used: its words, its numbers and a bar, the browser's own `<meter>`, so its
value, its limits and its good or bad range are native and read out. Set `high` and `optimum` on the
meter: colour B while it is well within the limit, colour A from its high mark. Say it in words too
when it matters (a chip beside it).

| Selector | Styles |
|---|---|
| `.ma-usage` | Two columns, each cell one baseline at the top of its line: the label, then the figure at the end; the bar under both. |
| `.ma-usage-label` | Sans 500 at `--ma-size-label` in `--ma-fg-2`. |
| `.ma-usage-figure` | `--ma-mono` at `--ma-size-small`, tabular numbers; its `small` (the total) in `--ma-fg-2`. |
| `.ma-usage > meter` | Full width, half a baseline tall; the bar a third of that, `--ma-rule`; the fill `--ma-b-text`, or `--ma-a-text` past the meter's `high`. |

```html
<div class="ma-usage"><span class="ma-usage-label">Build minutes this month</span>
  <span class="ma-usage-figure">54 <small>of 300</small></span>
  <meter min="0" max="300" high="270" optimum="0" value="54">54 of 300</meter></div>
```

### `.ma-form`

A form on the page's columns. The form is a subgrid: in `.ma-grid` it takes the content columns,
as any child does; in a `.ma-sub` it spans the sub (`grid-column: 1 / -1`); elsewhere give it a
`grid-column`. Its children are placed by three tokens, with no breakpoint of its own:

| Selector | Styles |
|---|---|
| `.ma-form` | `display: grid; grid-template-columns: subgrid`; items aligned to the start; no margin. |
| `.ma-form > label[for]` | `grid-column: var(--ma-form-label)`. Sans 500 at `--ma-size-micro` in `--ma-fg-2`, on the baseline, as `label.ma-label`. At least `--ma-control` half-baselines tall times `--ma-form-beside`, its words centred: beside a control it is level with the control's words; a label that wraps starts level with its control. |
| `.ma-form > *` (everything else) | `grid-column: var(--ma-form-field)`: a control, an `<ma-field>`, a label around a checkbox or radio, a `fieldset`, the actions. |
| `.ma-form > :not(label[for], :last-child)` | Half a baseline below each field. |
| `.ma-form-actions` | The form's buttons: a wrapping row, half a baseline apart vertically and `--ma-r2` across. |

On phones (`--ma-form-label` and `--ma-form-field` both `1 / -1`) each label is above its field,
both across the form. On wide screens the label is at the section edge (`1 / 3`) and the field
starts at the reading edge (`3 / 10`), where `<ma-row>` names start, so a form above a list of rows
shares its edges. The line numbers count the form's own columns, the twelve of a page-wide sub; in
a narrower container, or a page whose reading edge is elsewhere, set the tokens on the form (all
three where labels move between beside and above). Every height is a whole number of half-baselines.

The controls are the browser's, styled by [Controls](#controls) and nothing here: `.ma-form` only
places them. Pair each `label` with its control by `for` and `id`; `<ma-field>` carries its own
label, above its control, in the field columns.

```html
<form class="ma-form">
  <label for="branch">Branch</label><input id="branch" name="branch" required>
  <label for="runner">Runner</label><select id="runner" name="runner"><option>the next free one</option></select>
  <label><input type="checkbox" name="failed"> Only the failed jobs</label>
  <div class="ma-form-actions"><button>Start run</button><button type="reset" class="ma-quiet">Clear</button></div>
</form>
```

## Rooms

`rooms.css` turns on cross-document view transitions (`@view-transition { navigation: auto; }`).
Leaving a page, it dims (`--ma-dim`) and fades out; the next page fades in from the same dim,
overlapping a little, over `--ma-through` with `--ma-glide`. `core/rooms.js` adds the direction and
moves the title. Browsers without view transitions navigate as usual.

### Attributes

| Attribute | On | Read by | Effect |
|---|---|---|---|
| `data-ma-depth` | `<html>` | `core/rooms.js` | How deep the page is (a number; default 0). Going to a deeper page adds the transition type `deeper`; to a shallower one, `back`; otherwise `across`. |
| `data-ma-title` | the page's title | `core/rooms.js` | The page's title. It is given the `ma-title` transition name only when a door is used, so titles do not move between ordinary pages. |
| `data-ma-door` | an element with `href` | `core/rooms.js` | A door: following its link carries its label into the next page as that page's `data-ma-title`; coming back, the title returns to it. |
| `data-ma-door-label` | inside a door | `core/rooms.js` | The part of the door that carries over. Without it, the whole door does. |
| `data-ma-door-from` | `<html>` | `core/rooms.js` | Set by script on arrival through a door: the page it came from. Not for authors. |
| `data-ma-corridor` | any element | `rooms.css` | Stays in place during a transition (transition name `ma-corridor`, not animated). |
| `data-ma-follow` | any item | `core/rooms.js` | Something you can follow, with its key. See [Core: following](core.md#following). |
| `data-ma-followed` | one item | `rooms.css` | Set by script on the item you followed: draws the marker beside it. |

```html
<html data-ma-depth="1">
<header data-ma-corridor>…</header>
<ma-headline data-ma-title>Runs</ma-headline>
<a data-ma-door href="run.html"><span data-ma-door-label>Run 4812</span> passed</a>
```

### The follow marker

`[data-ma-followed]::after` draws the marker: one baseline (`--ma-lh`) of dots in colour B, from
the page's edge to one dot (`--ma-r1`) short of where a failure's bar hangs, a gutter
(`--ma-g`, else `--ma-gutter`) left of the item. So beside a failed `ma-row`, the row's own bar caps
the dots, and nothing is drawn behind the bar, the state shape or the text. The dots are
`color-mix(in srgb, var(--ma-b-text) 72%, transparent)` (at least 3:1 on the page in both themes),
`--ma-r1` apart across and `--ma-h / 2` apart down, laid from the end nearest the item so a whole
column meets the gap. Leftward it reaches back a margin and a gutter (`--ma-m` and `--ma-g` from
`.ma-grid`, else `--ma-margin` and `--ma-gutter`): from an item on the section edge, to the page's
edge, which is the window's unless the page has a `--ma-measure`. Its transition name is
`ma-follow`. In forced colours the dots are `CanvasText`.

| Selector | Styles |
|---|---|
| `[data-ma-followed]::after` | The marker, absolutely positioned: `top: var(--ma-follow-top, 0px)`, `height: var(--ma-lh)`, `left: calc((var(--ma-m, var(--ma-margin)) + var(--ma-g, var(--ma-gutter))) * -1)`, `right: calc(100% + var(--ma-g, var(--ma-gutter)) + var(--ma-r1))`. |
| `:where([data-ma-followed]:not(ma-row))` | `position: relative`, so the marker is placed against the item. Zero specificity: an item's own position wins. |
| `:where(ma-row)` | `--ma-follow-top: var(--ma-h)`: on a row, the marker sits on the row's middle, where its bar is. |
| `:where([data-ma-followed])` | `--ma-follow-ink`: the dots' colour. |
| `ma-row[conflict][moire="beside"][data-ma-followed]::after` | `display: none`: a row whose conflict moiré fills the same margin keeps the moiré, the more urgent signal; `aria-current` still says it is followed. |

| Custom property | Default | Meaning |
|---|---|---|
| `--ma-follow-top` | `0px`; `var(--ma-h)` on `ma-row` | How far below the item's top the marker starts: its first line. Keep it a whole number of `--ma-h`. |
| `--ma-follow-ink` | `color-mix(in srgb, var(--ma-b-text) 72%, transparent)` | The dots' colour. Keep it at 3:1 or more on the page. |

The marker is only as wide as the margin less one dot: on a phone at ma's default scale, about one
and a half dot columns. It lives in the margin by design; a page that wants more of it widens
`--ma-margin`.

`rooms.css` is a document stylesheet, so it draws the marker only on items in the document's own
tree, not inside a component's shadow root. Keep followable items in light DOM (slotted content
is), or adopt these rules into the shadow root and call `follow(this.renderRoot)` after it renders.

The item's `::after` is the marker's, so an item that draws its own `::after` needs an element
inside it, or around it, to carry `data-ma-follow` instead.

```html
<ma-row state="failed" href="run.html?id=4182" data-ma-door data-ma-follow="4182">
  <span slot="id" data-ma-door-label>#4182</span>feat/invoice-currency
</ma-row>
```

### View transition rules

| Selector | Animation |
|---|---|
| `::view-transition-old(root)` | `ma-leave`, over 55% of `--ma-through`. |
| `::view-transition-new(root)` | `ma-enter`, over 60% of `--ma-through`, starting at 40%. |
| `html:active-view-transition-type(deeper)::view-transition-new(root)` | `ma-enter-deeper`: rises half a baseline as it enters. |
| `html:active-view-transition-type(back)::view-transition-new(root)` | `ma-enter-back`: comes down half a baseline as it enters. |
| `::view-transition-group(ma-title)` | Moves over `--ma-through` with `--ma-glide`. |
| `::view-transition-old(ma-title)`, `::view-transition-new(ma-title)` | Full height, `object-fit: contain`. |
| `::view-transition-group(ma-corridor)`, `::view-transition-new(ma-corridor)` | Not animated. |
| `::view-transition-old(ma-corridor)` | Hidden. |
| `::view-transition-group(ma-follow)` | Moves over `--ma-through` with `--ma-productive-spatial`, so the marker arrives as the room does and never overshoots. With a marker in only one of the two rooms, it fades with the room. Under reduced motion it is simply there. |

## Keyframes

| Name | File | Movement |
|---|---|---|
| `ma-jolt` | `controls.css` | A sideways shake that dies away: -4px, 3px, -2px, 1px. |
| `ma-leave` | `rooms.css` | To `--ma-dim` and transparent. |
| `ma-enter` | `rooms.css` | From `--ma-dim` and transparent. |
| `ma-enter-deeper` | `rooms.css` | As `ma-enter`, from half a baseline lower. |
| `ma-enter-back` | `rooms.css` | As `ma-enter`, from half a baseline higher. |

## Attribute index

| Attribute | Values | Styled on |
|---|---|---|
| `data-tone` | `problem`, `live`, `info` | `.ma-card`, `.ma-chip`, `.ma-callout`, `.ma-banner`, `.ma-stat`; `problem` only on `.ma-count` |
| `data-shape` | `circle`, `ring`, `triangle`, `check`, other | `.ma-chip` |
| `data-ma-structure` | present | any ancestor of `.ma-grid` |
| `data-ma-break` | present | any element, under `data-ma-structure` |
| `data-ma-pair` | `b` | any element ([Tokens](tokens.md#data-ma-pair)) |
| `data-ma-corridor` | present | any element (`rooms.css`) |
| `data-ma-depth`, `data-ma-title`, `data-ma-door`, `data-ma-door-label`, `data-ma-door-from`, `data-ma-follow` | see [Rooms](#attributes) | read by `core/rooms.js`, not by CSS |
| `data-ma-followed` | present | any element (`rooms.css`): the follow marker |
| `aria-invalid` | `true` | `input`, `select`, `textarea` |
| `aria-current` | any | `nav.ma-nav a` |
| `aria-pressed`, `aria-checked` | `true` | `button.ma-filter` |
| `open` | present | `dialog.ma-sheet`, `details.ma-details` |
