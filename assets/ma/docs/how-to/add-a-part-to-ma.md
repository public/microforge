# Add a part to ma

Add something new to ma: a CSS part, a component, or a new state of one. At the end it is in the
right file, built from tokens, tested on the rhythm, shown in the Storybook, described in the
reference and reviewed.

## Before you start

- Have ma set up and its tests passing: [Develop ma](develop-ma.md).
- **Decide that it belongs in ma.** ma holds the system: tokens, the browser's controls, and parts
  any app draws again and again. A part shaped by one app (its own cards, wording or states) stays
  in that app, built from ma's tokens and parts. It comes into ma once a second app needs it, under
  a plain name that says what it is, not what the first app called it. See
  [what belongs in ma](../explanation/what-belongs-in-ma.md).
- **Decide what kind it is.**
  - A **CSS part** (in `src/styles/parts.css`) when it is markup any page can write with ordinary
    elements, and needs no script: chips, cards, facts, callouts.
  - A **component** (in `src/components/`) when it needs behaviour, state, or markup of its own
    that pages shouldn't repeat: a field that refuses, a row that lays itself on the grid.
  - A **control style** (in `src/styles/controls.css`) when it styles a native form control.

## Add a CSS part

1. Add the rules to `src/styles/parts.css`, inside `@layer ma.parts`, with a comment above them
   saying what the part is for and showing its markup.
2. Wrap every selector in `:where()`, so it has no specificity and an app's own CSS always wins.
   Name classes `ma-…`; give states as data attributes (`data-tone`, `data-shape`), not extra
   classes.

   ```css
   /* A divider between groups of a list, with its label: <p class="ma-divider">Earlier today</p> */
   :where(.ma-divider) {
     display: flex; align-items: center; gap: var(--ma-r2); height: var(--ma-lh); margin: 0;
     font: var(--ma-weight-strong) var(--ma-size-micro) / var(--ma-lh) var(--ma-sans); color: var(--ma-fg-2);
   }
   :where(.ma-divider)::after { content: ""; flex: 1; height: 1px; background: var(--ma-rule); }
   ```

3. Use tokens for every value: sizes from the scale (`--ma-r1`…`--ma-r7`), heights, paddings and
   gaps in whole `--ma-h`, colours by role and surface, durations from `--ma-t1`…`--ma-t4`. No
   media queries: if it changes on wide screens, add a placement token to the breakpoint block in
   `src/styles/tokens.css` and read it.

## Add a component

1. Write the class in `src/components/ma-<name>.ts`, extending `LitElement`. Start its styles
   from `base` (`../core/shared.js`). Document it in the class comment, as the other components
   do: what it is, then `@attr`, `@slot`, `@csspart`, `@cssprop` and `@fires`.
2. Register it in `src/elements/ma-<name>.ts`, and add that file to `src/elements/all.ts`:

   ```ts
   import { MaTally } from '../components/ma-tally.js';
   import { define } from '../core/define.js';

   define('ma-tally', MaTally);
   export { MaTally };

   declare global {
     interface HTMLElementTagNameMap {
       'ma-tally': MaTally;
     }
   }
   ```

3. Keep to the rules every component keeps:
   - heights are whole numbers of half-baselines, and edges sit on columns (a component that
     spans the page makes `:host` a subgrid: `grid-column: 1 / -1; display: grid;
     grid-template-columns: subgrid`);
   - the component declares its state (attributes and properties); how it moves comes from the
     shared controllers (`SettleController`, `DwellController`);
   - durations come from tokens only;
   - placement comes from tokens, never from breakpoints of its own.

## Test it

1. Add a test in `test/`: `test/parts.test.ts` for a CSS part, `test/ma-<name>.test.ts` for a
   component. Check its height with `onRhythm()` from `test/rhythm.ts`, in each state, and at
   `--ma-control: 4` if it contains a control:

   ```ts
   import { fixture, html, expect } from '@open-wc/testing';
   import { onRhythm } from './rhythm.js';

   describe('divider', () => {
     it('is one baseline tall', async () => {
       const d = await fixture(html`<p class="ma-divider">Earlier today</p>`);
       expect(Math.round(onRhythm(d).units)).to.equal(2);
       expect(onRhythm(d).ok).to.be.true;
     });
   });
   ```

2. Test what it says as well as how tall it is: a state carries a shape and a word, not only a
   colour; text is in the right voice; it passes `await expect(el).to.be.accessible()`.
3. Run the gates:

   ```sh
   npm run typecheck && npm run build && npm test
   ```

## Show it in the Storybook

Add a story to `storybook/stories/parts.stories.ts` (CSS parts) or
`storybook/stories/components.stories.ts` (components). Show every state, with neutral content (a
CI service's runs, branches, runners), and a one-line comment above the story saying what it shows:

```ts
/** A divider between today's runs and earlier ones, with its label. */
export const Divider = () => frame(html`<p>Run 4813 on feat/lit-tokens</p><p class="ma-divider">Earlier today</p><p>Run 4812 on main</p>`);
```

Then run the Storybook (`cd storybook && npm run storybook`) and look at the story in light and
dark, at phone and desktop widths, with the structure overlay on.

## Describe it in the reference

Add an entry to [the CSS reference](../reference/css.md) for a part or control style, or to
[the components reference](../reference/components.md) for a component: its markup or tag, its
attributes and states, the tokens it reads, and a short example. A new token also goes in
[the tokens reference](../reference/tokens.md).

## Review it

Review the story's screenshots with the ma-design-review skill before you ask anyone to merge:
see [Review a screen](review-a-screen.md). A review of a change to ma also flags anything named or
shaped after one app.

## Check it worked

- `npm run typecheck && npm run build && npm test` passes.
- The story shows every state, on the overlay's baselines, in both themes and at both widths.
- The reference entry exists and its example matches the code.
- The review's verdict is **ship**.
