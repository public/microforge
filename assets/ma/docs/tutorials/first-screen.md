# Your first screen on ma

In this tutorial you build one small, working screen with ma: the list of a CI service's runs. It
has a page headline, rows that show each run's state and progress, a field that refuses a bad
branch name and says why, and a button that starts a new run. The page follows the system's light
or dark setting, and at the end you turn on the structure overlay to see the columns and baselines
everything sits on. It takes about twenty minutes.

You need Node.js 22 or later, a checkout of ma's repository, and a recent Chrome, Edge or other
Chromium browser (ma uses subgrid, `pow()` in CSS and view transitions).

## 1. Where ma comes from

ma is not published to a registry. npm installs it straight from [its git repository](https://github.com/public/ma), and builds
its components (TypeScript, compiled into `dist/`) as it installs, so there is nothing to do first.
If you have a checkout of ma instead, `npm pack` in it makes a package file (`ma-0.0.0.tgz`, built
the same way) that you can install in place of the repository's address below.

## 2. Start a project

Make the project and install ma, Lit (which ma's components are built on) and a development
server:

```sh
mkdir runs-screen
cd runs-screen
npm init -y
npm install "git+https://github.com/public/ma.git" lit
npm install --save-dev @web/dev-server
```

(From a packed checkout instead: `npm install ../ma/ma-0.0.0.tgz lit`.)

`node_modules/ma/` now holds ma's stylesheets (`src/`) and its compiled components (`dist/`). The
stylesheet is always `node_modules/ma/src/ma.css` for a `<link>`, and `ma/ma.css` for a bundler or
a CSS `@import` that follows the package's exports.

## 3. An empty page on ma

Create three files.

<!-- file: index.html -->
```html
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Runs</title>
  <link rel="stylesheet" href="node_modules/ma/src/ma.css">
  <link rel="stylesheet" href="app.css">
  <script type="module" src="app.js"></script>
</head>
<body>
  <main class="ma-grid">
    <p>Runs will go here.</p>
  </main>
</body>
</html>
```

<!-- file: app.css -->
```css
/* This screen's own styles. */
```

<!-- file: app.js -->
```js
// This screen's own script.
```

`ma.css` brings in everything global: ma's fonts, its tokens, the page surface and the grid.
`main.ma-grid` is the page's grid: twelve columns between two margins.

Start the server:

```sh
npx web-dev-server --node-resolve --watch
```

Open http://localhost:8000/. You see "Runs will go here." in a serif face, inset from the left by
the page margin, on an off-white page, or a near-black one if your system is set to dark. Leave
the server running: with `--watch` it reloads the page when you save a file.

## 4. A headline

Replace `index.html` and `app.js`:

<!-- file: index.html -->
```html
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Runs</title>
  <link rel="stylesheet" href="node_modules/ma/src/ma.css">
  <link rel="stylesheet" href="app.css">
  <script type="module" src="app.js"></script>
</head>
<body>
  <main class="ma-grid">
    <ma-headline size="2">Runs</ma-headline>
  </main>
</body>
</html>
```

<!-- file: app.js -->
```js
import 'ma/elements/ma-headline.js';
```

Importing `ma/elements/ma-headline.js` registers the `<ma-headline>` element. The development
server's `--node-resolve` turns `ma/…` and `lit` into paths inside `node_modules`.

You see "Runs" in large display type. Its height is a whole number of baselines.

The browser's console shows one warning, "Lit is in dev mode". The development server picks Lit's
development build, which checks more as you work; a bundled production build does not print it.

## 5. The list of runs

Add the runs. Replace `index.html`, `app.css` and `app.js`:

<!-- file: index.html -->
```html
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Runs</title>
  <link rel="stylesheet" href="node_modules/ma/src/ma.css">
  <link rel="stylesheet" href="app.css">
  <script type="module" src="app.js"></script>
</head>
<body>
  <main class="ma-grid">
    <ma-headline size="2">Runs</ma-headline>
    <div class="ma-sub runs" id="runs">
      <ma-row state="queued"><span slot="id">#4814</span>docs/install<span slot="sub">→ staging</span><span slot="end">waiting</span></ma-row>
      <ma-row state="running" progress="60"><span slot="id">#4813</span>feat/lit-tokens<span slot="sub">→ eu-west</span><span slot="end">27 s</span></ma-row>
      <ma-row state="passed"><span slot="id">#4812</span>main<span slot="sub">→ eu-west</span><span slot="end">3 min</span></ma-row>
      <ma-row state="failed"><span slot="id">#4811</span>fix/rhythm<span slot="sub">→ staging</span><span slot="end">41 s</span></ma-row>
    </div>
  </main>
</body>
</html>
```

<!-- file: app.css -->
```css
/* This screen's own styles. */
.runs { margin-top: var(--ma-lh); }
```

<!-- file: app.js -->
```js
import 'ma/elements/ma-headline.js';
import 'ma/elements/ma-row.js';
```

Every child of `.ma-grid` spans its twelve columns. `ma-sub` makes the list a subgrid, so each
`<ma-row>` lays its parts on the page's own columns, even from inside its shadow root. The
margin above the list is `--ma-lh`, one baseline.

You see four rows, each two baselines tall:

- a hollow circle for the queued run;
- a turning arc for the running one, with its rule filled 60% in the live colour;
- a filled circle for the passed run;
- a triangle for the failed run, with a short bar outside the columns to its left.

The ids, targets and times are in a monospace face (what the machine reports); the branch names
are in the interface face.

## 6. A field that refuses, and a button that starts a run

Add a form above the list. Replace all three files:

<!-- file: index.html -->
```html
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Runs</title>
  <link rel="stylesheet" href="node_modules/ma/src/ma.css">
  <link rel="stylesheet" href="app.css">
  <script type="module" src="app.js"></script>
</head>
<body>
  <main class="ma-grid">
    <ma-headline size="2">Runs</ma-headline>
    <form class="ma-form start" id="start">
      <ma-field label="Branch" name="branch" required pattern="[\w.\-]+(/[\w.\-]+)*"
        placeholder="feat/tokens"
        message-missing="Name a branch to run"
        message-mismatch="Use letters, digits, . - _ /"></ma-field>
      <div class="ma-form-actions"><ma-button type="submit">Start run</ma-button></div>
    </form>
    <div class="ma-sub runs" id="runs">
      <ma-row state="queued"><span slot="id">#4814</span>docs/install<span slot="sub">→ staging</span><span slot="end">waiting</span></ma-row>
      <ma-row state="running" progress="60"><span slot="id">#4813</span>feat/lit-tokens<span slot="sub">→ eu-west</span><span slot="end">27 s</span></ma-row>
      <ma-row state="passed"><span slot="id">#4812</span>main<span slot="sub">→ eu-west</span><span slot="end">3 min</span></ma-row>
      <ma-row state="failed"><span slot="id">#4811</span>fix/rhythm<span slot="sub">→ staging</span><span slot="end">41 s</span></ma-row>
    </div>
  </main>
</body>
</html>
```

<!-- file: app.css -->
```css
/* This screen's own styles: only the space between the parts. */
.runs, .start { margin-top: var(--ma-lh); }
```

<!-- file: app.js -->
```js
import 'ma/elements/ma-headline.js';
import 'ma/elements/ma-row.js';
import 'ma/elements/ma-field.js';
import 'ma/elements/ma-button.js';

const form = document.querySelector('#start');
const field = form.querySelector('ma-field');
const list = document.querySelector('#runs');
let nextId = 4815;

function part(slot, text) {
  const span = document.createElement('span');
  if (slot) span.slot = slot;
  span.textContent = text;
  return span;
}

// The browser only sends 'submit' once every field in the form is valid.
form.addEventListener('submit', event => {
  event.preventDefault();
  const row = document.createElement('ma-row');
  row.state = 'running';
  const end = part('end', '0 s');
  row.append(part('id', '#' + nextId++), part('', field.value), part('sub', '→ staging'), end);
  list.prepend(row);
  field.value = '';

  let seconds = 0;
  const timer = setInterval(() => {
    seconds += 1;
    row.progress = seconds * 10;
    end.textContent = seconds + ' s';
    if (seconds === 10) { row.state = 'passed'; clearInterval(timer); }
  }, 1000);
});
```

`<ma-field>` and `<ma-button>` take part in the form like native controls: `required` and
`pattern` are the browser's own validation, and `type="submit"` submits the form. The two
`message-*` attributes are what the field says for each kind of refusal.

`class="ma-form"` lays the form on the page's columns: on a wide screen the field and the button
start where the run names start, and on a phone they take the whole width. The form takes this
from ma's tokens, so `app.css` holds only the space between the form and the list. The
[CSS reference](../reference/css.md#ma-form) shows a form with labels beside their fields.

Try it:

1. Press **Start run** with the field empty. The field shakes once, its outline turns colour A
   (pink by default), and the line under it says "Name a branch to run". No
   row is added.
2. Type `feat tokens` (with a space) and press **Start run**. The field refuses again: "Use letters,
   digits, . - _ /".
3. Start typing. The refusal clears.
4. Enter `feat/tokens` and press **Start run**. A new row appears at the top of the list, its
   rule fills over ten seconds, and it ends as passed.

The message line under the field is always there, empty or not, so a refusal never moves the list.
It holds one line, so keep messages short: on a phone this field is about 28 characters wide.

## 7. Light and dark

You have already done this: ma follows the system's setting, and you have not forced either. To
see the other one without changing your system, open DevTools, press Ctrl+Shift+P (Cmd+Shift+P on
macOS), run **Show Rendering**, and set **Emulate CSS media feature prefers-color-scheme** to
`dark`, then to `light`.

The page, the text, the rules and the state colours all change together. The shapes stay the same.

## 8. See the structure

Add `data-ma-structure` to the `<html>` element in `index.html`:

```html
<html lang="en" data-ma-structure>
```

Save. Over the page you now see:

- twelve tinted columns, inside the margins;
- a line at every baseline and a fainter one at every half-baseline.

Check what sits on them:

- The headline, the field's label and the rows' text sit on baselines.
- The headline starts at the first column: the section edge.
- The field, the button and the run names start at the same later column: the reading edge.
  (In a window narrower than about 900 px, the field and the button start at the section edge
  instead and take the whole width.)
- The state shapes sit in the first column. The failed run's bar is outside the columns, to the
  left of the first one: the one thing on the page that leaves the grid, because it is the thing
  to see.

Make the window narrower than about 900 px. The margins and gutters get smaller and the reading
edge moves one column to the right, and the form widens to the whole width, all from ma's tokens.

Remove `data-ma-structure` again when you have finished looking.

## What you built

A screen whose every size, gap and colour comes from ma's tokens, with no breakpoints or colours
of its own. Next:

- [Configure the tokens](../how-to/configure-tokens.md) to give it your own fonts, colours and scale.
- [Lay out a page](../how-to/lay-out-a-page.md) for the grid, subgrids and the two left edges.
- [Review a screen](../how-to/review-a-screen.md) before you show it to anyone.
- [The foundation](../explanation/foundation.md) explains why everything sits on one grid and
  one baseline, and [voices and colour](../explanation/voices-and-colour.md) why the shapes, faces
  and colours are what they are.
- [Components](../reference/components.md) lists every attribute, slot and token of the elements
  you used.
