# Extend a component

Make your own version of one of ma's components: subclass it, change its styles or behaviour, and
register it under your own tag, in the global registry or a scoped one. At the end your element
works in forms and keeps ma's rhythm, and ma's own element is untouched.

`define()` is in the [core reference](../reference/core.md#define); each component's attributes,
parts and tokens are in the [components reference](../reference/components.md).

## Before you start

- Try a token or a `::part()` first. Every component reads tokens for its sizes, colours and
  placement. Two expose parts: `<ma-field>` (`label`, `input`, `message`) and `<ma-button>`
  (`control`). A subclass is for a change those can't make.
- Import the class from `ma/components/…`, not `ma/elements/…`. The `elements` modules register
  the default tag (`ma-button`) as a side effect; the `components` modules export the class and
  register nothing. A component that draws others in its shadow root needs those registered too:
  a subclass of `MaRow` needs `ma/elements/ma-status.js` and `ma/elements/ma-moire.js`, one of
  `MaRail` needs `ma/elements/ma-button.js`.

## Steps

1. **Subclass the component.** Add to its `styles` rather than replacing them, so it keeps ma's
   rhythm and states:

   ```js
   // ci-button.js
   import { css } from 'lit';
   import { MaButton } from 'ma/components/ma-button.js';
   import { define } from 'ma/core/define.js';

   export class CiButton extends MaButton {
     static styles = [...MaButton.styles, css`
       button { text-transform: uppercase; letter-spacing: .08em; }
     `];
   }

   define('ci-button', CiButton);
   ```

   Use tokens in the added styles (`var(--ma-r2)`, `var(--ma-h)`, `var(--ma-t2)`), never fixed
   sizes or durations.

2. **Change behaviour the same way,** by overriding a method or a property default and calling
   `super`:

   ```js
   import { MaField } from 'ma/components/ma-field.js';
   import { define } from 'ma/core/define.js';

   export class BranchField extends MaField {
     constructor() {
       super();
       this.label = 'Branch';
       this.pattern = '[\\w.\\-]+(/[\\w.\\-]+)*';
       this.messageMismatch = 'Use letters, digits, . - _ /';
     }
   }

   define('branch-field', BranchField);
   ```

3. **Register into a scoped registry, if you use one.** Pass it as the third argument:

   ```js
   const registry = new CustomElementRegistry();
   define('ci-button', CiButton, registry);
   ```

   `define()` does nothing when the tag is already taken in that registry, so importing the
   module twice is safe.

4. **Declare the tag for TypeScript,** if your app is in TypeScript:

   ```ts
   declare global {
     interface HTMLElementTagNameMap { 'ci-button': CiButton; }
   }
   ```

5. **Use it** like the original:

   ```html
   <form>
     <branch-field name="branch" required></branch-field>
     <ci-button type="submit">Start run</ci-button>
   </form>
   ```

## Check it worked

1. In the console, `customElements.get('ci-button')` returns your class.
2. The element still takes part in its form: a `type="submit"` button submits it, and a field's
   value is in `new FormData(form)`.
3. Its height is unchanged. In a test, use ma's `onRhythm()` helper (`test/rhythm.ts`) and expect
   the same number of half-baselines as the original (a button is 3, or 4 with
   `--ma-control: 4`):

   ```js
   expect(Math.round(onRhythm(el).units)).to.equal(3);
   ```

4. With `data-ma-structure` on `<html>`, it sits on the same baselines as ma's own element.
