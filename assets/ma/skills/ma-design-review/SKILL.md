---
name: ma-design-review
description: >-
  Use when you design, build or review any interface on ma, or one meant to be on ma, in ma's
  repository or in an app that has ma, installed with npm or copied into a folder (a page, a view,
  a component, a form, a restyle of an existing app), before you show it to anyone or merge it. It
  anchors the design in ma's principles, whatever ma is configured to (its fonts, colours, scale
  and grid are tokens): one grid and baseline, a job for every mark, the motion grammar, three
  voices, colour by role, rationed organic moments, rooms, starting from the outcomes a screen
  must give the person using it. It has the checklist, how to check each item, the failure modes
  seen so far, and the review's output format.
---

# Reviewing a design against ma

ma is a design system for Lit. This skill is the bar every screen built on it must clear, in any
configuration. Run it on your own work before you show it. A screen that "uses ma's colours and
fonts" but keeps its own skeleton is **not** on ma; that is the most common failure (see the end).

**Before you follow a link here:** links and paths are in ma's folder (ma's repository,
`node_modules/ma` in an app that installed it, or the folder an app copied it to). If you reached
this skill through a link (from `.claude/skills` or `.agents/skills`), run `realpath` on this file
and resolve from the real one: ma's folder is two levels above its folder.

To build a screen rather than review one, start with ma's guide,
[Building with ma](../../docs/how-to/build-a-screen.md).

## Start here: what a screen should do for the person using it

Design for these first, and judge against them first. The principles and checks after them are how
ma gets there; a screen that follows every rule but misses one of these is not done.

- **They always know where they are, and how to get back.** Each view is a distinct place; going
  into something feels like going deeper, coming back feels like coming back, and what they chose
  carries through to where it took them. Why: people move between views all day, and losing their
  place costs more than any single screen saves.
- **They can glance in, act and leave.** Most visits are short. A view they are only passing
  through stays part of what is around it; one they have really entered takes over, and the rest
  recedes. Never half and half. Why: half-entered views are where people lose track of what they
  are looking at.
- **Their attention lands on the one thing that matters, first.** What leads up to it is quiet;
  it gets the room. What they have moved away from fades rather than disappears. Why: the person
  is here to make a decision or notice a problem, and everything else competes with that.
- **Space is part of the message.** The gaps and pauses are deliberate, so the important thing has
  room around it and movement ends in stillness. Why: crowding makes everything look equally
  important, and constant motion makes nothing look important.
- **They see what the machine actually says.** Exact values, ids and requests in the machine's own
  voice; the structure is visible, not dressed up. Why: they are trusting it with real decisions,
  and friendly paraphrase hides what they need to check.
- **It feels made by people, but only just.** One hand-made or natural touch, at the thing that
  matters most, in an otherwise exact, precise screen. Why: a little warmth makes it humane; more
  turns into decoration and stops meaning anything.
- **It feels part of something larger.** Edges that cut things off, glimpses of what is beyond the
  frame. Why: the screen is a view into a running system, not the whole of it, and it should feel
  that way.
- **They trust it at once.** Someone who knows this kind of tool finds the familiar things where
  they expect them and behaving as they expect: a select is a select, a dialog a dialog, a link a
  link. Why: every control that looks familiar and acts strangely makes them stop and doubt the
  rest.
- **Nothing is there for its own sake.** Every mark either leads their attention where it needs to
  go or tells them something that matters to them. Why: everything else is noise they have to read
  past.

## ma holds the system, the app holds the rest

A part shaped by one app (its own cards, wording or domain states) lives in the app, built from ma's
tokens and parts; it is not a finding that ma lacks it. It comes into ma only once a second use shows
what is general, renamed in plain terms. A review of ma itself flags app-specific parts, names or
example content in ma.

## Configuration is not a finding

ma's fonts, colours, surfaces, scale, grid and motion are tokens
([tokens](../../docs/reference/tokens.md)), and an app may set them to anything. Review a screen
against the values it is configured with, never against ma's defaults or your taste: a different typeface, palette, ratio or column count is not a
finding. A value that bypasses the tokens is: a hard-coded colour, size, gap, duration, font or
breakpoint, or a token used for a role it isn't (an act colour on information).

## Principles

1. **Remove before adding.** Answer a problem by deleting something or changing a value, before
   inventing a mechanism. A review that ends with more parts than it started with needs a reason
   for each.
2. **Every mark has a job.** Every colour, texture, shape, line, motion and gap must say what it
   tells the user. If it can't, it goes. No decoration, no "flair" without a purpose.
3. **One grid, one baseline.**
   - Everything sits on `.ma-grid` (`--ma-columns` columns) and subgrids of it (`.ma-sub`, which
     works through shadow roots).
   - Two left edges: the section edge, and the reading edge where running text starts (the row
     and display placement tokens set where). No third edge.
   - Every height, gap, padding and line height is a whole number of `--ma-h` (half the baseline,
     `--ma-lh`). Quarter steps, one-and-a-half steps and fixed px heights are off the unit. Touch
     size comes from `--ma-control`, not a px minimum. It is a count of half-baselines, not a
     length: `calc(var(--ma-h) * var(--ma-control))`; used as a length it is silently ignored.
   - Sizes come from the scale (`--ma-r1`…`--ma-r7`, `--ma-b2`…`--ma-b6`, made from `--ma-unit` and
     `--ma-ratio`). No other sizes.
4. **Breaks are deliberate and rare.** Something leaves the grid only because it is the thing to
   see: a page's headline hanging to the section edge, a failure's mark in the gutter. Breaks only
   read as breaks when everything else is strictly on the grid.
5. **Edges imply scale.** Patterns and textures stop at a deliberate, slightly off-grid edge rather
   than filling their box, so they read as a glimpse of something larger. An infinite pattern has
   no scale.
6. **Hard structure, rare organic moments.** The structure is precise (grid, flat colour, the
   machine voice, squircles). Organic touches (a hand-drawn mark, uneven colour coverage, grain)
   appear once per page at rest, at the thing that matters most, framed by the structure; besides
   it, an event happening while someone watches (an approval) may be drawn as it happens, and is
   its plain shape afterwards. A list of drawn marks is decoration.
7. **No islands.** Content sits on the page in ruled sections, not in floating rounded boxes with
   shadows. Only a panel inside a section, or something genuinely over the page (a sheet), gets a
   surface of its own. Only problems are tinted.
8. **Three voices**, whatever fonts they are set to. The authored voice (`--ma-serif`) for what a
   person or an agent wrote: reading headlines, quotes, someone's reason. The interface voice
   (`--ma-sans`) for the interface. The machine voice (`--ma-mono`) for what the machine reports:
   ids, hashes, timings, counts, exact requests. Never for labels: a small mono label over a
   heading or a card is decoration dressed as the machine.
9. **Colour by role, never alone.** Colour A (`--ma-a`): needs you, or a problem. Colour B
   (`--ma-b`): information, settled. Live (`--ma-live`): running, or wider than asked. Text uses
   the `-text` forms, which follow the theme. Every colour comes with a word, and a state with a
   shape: squircle = act on it, circle = settled, triangle = a problem, arc = still happening. Text
   at least 4.5:1 on what it sits on, tints included, or the app's own stated floor if higher.
10. **Motion only on events, and it means something.**
    - Unsettled things sit apart; settled things come together (`ma-mix`, `SettleController`).
    - A refusal jolts once and says why.
    - Two things in conflict: moiré beside them, never under text, faint; it forms once when the
      conflict starts, holds still, and fades when it ends.
    - Going inside something needs dwell (centred, still, and the cursor over it), never scroll
      position alone. What you leave behind is dimmed, not darkened.
    - Moving between places is moving between rooms: the corridor stays put, the room you leave
      dims, the next comes up out of the dim; deeper rises, back settles; a door's label becomes the
      next room's title. Cross-document view transitions for separate pages; `transition()` (same
      document) for a single-page app on navigation only, never on a data refresh.
    - Durations and easings come from tokens only, picked by how often the movement is met:
      `--ma-productive` with the productive curves for frequent ones, `--ma-expressive` for rare
      ones. Spatial curves may overshoot; effects curves (opacity, colour) never do. Reduced motion
      is handled in `tokens.css` and nowhere else; it keeps only `--ma-afterglow`, an opacity fade.
11. **Overprint only on display type** (the display sizes), on light surfaces. Small text is solid.
12. **No metaphors on screen.** Don't dress the design as print, optics, paper or film, or explain
    it that way: describe behaviour, and what it does for the person.
13. **Configurable, composable, extendable.** Values are tokens; layout changes come from tokens
    (no breakpoints inside components); native controls stay native (ids, forms, accessibility);
    app CSS can always override ma (layers, zero specificity).

## Two kinds of rule

- **Floor: never waived.** Text contrast, rhythm (whole half-baselines), native controls with ids
  and labels, reduced motion handled in tokens, no sideways scroll, nothing cut off or
  overlapping at 200% zoom, no console error, no CSP violation. A screen that fails one is not shippable, whatever else it does well.
- **Reflex: waivable, with a written reason.** Everything else in the principles (one organic
  moment per page, where a break goes, which voice, a sheet versus a section). Break one only with
  a reason specific to this page, and record it in the review. The same rule waived three times on
  different screens means the rule is wrong: raise it against ma instead of waiving it again.

## Two passes, in this order

1. **Judge first.** Look at the screenshots (the screens below) and form the verdict before you
   read the code or run any tool. The judgement is about the screen as a person meets it: does it
   give the person the outcomes at the top, is it on ma, is the thing that matters
   most the thing you see first, is anything there without a job.
   Best done by a reviewer who did not build it (a fresh subagent given only the screenshots and
   this skill). If you built it and judge it yourself, say so in the output: **self-reviewed**.
2. **Then the evidence.** The checks below, and the tools after them. Evidence can overturn a
   judgement (a contrast number, a rhythm failure); it never replaces one. A screen that passes
   every tool can still be generic, crowded or off the grid.

## How to check

Do all of these on the real screen, not on the code alone.

1. **The outcomes.** For each outcome at the top, say in a line how this screen gives it to the
   person, or that it doesn't. A missing outcome is the first finding, before any detail.
2. **Structure overlay.** Add `data-ma-structure` to `<html>` and screenshot. Every left edge is on
   the section edge or the reading edge; every text line sits on a baseline; every break is
   outlined and intended.
3. **Rhythm in tests.** Each component or part has a test that its height is a whole number of
   half-baselines (`onRhythm(el)` from ma's [page checks](../../docs/reference/core.md)), at each
   `--ma-control` the app uses.
4. **Screens.** The narrowest phone the app supports and a wide desktop, on each side of the
   configured breakpoint, in each theme it offers, with scrollbars visible (a scrollbar that comes
   and goes shifts the page; headless shots with hidden scrollbars miss it). No sideways scroll, no
   console errors, no CSP violation.
5. **The purpose pass.** For each mark on the screen, say its job in one line. Delete what has none.
6. **The island pass.** Count borders, radii and shadows. Each must be a panel, a control, or
   something over the page. The rest go.
7. **The token pass.** Search the app's styles for values that bypass the tokens: colours, sizes,
   gaps, radii without `corner-shape`, durations, font families, breakpoints.
8. **Contrast, as a matrix.** Rows: every text role used (body, secondary, colour A text, colour B
   text, live, machine). Columns: every surface it appears on (page, panel, sheet, each tint,
   selected control). One table per theme, each cell a ratio; any cell under the floor is a
   finding. Compute it from the resolved colours, not by eye.
9. **Motion, with how often.** List every animation as a row: what moves, the event that starts
   it, how often a person meets it, and why it moves. How often decides: something met a hundred
   times a day (opening a row, switching a tab, filtering) moves little or not at all; keyboard
   actions never animate; rare events (a refusal, a first approval, entering a new room) can carry
   more. Frequent rows use the productive tokens, rare ones the expressive tokens; a row that
   overshoots must be spatial and expressive. None start on load or on a timer unless something is
   really happening; loops only while it is. When you change motion, give a Before / After / Why
   table.
10. **Controls.** One control style per job. Filters are chips (`--ma-chip`), selected = filled;
   counts in the machine voice after the word, not badges. Segmented choices are the same chips,
   not a bordered strip.
11. **Genericity.** Cover the logo and the words. Could this screen belong to any product? If so,
    name what makes it ma (the two edges, the three voices, colour by role, the one organic moment)
    and where it is missing. ma's own marks (ruled sections, the machine voice for machine values,
    an authored headline) are not themselves "generic tells": judge by ma's principles, not by
    another skill's list of clichés. Do flag the habits generated interfaces fall into: a flourish
    with no motive (it changes no state and leads nowhere), copy about how the page is built
    instead of the person's task, a badge, tint or animation on a default state (passed, synced,
    verified), mono labels over headings, hype words.
12. **States.** Every control in each state it can reach: default, hover, focus, pressed, selected,
    disabled, waiting (after it was used, before the answer), refused. Every view in each of its
    states: loading (the shape of what is coming, in place; not a spinner over the content),
    empty (what will be here and how it gets here, or plainly "none"), failed (what went wrong in
    the machine's own words, and what the person can do next), and full, with the longest real
    content. A state nobody designed is the browser's or the framework's, and looks it.
13. **Stress.** The same screens with: the longest names, ids and messages the system produces;
    text a third longer (a translation); 200% zoom; the narrowest container each part is placed
    in; and the fallback fonts, before ma's have loaded. Nothing overflows, overlaps or is cut
    off. A menu, popover or tooltip inside a scrolling or clipped parent escapes it (`<dialog>`,
    the popover API), rather than being cut off by it.
14. **Copy.** Each control names what it does, a verb and its object ("Approve deploy", not "OK"
    or "Submit"). An error says what happened and what to do about it. The same thing has the same
    name on every screen. Words describe the person's task, never how the page is built. Don't
    reword facts or add claims while doing this pass: say what should change and why.

## Tools to use, not to copy

Measure with these rather than restating their advice here; their rules change faster than ma's.
Use what they find as evidence in the second pass. Where one conflicts with ma's principles (a
spacing rule, a "generic" flag on a ruled section), ma wins and the review says so.

- **Chrome DevTools MCP** (Google): drives a real Chrome for accessibility trees, Lighthouse
  audits, performance traces, console errors and CSP violations. Install once:
  `claude mcp add chrome-devtools --scope user -- npx chrome-devtools-mcp@latest --no-usage-statistics --no-performance-crux`.
- **modern-web-guidance** (Google Chrome): whether a CSS or web feature is usable and how to use
  it, and a scan for legacy patterns. As a plugin
  (`/plugin marketplace add GoogleChrome/modern-web-guidance`, then
  `/plugin install modern-web-guidance@googlechrome`) or one-off with
  `npx -y modern-web-guidance@latest search <feature>`.
- **Impeccable's detector**: `npx impeccable detect <file|dir|url> --json`. With ma's `DESIGN.md`,
  where your ma has it, at the app's root (it says how), it flags every colour, font, font size
  and radius that isn't
  one of ma's tokens: run it for the token pass, then search for literals that equal a token,
  which it lets through. Its other rules lint common design faults. Untested on Lit and shadow
  roots; ignore its monotonous-spacing rule (ma's rhythm is meant to be regular) and its
  overused-font rule on the fonts ma is configured with.
- **Vercel's web-design-guidelines** and **Addy Osmani's web-quality skills**, optional lint passes
  for interaction and quality details. Take findings, not taste.

Don't take from any of them: font CDNs or preconnects (ma self-hosts its fonts),
`'unsafe-inline'`, inline styles or scripts (CSP and Trusted Types), React or Tailwind specifics,
hover lifts and card grids, or decorative motion.

## Failure modes seen so far

- **Repaint, not rebuild.** An app's own class names given ma's tokens: it looks a bit like ma but
  keeps its own grid, cards, spacing and buttons. The fix is in the templates: ma's grid and parts,
  and the old CSS deleted. Measure it: the app's stylesheet should get shorter.
- **Values beside the tokens.** Radii, sizes and gaps left in px from before the port: round
  corners next to squircles, a quarter-step margin that pushes every line off the baseline.
- **Colour on paragraphs.** A whole sentence coloured by its state, so every line competes. The
  colour goes on a shape and a word; the sentence stays in ink.
- **Small text, stacked.** Small text on a full baseline, line after line, reads as double-spaced.
  Text that is read as a list or a paragraph is body size; small text is for one-line labels.
- **Tiles that stretch.** A row of stat tiles where one long message makes every tile tall. Tiles
  align to the top and keep their own height.
- **Mixed control styles.** A segmented strip next to big outlined buttons next to badges, three
  heights in one form.
- **Pills and badges.** Fully rounded pills and count badges. Use squircles (`corner-shape`) and
  counts in the machine voice.
- **A class doing two jobs.** Removing a surface from a shared class made another element that
  carries it (a sheet) see-through. Check every element that carries a class you restyle.
- **Unreviewed views.** A token change restyles every view at once; review each one, or move one
  view at a time.
- **Decoration added as "flair".** Extra blur, glows, infinite patterns. Gone on review.
- **Effects on small text.** Overprint and splits below display size just look broken.

## The review's output

1. **Verdict** first, one word and one line: **ship** (on ma), **fix** (on ma once the findings
   are done), **rebuild** (repainted, not rebuilt: the skeleton has to change), or **recapture**
   (the screenshots don't show what needs judging; take them again). Add **self-reviewed** if you
   built it.
2. **Must not be diluted:** one line naming what is working and must survive the fixes.
3. **Findings**, at most eight, ranked by what they cost the person using the screen. Each: what,
   where (selector or file:line), which principle, floor or reflex, and the smallest fix (prefer a
   deletion or a token). More than eight means the verdict is rebuild.
4. **Waivers:** each reflex rule broken on purpose, with its page-specific reason.
5. **Checks run**, with their result: overlay, rhythm tests, the screens, states, stress, copy,
   the token pass, the contrast matrix, the motion table, any tools.
6. **What you did not check**, and why.

Show the screenshots alongside, not instead of, the findings.

The trust outcome and the states, stress and copy checks are adapted from impeccable's design
guidance (https://github.com/pbakaus/impeccable) and changed to ma's terms: those parts are under
Apache-2.0, in `LICENSE-impeccable` beside this file. The rest of this skill is MIT, as ma is.
