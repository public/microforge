---
name: ma
description: A design system for Lit. Hard structure, rare organic moments; colour by role, three voices, one baseline.
colors:
  bg: "#fafaf7"
  fg: "#1d1b36"
  fg-2: "#5a566b"
  rule: "#dedde3"
  raised: "#f0efea"
  a: "#ff48b0"
  a-ink: "#c2006f"
  a-light: "#ff7cc8"
  b: "#0078bf"
  b-ink: "#005f99"
  b-light: "#5cb8ff"
  live: "#ffd23f"
  live-ink: "#8a6200"
  dark-bg: "#121217"
  dark-fg: "#e9e6dd"
  dark-fg-2: "#9a98a6"
  dark-rule: "#2c2c36"
  dark-raised: "#1b1b22"
typography:
  authored:
    fontFamily: '"IBM Plex Serif", "ma serif Georgia", "ma serif Times", "ma serif Noto", Georgia, serif'
    fontSize: '1rem'
    fontWeight: 400
  interface:
    fontFamily: '"IBM Plex Sans", "ma sans Arial", "ma sans Roboto", system-ui, sans-serif'
    fontSize: '0.9416rem'
    fontWeight: 500
  machine:
    fontFamily: '"IBM Plex Mono", "ma mono Menlo", "ma mono Consolas", "ma mono Courier", ui-monospace, monospace'
    fontSize: '0.8349rem'
    fontWeight: 400
  display-r5:
    fontFamily: '"IBM Plex Serif", "ma serif Georgia", "ma serif Times", "ma serif Noto", Georgia, serif'
    fontSize: '2.3038rem'
    fontWeight: 400
    letterSpacing: '-.02em'
  display-r6:
    fontFamily: '"IBM Plex Serif", "ma serif Georgia", "ma serif Times", "ma serif Noto", Georgia, serif'
    fontSize: '3.7275rem'
    fontWeight: 400
    letterSpacing: '-.02em'
  display-r7:
    fontFamily: '"IBM Plex Serif", "ma serif Georgia", "ma serif Times", "ma serif Noto", Georgia, serif'
    fontSize: '6.0311rem'
    fontWeight: 400
    letterSpacing: '-.02em'
  size-tiny:
    fontSize: '0.6971rem'
  size-micro:
    fontSize: '0.7862rem'
  size-small:
    fontSize: '0.8349rem'
  size-label:
    fontSize: '0.8867rem'
  size-control:
    fontSize: '0.9416rem'
  size-body:
    fontSize: '1rem'
  size-large:
    fontSize: '1.062rem'
  size-lede:
    fontSize: '1.272rem'
rounded:
  none: "0"
  r1: "0.3818rem"
  r2: "0.6172rem"
  r3: "1rem"
  round: "50%"
spacing:
  h: "0.8086rem"
  lh: "1.6172rem"
  r1: "0.3818rem"
  r2: "0.6172rem"
  r3: "1rem"
  r4: "1.6172rem"
  r5: "2.6172rem"
  r6: "4.2354rem"
  r7: "6.8535rem"
  b2: "0.7637rem"
  b3: "1.2353rem"
  b4: "2rem"
  b5: "3.2353rem"
  b6: "5.2354rem"
---
# ma

Generated from `src/styles/tokens.css` by `npm run design-md`; don't edit it by hand. These are ma's
default values. An app that sets its own tokens makes its own copy: run the same script with the app's
stylesheet loaded after ma's.

In an app on ma, every colour, font, size, gap and radius comes from a token (`var(--ma-…)`), so a
literal value is drift even when it equals one of these. impeccable's detector flags literals that
aren't in this file:

```sh
npx impeccable detect --json <your styles>
```

Put this file at the app's root (or in its `docs/`): the detector looks for a DESIGN.md above the
files it checks. If its `overused-font` rule flags one of ma's default faces, that's ma's configuration, not a
finding: tell it once with `npx impeccable ignores add-value overused-font "<the font>"` (written
to `.impeccable/config.json`).

How to judge a screen on ma is in `skills/ma-design-review/SKILL.md`.
