# Core

This page lists the modules in `ma/core/`: `define()`, `SettleController`, `ThemeController`, `Dwell` and
`DwellController`, rooms, the shared `base` style, the noise mask, the event-time helpers, the stroke engine and the ink renderer hook. Each entry gives the
TypeScript signature, parameters, return value, side effects and an example. Components use these
modules, and an app's own components can use them too.

| Import path | Exports |
| --- | --- |
| `ma/core/define.js` | `define` |
| `ma/core/settle.js` | `SettleController`, `SettleHost` (type) |
| `ma/core/theme.js` | `ThemeController`, `watchTheme`, `unwatchTheme`, `Paintable` (type) |
| `ma/core/dwell.js` | `Dwell`, `DwellController`, `Timers`, `DwellOptions`, `DwellHost`, `DwellControllerOptions` (types) |
| `ma/core/rooms.js` | `transition`, `doorFor`, `lend`, `directionFrom`, `follow`, `followed`, `through`, `trail`, `Direction` (type) |
| `ma/core/ids.js` | `copyIds`, `copyId`, `COPIED_MS` |
| `ma/core/shared.js` | `base` |
| `ma/core/noise.js` | `coverage` |
| `ma/core/events.js` | `timeOf`, `spanOf`, `given`, `TimedEvent` (type) |
| `ma/core/hand.js` | `mark`, `trace`, `handOf`, `fromPath`, `pressures`, `tickWidth`, `hash`, `prng`, `erf`, `MIN_WIDTH`, and the types `Shape`, `Box`, `Fit`, `Lognormal`, `Sample`, `Trace`, `Plan`, `Hand`, `PathPoint` |
| `ma/core/ink-renderer.js` | `setInkRenderer`, `inkRenderer`, `rendererFor`, `forcedColors`, `inkFrame`, `inkImage`, `settleOf`, `levelStroke`, `themeOf`, `motionCollapsed`, `useInk`, `forgetInk`, and the types `MaInkRenderer`, `InkMark`, `InkStroke`, `InkSample`, `InkFrame`, `InkPixels`, `InkSvg`, `InkResult`, `InkShown`, `InkKind`, `InkTone`, `InkUser` |

## define

```ts
function define<T extends CustomElementConstructor>(
  tag: string,
  cls: T,
  registry: CustomElementRegistry = customElements,
): T;
```

Registers `cls` under `tag` in `registry`, unless `registry.get(tag)` already returns a class, in
which case it does nothing. A taken tag keeps its first class.

| Parameter | Meaning |
| --- | --- |
| `tag` | The custom element name. |
| `cls` | The element class. |
| `registry` | The registry to define into. Defaults to the global `customElements`; pass a scoped registry to register there. |

Returns `cls`. Every `ma/elements/*` entry point calls `define()` with its default tag.

```js
import { MaButton } from 'ma/components/ma-button.js';
import { define } from 'ma/core/define.js';
import { css } from 'lit';

class LoudButton extends MaButton {
  static styles = [...MaButton.styles, css`button { text-transform: uppercase; }`];
}
define('my-loud-button', LoudButton);
```

See [Extend a component](../how-to/extend-a-component.md).

## SettleController

```ts
type SettleHost = ReactiveControllerHost & HTMLElement;

class SettleController implements ReactiveController {
  host: SettleHost;
  apart: string;
  settled: boolean;
  constructor(host: SettleHost, options?: { apart?: string });
  hostConnected(): void;
  unsettle(): void;
  settle(): void;
  jolt(): void;
}
```

A Lit reactive controller that holds whether its host is settled, and writes that state to the
host as an attribute and a custom property. The host's own styles decide what the state looks like,
typically by reading `--ma-off` and transitioning with `--ma-settle`. See
[Motion](../explanation/motion.md).

### Constructor

| Parameter | Meaning |
| --- | --- |
| `host` | A Lit element. The controller adds itself with `host.addController()`. |
| `options.apart` | The `--ma-off` value while unsettled. Default `'3px'`. |

### Members

| Member | Effect |
| --- | --- |
| `settled` | `true` when settled. Set on connect, from whether the host has `data-unsettled`. |
| `hostConnected()` | Called by Lit. Sets `settled` to `!host.hasAttribute('data-unsettled')`. |
| `unsettle()` | Sets `settled = false`, adds `data-unsettled` to the host, sets the host's inline `--ma-off` to `apart`. |
| `settle()` | Sets `settled = true`, removes `data-unsettled`, sets the host's inline `--ma-off` to `0px`. |
| `jolt()` | Removes `data-jolt`, forces a reflow, adds `data-jolt` again, and removes it on the next `animationend` on the host or in its shadow root. It does not change `settled` or `--ma-off`; the host's styles animate `[data-jolt]`. `ma-field` jolts through it. |

None of the methods request a Lit update.

### Example

```js
import { LitElement, css } from 'lit';
import { SettleController } from 'ma/core/settle.js';
import { base } from 'ma/core/shared.js';

class Draft extends LitElement {
  static styles = [base, css`
    :host { display: block; translate: var(--ma-off, 0px) 0; transition: translate var(--ma-t3) var(--ma-settle); }
  `];
  settle = new SettleController(this, { apart: '4px' });
}

draft.settle.unsettle();   // data-unsettled, --ma-off: 4px
draft.settle.settle();     // --ma-off: 0px
```

## ThemeController

```ts
interface Paintable { paint(): void }

class ThemeController implements ReactiveController {
  constructor(host: ReactiveControllerHost, repaint: () => void);
  hostConnected(): void;
  hostDisconnected(): void;
}

function watchTheme(p: Paintable): void;
function unwatchTheme(p: Paintable): void;
```

From `ma/core/theme.js`. A Lit reactive controller for an element whose colours are worked out in
script, so it has to redraw when the page's theme changes. It calls `repaint` while its host is on
the page, and stops when the host is removed. `ma-mark`, `ma-row`, `ma-coachmark` and `ma-moire`
use it.

The theme changes when the system's colour scheme or forced colours change, or when `class`,
`data-ma-pair` or `style` changes on `<html>`. The page is watched once, however many elements use
the controller, and `repaint` runs in the next animation frame. A theme or colour pair set on only
part of a page is not seen: call the element's `paint()` there.

`repaint` is not called when the host is first connected, so draw the first time yourself.

```js
import { LitElement } from 'lit';
import { ThemeController } from 'ma/core/theme.js';

class Swatch extends LitElement {
  theme = new ThemeController(this, () => this.paint());
  paint() { /* read the colour tokens and draw */ }
}
```

`watchTheme(p)` calls `p.paint()` on each theme change until `unwatchTheme(p)`, for something that
is not a Lit element. `ma/components/ma-mark.js` exports both too.

## Dwell

```ts
interface Timers {
  setTimeout(handler: () => void, ms: number): number;
  clearTimeout(id: number | null | undefined): void;
}

interface DwellOptions {
  dwell?: number;
  leave?: number;
  cursor?: boolean;
  onChange?: (inside: boolean) => void;
  timers?: Timers;
}

class Dwell {
  dwell: number;
  leave: number;
  onChange: (inside: boolean) => void;
  timers: Timers;
  centred: boolean;
  over: boolean;
  inside: boolean;
  t: number | null;
  constructor(options?: DwellOptions);
  get ready(): boolean;
  update(): void;
  setCentred(v: boolean): void;
  setOver(v: boolean): void;
  scrolled(): void;
}
```

The state machine behind `DwellController`, with no DOM access. It is inside once it has been
`ready` (centred and, where there is a cursor, the cursor over it) for `dwell` milliseconds with no
scroll; it leaves once it has not been `ready` for `leave` milliseconds.

### Options

| Option | Default | Meaning |
| --- | --- | --- |
| `dwell` | `500` | Milliseconds of being ready before going inside. |
| `leave` | `300` | Milliseconds of not being ready before leaving. |
| `cursor` | `true` | Whether the cursor must be over the target. With `false`, `over` starts `true`. |
| `onChange` | no-op | Called with the new `inside` value each time it changes. |
| `timers` | `globalThis` | The `setTimeout` and `clearTimeout` to use; pass fake timers in tests. |

### Members

| Member | Effect |
| --- | --- |
| `ready` | `centred && over`. |
| `update()` | When ready and not inside, arms a `dwell` timer to go inside. When not ready and inside, arms a `leave` timer to leave. When not ready and not inside, clears the pending timer. When ready and inside, does nothing. A timer changes `inside` only if `ready` still matches its target when it fires. |
| `setCentred(v)` | Sets `centred`, then `update()`. |
| `setOver(v)` | Sets `over`, then `update()`. |
| `scrolled()` | When ready and not inside, restarts the `dwell` timer. |
| `centred`, `over`, `inside`, `t` | Current inputs, output, and pending timer id. |

### Example

```js
import { Dwell } from 'ma/core/dwell.js';

const d = new Dwell({ dwell: 500, leave: 300, cursor: false, onChange: inside => console.log(inside) });
d.setCentred(true);   // logs true after 500 ms, unless scrolled() restarts the wait
d.setCentred(false);  // logs false after 300 ms, unless it is centred again first
```

## DwellController

```ts
type DwellHost = ReactiveControllerHost & HTMLElement;

interface DwellControllerOptions {
  target?: () => Element;
  rootMargin?: string;
}

class DwellController implements ReactiveController {
  host: DwellHost;
  target: () => Element;
  rootMargin: string;
  state: Dwell;
  io: IntersectionObserver;
  enter: () => void;    // pointerenter listener: state.setOver(true)
  exit: () => void;     // pointerleave listener: state.setOver(false)
  scroll: () => void;   // window scroll listener: state.scrolled()
  constructor(host: DwellHost, options?: DwellControllerOptions);
  hostConnected(): void;
  hostDisconnected(): void;   // also drops a pending change (state.cancel())
}
```

A Lit reactive controller that connects a `Dwell` to the page.

### Constructor

| Parameter | Default | Meaning |
| --- | --- | --- |
| `host` | none | A Lit element. The controller adds itself with `host.addController()`. |
| `options.target` | `() => host` | The element watched for position and cursor. |
| `options.rootMargin` | `'-40% 0px -40% 0px'` | `IntersectionObserver` root margin: by default the target counts as centred while it crosses the middle fifth of the viewport. |

### On connect

- Reads `--ma-dwell` and `--ma-leave` from the target's computed style (values in `ms` or `s`;
  otherwise 500 and 300).
- Sets `cursor` from `matchMedia('(hover: hover) and (pointer: fine)')`.
- Creates `state`, a new `Dwell` with those values.
- Observes the target with an `IntersectionObserver` that calls `state.setCentred()`.
- With a cursor, listens for `pointerenter` and `pointerleave` on the target (`state.setOver()`).
- Listens for `scroll` on `window` (passive) and calls `state.scrolled()`.

On disconnect it disconnects the observer and removes the listeners.

### Effects on the host

| Effect | When |
| --- | --- |
| `data-inside` attribute toggled | Each time `inside` changes. |
| `ma-inside` event, `detail: { inside: boolean }`, bubbles, composed | Each time `inside` changes. |

### Example

```js
import { LitElement, html } from 'lit';
import { DwellController } from 'ma/core/dwell.js';

class Panel extends LitElement {
  dwell = new DwellController(this);
  render() { return html`<slot></slot>`; }
}
// CSS: x-panel[data-inside] { ... }
panel.addEventListener('ma-inside', e => console.log(e.detail.inside));
```

## rooms

`ma/core/rooms.js` moves between pages with view transitions, in the direction given by page depth,
and gives a door's label the view transition name of the next page's title, so the label moves into the title's place. Pair it with `ma/styles/rooms.css` (see
[CSS](./css.md#rooms)), which defines the animations. Browsers without view transitions navigate
without them. See [Move between pages](../how-to/move-between-pages.md).

### Data attributes

| Attribute | On | Meaning |
| --- | --- | --- |
| `data-ma-depth="<n>"` | `<html>` | The page's depth, a number. Missing means `0`. |
| `data-ma-title` | one element | The page's title. It takes the view transition name `ma-title` only in a navigation that starts from, or returns to, a door. |
| `data-ma-door` | any element with `href` | A door: an `<a>` or an `ma-row`. Matched to a URL by pathname, search and hash (so hash routes have doors too). |
| `data-ma-door-label` | inside a door | The part of the door that becomes the next page's title. Without one, the door element itself. |
| `data-ma-corridor` | any element | Read by `rooms.css`, not by the script: named `ma-corridor`, it does not animate. |
| `data-ma-door-from` | `<html>` | Written by the script after a navigation that started from a door: the pathname and search of the page the navigation came from. |
| `data-ma-follow="<key>"` | any item | Something you can follow. Give the same key to the same thing at every depth: a failed run in the list, the job where it failed, the line of its log that says why. |
| `data-ma-followed` | one item | Written by the script on the item with the key you followed (see [follow](#follow)). `rooms.css` draws the marker beside it. |
| `aria-current="true"` | the followed item | Written by the script with `data-ma-followed`, unless the item already has an `aria-current`; taken away again when the marker moves on. |

### Direction

```ts
type Direction = 'deeper' | 'back' | 'across';
function directionFrom(from: number, to: number): Direction;
```

Returns `'deeper'` when `to > from`, `'back'` when `to < from`, and `'across'` when they are equal.
Across documents, `from` is the depth of the page left and `to` the depth of the page arriving; the
result is added to the view transition's types. `transition()` does not compute a direction: the
caller passes it as `type`.

### Following

Going deeper from an item, a marker in the margin moves to the same thing in the next view, and
back to the item you went through when you return. The script keeps a trail: for each depth, the
key of the item you went through there. An item is gone through by a primary click, or Enter, on a
link inside it (an `<a href>`, a door, an element with `role="link"`, or the item itself, such as
an `<ma-row href>`): its key is stored for the current depth, the trail below that depth is
forgotten, and the item is marked at once, so the marker starts from it when the room changes.
Clicks with a modifier key or another button are ignored. Going back (the back button, a trail
link outside any item) leaves the trail as it is.

In each view, the marker goes to the first item whose key is, in order: the key you went through
at this depth (you are coming back), then the keys you went through at shallower depths, nearest
first (you are going deeper, and the view has the same thing). With no match there is no marker.
The trail is kept in `sessionStorage` under `ma-follow`, so it lasts for the tab's session and
across documents.

Keyboard focus follows: when the navigation was made by keyboard, the followed item is focused when
it is marked (or its first focusable descendant; an item that cannot take focus gets
`tabindex="-1"`, so no tab stop is added). After a pointer navigation focus is not moved. The
module listens for `keydown`, `pointerdown` and `click` on `window` in the capture phase, and
uses one more `sessionStorage` key, `ma-follow-keyed`, to carry a keyboard navigation to the next
document.

Items inside a shadow root are not seen by the automatic calls, which look in `document`: keep
followable items in light DOM, or call `follow(root)` with the shadow root (see
[CSS: the follow marker](css.md#the-follow-marker)).

### follow

```ts
function follow(root: ParentNode = document, at: number = depth()): HTMLElement | null;
```

Marks the item in `root` that the view at depth `at` shows as followed: sets `data-ma-followed` and
`aria-current="true"` on it, takes them off any other item in `root`, and returns it, or `null`
when no item matches (any marks are then taken off). At most one item is marked. If the page was
reached by keyboard and nothing has been focused since, it focuses the item. The module calls it on
import, on `DOMContentLoaded`, on `pagereveal`, on a page restored from the back-forward cache, and
in `transition()`. Call it yourself after a view draws its items outside those moments.

```js
import { follow } from 'ma/core/rooms.js';
renderJobs(run);   // your own rendering
follow();
```

### followed

```ts
function followed(at: number = depth()): string[];
```

The keys a view at depth `at` looks for, in the order `follow()` tries them.

### through

```ts
function through(item: Element | string, at: number = depth()): string | null;
```

Records going through `item` at depth `at`: its key (the `data-ma-follow` of the item or its
nearest ancestor with one, or the string itself) is stored at `at`, and the trail below `at` is
dropped. Returns the key, or `null` (recording nothing) when the element has no key. The module
calls it on clicks; call it when your app moves deeper some other way.

### trail

```ts
function trail(): (string | null)[];
```

The stored trail: index `n` is the key gone through at depth `n`, or `null`.

### transition

```ts
function transition(
  update: () => unknown,
  options?: { type?: string; door?: HTMLElement },
): Promise<void>;
```

Runs `update` inside a same-document view transition, for single-page apps.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `update` | none | Changes the page. It is awaited, so it may return a promise that resolves once the DOM has changed. |
| `options.type` | `'across'` | The view transition type: `'deeper'`, `'back'`, `'across'` or any other string `rooms.css` or the app styles. |
| `options.door` | none | A door element. It is lent the title's name (`lend()`) for the old snapshot; the name is given back before `update` runs. |
| `options.to` | the new view's `[data-ma-title]` | With `door`: finds, after `update`, the element that takes the title's name in the new snapshot. Its name is cleared when the transition finishes. Going back, pass the door the title returns to. |

After `update` it marks the followed item (`follow()`); when `update` left `data-ma-depth` as it
was, a `'deeper'` transition raises it by one and a `'back'` transition lowers it by one (not
below `0`), so the trail matches the view. If the transition was started by keyboard, the followed
item is focused once it has finished.

Returns a promise that resolves when the transition has finished. A failed or skipped transition
does not reject. Without `document.startViewTransition`, it awaits `update()` and returns.

```js
import { transition, doorFor } from 'ma/core/rooms.js';

link.addEventListener('click', async e => {
  e.preventDefault();
  await transition(() => showRun(7), { type: 'deeper', door: doorFor('run.html?id=7') });
});
```

### doorFor

```ts
function doorFor(url: string, root: ParentNode = document): HTMLElement | null;
```

Returns the first `[data-ma-door][href]` in `root` whose `href` has the same pathname, search and
hash as `url` (both resolved against `location.href`): its `[data-ma-door-label]` if it has one, else the
door itself. Returns `null` when there is no match.

### lend

```ts
function lend(door: HTMLElement, root: ParentNode = document): () => void;
```

Sets the `[data-ma-title]` element's `view-transition-name` to `none` and the door's to `ma-title`.
Returns a function that clears both inline names.

```js
const giveBack = lend(doorFor('run.html?id=7'));
// ... take the snapshot ...
giveBack();
```

### Cross-document behaviour

Importing the module installs `pageswap` and `pagereveal` listeners on `window` when the browser
supports `onpagereveal`. It dispatches no events of its own. It uses two `sessionStorage` keys,
`ma-depth` and `ma-door`.

| Event | What the module does |
| --- | --- |
| `pageswap` (page left) | Stores the page's depth in `ma-depth`. If the destination URL has a door on this page, lends it the title name and stores `ma-door = in`. Otherwise, if the destination is the page recorded in `data-ma-door-from`, names this page's title `ma-title` and stores `ma-door = out`. |
| `pagereveal` (page arriving) | Marks the followed item (`follow()`). Adds `directionFrom(stored depth, this depth)` to the transition's types (with no stored depth, `across`). When `ma-door` is `in` (the navigation started from a door): sets `data-ma-door-from` on `<html>` to the previous page's pathname and search, and names this page's title `ma-title`. When `ma-door` is `out` (navigating back to the page that holds the door): lends the name to the door whose `href` matches the previous page. Clears the names when the transition finishes. |

Between pages with no door involved, no element is named `ma-title`, so titles do not morph.

## ids

Ids that copy: a click on a `<button class="ma-id" data-full="…">` copies its full id, marks it
`data-ma-copied` for `COPIED_MS` (1600 ms; the part shows "copied"), and says so in one polite
`role="status"` region on the page. Plain functions, no Lit.

| Export | What it does |
|---|---|
| `copyIds(root = document)` | One click listener on `root` for every `button.ma-id[data-full]` under it, now and later. Returns a function that removes it. |
| `copyId(el)` | Copies `el`'s `data-full` (else its text). Resolves `true` when copied; on failure marks it `data-ma-copied="failed"` and says it couldn't. |

```js
import { copyIds } from 'ma/core/ids.js';
copyIds();
```

## base

```ts
const base: CSSResult;   // from ma/core/shared.js
```

A Lit `css` fragment for a component's `static styles`:

| Rule | Effect |
| --- | --- |
| `:host { box-sizing: border-box }` and `*, *::before, *::after { box-sizing: inherit }` | Border-box sizing in the shadow root. |
| `.sq` | Squircle corners: `border-radius: var(--ma-r3)` with `corner-shape: squircle`; `var(--ma-r1)` radius where `corner-shape` is not supported. Marks something you can act on. |
| `:focus-visible` | `2px` outline in `--ma-focus`, offset `3px`. |

`ma-button` and `ma-field` start from it.

```js
import { LitElement, css } from 'lit';
import { base } from 'ma/core/shared.js';

class Chip extends LitElement {
  static styles = [base, css`:host { display: inline-block; }`];
}
```

## coverage

```ts
const coverage: (seed: number) => string;   // from ma/core/noise.js
```

Returns a CSS `url()` holding an SVG fractal-noise alpha mask (120 by 120 pixels), for
uneven coverage. Different seeds give different patterns. `ma-mix` uses seeds 3 and 11 for its
`organic` layers.

```js
import { coverage } from 'ma/core/noise.js';
el.style.mask = coverage(5);
```

## hand

ma's stroke engine: the centreline, in time, of every hand-drawn mark ([`ma-coachmark`](./components.md#ma-coachmark)'s
strokes, and the level strokes of [`ma-mark`](./components.md#ma-mark) and `ma-row`'s `mark`).
Plain TypeScript, no Lit, no dependencies. It draws nothing: an app's
[ink renderer](#ink-renderer) turns the centreline into pixels.

A mark is one to five pen strokes in the sigma-lognormal form of Plamondon's kinematic theory, as
Berio, Leymarie and Plamondon use it for drawing. Stroke *i* aims from one virtual target to the
next, laid on the target's box. Its speed is a lognormal in time and its direction turns along a
circular arc:

```text
w(t)  = ½ (1 + erf((ln(t − t0) − μ) / (σ √2)))      the share of the stroke done
φ(t)  = θ + δ · w(t)                                 the direction now
v(t)  = D / (σ √(2π) (t − t0)) · exp(−(ln(t − t0) − μ)² / (2σ²))
p(t)  = p0 + Σ (D/δ) · (sin φ − sin θ, cos θ − cos φ)    (D · w · (cos θ, sin θ) as δ → 0)
```

The position is in closed form, so nothing is integrated or smoothed. A stroke between two targets
a chord *L* apart at angle *α* has `D = L · (δ/2) / sin(δ/2)` and `θ = α − δ/2`, so once every
stroke is done the pen is exactly on the last target; overlapping strokes (each starts before the
last has stopped) round the corners between. Longer strokes take longer, but much less than in
proportion (`μ` grows with `0.3 · ln L`).

| Set by the person (`handOf(person)`) | Set by the item (`seed`) |
| --- | --- |
| Speed (`mu`) and sharpness (`sigma`) of every stroke | The exact targets, within small offsets |
| Overlap between strokes (`gap`): smooth or angular joins | Each stroke's start time and delay, within the person's range |
| Curvature (`bow`) and slant | A loop's start angle, closure and radius drift |
| Overshoot, lead-ins and flicks | The small arc and rise of a strike or underline |
| A tick's proportions; a loop's strokes, direction and squareness | |
| Pressure ramps and weight | |

The four marks, fitted to a `Fit` (`{ box, unit }`, where `unit` is `--ma-h` in pixels):

- **tick**: a short stroke down and a long one up, sometimes with a lead-in or a flick, drawn at a
  unit size and scaled whole (never stretched) into a square as tall as the box, at its start.
- **loop**: three to five strokes round a unit circle, each an exact arc, starting at an angle from
  the item and ending 15–40° past the start; laid on a superellipse that clears the box's corners,
  drifting outward so the end passes outside the start. The stretch slows the pen on the tight ends
  and speeds it along the long sides, as a hand does (the two-thirds power law), so the speed is
  measured again from the mapped positions.
- **strike** and **under**: one stroke (two on a long line) across the text's middle, or along the
  box's bottom edge, a little past both ends. The model reaches its last target only as time runs
  out, so the end is corrected onto it by a shear that grows smoothly over the last stretch.

Each mark is checked against a keep-out (a loop must not cross the box, a strike must stay in its
line, an underline must stay under the text). A mark that fails is drawn again from the next
variation of the item (`item#1`, `item#2`…, and for a loop a little wider), so the result is still
the same every time. Nothing calls `Math.random`.

### Functions

```ts
function mark(shape: Shape, fit: Fit, person: string, item: string): Trace;
function trace(strokes: Lognormal[], start?: [number, number], dt?: number): Trace;   // dt default 1/240 s
function handOf(person: string): Hand;
function fromPath(path: PathPoint[], fit: Fit): Trace;
function pressures(tr: Trace, hand?: Pick<Hand, 'rampIn' | 'rampOut'>): number[];
function tickWidth(height: number, unit: number): number;
function hash(s: string): number;           // FNV-1a
function prng(seed: number): () => number;  // mulberry32, warmed up
function erf(x: number): number;
const MIN_WIDTH = 1.5;   // the narrowest a line should be drawn, px, so its thin ends still show
```

| Function | Returns |
| --- | --- |
| `mark` | The pen's path for a shape in a box: `{ points: { x, y, t, v }[], duration, plan }`, sampled every 1/240 s, with position in CSS pixels, time in seconds and speed in pixels a second. The same inputs always give the same trace. |
| `trace` | The path of a list of strokes from a start point, in closed form. Its `plan` (`{ strokes, start }`) keeps a copy of the strokes and the start point: the model's own space, before `mark` fits the trace to its box (a tick at 100 units, a loop on the unit circle, a strike or underline in the box's pixels before its end is landed). |
| `handOf` | The hand a person seed fixes. |
| `fromPath` | A trace from an outside path (a learned model's, a recorded gesture's): `[x, y, t?, p?]` with `x` and `y` as shares of the box and `t` in seconds (default 120 points a second). Speed is measured from the positions; `p`, where given, is used as the pressure. |
| `pressures` | A pressure from 0 to 1 at each sample: slow is heavy, fast is light, rising as the pen lands and falling as it lifts (`rampIn`, `rampOut`, as shares of the mark's time). A sample's own `p` wins. |
| `tickWidth` | How wide a tick in a box this tall is, so a host can make room for it. |

```js
import { mark, pressures } from 'ma/core/hand.js';
const tr = mark('loop', { box: { x: 0, y: 0, width: 160, height: 26 }, unit: 13 }, 'sam', 'r-5521');
const p = pressures(tr);   // one pressure per sample, 0 to 1
```

## ink-renderer

**ma ships no ink renderer and draws no ink: an app must install one** for its hand-drawn marks to
show. A renderer is anything that turns a stroke into pixels or SVG: a brush, an ink or paper
simulation, a WebGL simulation that returns pixels, or SVG drawn as it is or cached on a canvas.
Every hand-drawn mark in ma goes through it: [`ma-coachmark`](./components.md#ma-coachmark)'s
strokes (kind `stroke`), [`ma-mark`](./components.md#ma-mark)'s highlighter band (kind `band`) and
[`ma-row`](./components.md#ma-row)'s `mark` progress stroke (kind `progress`). ma computes the mark
(its centreline in time with speed and pressure, its box, its colour by role, the theme, reduced
motion and forced colours), keeps the clock and fires its events; the renderer gives the frame.
Plain TypeScript, no Lit, no dependencies.

With no renderer the coachmarks and the band show nothing. Nothing is lost for anyone: they are
`aria-hidden` decoration, and their meaning is always in words beside them. A row's progress is
information, not decoration, so `ma-row mark` with no renderer (or a failing one) shows its
ordinary bar instead. ma ships one renderer as its own entry point, light ink
([`ma/ink/lite`](ink-lite.md)), which no component imports; ma's own docs, site and Storybook install it.

```ts
type InkKind = 'stroke' | 'band' | 'progress';
type InkTone = 'person' | 'check' | 'highlight' | 'live' | 'overrun';
interface InkSample { x: number; y: number; t: number; v: number; p: number }
interface InkStroke {
  points: readonly InkSample[]; start: number; duration: number;
  width: number; min: number; box: Box; plan?: Plan;
}
interface InkMark {
  element: HTMLElement; kind: InkKind; shape?: Shape; progress?: number; tone: InkTone;
  colour: string; surface: string; strokes: readonly InkStroke[]; duration: number;
  width: number; height: number; dpr: number; theme: 'light' | 'dark';
  reducedMotion: boolean; forcedColors: boolean; seed: number;
}
interface InkFrame { t: number; final: boolean; canvas: HTMLCanvasElement; context: CanvasRenderingContext2D; signal: AbortSignal }
type InkPixels = HTMLCanvasElement | OffscreenCanvas | ImageBitmap;
type InkSvg = SVGSVGElement | string;   // an <svg> element, or its markup
type InkResult = InkPixels | InkSvg;
interface MaInkRenderer {
  frame(mark: InkMark, frame: InkFrame): InkResult | Promise<InkResult>;
  timeout?: number;            // ms of silence while a frame waits, default 1000 (first answer: 60 s)
  settle?: number;             // s the ink takes to settle after the pen lifts, default 0, at most 2
  release?(mark: InkMark): void;
}
function setInkRenderer(r: MaInkRenderer | null): void;
function inkRenderer(): MaInkRenderer | null;
```

### The mark

| Field | Meaning |
| --- | --- |
| `element` | The element drawing it, to read more styles from. A renderer must not change it. |
| `kind`, `shape` | Which mark. `shape` (`tick`, `loop`, `strike`, `under`) is set for kind `stroke` only. |
| `progress` | For kind `progress`: how far the run has come, 0 to 1. The frame is the drawn part of the rule. |
| `tone` | The colour role, by its word: `person` (colour B), `check` (colour A), `highlight` (colour A tinted toward white, behind text), `live` (the live colour as text uses it), `overrun` (colour A). |
| `colour`, `surface` | The role's colour, resolved (`rgb()` or `#rrggbb`), and the surface under it. A band's colour is already tinted and mixed toward the surface by `--ma-mark-opacity`, so text over it stays 4.5:1; the others are at least 3:1 on the page in both themes. In forced colours it is the system's text colour (`CanvasText`). |
| `strokes` | One per continuous stroke: a coachmark's strike has one per line of text (up to five), a band one per line box, the others one. Each has its centreline `points` in the frame's CSS pixels, with `t` in seconds from the stroke's own `start`, `v` in pixels a second and `p` the pressure from ma's model (0 to 1: slow is heavy, fast is light, rising as the pen lands and falling as it lifts); its `start` and `duration` in the mark's time; the widest and narrowest line (`width`, `min`, CSS px); the `box` it marks in the frame's pixels; and, for a modelled stroke, the `plan` it was computed from. A band's or a progress stroke's centreline is a level pen stroke from the same model, its ends inside its box. |
| `duration` | The whole mark's time in seconds; strokes follow each other. A frame at `t >= duration` is the finished mark. |
| `width`, `height`, `dpr` | The frame's size in CSS pixels, and the device pixel ratio; the pixels are `width·dpr` by `height·dpr`. |
| `theme` | `light` or `dark`, from the element's computed `color-scheme`. |
| `reducedMotion` | `true` when `tokens.css` has collapsed `--ma-t4`: only the finished mark is asked for. |
| `forcedColors` | `true` in forced colours. `colour` is then the system's text colour; the renderer decides how to draw. A plain line in that colour is the safe choice, and a band (kind `band`) must not be filled behind the text in it, or the text disappears: draw it as a thin line under the text (`box`'s bottom edge) instead. |
| `seed` | A 32-bit number for any grain or noise, the same for the same mark every time: from `person` and `seed` for a coachmark, from `seed` for a band; every progress stroke shares one. |

A stroke's `plan` is the [hand](#hand)'s `Plan`: its `Lognormal` strokes (`t0`, `mu`, `sigma`, `D`,
`theta`, `delta`, as in the formulas there) and the pen's start, in the model's own space before
the mark was fitted to its box (a tick at 100 units, a loop on the unit circle, a strike or
underline in the box's pixels before its end was landed). It is there for a renderer that wants to
re-sample the stroke itself; the `points` already carry its time, speed and pressure. `Box`,
`Shape`, `Plan` and `Lognormal` come from `ma/core/hand.js`.

The same `InkMark` object is passed for every frame of one drawing, so a renderer can keep state
per mark in a `WeakMap`. A new object means the mark was fitted again (a resize, a font load, a
new seed, a theme change); `release(mark)` is called for the old one.

### Frames

`frame(mark, { t, final, canvas, context, signal })` draws the mark as it stands at `t` seconds of
the model's time. `canvas` is a fresh, cleared canvas of the frame's pixel size and `context` its
2D context, scaled so one unit is one CSS pixel: draw into it and return it, or return pixels
of your own (a canvas, an `OffscreenCanvas` or an `ImageBitmap`), which ma scales to the frame, or
return SVG. The canvas is made only when `canvas` or `context` is first read, so a renderer that
answers with SVG allocates none. It may answer at once or with a promise. `signal` aborts when the
frame is no longer wanted.

SVG is an `<svg>` element or its markup (a string starting `<svg`), its user units the frame's CSS
pixels (`viewBox="0 0 width height"`); ma shows it over the whole frame, at the frame's CSS size, and
the browser draws it at the screen's resolution. A renderer may return the same element for every
frame of a mark, changed in place: ma places it once, and the element is on screen as soon as it is
changed, so change it only in `frame()`. Markup is parsed into an element; like the renderer's own code, it is trusted, not sanitised.
Give it presentation attributes, not `style` attributes, which a strict `style-src` drops. A
coachmark shows the `<svg>` in its canvas's place (part `ink`, `aria-hidden`, the canvas hidden), so
an app styling `::part(ink)` styles either; a band and a progress stroke are shown as an SVG `data:`
URL background, so ids in it need be unique only within it. Every consumer handles both kinds, and a
renderer may answer one frame with pixels and the next with SVG.

- `ma-coachmark` asks for frames along its reveal, on its own clock (one second of the model's
  time is `--ma-t4`). If the renderer has a `settle`, it goes on asking for that long after the pen
  lifts, so the ink can be shown settling (drying), with `final: false`; then it asks for the finished
  mark (`final: true`, from the duration plus `settle`). `ma-drawn` fires and `draw()` resolves then.
  A still mark (on connect, on a refit) and any mark under reduced motion ask only for the finished one. One frame is in flight at a time: while a promise is
  pending, ma keeps only the latest time wanted and asks for it next, and pixels from an older fit
  are dropped. `ma-drawn` and `draw()` keep ma's clock and do not wait for the renderer's answers.
- `ma-mark` and `ma-row` ask only for the finished mark, again when it is fitted again: a band
  when its lines move (a rewrap, a font loading, a new size, new text, a mark that was hidden being
  shown), a progress stroke when it comes to rest after growing or the row resizes; both on a theme
  or forced-colours change. Their frame is shown as a `data:` URL background (pixels as a PNG, SVG
  as it is), which the [strict CSP](../how-to/serve-under-a-strict-csp.md) already allows.
- No element asks again when only the device pixel ratio changes (a window moved to another
  screen, or a zoom that changes no element's size): pixels drawn for the old ratio are scaled, and SVG is drawn again by the browser
  at the new resolution, its contents as they were made for the old ratio. A refit (a resize, a theme
  change) asks again at the new ratio.

### When a renderer fails

A renderer that throws, rejects, returns anything that is neither pixels nor SVG, or answers no frame
for `timeout` ms while one is waited for has failed that frame: the time runs from when the frame was asked for, and
starts again whenever the same renderer answers any frame, so marks queued behind one another do not fail while it is
working through them. Before its first answer a renderer has 60 s (or `timeout`, if longer), since that wait has
its own start in it, such as a worker to download; one that never answers fails only then. A coachmark is then hidden and asked only for its finished
frame, at the end of its reveal (so one slow frame does not blank it); a band is hidden; a row's
progress goes back to its ordinary bar. Each is asked again when it is fitted again (a resize, a
new seed, a theme change, a new renderer). ma's clock goes on (`draw()` resolves and `ma-drawn`
fires on time). Until a renderer's first pixels arrive the mark shows nothing. The pixels are
`aria-hidden`.

### Choosing the renderer

`setInkRenderer(r)` installs one renderer for every mark on the page; the marks already on it draw
again, still (no reveal), with it, and `setInkRenderer(null)` removes it (the marks show nothing).
Each element's own `renderer` property wins: unset (`undefined`) uses the page's, `null` draws
nothing.
`inkRenderer()` returns the page's renderer.

The other exports are what the elements use, for an app's own element that wants the same hook:
`rendererFor(own)` (the renderer an element draws with), `forcedColors()`, `inkFrame(r, mark, t,
out, { signal? })` (one frame: `true` once pixels are in `out`, the `<svg>` element to show in its
place when the renderer answered with SVG, or `false`; at once or as a promise; type `InkShown`),
`inkImage(r, mark, signal?)` (the finished mark as a CSS `url()` of a PNG or an SVG, or `null`), `settleOf(r)` (a renderer's `settle`, read from 0 to 2 s), `levelStroke(box, item, start, min?)` (the level stroke a band
is drawn with), `themeOf(el)`, `motionCollapsed(el)`, and `useInk(u)`/`forgetInk(u)` (call
`u.inkChanged()` when the page's renderer changes).

### Light ink

`ma/ink/lite` is a renderer made of SVG filters, with no WebGL: install it with
`setInkRenderer(inkLite())`. It answers with pixels from a canvas it caches each mark's picture in
(the default), or with SVG and no canvas (`inkLite({ output: 'svg' })`). Its options, cost, limits and CSP needs are in [ink-lite.md](ink-lite.md).

```js
import { setInkRenderer } from 'ma/core/ink-renderer.js';
import { inkLite } from 'ma/ink/lite';
setInkRenderer(inkLite());
```

## events

Events in time, as `<ma-history>` and `<ma-tick-rule>` take them.

```ts
interface TimedEvent { time: number | string | Date; state?: string }
function timeOf(t: number | string | Date): number
function spanOf(events: readonly TimedEvent[]): { from: number; to: number } | null
function given(v: number | string | Date | undefined): number | undefined
```

- `timeOf()` turns a time into ms since the epoch: a number as it is, a numeric string as a number,
  an ISO date or a `Date` through `Date`.
- `spanOf()` gives the earliest and latest event times, or `null` for no events. It loops, so it
  takes any number of events.
- `given()` is `timeOf()` for an optional attribute: `undefined` when it is unset or empty.

```js
import { spanOf } from 'ma/core/events.js';
spanOf([{ time: '2026-12-01T10:00Z' }, { time: 1764583200000 }]);   // { from: …, to: … }
```

## See also

- [Components](./components.md)
- [Motion](../explanation/motion.md)
- [Foundation](../explanation/foundation.md)

## Checks (`ma/core/checks.js`)

Measures a page as the browser renders it, for an app's own tests or a page's console. The same
helpers back ma's tests.

| Export | Returns |
| --- | --- |
| `checkPage(root = document.body, { floor = 4.5 })` | `Finding[]`, empty when the page passes: text under the contrast `floor` against its backdrop; an ma component (`ma-*`) or part (`.ma-*`) whose height isn't a whole number of half-baselines; the page scrolling sideways, or an element reaching past the window. See [what it skips](#what-checkpage-skips). |
| `onRhythm(el)` | `{ height, h, units, ok }`: whether `el` is a whole number of half-baselines tall. |
| `halfBaselinePx(el?)` | `--ma-h` in px. |
| `contrast(a, b)` | The WCAG ratio of colour `a` (text, an edge) on background `b`. Alpha counts: `b` is laid over white, `a` over that. |
| `backdrop(el)` | The colour behind `el`: its own and its ancestors' backgrounds, laid over each other. |
| `token(el, name)` | The colour a custom property resolves to on `el`. |
| `rgb(c)`, `over(top, under)`, `luminance(c)` | Colour helpers. `rgb(c)` reads any CSS colour (`oklab()`, `lch()`, `color(display-p3 …)`, a name) as sRGB `[r, g, b, alpha]`, clipping what falls outside sRGB. |

The colour helpers throw on a string that is no colour, so it can't pass a check.

### What `checkPage` skips

`aria-hidden` hides from a screen reader, not from the eye: text in it is measured for contrast, and
ma parts in it for rhythm, like any other. It skips:

- **What isn't rendered:** `display: none`, `visibility: hidden`, a box with no width or height.
- **Contrast of text nobody sees:** wholly transparent text (drawn by something else), or text under
  an ancestor at `opacity: 0`.
- **Overflow of `aria-hidden` elements:** decoration hangs past the window's edge by design. If it
  makes the page scroll sideways, that is still found.
- **Overflow inside a box that scrolls or clips sideways,** or under `data-ma-bleed`.
- **Rhythm of inline and short boxes,** which sit on their line, and of a part marked `data-ma-free`.

Text in layers that multiply over each other (`ma-mix`) is judged by the colour they make together.
Contrast is read from computed colours: images, gradients and partial opacity aren't taken into
account.

A `Finding` is `{ check: 'contrast' | 'rhythm' | 'overflow', element, detail }`; each `detail` ends
with where to read on, ma's guide and its design review skill. Mark a deliberate
break (something hung past the edge on purpose) `data-ma-bleed`, and a part an app sizes freely
`data-ma-free`; the checks skip them.

```js
import { checkPage } from 'ma/core/checks.js';
expect(checkPage().map(f => f.detail)).to.deep.equal([]);
```

