# Lay out a page

Put a page on ma's grid: sections on subgrids, your own components lined up with the page's
columns from inside their shadow roots, text starting at one of the two left edges, and at most one
deliberate break. At the end the structure overlay shows every edge on a column and every line on
a baseline.

The classes are in the [CSS reference](../reference/css.md#layout); why there is one grid and two
edges is in [the foundation](../explanation/foundation.md).

## Before you start

`ma.css` is loaded on the page. Placement uses the tokens `--ma-row-id`, `--ma-row-main`,
`--ma-row-end`, `--ma-row-wide` and `--ma-break-column` ([tokens reference](../reference/tokens.md#placement-and-size)),
which change at ma's one layout breakpoint, so your layout needs no media queries.

## Steps

1. **Make the page's grid.** Put the page's content in one `.ma-grid`:

   ```html
   <main class="ma-grid">
     <ma-headline size="2">Runs</ma-headline>
     <section class="ma-sub runs">…</section>
   </main>
   ```

   The grid is `--ma-columns` columns (12) between two margin tracks. Each child spans all the
   columns unless you place it.

2. **Make each section a subgrid.** Give a section `ma-sub`. It spans the columns and passes them
   down, so inside it column line 1 is the first column and line 13 the end of the twelfth. Place
   its children on those lines, not on the outer grid's (where line 1 is the margin).

3. **Start each thing at one of the two left edges.**
   - The **section edge**, column 1: headlines, state marks, the start of a section.
   - The **reading edge**, where running text starts: the start of `--ma-row-main`. Column 4 on a
     phone, column 3 on a wide screen, by default.

   ```css
   .runs { margin-top: var(--ma-lh); }
   .runs > h2 { grid-column: 1 / -1; }                 /* section edge */
   .runs > p { grid-column: var(--ma-row-wide); }      /* reading edge to the end */
   ```

   Nothing starts at a third edge.

4. **Line your own components up from inside their shadow roots.** Subgrid works through a
   shadow root, so a component can lay its parts on the page's columns. On the host, span the
   columns and make a subgrid; place the parts with the placement tokens:

   ```js
   import { LitElement, html, css } from 'lit';
   import { base } from 'ma/core/shared.js';
   import { define } from 'ma/core/define.js';

   class RunSummary extends LitElement {
     static styles = [base, css`
       :host { grid-column: 1 / -1; display: grid; grid-template-columns: subgrid; }
       .id { grid-column: var(--ma-row-id); font: var(--ma-weight) var(--ma-size-small) / var(--ma-lh) var(--ma-mono); color: var(--ma-fg-2); }
       .text { grid-column: var(--ma-row-main); font: var(--ma-weight) var(--ma-size-body) / var(--ma-lh) var(--ma-sans); }
     `];
     render() { return html`<span class="id"><slot name="id"></slot></span><span class="text"><slot></slot></span>`; }
   }
   define('run-summary', RunSummary);
   ```

   Put it, like `<ma-row>`, inside a `.ma-sub`.

5. **Keep heights and gaps on the half-baseline.** Every margin, padding, gap and fixed height is
   a whole number of `--ma-h`: `var(--ma-h)`, `var(--ma-lh)` (two), `calc(var(--ma-h) * 3)`. Line
   heights are `var(--ma-lh)` or a whole multiple of `var(--ma-h)`.

6. **Make at most one deliberate break.** A break is the one thing that leaves the grid because it
   is the thing to see. For the page's headline, add `break` and place the text around it at the
   reading edge: on wide screens the headline then hangs out to the section edge
   (`--ma-break-column`).

   ```html
   <ma-headline break>Three runs failed on main</ma-headline>
   ```

   If you place your own element off the grid on purpose, add `data-ma-break` to it so the
   overlay outlines it. A failed `<ma-row>`'s mark in the gutter is a break ma already makes.

7. **Cap the width, if the page needs it.** Set `--ma-measure` (for example `72rem`); the grid
   stops growing there and centres.

## Check it worked

1. Add `data-ma-structure` to `<html>` and look at the page at a phone width and a desktop width.
   The overlay draws the columns, every baseline and every half-baseline, and outlines each
   `[data-ma-break]`.
2. Check that every left edge is on the section edge or the reading edge, that every line of text
   sits on a baseline, and that the only outlined element is the break you meant.
3. For a component or part of your own, add a test that its height is a whole number of
   half-baselines. ma's `test/rhythm.ts` has the helper (`onRhythm(el).ok`); copy it into your
   tests.
4. Remove `data-ma-structure` when you have finished.
