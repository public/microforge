# Develop ma

Set up a checkout of ma and run everything its CI runs: install, type check, build, the tests in
headless Chrome, the docs with live reload, the Storybook and the site. At the end you can change
ma and know the change passes before you push it.

## Before you start

You need Node.js 22 or later, and Chrome or Chromium for the tests.

## Install

```sh
npm install
```

Light ink comes from the `wet-ink` package, pinned in `package.json` to a commit of
[Wet Ink](https://github.com/public/pen). The pin is the full id of a commit on `main` of
[public/pen](https://github.com/public/pen) on GitHub. It keeps installing while that `main` contains the
commit, however far `main` moves on. Don't pin another copy of the repository: it uses SHA-256 object names,
and npm fails to fetch (`mismatched algorithms`) a commit that only a ref other than a branch or tag points
at, as some copies add to each merged commit.

The Storybook has its own `package.json`; install it only when you need it (see below).

## Type check

```sh
npm run typecheck
```

This checks the sources (`src/`), the tests (`test/`) and the stories (`storybook/stories/`). It
emits nothing.

## Build

```sh
npm run build
```

This compiles `src/` into `dist/`: JavaScript with `.d.ts` types, which is what apps import
(`ma/elements/…`, `ma/components/…`, `ma/core/…`) and what the docs pages load. `dist/` is not
committed. Run the build again after changing a `.ts` file. `npm pack` builds it first (the
`prepack` script), so a package file always has `dist/`; so does `npm install` (the `prepare`
script), which is how an install from ma's git URL gets `dist/`, and why a plain `npm install` in
this checkout builds too (CI installs with `--ignore-scripts`).

The stylesheets and fonts are not built: apps use `src/ma.css`, `src/styles/` and `src/fonts/`
as they are.

## Test

```sh
npm test
```

The tests run in headless Chrome with web-test-runner, from the TypeScript sources, with
`ma.css` loaded first as on a page. They expect Chrome at `/usr/bin/google-chrome`; point
`CHROME_PATH` at another Chrome or Chromium binary:

```sh
CHROME_PATH=/path/to/chromium npm test
```

The console shows "Lit is in dev mode" once; that is expected. Every other line of browser output
is worth reading.

After changing a token's value, regenerate `DESIGN.md` (ma's tokens in the format impeccable's
detector reads; a test fails until it matches):

```sh
npm run design-md
```

## Serve the docs

```sh
npm run serve
```

This builds, then serves the repository and opens `docs/` in your browser. The example pages
built from ma start at `docs/rooms.html`; the configure page (`docs/configure.html`) changes the
scale, grid and colours live. The pages load `dist/` (and Lit through an import map), so after
changing a `.ts` file run `npm run build` and reload the page. The server does not reload the page
for you.

## Run the Storybook

```sh
cd storybook
npm install
npm run storybook   # http://localhost:6006
```

The toolbar switches the theme (system, light, dark), touch size (`--ma-control: 4`) and the
structure overlay; the viewport menu has the phone (390) and desktop (1440) widths a review uses.
The stories import ma straight from `../src`, so they need no build.

For a static copy in `storybook/dist`:

```sh
npm run build
```

## Build the site

```sh
npm run site
```

This builds `dist/`, then `scripts/site.mjs` writes the homepage, the docs (the example pages and
these Markdown pages) and the Storybook into `dist-site/`, with every page's script bundled and a
strict CSP in every page. ma's own pages also opt in to view transitions in an inline `<style>`,
which the CSP allows by its hash. It needs the Storybook installed; leave the Storybook out with:

```sh
npm run site -- --no-storybook
```

The build stops with an error if a page in `site/` or `docs/` has an inline script or a `style`
attribute. To look at the result, serve `dist-site/` with any static server:

```sh
npx web-dev-server --root-dir dist-site
```

The site's own links are relative, so it works at a host's root and below a path. Check the built
site (with the Storybook in it) with:

```sh
npm run check:site
```

It fails on a link to `/` or out of the site, a link to a file that isn't there, a page without
its CSP, and a page that doesn't opt in to view transitions (ma's own pages inline, under a CSP that
allows it).

```sh
npm run check:width
```

This one opens every page of the built site's docs in Chromium (`CHROME_PATH`) 320px wide, and
305px wide, what a classic scrollbar leaves of a 320px window. It fails on a page that scrolls sideways and on a
corridor that cuts off a link.

## How the site goes live

A push to main runs `.github/workflows/pages.yml` on GitHub, which builds the site, checks it and
publishes it at https://public.github.io/ma/. It can also be run by hand there.

GitHub Pages sends no headers of ours, so the CSP is a `<meta>` tag that `scripts/site.mjs` writes
into each page. Without headers:

- a meta tag can't say `frame-ancestors`, so any site may frame these pages;
- there is no `X-Content-Type-Options: nosniff`;
- the hashed files get no long cache;
- `'self'` means all of `public.github.io`, not only `/ma/`, and the pages share that origin's
  storage.

## CI

CI runs `.mf/workflows/ci.yml` with Node and a headless Chromium. It installs offline, from the
lockfile:

```sh
npm ci --offline --ignore-scripts
npm run typecheck
npm run build
npm run check:reference
npm run check:type
npm run check:package
npm test
(cd storybook && npm ci --offline --ignore-scripts)
node scripts/site.mjs
npm run check:site
npm run check:width
```

`check:reference` fails if docs/reference/components.md leaves out a component or anything one
declares (an attribute or property, slot, CSS part or custom property). `check:package` packs a
fresh copy of the checkout and fails unless `dist/` and every exported path, `ma/ma.css` among
them, are in the package, with the [guide to building with ma](build-a-screen.md), the design review
skill, [use ma in an app](use-ma-in-an-app.md) and everything they link. Run the same commands before you push.

## Check it worked

- `npm run typecheck` prints nothing after its command line.
- `npm test` ends with "all tests passed" and `0 failed`.
- With `npm run serve` running, `docs/runs.html` shows rows moving and a field that refuses an
  empty branch.

When you add something to ma, see [Add a part to ma](add-a-part-to-ma.md).
