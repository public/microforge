# Move between pages

Give your pages ma's page transitions: the page you leave dims and fades, the next comes up,
rising when you go deeper and settling when you go back; a header you mark stays still; the
label of the link you followed becomes the next page's title; and a marker in the margin stays on
what you followed, from one page to the next and back. At the end this works between
separate HTML documents, and inside a single-page app on navigation.

The attributes and functions are in the [core reference](../reference/core.md#rooms); what each
movement means is in [motion](../explanation/motion.md#moving-between-pages).

## Before you start

- The pages are on the same origin. Cross-document transitions need a browser with cross-document
  view transitions (Chromium-based browsers, today); other browsers navigate as usual.
- A transition needs both pages to opt in, which `rooms.css` does. Chromium (seen in 156) logs
  `InvalidStateError: … ViewTransition opt-in disabled` in the page a link leads to when that page,
  on the same origin, doesn't opt in, and also skips the transition with that error when the page's
  stylesheet arrives late. Where a stylesheet can arrive late, or a page doesn't load `rooms.css`,
  put the opt-in inline in its `<head>`:

  ```html
  <style>@view-transition{navigation:auto}</style>
  ```

  A [strict CSP](serve-under-a-strict-csp.md) allows exactly that text by its hash:
  `style-src 'self' 'sha256-SREix9zPMZHrSuo8zRSjb672r1gsHIh96MJuaZq6iJo='`.
- Reduced motion needs nothing from you: ma's tokens make the transition almost instant.

## Between separate pages

1. **Load the styles and the script on every page.** `rooms.css` is not part of `ma.css`. The
   script installs itself when imported.

   ```html
   <link rel="stylesheet" href="node_modules/ma/src/ma.css">
   <link rel="stylesheet" href="node_modules/ma/src/styles/rooms.css">
   <script type="module" src="app.js"></script>
   ```

   ```js
   // app.js
   import 'ma/core/rooms.js';
   ```

2. **Give each page its depth** on `<html>`. Going to a higher number is deeper, a lower number is
   back, the same number is across.

   ```html
   <!-- runs.html: the list -->
   <html lang="en" data-ma-depth="1">
   <!-- run.html: one run -->
   <html lang="en" data-ma-depth="2">
   ```

3. **Mark what stays still.** Put `data-ma-corridor` on the header that is the same on every page.
   It does not move during the transition.

   ```html
   <header data-ma-corridor>…</header>
   ```

4. **Mark each page's title** with `data-ma-title`:

   ```html
   <ma-headline size="2" data-ma-title>#4812</ma-headline>
   ```

5. **Mark the links that carry their label into the next page's title.** Add `data-ma-door` to a
   link with an `href` (an `<a>` or an `<ma-row href>`). Put `data-ma-door-label` on the part that
   becomes the title; without it, the whole link does.

   ```html
   <ma-row state="passed" href="run.html?id=4812" data-ma-door>
     <span slot="id" data-ma-door-label>#4812</span>main
   </ma-row>
   ```

   Going back the same way (the back button, or a link to the same URL), the title returns into
   the label. Titles move only through these links: between other pages the whole page changes and
   titles don't move.

## Keep a marker on what you followed

Going deeper from an item (a run, then its failed job, then the line of its log that says why), a
marker in the margin moves to the same thing in the next page, and back to the item you went
through when you return.

1. **Give each item you can follow a key** with `data-ma-follow`. The same thing gets the same key
   on every page; in a page that shows the parts of what you opened, the part that continues it
   (the job where the run failed) gets the run's key.

   ```html
   <!-- runs.html (depth 1) -->
   <ma-row state="failed" href="run.html?id=4182" data-ma-door data-ma-follow="4182">…</ma-row>
   <!-- run.html?id=4182 (depth 2): the failed job continues the run -->
   <ma-row state="passed" href="job.html?id=4182&job=build" data-ma-follow="4182/build">build</ma-row>
   <ma-row state="failed" href="job.html?id=4182&job=migrate" data-ma-follow="4182">migrate</ma-row>
   <!-- job.html (depth 3): the line that says why -->
   <p data-ma-follow="4182">error: lock timeout after 600 s on table invoices</p>
   ```

   Nothing else is needed: going through an item (clicking a link in it, or pressing Enter on it)
   remembers its key, and each page marks the item with the key you followed. Coming back, the
   item you went through is marked, whichever way you came back.
2. **If a script draws the items**, make it render-blocking and call `follow()` once they are
   drawn, so they are there when the page comes up and the marker can move to them. Make the
   script that imports `ma/core/rooms.js` render-blocking too.

   ```html
   <script type="module" src="app.js" blocking="render"></script>
   ```

   ```js
   import { follow } from 'ma/core/rooms.js';
   drawJobs();
   follow();
   ```

3. **Keep the item's `::after` free**: the marker is drawn there. On anything other than an
   `ma-row`, the marker starts at the item's top; set `--ma-follow-top` (a whole number of
   `--ma-h`) if its first line is lower.

The marker is drawn, and hidden from assistive technology; the followed item gets
`aria-current="true"` instead. Say where the person is in words too: a trail of the pages above
this one, for example. When the person moves by keyboard, focus goes to the followed item.

## In a single-page app

Use `transition()` when the app changes view on navigation: going into an item, coming back out,
switching places. Never use it for a data refresh, a filter or a sort.

1. **Load `rooms.css`** as above, and keep `data-ma-corridor` on the header.
2. **Wrap the view change in `transition()`**, with the direction as `type` (`'deeper'`, `'back'`
   or `'across'`). The update function changes the DOM; return a promise if the change is
   asynchronous (for example a Lit element's `updateComplete`).

   ```js
   import { transition } from 'ma/core/rooms.js';

   await transition(() => showSettings(), { type: 'across' });
   ```

3. **To carry a label into the new view's title**, pass the label as `door`. `transition()` names
   it in the old view and, after `update`, names the new view's `[data-ma-title]`. Going back, pass
   the title as `door` and, as `to`, a function that finds the label it returns to:

   ```js
   import { transition } from 'ma/core/rooms.js';

   // Into a run: the row's label becomes the run's title.
   const openRun = id => transition(() => showRun(id), {
     type: 'deeper',
     door: view.querySelector(`ma-row[href="#${id}"] [data-ma-door-label]`),
   });

   // Back to the list: the title goes back into the row's label.
   const backToList = id => transition(showList, {
     type: 'back',
     door: view.querySelector('[data-ma-title]'),
     to: () => view.querySelector(`ma-row[href="#${id}"] [data-ma-door-label]`),
   });
   ```

   `showRun` and `showList` are your own functions that render the view. If they render
   asynchronously, return their promise from `update`, so `to` runs after the new view is there.

4. **To keep a marker on what you followed**, give items keys with `data-ma-follow` as for separate
   pages. `transition()` marks the followed item after `update`, and moves `data-ma-depth` one step
   for `'deeper'` and `'back'` unless `update` set it. Clicking a link in an item remembers its
   key; if your app goes deeper some other way, call `through(item)` before `transition()`.

## Check it worked

1. Follow a link marked `data-ma-door`. The page you leave dims and fades, the next rises a little
   as it comes up, the marked header stays still, and the link's label moves into the title.
2. Go back. The new page settles down from above, and the title moves back into the label.
3. To watch slowly, open DevTools, **More tools**, **Animations**, and set the speed to 10%.
4. In the console of a page you reached through such a link,
   `document.documentElement.dataset.maDoorFrom` is the path you came from.
5. Open an item with `data-ma-follow`, then go back. The dots in the margin move to the same thing
   on the next page, if it has one, and back to the item you opened. On a failed row they end one
   dot short of its bar.
6. With **Emulate CSS media feature prefers-reduced-motion** set to `reduce` (DevTools,
   **Rendering**), the change is immediate, and the marker is simply there.
