# ma, vendored

ma is Alex's design system (repo `ma` on this forge). This folder is a copy of it, unchanged and in
ma's own layout, from ma's main at a8a9320ef0cd48113ef297a7372f3bd933471d5b: `ma.css` and the styles
it imports, the three typefaces and their licence (SIL Open Font License 1.1, in `fonts/`), and, for
whoever builds a screen, ma's `docs/`, design review skill (`skills/`), `LICENSE` and `DESIGN.md`.
No components or JavaScript: mf's pages use ma's tokens, base, layout, controls and parts as CSS,
and mf's web server serves only the stylesheets and fonts. mf's own look (its colours, and what ma's
main doesn't have yet) is `../mf.css`.

How ma says to copy it: [use-ma-in-an-app.md](docs/how-to/use-ma-in-an-app.md). ma's `core/checks.js`
is not copied, as ma builds it: for the page checks, build ma in a clone outside this repository.

To update: in a clone of ma at the commit you want, run `scripts/vendor-ma.sh <that clone>` here
(it copies what it lists and removes what is no longer listed), then change the commit
above and in `THIRD-PARTY-NOTICES.md`. `scripts/ma-behind.sh` says how far this copy is behind.

For whoever builds a page of mf:

- `core/checks.js` in a running page: in a clone of ma outside this repository, `npm ci` builds
  `dist/core/checks.js`; in a Playwright script, answer `**/ui/static/_checks.js` with that file
  (`context.route`), then `(await import('/ui/static/_checks.js')).checkPage()` in the page.
- mf's own pages with data: run your own mf, its `mf.toml` with `[web] origin = "http://localhost:<port>"`,
  `rp_id = "localhost"` and, for CI runs without boxes, `[ci] sandbox = "none"`; sign in with a
  passkey on a virtual authenticator (CDP `WebAuthn.enable`, `WebAuthn.addVirtualAuthenticator`).
- Where ma's skill and docs say `DESIGN.md` they mean `assets/ma/DESIGN.md` (ma's tokens), not the
  `DESIGN.md` at this repository's root (how the forge works).
