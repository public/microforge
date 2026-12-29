# Components

This page lists every ma component: its tag, class and import paths, and its attributes and
properties, slots, CSS parts, events, the custom properties it reads, and its public methods. For
the tokens themselves see [Tokens](./tokens.md); for the global classes see [CSS](./css.md).

## Importing

ma ships each component twice: as a class, and as an entry point that registers the class under its
default tag.

| Import path | What it does |
| --- | --- |
| `ma/elements/<tag>.js` | Registers the default tag with [`define()`](./core.md#define) and re-exports the class. `ma-row` and `ma-rail` also register the tags their shadow roots draw (see each). |
| `ma/elements/all.js` | Imports every `ma/elements/*` entry point, so every default tag is registered. |
| `ma/components/<tag>.js` | Exports the class only. Nothing is registered. |

```js
import 'ma/elements/ma-button.js';                       // registers <ma-button>
import 'ma/elements/all.js';                             // registers every tag
import { MaButton } from 'ma/components/ma-button.js';   // the class, to subclass or register yourself
```

`define()` skips a tag that is already registered, so importing an entry point twice, or after an
app has registered its own class under the same tag, changes nothing. To subclass a component and
register it under another tag, see [Extend a component](../how-to/extend-a-component.md).

Each `ma/elements/*` entry point also adds its tag to TypeScript's `HTMLElementTagNameMap`.

Components read the global tokens, so a page loads `ma/ma.css` once (see [CSS](./css.md)).

All components are `LitElement` subclasses with a shadow root. In the tables below, "Reflects" means
the property is written back to its attribute.

| Tag | Class | Element entry point | Class module |
| --- | --- | --- | --- |
| `ma-button` | `MaButton` | `ma/elements/ma-button.js` | `ma/components/ma-button.js` |
| `ma-field` | `MaField` | `ma/elements/ma-field.js` | `ma/components/ma-field.js` |
| `ma-status` | `MaStatus` | `ma/elements/ma-status.js` | `ma/components/ma-status.js` |
| `ma-row` | `MaRow` | `ma/elements/ma-row.js` | `ma/components/ma-row.js` |
| `ma-meta` | `MaMeta` | `ma/elements/ma-meta.js` | `ma/components/ma-meta.js` |
| `ma-headline` | `MaHeadline` | `ma/elements/ma-headline.js` | `ma/components/ma-headline.js` |
| `ma-mix` | `MaMix` | `ma/elements/ma-mix.js` | `ma/components/ma-mix.js` |
| `ma-mark` | `MaMark` | `ma/elements/ma-mark.js` | `ma/components/ma-mark.js` |
| `ma-coachmark` | `MaCoachmark` | `ma/elements/ma-coachmark.js` | `ma/components/ma-coachmark.js` |
| `ma-ref`, `ma-note` | `MaRef`, `MaNote` | `ma/elements/ma-ref.js` | `ma/components/ma-ref.js` |
| `ma-moire` | `MaMoire` | `ma/elements/ma-moire.js` | `ma/components/ma-moire.js` |
| `ma-rail` | `MaRail` | `ma/elements/ma-rail.js` | `ma/components/ma-rail.js` |
| `ma-band` | `MaBand` | `ma/elements/ma-band.js` | `ma/components/ma-band.js` |
| `ma-term` | `MaTerm` | `ma/elements/ma-term.js` | `ma/components/ma-term.js` |
| `ma-history` | `MaHistory` | `ma/elements/ma-history.js` | `ma/components/ma-history.js` |
| `ma-tick-rule` | `MaTickRule` | `ma/elements/ma-tick-rule.js` | `ma/components/ma-tick-rule.js` |

## ma-button

Something you can act on: a button whose height is `--ma-control` half-baselines.

- Class: `MaButton`
- Import: `ma/elements/ma-button.js` (registers `ma-button`), `ma/components/ma-button.js` (class)

**Form participation.** `MaButton` is form-associated (`static formAssociated = true`) and renders a
native `<button>` in its shadow root. The shadow root delegates focus. When the host is in a form
and not disabled, a click with `type="submit"` calls `form.requestSubmit()` and one with
`type="reset"` calls `form.reset()`; `type="button"` does nothing to the form. It acts when a native
button would: after every `click` listener, and not at all if one of them, on the `ma-button`, an
ancestor, the form, the `document` or the `window`, has called `preventDefault()`. Stopping
propagation alone doesn't stop it. `click()` from a script and a click on a `<label for>` it count
as they do on a native button. After a label's click, or a `click` event a script dispatches on the
element itself, it acts one task later, not before `dispatchEvent()` or `label.click()` returns. A
submit button with a `name` sends `name=value` with the submission it makes (through
`ElementInternals.setFormValue()`, for that submission only), as a native submit button does. The
submit event's `submitter` is `null`: a custom element cannot be one, so tell submit buttons apart
by name and value. For the same reason a form with `method="dialog"` closes its dialog with an empty
`returnValue`: read the name and value in the `submit` event. Enter in a native field doesn't count it
as a submit button either: see Enter under [ma-field](#ma-field). A disabled `<fieldset>` around it
disables it too (`formDisabledCallback`), without setting its `disabled` attribute.

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `variant` | `variant` | `'quiet' \| undefined` | `undefined` | yes | `quiet`: transparent, with an outline in `--ma-fg`. Unset: filled. |
| `type` | `type` | `'button' \| 'submit' \| 'reset'` | `'button'` | yes | What a click does to the owning form. |
| `name` | `name` | `string \| undefined` | `undefined` | yes | With `type="submit"`, the name of the entry it sends. |
| `value` | `value` | `string \| undefined` | `undefined` | no | With `type="submit"` and a `name`, the entry's value (`''` when unset). |
| `wrap` | `wrap` | `boolean` | `false` | yes | Lets the label wrap, as [`.ma-wrap`](css.md#a-label-that-may-wrap) does on a native button; `--ma-control` is then the least height. |
| `disabled` | `disabled` | `boolean` | `false` | yes | Disables the native button and ignores clicks. Filled or quiet, it is drawn as a disabled button: `--ma-disabled-bg`, a 1.5px `--ma-disabled-edge` outline and a `--ma-disabled-fg` label, with no hover or press. |

### Slots

| Slot | Content |
| --- | --- |
| (default) | The button's label. |

### CSS parts

| Part | Element |
| --- | --- |
| `control` | The native `<button>`. |

### Events

None of its own. The native `<button>` fires `click`, which is composed and reaches the host.

### Custom properties read

| Property | Use |
| --- | --- |
| `--ma-control` | Height, in half-baselines (`--ma-h`). |
| `--ma-act-bg`, `--ma-act-fg`, `--ma-act-hover` | Filled background, text and hover background. |
| `--ma-fg`, `--ma-b` | Quiet variant: text and outline; hover tint. |
| `--ma-disabled-bg`, `--ma-disabled-fg`, `--ma-disabled-edge` | Disabled: fill, label and outline. |

Also reads `--ma-h`, `--ma-r1`, `--ma-r2`, `--ma-r3`, `--ma-r4`, `--ma-sans`, `--ma-t1`, `--ma-t2`,
`--ma-glide` and `--ma-focus`.

### Read-only properties

| Property | Type | Value |
| --- | --- | --- |
| `form` | `HTMLFormElement \| null` | The owning form, from `ElementInternals`. |

### Methods

None beyond `LitElement`.

### Example

```html
<form>
  <ma-button type="submit">Run</ma-button>
  <ma-button variant="quiet" type="reset">Clear</ma-button>
</form>
```

## ma-field

A labelled text input that takes part in its form. It is a label line, the control, and a message
line that is always present, so a message never moves what is below it. A refusal jolts the control
and shows why.

- Class: `MaField`
- Import: `ma/elements/ma-field.js` (registers `ma-field`), `ma/components/ma-field.js` (class)

**Form participation.** `MaField` is form-associated (`static formAssociated = true`) and renders a
native `<input>` inside a `<label>` in its shadow root. The shadow root delegates focus. After every
update it sets the form value to `value` through `ElementInternals.setFormValue()` and copies the
native input's validity to the host with `setValidity()` (the native input is the validation
anchor). The native input receives `type`, `required`, `pattern`, `name` and `disabled`.

When the form validates the field and it is invalid, the host's `invalid` event calls
`refuse()` and cancels the event, so the browser shows no validation bubble beside the field's own
message; if the field is the first invalid control of its form (or has no form) it takes focus, before
`ma-refused` fires, so a listener may move the focus on. The browser still focuses the first invalid
*native* control, after a submit or `form.reportValidity()`: one that follows the field takes focus
from it. The
message is chosen in this order:

1. Value missing: `message-missing`, else "`<label>` is needed" (or "This is needed" with no label).
2. Pattern or type mismatch: `message-mismatch`, else "“`<value>`” is not valid here".
3. Otherwise the native input's `validationMessage`, else "Not accepted".

On form reset (`formResetCallback`) `value` returns to the `value` attribute (`''` without one) and
any refusal is cleared. Typing clears a refusal. A disabled `<fieldset>` around it disables it
(`formDisabledCallback`) without setting its `disabled` attribute; disabled either way, it is not
submitted and not validated.

**Enter.** Enter in the field does what it does in a native input of the same form (the browser's own
implicit submission can't reach into the shadow root, so the field does it):

- The form's first submit button in tree order, a `<button>`, `<input type="submit">` or
  `type="image"`, or `<ma-button type="submit">`, is clicked, so its `name` and `value` are sent. If
  it is disabled, by itself or by a fieldset, nothing happens.
- With no submit button, the form is submitted (`requestSubmit()`, no submitter) only if it has no
  more than one field that blocks implicit submission. Native inputs and `ma-field`s count alike, by
  type (`text`, `search`, `url`, `tel`, `email`, `password`, `number`, `date`, `month`, `week`,
  `time`, `datetime-local`), disabled or not. Enter in a native input doesn't count `ma-field`s, so a
  form that mixes the two should have a native submit button.
- The form validates as for a click on the button, and `novalidate` and `formnovalidate` count.
- To stop it, call `preventDefault()` on `keydown`, on the field, its form or the document. A
  `keypress` listener runs too late. With a submit button, `preventDefault()` on the `click` it gets
  stops it too.
- Nothing happens while an input method is composing, outside a form, or for the types Enter leaves to
  the control (`button`, `submit`, `reset`, `file`, `color`, `image`). A held Enter repeats.

With an `ma-button`, as for any click on it, the submit event's `submitter` is `null`.

The browser doesn't count an `ma-button` as a submit button, so in a form with several native text
fields and only an `ma-button`, Enter in a native field does nothing. Use a native submit button
there: `<button class="ma-btn">`.

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `label` | `label` | `string` | `''` | no | Label text, shown above the control. |
| `name` | `name` | `string \| undefined` | `undefined` | yes | Form field name; also set on the native input. |
| `value` | `value` | `string` | `''` | no | The current value; updated as you type. The attribute is the initial value, which a form reset returns to. |
| `placeholder` | `placeholder` | `string` | `''` | no | Native placeholder. |
| `type` | `type` | `string` | `'text'` | no | Native input type. |
| `required` | `required` | `boolean` | `false` | yes | Native validation: a value is needed. |
| `disabled` | `disabled` | `boolean` | `false` | yes | Not editable, not submitted, not validated; drawn with the `--ma-disabled-*` tokens. |
| `pattern` | `pattern` | `string \| undefined` | `undefined` | no | Native validation pattern. Not set on the input when empty. |
| `messageMissing` | `message-missing` | `string \| undefined` | `undefined` | no | Message for a missing value. |
| `messageMismatch` | `message-mismatch` | `string \| undefined` | `undefined` | no | Message for a pattern or type mismatch. |
| `refused` | `refused` | `boolean` | `false` | yes | Set by `refuse()`, cleared by typing or reset. Colours the control and message. |
| `message` | (none, internal state) | `string` | `''` | no | The message line's text. |

The host also carries `data-jolt` while the jolt animation runs (set by `SettleController.jolt()`);
it is removed on `animationend`.

### Read-only properties

| Property | Type | Value |
| --- | --- | --- |
| `form` | `HTMLFormElement \| null` | The owning form, from `ElementInternals`. |
| `validity` | `ValidityState` | The host's validity, from `ElementInternals`. |
| `willValidate` | `boolean` | Whether form validation checks it (not when disabled). |
| `validationMessage` | `string` | The reason it is invalid, from `ElementInternals`. |

### Slots

None.

### CSS parts

| Part | Element |
| --- | --- |
| `label` | The `<label>` that holds the label text and the input. |
| `input` | The native `<input>`. |
| `message` | The message line (`<p role="status" aria-live="polite">`). |

### Events

| Event | Detail | Bubbles | Composed | When |
| --- | --- | --- | --- | --- |
| `ma-refused` | `{ message: string }` | yes | yes | `refuse()` runs, from form validation or a direct call. |
| `input` | none (`InputEvent`) | yes | yes | The native input's own event, once per change as you type; it is composed, so it reaches the host. |
| `change` | none (`Event`) | yes | no | Re-dispatched from the host when the native input commits a change (its own `change` is not composed). |

### Custom properties read

| Property | Use |
| --- | --- |
| `--ma-control` | Control height, in half-baselines (`--ma-h`). |
| `--ma-a-text` | Control outline and message colour while refused. |
| `--ma-t4`, `--ma-settle` | Jolt duration and curve. |

Also reads `--ma-h`, `--ma-lh`, `--ma-r1`, `--ma-r3`, `--ma-sans`, `--ma-mono`, `--ma-fg`,
`--ma-fg-2`, `--ma-raised`, `--ma-rule`, `--ma-t2`, `--ma-glide` and `--ma-focus`.

### Methods

| Method | Returns | Effect |
| --- | --- | --- |
| `refuse(message: string)` | `void` | Shows `message`, sets `refused`, restarts the jolt and fires `ma-refused`. Use it for refusals from a server too. |
| `checkValidity()` | `boolean` | `ElementInternals.checkValidity()`. |
| `reportValidity()` | `boolean` | `ElementInternals.reportValidity()`: when invalid, refuses with its message and takes focus, with no browser bubble. |

### Example

```html
<form>
  <ma-field name="branch" label="Branch" required pattern="[a-z/]+"
            message-missing="Name a branch to run"></ma-field>
  <ma-button type="submit">Run</ma-button>
</form>
```

## ma-status

The state of something, as a shape; colour repeats it.

- Class: `MaStatus`
- Import: `ma/elements/ma-status.js` (registers `ma-status`), `ma/components/ma-status.js` (class)

The shapes follow ma's vocabulary: a squircle means act on it, a circle settled, a triangle a
problem, an arc still happening.

| State | Shape | Colour | Says |
| --- | --- | --- | --- |
| `needs-you` | Filled squircle (`corner-shape: squircle`; a rounded square where that is not supported) | `--ma-a-text` | Someone has to act on it. |
| `passed` | Filled circle | `--ma-b-text` | Settled, and it worked. |
| `failed` | Triangle | `--ma-a-text` | A problem. |
| `running` | An arc that turns once per `--ma-spin` | `--ma-live-text`, else `--ma-live` | Still happening. |
| `queued` | Empty circle, 1.5px | `--ma-fg-2` | Waiting to run. |
| `skipped` | Empty circle, 1.5px, crossed through | `--ma-fg-2` mixed 72% toward `--ma-bg` (dimmed, still at least 3:1 on the surface) | It never ran. Not a problem, so no problem colour. |

The shape is one em square. Give it its state's word close by (a label, the row's text), as every
state in ma has a word as well as a shape: `queued` and `skipped` are both quiet rings.

After each update the host gets `role="img"` and `aria-label` set to `label`, or, when `label` is
empty, to the state in words (`needs-you` is announced as "needs you").

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `state` | `state` | `MaState`: `'passed' \| 'failed' \| 'running' \| 'queued' \| 'needs-you' \| 'skipped'` | `'queued'` | yes | The state shown. |
| `label` | `label` | `string \| undefined` | `undefined` | no | What assistive technology announces. |

### Slots, parts, events, methods

None.

### Other exports

`ma/components/ma-status.js` also exports the type of the state:

```ts
export type MaState = 'passed' | 'failed' | 'running' | 'queued' | 'needs-you' | 'skipped';
```

### Custom properties read

`--ma-a-text`, `--ma-b-text`, `--ma-bg`, `--ma-fg-2`, `--ma-live`, `--ma-live-text`, `--ma-spin`. The shape is
`1em` square, so it follows the surrounding font size.

### Example

```html
<ma-status state="failed" label="Build failed"></ma-status>
```

## ma-row

One item in a list, laid on the page's own columns. A row is two baselines tall; a conflict adds
one baseline for its reason, and half of one for each further line it wraps onto. A failed row draws a
marker in the gutter to its left.

- Class: `MaRow`
- Import: `ma/elements/ma-row.js` (registers `ma-row`), `ma/components/ma-row.js` (class)

The row's shadow root draws `<ma-status>` and `<ma-moire>`. `ma/elements/ma-row.js` registers both
under their default tags along with `ma-row`; `ma/components/ma-row.js` registers nothing, so an
app that registers the class itself also imports `ma/elements/ma-status.js` and
`ma/elements/ma-moire.js` (or registers its own classes under those tags).

**Layout.** The host spans `grid-column: 1 / -1` with `grid-template-columns: subgrid`, so put rows
in a subgrid container that spans the twelve columns, for example
`<div class="ma-sub" style="grid-column: 2 / -2">` (see [CSS](./css.md#layout)). The status shape
sits in the container's first column; the rule runs from column 2 to the last column, so it ends
under the end of the `end` slot.

**Link.** With `href` set, the host gets `role="link"` and `tabindex="0"`; a click or Enter calls
`location.assign(href)`. Without `href` both attributes are removed. Add `data-ma-door` to the row
to carry its label into the next page's title (see [rooms](./core.md#rooms)).

**Progress.** Progress is always on the rule, never under the name, so a person looks for it in
one place. While `state` is `running` (or whatever the state, with `progress-kind="held"`), the
rule becomes a bar a third of `--ma-h` thick, from the content edge to the end column, and its form says what the item
knows:

| `progress-kind` | `progress` and `total` | On the rule | Word | `aria-valuetext` |
| --- | --- | --- | --- | --- |
| absent | `progress` is a share, 0–100; `total` is ignored. | Fills in `--ma-live-text`. | | none |
| `count` | `progress` of `total` things done. | Fills by `progress / total`. | | `212 of 330` |
| `steps` | `progress` of `total` steps done (whole steps, at most 48). | One segment per step, a gap between them: done steps in `--ma-live-text`, the step under way faintly (40% toward the page), the rest in `--ma-rule`. | | `step 3 of 5`; `5 of 5 steps done` |
| `estimate` | `progress` so far, of `total`, how long it usually takes (any unit, the same for both). | Fills toward the end, which means "usually done here". Past it, the whole rule in `--ma-a-text`. | `overrun`, past it | `9 of a usual 11`; `overrun: 13, usually 11` |
| `held` | `progress` of `total` steps done, then held for a person. | The done steps in `--ma-live-text`, as a running row's; the held step hollow (a 1px `--ma-a-text` edge), the rest in `--ma-rule`. Colour A is only on the held step and the word: the one thing that needs someone. | `held` | `held for a person before step 4 of 5` |

With a kind, `total` defaults to 100 and `progress` is clamped to `0..total` (an estimate's
`progress` may run past it; `aria-valuenow` stops at `total`). The word sits under the `end`
slot, on the `sub` line, in `--ma-a-text`, so the colour always comes with a word and the row
keeps its height. A held item is usually `state="needs-you"`; once a person approves it, set
`progress-kind="steps"` and `state="running"`: the done steps stay as they are and the held
step becomes the step under way. The bar carries
`role="progressbar"`, `aria-valuenow`, `aria-valuemin="0"`, `aria-valuemax` (`total`, or 100) and
`aria-valuetext`. The fill moves by `--ma-productive` (an update is frequent); its colour changes
by `--ma-expressive` (an overrun or an approval is rare). In forced colours the bar is drawn in
`CanvasText` on `GrayText`.

**Drawn by hand.** With `mark`, the fill of a share, a count or an estimate is a hand-drawn stroke
instead, drawn by the app's [ink renderer](./core.md#ink-renderer) (`renderer`, or
`setInkRenderer()` for the page; ma ships none). ma asks it for the finished stroke for the drawn
part of the rule (kind `progress`, with `progress` from 0 to 1): one level stroke as thick as the
bar and as wide as the progress, in `--ma-live-text` (tone `live`; `--ma-a-text`, tone `overrun`,
once an estimate overruns), not lightened, so a stroke in it is at least 3:1 on the page in both
themes. It asks again as the stroke grows or the row resizes, and when the page's theme changes,
and shows the frame as `--mk-ink` on the progress part (its pixels as a PNG `data:` URL, or its
SVG as an SVG `data:` URL); while the stroke grows it is asked again
once, when it comes to rest. With no renderer, or one that fails, the fill is the ordinary bar:
progress is information, not decoration. The progress bar's role and values are the same either
way. It is an organic moment: give it to one row at a time, the one a person is waiting on. Steps and held
keep their segments.

**Conflict.** With `conflict` set, the row shows a line "conflict: `<conflict>`" above its rule,
inside the row it belongs to, in `--ma-row-wide`: the word "conflict" in `--ma-a-text`, the reason
in `--ma-fg`. It is small text, so its lines are half a baseline each, with half a baseline under
it: a one-line reason adds a baseline, and a long reason on a narrow screen makes the row taller by
half a baseline a line rather than run into the next one. Beside the row it draws an [`ma-moire`](#ma-moire)
(with `moire-pattern` as its `pattern`), in a strip from the middle of the gutter to its right out
to the page's edge (half of `--ma-g` plus `--ma-m`, which `.ma-grid` sets; outside one, half of
`--ma-r4`), clear of its text. Every conflicting row in one list draws one field, spanning them,
with its ends cut, so two conflicting rows show one field beside both. `moire` says where it goes:

| `moire` | The moiré |
| --- | --- |
| absent or `beside` | Beside the row, as above (the default). |
| `off` | None. The reason line still shows. |

There is no moiré over the row: under its text it took secondary text under 4.5:1 on dark.

When `conflict` clears, the reason and the moiré are kept, the moiré with `leaving` set, until it
has faded out, so the row closes up once, after nothing else is moving; a conflict that comes back before then takes it back. When `conflict` or `moire`
changes, every row with `conflict` in the same parent (any `MaRow`, under whatever tag it is
registered) calls `place()` on its moiré on the next frame.

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `state` | `state` | `MaState` (see [ma-status](#ma-status)) | `'queued'` | yes | Passed to the row's `ma-status`; `running` shows progress, `failed` the gutter marker, `skipped` dims the name to `--ma-fg-2`. |
| `progressKind` | `progress-kind` | `MaProgressKind \| undefined`: `'count' \| 'steps' \| 'estimate' \| 'held'` | `undefined` | yes | The form progress takes (see Progress above). |
| `progress` | `progress` | `number` | `0` | no | How far it has got: 0–100 with no kind, else in the kind's unit, of `total`. Clamped as above. |
| `total` | `total` | `number \| undefined` | `undefined` (100) | no | With a kind: the things to do, the steps, or the usual duration. |
| `mark` | `mark` | `boolean \| undefined` | `undefined` | yes | Draw the rule's fill by hand (see Drawn by hand above). |
| `renderer` | (none) | `MaInkRenderer \| null \| undefined` | `undefined` | no | Draws the `mark` stroke (see [ink-renderer](./core.md#ink-renderer)). Unset: the page's renderer, if any. `null`: none. |
| `conflict` | `conflict` | `string \| undefined` | `undefined` | yes | Why this item clashes with another; shows the reason and the moiré. |
| `moire` | `moire` | `'beside' \| 'off' \| undefined` | `undefined` (beside) | yes | Where the conflict's moiré goes (see Conflict above). |
| `moirePattern` | `moire-pattern` | `MaMoirePattern \| undefined` (see [ma-moire](#ma-moire)) | `undefined` (dots) | yes | The moiré's screens. |
| `href` | `href` | `string \| undefined` | `undefined` | yes | Makes the row a link. |

### Slots

| Slot | Content | Placement |
| --- | --- | --- |
| (default) | The name. | `--ma-row-main`, first line; truncated with an ellipsis. |
| `id` | A short identifier. | `--ma-row-id`, first line; whole (see Long values below). |
| `sub` | A second line under the name. | `--ma-row-main`, second line; truncated with an ellipsis, except on a failed row. |
| `end` | A value at the end of the row (a duration, a time). | `--ma-row-end`, first line, aligned to the end; whole. |

**Long values.** An id and an end are exact values, so they are never cut: each may reach three
quarters of the way into the gap beside its column, and a longer one breaks (anywhere, if it has
no space) onto further lines, the row growing by a baseline a line. Keep them short: a short hash
or number, a short time (`3 min`, not `3 minutes ago`). On one line, with ma's sizes and a system
mono face, in a row across the content columns:

| Window | `id` | `end` |
| --- | --- | --- |
| 320px | 5 characters | 10 |
| 360px | 6 (barely) | 9 |
| 390px | 6 | 10 |

Under 22.5rem the end takes a column from the name (`--ma-row-main: 4 / 9`, `--ma-row-end:
9 / 13`). An app whose values are longer sets the `--ma-row-*` tokens itself: `--ma-row-main` and
`--ma-row-end` together, since the two meet.

**A failure's reason.** On a `failed` row the `sub` line wraps instead, half a baseline a line, so
it is read in full: to the row's end, or to the word `held` where the row shows one.

### CSS parts

Style them from outside with `ma-row::part(<name>)`. The columns clip their text (`overflow`), so a
part that should reach out of its column needs `overflow: visible` (`end` doesn't clip). A font set
on `::part(id)` or `::part(end)` doesn't reach their text, which is in the machine voice
(`--ma-mono`, `--ma-size-small`); style the slotted element for that.

What you put there keeps its own box: a chip, a count, an id, a link, a small button, a `span` of
your own. A row it fits stays its usual height, and a `div` or `p` is laid out inline. The text
takes a half-baseline line height (the row's own lines stay a baseline), so a component or element
of yours in `id` or `end`, nested or not, sets a `line-height` (or a height) where its box has to be
taller than half a baseline. A whole baseline of its own (ma's usual `font` shorthand) is fine where
the browser has `calc-size()`; without it, such a span or a chip makes the row up to 2px taller. A
value too long for such a box wraps on half baselines and the row grows with it, the name level with
its last line in an `inline-block`. What can't wrap (a chip, a button) is cut at the edge of `id`,
which is narrow on a phone: put it in `end`.

A button there (with `parts.css`) takes the first line and hangs the rest under it, so the row stays
its height. Where the row writes under its end (a failed row's reason, a conflict's, `held` or
`overrun`: also any `estimate`), a button in `end` takes two baselines of its own instead, and the
row grows by one.

| Part | Element |
| --- | --- |
| `state` | The row's `ma-status`. |
| `id`, `name`, `sub`, `end` | The columns holding the `id`, default, `sub` and `end` slots. |
| `rule` | The 1px line under the row. |
| `progress` | The progress on the rule: the bar, the steps' row of segments, or with `mark` the stroke. |
| `progress-fill` | The bar's filled part (a share, a count or an estimate, without `mark`). |
| `progress-step` | Each step's segment (`steps`, `held`), with `data-s` set to `done`, `now` or `todo`. |
| `progress-word` | The word under the end: `overrun` or `held`. |
| `conflict` | The "conflict: …" line. |
| `conflict-word` | The word "conflict" in it. |
| `moire` | The `ma-moire`, when it is drawn. |

The failure marker is the host's `::before`; style it as `ma-row[state="failed"]::before`.


### Events

None of its own.

### Custom properties read

| Property | Use |
| --- | --- |
| `--ma-row-id` | Columns of the `id` slot. |
| `--ma-row-main` | Columns of the name and the `sub` slot. |
| `--ma-row-end` | Columns of the `end` slot and the progress word. |
| `--ma-row-wide` | Columns of the conflict line. |
| `--ma-m` | Part of the moiré's strip (with half of `--ma-g`). `.ma-grid` sets it; elsewhere it is `0px`. |
| `--ma-g` | Offset of the failure marker into the gutter, and half of it part of the moiré's strip. `.ma-grid` sets it from `--ma-gutter` for everything inside it; outside a `.ma-grid` it falls back to `--ma-r4`. |
| `--ma-live-text` | Progress colour; the hand-drawn stroke reads it when it paints. |
| `--ma-a-text` | An overrun estimate, a held item's held step, and the word. |
| `--ma-productive`, `--ma-productive-spatial` | How the fill moves. |
| `--ma-expressive`, `--ma-expressive-effects` | How the fill's colour changes (an overrun, an approval). |
| `--ma-r1` | Half of it is the gap between steps. |

Also reads `--ma-h`, `--ma-lh`, `--ma-sans`, `--ma-mono`, `--ma-fg`, `--ma-fg-2`, `--ma-a-text`,
`--ma-raised`, `--ma-rule`, `--ma-t2` and `--ma-glide`. The defaults of the placement tokens are
listed in [Tokens](./tokens.md).

### Methods

None beyond `LitElement`.

### Example

```html
<div class="ma-sub" style="grid-column: 2 / -2">
  <ma-row state="passed" href="run.html?id=7" data-ma-door>
    <span slot="id">#7</span><span data-ma-door-label>feat/tokens</span>
    <span slot="sub">a1b2c3d</span><span slot="end">4 min</span>
  </ma-row>
  <ma-row state="running" progress-kind="steps" progress="2" total="5">deploy → eu-west</ma-row>
  <ma-row state="running" progress-kind="estimate" progress="13" total="11">e2e (chrome)</ma-row>
  <ma-row state="needs-you" progress-kind="held" progress="3" total="5">main → production</ma-row>
  <ma-row state="running" progress-kind="count" progress="34" total="120" mark>fix/retry</ma-row>
  <ma-row state="running" conflict="#4812 is also deploying to eu-west" moire-pattern="lines">feat/tokens</ma-row>
</div>
```

## ma-meta

A band of dense facts in the mono voice, exactly two baselines tall (half a baseline of space, one
line, half a baseline of space), ruled above and below. It goes before an open headline.

- Class: `MaMeta`
- Import: `ma/elements/ma-meta.js` (registers `ma-meta`), `ma/components/ma-meta.js` (class)

### Attributes and properties

None.

### Slots

| Slot | Content |
| --- | --- |
| (default) | The facts, each in its own element. They wrap, with `--ma-r3` between them. |

### Parts, events, methods

None.

### Custom properties read

`--ma-h`, `--ma-lh`, `--ma-r3`, `--ma-mono`, `--ma-fg-2`, `--ma-rule`.

### Example

```html
<ma-meta><span>notes/014</span><span>6 min</span></ma-meta>
```

## ma-headline

A display heading on whole baselines.

- Class: `MaHeadline`
- Import: `ma/elements/ma-headline.js` (registers `ma-headline`), `ma/components/ma-headline.js` (class)

After each update the host gets `role="heading"`, `aria-level` set to `level`, a `data-ma-break`
attribute matching `break`, and an inline `--grain` property (a noise image when `organic` is set,
else `none`).

`break` and `organic` are each meant for one heading per page; see
[Voices and colour](../explanation/voices-and-colour.md) and [Foundation](../explanation/foundation.md).

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `level` | `level` | `number` | `1` | no | Heading level for assistive technology (`aria-level`). |
| `size` | `size` | `'1' \| '2'` | `'1'` | yes | Which display size and line count to use. |
| `break` | `break` | `boolean` | `false` | yes | As a child of `.ma-grid`, place the heading at `--ma-break-column` (the rule is in `layout.css`: a page's grid rule beats a component's own `:host` styles). |
| `organic` | `organic` | `boolean` | `false` | yes | Draw a band of noise texture behind the heading, fading out above and below, blended by `--ma-mark-blend` (multiplied into a light page, laid over a dark one). |

### Slots

| Slot | Content |
| --- | --- |
| (default) | The heading text; may hold `ma-mix` and `ma-mark`. |

### Parts, events, methods

None.

### Custom properties read

| Property | Use |
| --- | --- |
| `--ma-display-weight` | Weight of the headline. |
| `--ma-display-1-size`, `--ma-display-1-lines` | Font size and height in baselines for `size="1"`. |
| `--ma-display-2-size`, `--ma-display-2-lines` | Font size and height in baselines for `size="2"`. |
| `--ma-display-1-spacing`, `--ma-display-2-spacing` | Letter spacing for each size. |
| `--ma-break-column` | `grid-column` with `break` set, as a child of `.ma-grid`. |
| `--ma-mark-blend` | The `organic` band's blend mode (default `multiply`). |

Also reads `--ma-lh` and `--ma-serif`. The defaults of these tokens, and their wide-screen values,
are listed in [Tokens](./tokens.md).

### Example

```html
<ma-headline break organic>
  <ma-mix organic>Build less. <ma-mark>Ship it.</ma-mark></ma-mix>
</ma-headline>
```

## ma-mix

Display type drawn as two colour layers, in `--ma-a` and `--ma-b`, that multiply where they overlap.
Settled, the layers coincide; unsettled, they sit apart. It is meant for display sizes (1.618rem and
up). Where `--ma-mix-layers` is `none` (dark surfaces, by default) it shows plain text.

- Class: `MaMix`
- Import: `ma/elements/ma-mix.js` (registers `ma-mix`), `ma/components/ma-mix.js` (class)

The slotted content stays in place (coloured `--ma-mix-src`) and each layer is a copy of it, marked
`aria-hidden="true"`. A `MutationObserver` re-copies the content when the children or text change.
In the copies, every `MaMark` (under whatever tag) gets `bare` and every `id` is removed.

The distance between the layers is `--ma-off`: `0px` by default, `3px` with `unsettled`. `unsettled`
moves through a [`SettleController`](./core.md#settlecontroller), which sets `--ma-off` (and
`data-unsettled`) inline on the host, so the attribute wins over an inline value left by an earlier
settle. The layers move with `--ma-t3` and `--ma-settle`.

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `unsettled` | `unsettled` | `boolean` | `false` | yes | Set the layers apart. |
| `organic` | `organic` | `boolean` | `false` | yes | Mask each layer with uneven coverage (a different noise seed each). |

### Slots

| Slot | Content |
| --- | --- |
| (default) | The text, with any inline markup (`em`, `ma-mark`). |

### Parts, events, methods

None.

### Custom properties read

| Property | Use |
| --- | --- |
| `--ma-off` | Distance between the layers. |
| `--ma-a`, `--ma-b` | Layer colours. |
| `--ma-mix-layers` | `display` of the layers (`block` or `none`). |
| `--ma-mix-src` | Colour of the source text (`transparent` when the layers show). |
| `--ma-t3`, `--ma-settle` | Duration and curve of the layers' movement. |

### Example

```html
<ma-mix unsettled>Draft</ma-mix>
```

## ma-mark

A hand-drawn highlighter band behind text, in colour A lightened toward white. ma draws no ink:
the band is drawn by the app's [ink renderer](./core.md#ink-renderer) (`renderer`, or
`setInkRenderer()` for the page; ma ships none). With no renderer, or one that fails, there is no
band and the text is all there is.

- Class: `MaMark`
- Import: `ma/elements/ma-mark.js` (registers `ma-mark`), `ma/components/ma-mark.js` (class)

On connect it calls `paint()` on the next animation frame. `paint()` reads `--ma-a` (falling back
to `#ff48b0`), `--ma-bg` (falling back to `#ffffff`), `--ma-mark-opacity` (falling back to `1`) and
`seed`, and asks the renderer for the finished band (kind `band`, tone `highlight`): one level
stroke per line box the text takes, at the band's place in the line (38% of its height, at 81%).
The colour it gives is colour A lightened toward white and mixed toward the surface by
`--ma-mark-opacity` (`bandColour(a, opacity, surface, .34)`), rather than made see-through, so text
over it stays 4.5:1: on dark (`--ma-mark-opacity: .38`) the band is faint enough for light text to
read over it; on light it is at full strength. In forced colours the renderer is given the system
text colour and `forcedColors: true`. A renderer that wants the ends to slant with italic text
reads the element's computed font style.

The band's frame is set as `--ink` on the host (its pixels as a PNG `data:` URL, or a renderer's SVG
as an SVG `data:` URL) and laid behind the text across its lines as if
they were one (`box-decoration-break: slice`), so each line shows its own stroke; a wrapped mark
has its padding at its two ends only. It asks again when its parent's width changes (a rewrap) and
when the theme changes.

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `seed` | `seed` | `number` | `0` | yes | A whole number that gives this mark its own stroke (its centreline and the renderer's `seed`); the same seed, the same stroke. Changing it asks again. |
| `renderer` | (none) | `MaInkRenderer \| null \| undefined` | `undefined` | no | Draws the band (see [ink-renderer](./core.md#ink-renderer)). Unset: the page's renderer, if any. `null`: none. |
| `bare` | `bare` | `boolean` | `false` | yes | Same box, never drawn: a bare mark is never sent to a renderer, and setting it drops a band already drawn. `ma-mix` sets it on its copies. |

### Slots

| Slot | Content |
| --- | --- |
| (default) | The marked text. |

### Parts, events

None.

### Custom properties read

| Property | Use |
| --- | --- |
| `--ma-a` | The band's colour, read by `paint()`. |
| `--ma-mark-opacity` | The band's strength, read by `paint()`: how far the colour stays from the surface. |
| `--ma-bg` | The surface the colour is mixed toward, read by `paint()` and given to the renderer. On another surface, set `--ma-bg` there. |
| `--ma-mark-blend` | Blend mode of the band; falls back to `multiply`. |
| `--ma-t4` | Read to tell the renderer whether motion is reduced. |

### Methods

| Method | Returns | Effect |
| --- | --- | --- |
| `paint()` | `void` | Asks the renderer again from the current `--ma-a`, `--ma-bg`, `--ma-mark-opacity`, theme and `seed`. Every connected mark calls it when the system's colour scheme changes or when `class`, `data-ma-pair` or `style` changes on `<html>`, and when the page's renderer changes. Call it yourself after a theme class or colour pair changes on part of the page. |

### Other exports

`ma/components/ma-mark.js` also exports:

```ts
export function bandColour(hex: string, opacity: number, surface: string, tint: number): string;
export function hexOf(colour: string, fallback: string): string;
export interface Paintable { paint(): void }
export function watchTheme(p: Paintable): void;
export function unwatchTheme(p: Paintable): void;
```

`bandColour()` lightens a `#rrggbb` colour toward white by `tint` (0 to 1), then mixes it toward
`surface` by `1 - opacity`: the band's colour with `tint` `.34`. `hexOf()` turns any CSS colour
into `#rrggbb` through a canvas, or returns `fallback`. `watchTheme(p)` calls `p.paint()` whenever
the page's theme changes (the system's colour scheme, or `class`, `data-ma-pair` or `style` on
`<html>`), until `unwatchTheme(p)`; every mark, every `ma-coachmark` and every `ma-row` with `mark`
uses it.

### Example

```html
<p>We <em><ma-mark>build less</ma-mark></em>.</p>
```

## ma-ref and ma-note

A reference in the text and its side note. Pointing at either, or focusing either (or something in
the note), gives both
the same background tint.

- Classes: `MaRef`, `MaNote`
- Import: `ma/elements/ma-ref.js` (registers `ma-ref` and `ma-note`), `ma/components/ma-ref.js`
  (both classes)

`MaRef` renders `<a href="#<for>" aria-describedby="<for>">` (with no `for`, neither attribute). On
pointer enter or focus it sets the `lit` attribute on itself and on the element with id `for` in the
same root; on pointer leave or blur it removes it. `MaNote` sets `role="note"` and, on pointer enter
and leave and on focus moving in and out of it, toggles `lit` on itself and on every `MaRef` (under
whatever tag) with `for="<its id>"` in the same root. Notes are placed beside their
paragraph on the subgrid by the page.

### ma-ref attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `for` | `for` | `string \| undefined` | `undefined` | yes | The id of the note. |
| (none) | `lit` | boolean attribute | absent | n/a | Set while the pair is pointed at or focused. |

### ma-note attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `n` | `n` | `string \| undefined` | `undefined` | no | The number shown in bold before the note. |
| (none) | `id` | string | none | n/a | Matched by `ma-ref[for]`. |
| (none) | `lit` | boolean attribute | absent | n/a | Set while the pair is pointed at or focused. |

### Slots

| Element | Slot | Content |
| --- | --- | --- |
| `ma-ref` | (default) | The reference mark, for example `1`. |
| `ma-note` | (default) | The note text. |

### Parts, events, methods

None.

### Custom properties read

`ma-ref`: `--ma-b`, `--ma-b-text`, `--ma-fg`, `--ma-focus`, `--ma-sans`, `--ma-t2`, `--ma-glide`.
`ma-note`: `--ma-b`, `--ma-b-text`, `--ma-fg`, `--ma-fg-2`, `--ma-lh`, `--ma-r2`, `--ma-r3`,
`--ma-sans`, `--ma-t2`, `--ma-glide`.

### Example

```html
<p>Rows lay themselves on the subgrid.<ma-ref for="n1">1</ma-ref></p>
<ma-note id="n1" n="1">Any container with class ma-sub.</ma-note>
```

## ma-coachmark

A mark drawn by hand on something a person did or must check: a tick, a loop, a strike or an
underline, fitted to what it marks. Each mark is one to five pen strokes from ma's stroke engine
([`ma/core/hand.js`](./core.md#hand)), in one person's hand (`person`) and varied by the item
(`seed`), so a record always shows the same mark, one person's marks share a hand, and no two
records match. It is drawn once, on an event, at the pen's own speed, and then stays still.

- Class: `MaCoachmark`
- Import: `ma/elements/ma-coachmark.js` (registers `ma-coachmark`), `ma/components/ma-coachmark.js` (class)

It is a separate element from [`ma-mark`](#ma-mark), the highlighter band behind text: that one is
an inline band behind text, this one is an overlay fitted to another box, with a reveal. ma draws
the ink of neither: both, and `ma-row`'s hand-drawn progress, are drawn by the app's
[ink renderer](./core.md#ink-renderer). ma ships none, so with no renderer installed the marks
show nothing and the words carry the meaning, as they always do.

**The words carry the meaning.** The mark's `<canvas>` (or a renderer's `<svg>`) is `aria-hidden` and takes no pointer, so the
meaning must be in text beside it ("approved by sam at 13:20", "revoked", "check before you
allow", "new · first failure"). Wrapped content stays readable and reachable: only the mark is
hidden, and the host still takes clicks on what it wraps.

**Where it goes.**

| Shape | What it fits | Placement |
| --- | --- | --- |
| `loop` | The whole value: the text's extent, all its lines, plus padding. Never crosses it. | Wrap the value: `<ma-coachmark shape="loop">users.legacy_email</ma-coachmark>`. Leave a half-baseline above and below (the facts list's `padding-block: var(--ma-h)` does). |
| `strike` | Each line of the text, through its middle, a little past both ends; the text stays readable. One stroke per line, up to five lines. | Wrap the text. |
| `under` | The target's box: the whole width, along its bottom edge, a little past both ends. | Wrap the text, or put it empty beside what it underlines and name it with `for`. In a row, underline the words that say why, not the whole row: `<ma-row>…<span slot="sub" id="t4-why">new · first failure</span><ma-coachmark shape="under" for="t4-why"></ma-coachmark></ma-row>` (it sits over the row, so the sub cell's clipping does not cut its ends; where the cell truncates the words, the line stops with them). |
| `tick` | A square as tall as the target, less three-eighths of `--ma-h` above and below. | In the line, where it is put: it makes room for itself (the tick's width, about 1.15 times its height) and takes no content. In a row, `<ma-coachmark slot="end" shape="tick">`: as tall as the row. Give the end column room for it. |

The target, in order: the `target` property (an element, or a box relative to the coachmark's own
top-left corner); the element whose id is `for`; the coachmark itself when it wraps content; else
its parent element. An empty `loop`, `strike` or `under` takes no room: it is absolutely
positioned, so it sits over the nearest positioned ancestor (an `<ma-row>` is one) and is not
clipped by a row's name or sub cell. Its geometry is measured from its own box and the target's,
so it may be anywhere in the same positioned container as its target.

**A target cut off at a side.** Where a box between the target and the mark cuts it off
(`overflow: hidden` or `clip`, as a row's truncated name or sub line does), a `loop`, `strike` or
`under` fits only the part that shows: its ends and overshoot still reach past that part. A target
wholly cut off gets no mark (`draw()` still resolves and `ma-drawn` still fires); it appears when the
target shows again. A box that scrolls doesn't trim a mark, and nor does any box around it: it is
fitted to the whole target, so it doesn't shrink or jump with the scrolling. Only a `tick` ignores cutting: it stands where it is put.

**Drawn once, on an event.** On connect the mark appears finished, with no reveal (a page that
loads shows what was already done). It is revealed when its event happens: when `draw()` is called,
or when `shape`, `seed`, `person` or `path` changes after the first fit. An app that adds a mark
for an event that has just happened calls `draw()` right after inserting it, and the reveal starts
from nothing. The reveal follows the model's own clock, asking the renderer for the pen's path up to each
frame's time, so a stroke starts fast, a tick pauses at its vertex and each stroke tails off;
one second of the model's time lasts `--ma-t4`. Under reduced motion `tokens.css` collapses
`--ma-t4`, and the finished mark shows at once. When the reveal ends the mark is still and
`ma-drawn` fires. A resize, a font load or a change of `target`, `for` or `tone` refits the still
mark to the new geometry and never draws it again.

**Through the renderer.** ma fits the mark, keeps the clock and fires `ma-drawn`, and asks the
app's [ink renderer](./core.md#ink-renderer) (the `renderer` property, or `setInkRenderer()` for the
page) for a frame at each step of the reveal and for the finished mark (kind `stroke`, with the
`shape`); under reduced motion, only for the finished one. Pixels are shown in a `<canvas>` over the
mark's frame; a renderer that answers with SVG has its `<svg>` shown in the canvas's place, the same
box, with the canvas hidden. With no renderer, or one that fails, the mark shows nothing; the clock still runs.

**How often: one per page, plus the event happening now.** At rest a page shows at most one
hand-drawn mark, at the thing that matters most. Besides it, an event that happens while someone is
watching (an approval, a check that passes) may be drawn by hand as it happens; earlier events of
the same kind, in a list or on the next visit, are their plain shape (`<ma-status>`). So in a list of
approvals only the one approved just now gets a drawn tick, and a list never fills with drawn marks.
See [the one organic moment](../explanation/voices-and-colour.md#the-one-organic-moment).

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `shape` | `shape` | `'tick' \| 'loop' \| 'strike' \| 'under'` | `'tick'` | yes | Which mark. |
| `person` | `person` | `string` | `''` | yes | Whose hand: any id. The same id always gives the same way of moving (speed, sharpness, overlap, curvature, slant, overshoot, pressure). |
| `seed` | `seed` | `string` | `''` | yes | The item's id: the same id, the same mark. Give each item its own. |
| `tone` | `tone` | `'person' \| 'check' \| undefined` | `undefined` | yes | `person`: colour B, a person did this. `check`: colour A, check this. Unset: `person` for `tick` and `strike`, `check` for `loop` and `under`. |
| `for` | `for` | `string \| undefined` | `undefined` | yes | The id of the element to mark (looked up in the coachmark's root), when it does not wrap its content. |
| `target` | (none) | `Element \| Box \| null` | `null` | no | The element to mark, or a box `{ x, y, width, height }` in CSS pixels relative to the coachmark's top-left corner. Overrides `for`. |
| `renderer` | (none) | `MaInkRenderer \| null \| undefined` | `undefined` | no | Draws the ink (see [ink-renderer](./core.md#ink-renderer)). Unset: the page's renderer, if any. `null`: none. A change draws the still mark again. |
| `path` | (none) | `PathPoint[] \| null` | `null` | no | A path from elsewhere (a learned model's, a recorded gesture's) drawn in place of the model: `[x, y, t?, p?]` with `x` and `y` as shares of the fitted box, `t` in seconds (default 120 points a second) and `p` an optional pressure from 0 to 1. |

### Slots

| Slot | Content |
| --- | --- |
| (default) | What a `loop`, `strike` or `under` marks. A `tick` renders no slot. |

### Parts

| Part | Element |
| --- | --- |
| `ink` | The `<canvas>` the renderer's pixels are shown in, over the mark's frame, or the renderer's `<svg>` in its place when it answers with SVG; hidden while there are none. `aria-hidden`. |

### Events

| Event | Detail | When |
| --- | --- | --- |
| `ma-drawn` | none | A reveal has finished and the mark is still. Bubbles and is composed. Not fired for the still mark drawn on connect or on a refit. |

### Custom properties read

| Property | Use |
| --- | --- |
| `--ma-b-text` | The colour given to the renderer for `tone="person"`. |
| `--ma-a-text` | The colour given to the renderer for `tone="check"`. |
| `--ma-h` | The half-baseline: the mark's padding, gaps and weight scale with it (the widest line is about a quarter of it; never under 1.5px). |
| `--ma-t4` | The pen's clock: one second of the model's time. Reduced motion makes it instant. |

In forced-colours mode the renderer is given `CanvasText`, whatever the tone, and `forcedColors: true`.

### Methods

| Method | Returns | Effect |
| --- | --- | --- |
| `draw()` | `Promise<void>` | Reveals the mark now, from nothing, at the pen's speed; resolves when it is still (at once under reduced motion). Calling it again restarts the reveal. |

### Example

```html
<dl class="ma-facts">
  <dt>Migration</dt>
  <dd style="padding-block: var(--ma-h)">
    <ma-coachmark shape="loop" seed="r-5521">drops users.legacy_email</ma-coachmark>
    check before you allow
  </dd>
</dl>
<div class="ma-sub" style="grid-column: 2 / -2">
  <ma-row state="passed"><span slot="id">#417</span>web · main
    <span slot="sub">approved by sam at 13:20 → production</span>
    <ma-coachmark slot="end" shape="tick" person="sam" seed="dep-417"></ma-coachmark></ma-row>
</div>
<p>Token <ma-coachmark shape="strike" person="kim" seed="tok-rt-7f3a">tok-rt-7f3a</ma-coachmark> revoked by kim</p>
```

```js
// when sam approves #419: the row says so in words, and the tick is drawn once
const tick = Object.assign(document.createElement('ma-coachmark'), { shape: 'tick', person: 'sam', seed: 'dep-419' });
tick.slot = 'end';
row.append(tick);
tick.draw();
```

## ma-moire

Two things in conflict, as interference between two fine screens, one in `--ma-live` and one in
`--ma-a-light`. `ma-row` uses it to show a conflict.

- Class: `MaMoire`
- Import: `ma/elements/ma-moire.js` (registers `ma-moire`), `ma/components/ma-moire.js` (class)

The host is `position: absolute; inset: 0`, so it fills its nearest positioned ancestor, and is
`pointer-events: none`. On connect it sets `aria-hidden="true"`: the meaning is in the text beside
it (`ma-row`'s reason line). In forced colours it is not drawn.

**One field.** Geometry is in a container's coordinates: for an element in a shadow root, the
shadow host's parent (for `ma-row`, the list); otherwise its `offsetParent`, else its parent.
Every `ma-moire` under one container draws one field, spanning all of their boxes, with its top
and bottom ends cut on a slant (`--ma-h`; the top rises and the bottom falls toward the right):
open beside each instance, closed between them. A `ResizeObserver` on the container calls
`place()`, and so does an instance joining or leaving.

**Forms once, then holds.** When the first instance in a field connects, the second screen turns
from on top of the first to its place (dots, lines) or shifts (rings), over `--ma-expressive` with
`--ma-expressive-spatial`, redrawn every frame while it moves; then the field is still and nothing
runs. Each instance fades in over `--ma-expressive` with `--ma-expressive-effects`. Under reduced
motion `--ma-expressive` is `1ms`, so it is formed at once. Moving an instance in the page, or
calling `place()`, does not form it again.

**Safe form.** The values are in the exported `MOIRE`, in CSS px (about 1/40 of a degree at 60 cm):

| | Value | At 60 cm |
| --- | --- | --- |
| `pitch`, the screens' period | `4` | about 9.9 cycles per degree |
| `fringe`, the interference's period | `64` | about 0.62 cycles per degree |
| `contrast`, the screens' peak where they coincide, against `--ma-bg` | `1.8` | |

Both periods stay out of the 1.5–7 cycles per degree that make patterns uncomfortable. Dots and
lines turn by `2·asin(pitch / (2·fringe))`, about 3.6°; rings' second centre moves down by
`pitch·R / fringe`, with the centre `R` (three times the field's larger side) to the field's left.
The field is drawn on a canvas per device pixel, from a profile cut at as many harmonics as the
pixels hold, and the two screens add rather than multiply, so there is no detail finer than the
device can show: a turned screen does not beat against the pixel grid at 1x, as a crisp 3px dot
screen turned 4° does (about 2.8 cycles per degree). The tests measure it at 1x and 2x.

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `pattern` | `pattern` | `MaMoirePattern \| undefined`: `'dots' \| 'lines' \| 'rings'` | `undefined` (dots) | yes | The screens: dot screens, lines at `--ma-moire-angle`, or rings about a centre far to the field's left. |
| `leaving` | `leaving` | `boolean \| undefined` | `undefined` | yes | The conflict has ended: fade out over `--ma-expressive`, then fire `ma-moire-gone`. Cleared before then, it fades back in. |
| `geometry` | | read-only | `null` until placed | | Where it sits: its box (`x`, `y`, `w`, `h`) and the field's (`fx`, `fy`, `fw`, `fh`) in the container's coordinates, the cut's drop (`cut`), the turn's centre (`centre`) and how far the turn has got (`k`, 0 to 1). |
| `formed` | | `Promise<void>`, read-only | | | Resolves once its field has formed. |

### Slots, parts

None.

### Events

| Event | When |
| --- | --- |
| `ma-moire-gone` | The fade after `leaving` has finished. Not composed and does not bubble: it is for the element that holds it (`ma-row` removes it then). |

### Custom properties read

| Property | Use | Default |
| --- | --- | --- |
| `--ma-moire-angle` | Direction of the lines pattern, in degrees; `0` is horizontal, not unset. | `60` |
| `--ma-live`, `--ma-a-light` | The two screens' colours. | none |
| `--ma-bg` | The page under it: the screens' strength is set against it. | none |
| `--ma-h` | How far the cut ends slant. | |
| `--ma-expressive`, `--ma-expressive-spatial`, `--ma-expressive-effects` | The turn and the fades. | |

### Methods

| Method | Returns | Effect |
| --- | --- | --- |
| `place()` | `void` | Recomputes where it sits in its field, then draws. Call it after the container's contents move. |
| `draw()` | `void` | Draws its slice of the field as it is now. |

### Other exports

```ts
export type MaMoirePattern = 'dots' | 'lines' | 'rings';
export const MOIRE: { readonly pitch: 4; readonly fringe: 64; readonly contrast: 1.8 };
```

### Example

```html
<div style="position: relative; height: 3rem">
  <ma-moire pattern="lines"></ma-moire>
</div>
```

## ma-rail

Long scrollable content (a log, a long list) with a rail beside it: one line the length of the
content, from "line 1" to "line N", in place of the scrollbar. Problems are marked right of the
line, reads left of it, and the current view is the thick part of the line (in `--ma-fg-2`), on a
faint band across the rail, so it is not mistaken for a read. Point at a mark to name
it; click it to jump there.

- Class: `MaRail`
- Import: `ma/elements/ma-rail.js` (registers `ma-rail`), `ma/components/ma-rail.js` (class)

The rail's next-problem control is an `<ma-button>`. `ma/elements/ma-rail.js` registers it along
with `ma-rail`; `ma/components/ma-rail.js` registers nothing, so an app that registers the class
itself also imports `ma/elements/ma-button.js`.

**Layout.** From the top: the head (the `head` slot, then the **Next problem** control at the end),
the content and the rail side by side, a sideways strip while the content is wider than its view,
and the line below, which names what is pointed at. The head wraps onto whole baselines rather than
cutting its title off; on a narrow screen the control drops under the title. The content shows
`--ma-rail-rows` baselines and is ruled above and below; the rail is `--ma-rail-width` wide and
ruled off from the content. The element is a whole number of half-baselines in every state.

**Content.** Put one child element per line in the default slot. Lines keep their full length
(`white-space: pre`, `width: max-content`); the app styles them (font, line numbers). The rail
counts the children as the lines, unless `lines` is set, and measures where each one sits, so lines
of different heights are placed where they really are.

**Marks.** `marks` is data: an array of `MaRailMark`.

| Kind | Drawn | Meaning |
| --- | --- | --- |
| `problem` | Right of the line: a triangle (ma's shape for a problem) pointing at the line, and a leader out to the line number at the rail's far edge, in `--ma-a-text`. | A problem at that line. |
| `read` | Left of the line: a 2px bar as long as `line`–`to`. `weight` (0–1) sets how dark: from `--ma-fg-2` mixed 72% toward `--ma-bg` (still at least 3:1) at 0, to `--ma-fg-2` at 1. | Someone read those lines; the app gives heavier weights to longer and more recent reads. |
| `own` | Left of the line: a 4px bar in `--ma-fg`. | The viewer's own read. |

Problem numbers sit at their line, pushed apart just enough that two never touch and kept between
the two ends, so the column of numbers under "line 1" reads as the rail's own scale, not as text of
the content beside it; each leader shows where its number really belongs. Problems closer together than a triangle's height share the first one's triangle, and their leaders
fan out from it. When more problems are marked than numbers fit, every k-th keeps its number and the
rest keep only their triangle.

The rail does not track reading. The app decides what counts as read (from `ma-rail-view`, say) and
sends marks; the rail draws them.

**Jumping.** Clicking a mark (or Enter on it) calls `jump()`: it fires `ma-rail-jump`, then scrolls
the content at once so the line, or a read's range, is centred, and sets `data-ma-rail-hit` on
those line elements. They light with a wash of `--ma-fg` and fade out over `--ma-afterglow`
(`--ma-productive-effects`: jumps are met often); the attribute is removed when the fade ends. The scroll is instant
rather than smooth: a jump is met often and often comes from the keyboard, and the afterglow carries
the cue. **Next problem** calls `next()`: the first problem below the middle of the view, wrapping
round to the first.

**The line below.** A `role="status"` line, always present, that says what the pointed or focused
mark is (its `label`), or after a jump what was jumped to ("2 of 3: …" from **Next problem**), in
the machine voice (`--ma-mono`), as a label quotes what was reported. With nothing to say it shows
`hint` in the interface voice, which by default counts the problems and reads and says which side
each is on.

**Sideways.** The content's scrollbars are hidden, as the rail replaces the vertical one. While the
content is wider than its view, a strip under it shows the visible part as the thick part of a line,
with the words "scrolls sideways"; pointing or dragging on it scrolls sideways. The content also
scrolls sideways by touch, trackpad and the arrow keys.

**Keyboard.** The content is a focusable region named by `label`, so the arrow keys scroll it. The
rail is a vertical toolbar and one tab stop: the arrow keys (and Home and End) move between marks in
line order, and Enter or Space jumps. Each mark is a button named by its `label`; the shapes, the
line, the view and the ends are `aria-hidden`.

**Forced colours.** The line and reads in `GrayText`, the view's thick part, your reads and the problems in
`CanvasText`; a lit line gets a `Highlight` outline instead of the wash.

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `marks` | `marks` (JSON) | `MaRailMark[]` | `[]` | no | The marks. |
| `lines` | `lines` | `number \| undefined` | `undefined` | no | How many lines the content has. Unset: the number of child elements. |
| `label` | `label` | `string` | `'content'` | no | The content's accessible name; the rail is named "problems and reads along the `<label>`". |
| `unit` | `unit` | `string` | `'line'` | no | The word before the end numbers ("line 1", "line 412"). |
| `nextLabel` | `next-label` | `string` | `'Next problem'` | no | The next-problem control's text. |
| `hint` | `hint` | `string \| undefined` | `undefined` | no | The line below when nothing is pointed at. Unset: "3 problems right of the line, 4 reads left of it." |

### Read-only properties

| Property | Type | Value |
| --- | --- | --- |
| `count` | `number` | How many lines the content has (`lines`, else the child elements). |
| `view` | `MaRailViewDetail` | The first and last lines in view, and `count`. |

### Slots

| Slot | Content |
| --- | --- |
| (default) | The content: one child element per line. |
| `head` | A title for the content. Styled `--ma-weight-strong`, `--ma-size-control` / `--ma-lh` in the interface voice by default; it wraps. |

### CSS parts

| Part | Element |
| --- | --- |
| `head` | The head row: the `head` slot and the control. |
| `next` | The **Next problem** `ma-button` (quiet). Hidden with no problems; the head keeps its height. |
| `content` | The scroller holding the default slot. |
| `rail` | The rail. |
| `sideways` | The sideways strip. |
| `say` | The line below. |

### Events

| Event | Detail | Bubbles | Composed | When |
| --- | --- | --- | --- | --- |
| `ma-rail-jump` | `{ line, to, mark, via }` (`MaRailJumpDetail`) | yes | yes | Before a jump. `via` is `'mark'`, `'next'` or `'call'`; `mark` is the mark, or `null` from a call. Cancelable: `preventDefault()` and the rail neither scrolls nor lights anything (for content the app scrolls itself). |
| `ma-rail-view` | `{ first, last, lines }` (`MaRailViewDetail`) | yes | yes | Once per frame while the view moves, and after the content is measured. For the app to track reading. |

### Custom properties read

| Property | Use |
| --- | --- |
| `--ma-rail-rows` | Baselines of content in view. Default `16`. |
| `--ma-rail-width` | The rail's width. Default `--ma-r6`. |
| `--ma-a-text` | Problems: triangle, leader and number. |
| `--ma-fg-2`, `--ma-bg` | The line, the view's thick part, the ends, others' reads (by weight) and the sideways line. |
| `--ma-fg` | Your reads, the view's band and the lit wash (as tints), the sideways thumb and the line below. |
| `--ma-afterglow`, `--ma-productive-effects` | How a lit line fades. |
| `--ma-control` | The head's height, as the control's. |

Also reads `--ma-h`, `--ma-lh`, `--ma-r1`, `--ma-r2`, `--ma-r3`, `--ma-r6`, `--ma-sans`,
`--ma-mono`, `--ma-rule` and `--ma-focus`.

### Methods

| Method | Returns | Effect |
| --- | --- | --- |
| `jump(line: number, to = line, mark = null, via = 'call')` | `boolean` | Fires `ma-rail-jump`; unless it is cancelled, centres lines `line`–`to`, lights them and names them in the line below. Returns whether it jumped. |
| `next()` | `number \| null` | Jumps to the next problem below the middle of the view, wrapping round. Returns its line, or `null` with no problems. |

### Other exports

```ts
export type MaRailKind = 'problem' | 'read' | 'own';
export interface MaRailMark { line: number; to?: number; kind: MaRailKind; label: string; weight?: number }
export interface MaRailJumpDetail { line: number; to: number; mark: MaRailMark | null; via: 'mark' | 'next' | 'call' }
export interface MaRailViewDetail { first: number; last: number; lines: number }
```

`ma/elements/ma-rail.js` re-exports these types.

### Example

```html
<ma-rail label="run log">
  <p slot="head">#4191 feat/currency · test · failed in 7m 41s</p>
  <div>$ cargo test --workspace --locked</div>
  <div>test ledger::export::writes_v1_header ... FAILED</div>
  <!-- … one element per line … -->
</ma-rail>
<script type="module">
  const rail = document.querySelector('ma-rail');
  rail.marks = [
    { line: 2, kind: 'problem', label: 'line 2: ledger::export::writes_v1_header failed' },
    { line: 1, to: 40, kind: 'read', weight: .6, label: 'jon read lines 1–40 for 48 s, 1 h ago' },
  ];
  rail.addEventListener('ma-rail-view', e => { /* the app decides what counts as read */ });
</script>
```

## ma-band

A count against a limit, as a band of dots that comes in from the window's left edge: one step per
unit (jobs waiting, runners updated), a slanted front, and a cut at the track's end that is the
limit. The figure is always said in words above the band; the band itself is `aria-hidden`. Three
baselines tall: the line of words, half a baseline, and a track three half-baselines tall. Words
that wrap take whole baselines.

- Class: `MaBand`
- Import: `ma/elements/ma-band.js` (registers `ma-band`), `ma/components/ma-band.js` (class)

**Placement.** The host is `display: block`; place it on the page's columns as any block. The track
is the host's width, and the cut sits at its right end. To the left of the track the band carries on
to the window's left edge (an ancestor with `overflow: hidden` or `clip` cuts it there instead); it
is `pointer-events: none`, and nothing reaches past the host's right edge, so it adds no sideways
scroll.

**Steps.** The track is `total` steps wide. Each step is a whole number of dot columns (at least two,
with the dot pitch nearest `--ma-r1`). The last column of every step on the track is left out, and
the last column before the track, so the steps can be counted; the slanted front then cuts into a
gap rather than into a step's dots. Left of the track the band is drawn faint (35% opacity): it
comes from beyond the frame and is not a step. On a narrow track with a large `total` a step may be
only one dot column and a gap (countable slowly); below two columns the band is plain dots and only
the words carry the count. Keep `total` to what can be counted at the narrowest width the app
supports (about `100%` of the track divided by twice `--ma-r1`). When a step would be narrower than two columns, the band is plain dots
and the host has no `data-steps`. The pitch is measured with a `ResizeObserver` on the track.

**Position.** The band's front stands `min(value, total)` steps along the track; it moves by
`transform` only and comes to rest on a step. At `0` it is wholly off the window's left edge.
Nothing moves on the first render: transitions start once the track has been laid out (the host
then has `data-ready`).

**Past the limit.** With `value` above `total`, the band holds at the cut, the cut turns
`--ma-a-text` and 2px, and the words end with "· *n* `over-label`" in `--ma-a-text` (for example
"· 7 over"). The host gets `data-over`.

| `state` | Dots | Says |
| --- | --- | --- |
| absent | `--ma-b-text` | A count that informs: a queue. |
| `moving` | `--ma-live-text` | Still happening: a rollout under way. |
| `complete` | `--ma-fg-2` | Done: quiet. |

Changing between the live colour and the others fades by opacity. Every dot colour is at least 3:1
on the page in both themes. In forced colours the dots and cut are `CanvasText`, and the cut past
the limit `Highlight`.

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `value` | `value` | `number` | `0` | no | How many; rounded, at least 0. |
| `total` | `total` | `number` | `1` | no | The limit: the track's width in steps, and where the cut is; rounded, at least 1. |
| `state` | `state` | `'moving' \| 'complete' \| undefined` | `undefined` | yes | The band's colour (see above). |
| `motion` | `motion` | `'productive' \| 'expressive' \| undefined` | `undefined` (productive) | yes | Productive for a count that changes many times an hour; expressive for a rare one, such as a rollout's steps. |
| `overLabel` | `over-label` | `string` | `'over'` | no | The words after the count past the limit. |

Read-only: `count` (the value as drawn) and `limit` (the total as drawn).

The over state's shape is the cut itself: it thickens to 2px as it turns colour A, with the count
over in words; no extra problem mark is drawn beside the limit it already marks.

### Slots

| Slot | Content |
| --- | --- |
| (default) | The words after the figure: `jobs waiting for linux-8cpu · sized for 24`, `of 6 runners on image 2026.12`. |

### CSS parts

| Part | Element |
| --- | --- |
| `words` | The line of words. |
| `value` | The figure, in the machine voice. |
| `over` | The count past the limit, when there is one. |
| `track` | The band's track. |
| `cut` | The limit's cut (an SVG line). |

### Events

None.

### Custom properties read

| Property | Use |
| --- | --- |
| `--ma-productive`, `--ma-productive-spatial`, `--ma-productive-effects` | Duration and curves by default. |
| `--ma-expressive`, `--ma-expressive-spatial`, `--ma-expressive-effects` | With `motion="expressive"`. |
| `--ma-b-text`, `--ma-live-text`, `--ma-fg-2` | Dot colours by state. |
| `--ma-a-text` | The cut and the words past the limit. |
| `--ma-r1` | The dot pitch. |

Also reads `--ma-h`, `--ma-lh`, `--ma-sans`, `--ma-mono`, `--ma-fg` and `--ma-fg-2`.

### Example

```html
<ma-band value="6" total="24">jobs waiting for linux-8cpu · sized for 24</ma-band>
<ma-band value="3" total="6" state="moving" motion="expressive">of 6 runners on image 2026.12</ma-band>
```

## ma-term

The lifetime of something with a term (a token, a grant, a lease), from its start to its set end,
drawn and said in words. Three lines, three baselines: a note at the bar's point, the bar, and the
start and end in words. The bar is `aria-hidden`; the words carry the meaning, so each state reads
differently without the drawing.

- Class: `MaTerm`
- Import: `ma/elements/ma-term.js` (registers `ma-term`), `ma/components/ma-term.js` (class)

| `state` | Bar | Note | End |
| --- | --- | --- | --- |
| `active` | What has run, to `now`, 4px in `--ma-fg`; the rest of the term a 1px line; an end tick. | "14 days left" (or "ends today"), at `now`. | "ends 20 Dec" |
| `expired` | The whole term filled, dimmed to `--ma-fg-2`, up to its end tick. | "expired", at the end. | "ended 1 Dec, as set" |
| `stopped` | What ran in `--ma-fg`, cut short at `stop` by a 2px tick in `--ma-b-text` (a person's act); the days it never used left empty (an outline); an end tick. | "`verb` 4 Dec by `by` · 8 days unused", at the cut: the person's act (verb, date, name) in `--ma-b-text`, the unused days in `--ma-fg-2`. | "would end 12 Dec" |

The start reads "started 2 Nov" in every state. The words are in the interface voice (`--ma-sans`);
the dates and counts in them are in the machine voice (`--ma-mono`), each in an element with class
`v`. The note ends at its point when the point is past
halfway, and starts there before it; a note too long for that side moves off the point rather than
out of the box. Dates are written as the day in UTC ("1 Dec"), so they read the same in every time
zone; set `format` to write them otherwise. Days are whole days, rounded. Lines that wrap take whole
baselines. In forced colours the bar is `CanvasText` and the cut `Highlight`.

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `state` | `state` | `MaTermState`: `'active' \| 'expired' \| 'stopped'` | `'active'` | yes | Where the term stands. |
| `start` | `start` | `string \| undefined` | `undefined` | no | When it began: an ISO date or date-time. |
| `end` | `end` | `string \| undefined` | `undefined` | no | Its set end. |
| `stop` | `stop` | `string \| undefined` | `undefined` | no | When a person stopped it (`stopped`). |
| `by` | `by` | `string \| undefined` | `undefined` | no | Who stopped it. |
| `verb` | `verb` | `string` | `'stopped'` | no | The word for stopping it: `revoked` for a token, `ended` for a lease. |
| `now` | `now` | `string \| undefined` | `undefined` (the current date at render) | no | Today, for an active term. The component keeps no clock: set it again to move the bar on. |
| `format` | none | `(date: Date) => string` | day and short month, in UTC | no | How dates are written. |

Read-only: `at`, where the bar's point stands, from 0 (the start) to 1 (the set end).

### Slots

None.

### CSS parts

| Part | Element |
| --- | --- |
| `note` | The line above the bar. |
| `bar` | The bar. |
| `start`, `end` | The start's and the end's words. |

### Events

None.

### Custom properties read

`--ma-fg` (what has run), `--ma-fg-2` (the rest, the end tick, the empty days, an expired term and
the words), `--ma-b-text` (a person's stop, and who and when in its note), `--ma-lh`, `--ma-r3`,
`--ma-sans`, `--ma-mono`.

### Other exports

```ts
export type MaTermState = 'active' | 'expired' | 'stopped';
```

### Example

```html
<ma-term state="stopped" verb="revoked" by="dana" start="2026-11-02" stop="2026-12-04" end="2026-12-12"></ma-term>
<ma-term state="expired" start="2026-09-01" end="2026-12-01"></ma-term>
```

## ma-history

A heading with its history drawn behind it: a dot per event, a column per period (a day by
default), the newest at the right. A period's failures sit at the foot of its column in colour A,
so a bad day is a column of colour, a busy one is tall and a quiet weekend is a gap. The field
starts where the history starts, or off the window's left edge when the history is longer than the
room, and ends at an angled cut at the host's inline end: the end of the last period, normally now.
Place the host on the columns where "now" should fall.

- Class: `MaHistory`
- Import: `ma/elements/ma-history.js` (registers `ma-history`), `ma/components/ma-history.js` (class)

**Placement.** Read from tokens, so the component has no breakpoint of its own. On phones the
field is a one-line band under the heading (`--ma-history-space` leaves one `--ma-lh` for it); on
wide screens it sits behind the heading, reaching half a line above it, and adds no height. Either
way the host's height is the heading's plus a whole number of half-baselines.

**Quiet by design.** The dots are drawn at low contrast (30% and 50% colour mixes), so the heading
stays what is read: text over the densest dots keeps 4.5:1 in both themes. The field is
`aria-hidden` and under 3:1 on purpose; it is never the only place the data is said. Put the
numbers in text beside the heading (a count, the worst period).

**The band on phones** is one line tall, so on a busy history the busy periods all reach its top:
it shows where the failures were and the rhythm of busy and quiet periods, not how busy each was.

**Drawing.** SVG, two paths (events and failures). Columns, rows and dots are worked out in whole
device pixels, and the drawing is moved by the fraction of a pixel that puts the host's end and top on device
pixels, so each event is a separate dot at 1x as at 2x. The same data always draws the same
field. It is drawn once per change of data, and again only when the
band's height or the device pixel ratio changes, never on a timer. Data shows at once when nothing was drawn
before (on load, or data that arrives after the first render); a change of data over a drawn field
fades the new field in over the old (`--ma-productive`, `--ma-productive-effects`, opacity only). A column taller than the band is cut by the band's top,
and the newest columns by the cut, which leans back from the foot. Failures are drawn first, from
the foot, so a cut column loses its other events before its failures.

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `events` | | `HistoryEvent[]` | `[]` | no | One `{ time, state }` per event. `state: 'failed'` is drawn in colour A; any other state, or none, as an event. |
| `periods` | | `HistoryPeriod[] \| undefined` | `undefined` | no | Instead of `events`: `{ count, failed }` per period, oldest first, the last ending at `to`. Wins over `events` when set. |
| `to` | `to` | `number \| string \| Date \| undefined` | the newest event | no | The end of the last period: ms since the epoch (a number or numeric string), an ISO date, or a `Date`. Pass the end of today (local midnight) for a column per calendar day. |
| `period` | `period` | `number` | `86400000` | no | Length of a column, in ms. |
| `history` | | `HistoryPeriod[]` | | read-only | The data as periods, oldest first. |

### Slots

| Slot | Content |
| --- | --- |
| (default) | The heading, usually an `ma-headline`. |

### CSS parts

| Part | Element |
| --- | --- |
| `field` | The layer the history is drawn in. |

### Events

None.

### Custom properties read

| Property | Use | Default |
| --- | --- | --- |
| `--ma-history-inset` | `inset` of the field (placement token). | `calc(var(--ma-h) * -1) 0 0 0` |
| `--ma-history-space` | `padding-bottom` left for a band under the heading (placement token). | `0px` |
| `--ma-history-pitch` | Distance between columns, rounded to whole device pixels. | `calc(var(--ma-r1) / 2)` |
| `--ma-history-angle` | Lean of the cut from upright, in degrees. | `22` |
| `--ma-history-ok` | Fill of an event. | `color-mix(in srgb, var(--ma-b-text) 30%, transparent)` |
| `--ma-history-failed` | Fill of a failure. | `color-mix(in srgb, var(--ma-a-text) 50%, transparent)` |

Also reads `--ma-productive` and `--ma-productive-effects` for the fade. In forced colours events
are `GrayText` and failures `CanvasText`.

### Methods

| Method | Returns | Effect |
| --- | --- | --- |
| `draw(fade: boolean)` | `void` | Draws the field from the current data; with `fade`, into the hidden layer, which then fades in over the shown one. Called for you; call it only after changing a token it reads by script (`--ma-history-pitch`, `--ma-history-angle`). |

### Other exports

```ts
export type HistoryEvent = TimedEvent;   // from ma/core/events.js
export { timeOf };                      // re-exported from ma/core/events.js
export interface HistoryPeriod { count: number; failed: number }
export interface HistoryGeometry { height: number; pitch: number; slant: number; dpr?: number }
export interface HistoryPaths { ok: string; failed: string; width: number; height: number; cut: string }
export function periodsOf(events: readonly HistoryEvent[], to: number, period?: number): HistoryPeriod[]
export function historyPaths(periods: readonly HistoryPeriod[], g: HistoryGeometry): HistoryPaths
```

`periodsOf()` counts events into periods ending at `to`, oldest first; an event exactly on a
boundary belongs to the earlier period, and events after `to` are left out. `historyPaths()` is the
drawing as pure data: the SVG path of events and of failures, the field's width (columns times
pitch plus the cut's run), its height (the band's, down to whole device pixels) and the cut's
polygon.

### Example

```html
<ma-history id="runs" to="2026-12-07T00:00:00"><ma-headline size="2">Runs</ma-headline></ma-history>
<p class="ma-meta-line">7,100 runs since 12 March · Tuesday 1 Dec: 14 of 41 failed</p>
<script type="module">
  document.querySelector('#runs').events = runs.map(r => ({ time: r.finishedAt, state: r.state }));
</script>
```

## ma-tick-rule

A section rule whose ticks are real events, each at the time it happened between `from` and `to`:
a busy week is dense, a quiet weekend bare. A failure's tick stands taller and is in colour A
(map a rolled-back deploy to `failed`). Under the rule the two ends of the time axis are labelled
in the machine voice; they are slots, so the app formats its own dates.

- Class: `MaTickRule`
- Import: `ma/elements/ma-tick-rule.js` (registers `ma-tick-rule`), `ma/components/ma-tick-rule.js` (class)

Two baselines tall: the ticks on the first, standing on the rule (`--ma-rule`, 1px); the labels on
the second. Ticks are SVG strokes, 1px for an event (0.6 of the line tall) and 2px for a failure (0.95),
drawn with `shape-rendering: crispEdges` so they land on device pixels and keep their width at any
size. Events closer together than a pixel share a tick, so a count belongs in the text beside it. They are graphics at 3:1 or more in
both themes, and `aria-hidden`: say what they show in text nearby. Data shows at once when no ticks were
drawn before; a change of data over drawn ticks fades the new ones in over the old
(`--ma-productive`).

### Attributes and properties

| Property | Attribute | Type | Default | Reflects | Meaning |
| --- | --- | --- | --- | --- | --- |
| `events` | | `TimedEvent[]` | `[]` | no | One `{ time, state }` per event; `state: 'failed'` draws taller, in colour A. Events outside `from`–`to` are left out. |
| `from` | `from` | `number \| string \| Date \| undefined` | the oldest event | no | Start of the axis: ms since the epoch, an ISO date or a `Date`. |
| `to` | `to` | `number \| string \| Date \| undefined` | the newest event | no | End of the axis. |

### Slots

| Slot | Content |
| --- | --- |
| `start` | The label at the start of the axis. |
| `end` | The label at its end. |

### CSS parts

| Part | Element |
| --- | --- |
| `ticks` | The line of ticks, with the rule under them. |
| `axis` | The line of labels. |

### Events, methods

None.

### Custom properties read

| Property | Use | Default |
| --- | --- | --- |
| `--ma-tick-rule-ok` | Stroke of an event's tick. | `var(--ma-fg-2)` |
| `--ma-tick-rule-failed` | Stroke of a failure's tick. | `var(--ma-a-text)` |

Also reads `--ma-lh`, `--ma-r3`, `--ma-b2`, `--ma-mono`, `--ma-fg-2`, `--ma-rule`, and
`--ma-productive` with `--ma-productive-effects` for the fade. In forced colours ticks are
`CanvasText`, failures `Highlight` and the rule `GrayText`.

### Other exports

```ts
export interface TickPaths { ok: string; failed: string }
export function tickPaths(events: readonly TimedEvent[], from: number, to: number): TickPaths
```

The ticks as two SVG paths in a box 1000 wide and 1 tall, standing on its foot.

### Example

```html
<h3>Deploys</h3>
<ma-tick-rule id="deploys" from="2026-11-23" to="2026-12-07">
  <span slot="start">23 Nov</span><span slot="end">6 Dec</span>
</ma-tick-rule>
<p class="ma-meta-line">25 in the last 14 days · 2 rolled back on Tuesday</p>
```

## See also

- [Core](./core.md): `define()`, the controllers and rooms.
- [Motion](../explanation/motion.md): settling, jolts and the conflict's moiré.
- [Outcomes](../explanation/outcomes.md).
