# Configure ma's tokens

Give ma your own fonts, colours, proportions, grid and control size, force light or dark, and
change any of them for one part of a page. At the end your screens use your values everywhere, and
no component needs changing.

Every token is listed, with its default, in the [tokens reference](../reference/tokens.md).

## Before you start

- Load `ma.css` first, then your own stylesheet:

  ```html
  <link rel="stylesheet" href="node_modules/ma/src/ma.css">
  <link rel="stylesheet" href="app.css">
  ```

- Keep your token overrides out of `@layer`. ma's rules are all in layers (`ma.tokens`,
  `ma.base` and so on), and a rule outside any layer wins over every layered rule. That includes
  ma's own media queries, so a value you set on `:root` holds at every width.

## Set the fonts

1. Self-host the font files and declare them with `@font-face`. ma loads nothing from other
   sites, and a strict CSP (`font-src 'self'`) blocks font CDNs.
2. Point the voice tokens at them:

   ```css
   @font-face { font-family: "Source Serif"; src: url("fonts/SourceSerif.woff2") format("woff2"); font-weight: 300 700; font-display: swap; }
   @font-face { font-family: "Inter"; src: url("fonts/Inter.woff2") format("woff2"); font-weight: 400 700; font-display: swap; }
   @font-face { font-family: "JetBrains Mono"; src: url("fonts/JetBrainsMono.woff2") format("woff2"); font-weight: 400 700; font-display: swap; }

   :root {
     --ma-serif: "Source Serif", Georgia, serif;          /* what a person wrote */
     --ma-sans: "Inter", system-ui, sans-serif;           /* the interface */
     --ma-mono: "JetBrains Mono", ui-monospace, monospace; /* what the machine reports */
   }
   ```

ma's own `@font-face` rules stay in `ma.css`, but the browser only downloads a font that something
on the page uses, so the IBM Plex files are no longer fetched. ma's own fonts have a 700 only in the serif; give
your serif a bold if your text uses `<b>` or `<strong>`.

## Set the colour roles

1. Set each role's three forms on `:root`: the colour itself, `-ink` (its text form on light) and
   `-light` (its text form on dark). Live has `-ink` only.

   ```css
   :root {
     --ma-a: #e8590c; --ma-a-ink: #a63c00; --ma-a-light: #ff9a5c;   /* needs you, a problem */
     --ma-b: #1971c2; --ma-b-ink: #155a9c; --ma-b-light: #74b9ff;   /* information, settled */
     --ma-live: #f5c518; --ma-live-ink: #7a5d00;                     /* running */
   }
   ```

2. Do not set the `-text` forms (`--ma-a-text` and so on): ma picks `-ink` or `-light` for the
   current theme.
3. Check each text form reaches 4.5:1 against the surfaces it sits on, in both themes.

To try ma's second built-in pair without writing your own, add `data-ma-pair="b"` to `<html>`.

## Set the surfaces

Write light and dark the same way ma does, so the system setting and the forcing classes keep
working:

```css
:root, .ma-light {
  --ma-bg: #ffffff; --ma-fg: #16161d; --ma-fg-2: #555360; --ma-rule: #e2e1e6; --ma-raised: #f3f2ef;
}
.ma-dark {
  --ma-bg: #0e0e12; --ma-fg: #ecebe6; --ma-fg-2: #9c9aa6; --ma-rule: #2a2a33; --ma-raised: #18181f;
}
@media (prefers-color-scheme: dark) {
  :root:not(.ma-light) {
    --ma-bg: #0e0e12; --ma-fg: #ecebe6; --ma-fg-2: #9c9aa6; --ma-rule: #2a2a33; --ma-raised: #18181f;
  }
}
```

Keep the two dark blocks identical.

## Set the scale

Change the two values the whole scale and the baseline are made from:

```css
:root { --ma-unit: 1rem; --ma-ratio: 1.5; }
```

Every step (`--ma-r1` to `--ma-r7`, `--ma-b2` to `--ma-b6`), the baseline `--ma-lh` and the
half-baseline `--ma-h` follow. Don't set the steps themselves.

## Set the grid

1. Set the column count, margins, gutters and the page's maximum width:

   ```css
   :root { --ma-columns: 8; --ma-margin: var(--ma-r4); --ma-gutter: var(--ma-r3); --ma-measure: 72rem; }
   ```

2. If you change `--ma-columns`, set the placement tokens for the new count as well. Their
   defaults are column lines for twelve columns:

   ```css
   :root {
     --ma-columns: 8;
     --ma-row-id: 2 / 3; --ma-row-main: 3 / 7; --ma-row-end: 7 / 9; --ma-row-wide: 3 / -1;
     --ma-break-column: 2 / 8;
   }
   ```

3. To use different values on wide screens, use ma's breakpoint, `56rem`, so the page still has
   only one:

   ```css
   @media (min-width: 56rem) { :root { --ma-margin: var(--ma-r6); } }
   ```

## Set the control size

`--ma-control` is a count of half-baselines, not a length. It is 3, and 4 where the pointer is a
finger (`pointer: coarse`). To make every control the touch size:

```css
:root { --ma-control: 4; }
```

Never give it a length such as `44px`: it is used inside `calc(var(--ma-h) * var(--ma-control))`,
where a length is ignored.

## Force light or dark

Add `ma-light` or `ma-dark` to `<html>` for the whole page, or to any element for that part only:

```html
<html lang="en" class="ma-dark">
```

```html
<section class="ma-light">…</section>
```

## Change tokens for part of a page

Set the tokens on that element. Most apply to it and everything inside it at once. Three kinds
need more, because a custom property is worked out where it is declared, and descendants inherit
the result:

- **The scale.** Add the `ma-scale` class where you change `--ma-unit` or `--ma-ratio`, so the
  steps, the text sizes and the baseline are worked out again there. Also set `line-height: var(--ma-lh)` on it,
  so its plain text follows the new baseline, and declare again the tokens made from the steps
  that you use inside it (the grid's margin and gutter, `--ma-chip`, the display sizes):

  ```css
  .compact {
    --ma-ratio: 1.5;
    line-height: var(--ma-lh);
    --ma-margin: var(--ma-r3); --ma-gutter: var(--ma-r2); --ma-chip: var(--ma-lh);
  }
  ```

  ```html
  <section class="ma-scale compact">…</section>
  ```

- **A colour's text form.** The `-text` forms are picked from `-ink` and `-light` on the page,
  so a different `-ink` or `-light` on a section changes nothing there by itself. Either:
  - put `ma-light` or `ma-dark` on the same element, which picks them again there, but also fixes
    that section to one theme and paints its background:

    ```html
    <section class="ma-light release">…</section>
    ```

    ```css
    .release { --ma-a: #e8590c; --ma-a-ink: #a63c00; }
    ```

  - or, to keep the section following the system setting, set its `-text` form for each theme:

    ```css
    .release { --ma-a: #e8590c; --ma-a-text: #a63c00; }
    .ma-dark .release { --ma-a-text: #ff9a5c; }
    @media (prefers-color-scheme: dark) { :root:not(.ma-light) .release { --ma-a-text: #ff9a5c; } }
    ```
- **The column count.** Set the placement tokens on the same element, as in
  [Set the grid](#set-the-grid).

## Check it worked

1. In DevTools, select an element and read the token in **Computed** (filter by `--ma-`), or run
   `getComputedStyle($0).getPropertyValue('--ma-h')` in the console.
2. Add `data-ma-structure` to `<html>`: the overlay draws your columns, gutters and baselines.
3. Look at the page in both themes (DevTools, **Rendering**, **Emulate CSS media feature
   prefers-color-scheme**) and at a phone width and a desktop width.
4. To try values before you write them, run ma's docs (`npm run serve` in ma) and open the
   configure page, which changes the scale, grid and colours live.

Why there are two scale values and one breakpoint: [the foundation](../explanation/foundation.md).
What the colour roles mean: [voices and colour](../explanation/voices-and-colour.md).
