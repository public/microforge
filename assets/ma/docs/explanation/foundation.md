# The foundation: scale, rhythm and grid

Why does ma derive every size from two values, put every height on half a baseline, and lay
everything on one grid with two left edges? This page explains what that foundation does for the
person using a screen, what it costs, and why components are built on it rather than beside it.

## Why a foundation comes first

Most design systems start from components and add spacing rules afterwards. ma starts the other
way round: one scale, one baseline and one grid, and components that stand on them. The reason is
an outcome rather than a preference. A person should be able to tell, without reading anything,
which thing on the screen matters most. That only works if everything that does not matter is
quietly regular. When sizes, gaps and edges are all slightly different, every element competes a
little, and the one deliberate difference (a larger headline, a mark out in the gutter) no longer
stands out. Regularity is what gives the exceptions their meaning.

It also makes ma predictable to build with. If every height is a count of the same unit and every
edge sits on a column, two parts made by different people line up without anyone checking them
against each other, and a test can check the rule instead of a reviewer's eye.

## One proportional scale

Every size in ma comes from two tokens: `--ma-unit` and `--ma-ratio`. The scale is a geometric
series: each `r` step (`--ma-r1` to `--ma-r7`) is the unit multiplied or divided by the ratio, and
each `b` step (`--ma-b2` to `--ma-b6`) is double an `r` step, which fills the gaps between them.
The baseline itself, `--ma-lh`, is one of those steps.

The effect is that sizes on a screen are related to each other, not merely close to each other. A
headline, the body text, the gap under a section and the margin of the page all belong to one
series, so they read as related. People do not consciously notice this; they notice its
absence, as a screen where nothing quite fits.

The alternative, a hand-picked list of sizes (12, 14, 16, 20, 24, 32), is easier to reason about
one value at a time, but it has no relationship between values, and changing the overall feel of a
product means editing every entry. With two values, an app can make ma denser or more open by
changing one number, and the whole scale and the rhythm follow. The cost is that you cannot drop in
an arbitrary size: a 15 px gap has no place in the series. That is intended. The one technical
wrinkle is that custom properties are computed where they are declared, so changing the unit or
ratio on part of a page needs the `ma-scale` class there to recompute the series. The exact steps
and their defaults are in [the token reference](../reference/tokens.md).

## The baseline and the half-baseline

Text sits on a baseline grid of `--ma-lh`. The vertical unit for everything else is half of it,
`--ma-h`. Every line height, gap, padding and control height is a whole number of `--ma-h`.

The half-step exists because a full baseline is too coarse for the inside of a control or the air
around a dense line, and anything finer breaks the rhythm. With half-baselines, a button can be
three half-steps tall, a field can add a label line and a message line around it, and the text
after them still lands on the baseline. Quarter steps, one-and-a-half steps and fixed pixel heights
are not allowed, because each one shifts everything below it off the rhythm, and the error
accumulates down the page.

This is why ma's components have heights stated as counts: a row is exactly two baselines, and a
conflict adds exactly one; a field is four half-baselines plus its control; the band of facts
before a headline is exactly two baselines. It is also why a field's message line is always
present, even when empty. A message appearing never pushes anything below it, so a refusal does
not make the page jump.

Rhythm is a floor rule (see [outcomes](outcomes.md#floor-and-reflex)): ma's tests check that each
component's height is a whole number of half-baselines, and an app's parts should be tested the
same way.

## The grid and its two left edges

Everything sits on `.ma-grid`, with a configurable number of columns (`--ma-columns`), a margin and
a gutter. Components join the page's grid through subgrid (`.ma-sub`), which works through shadow
roots, so a row inside a component lines its id, name and end values up with the columns of the
page around it rather than with a private layout of its own.

There are exactly two left edges. The section edge is where sections, rules and labels start. The
reading edge is where running text and the main content of rows start. Tokens for row and display
placement decide which columns these are, so they move together when the layout changes; their
values are in [the token reference](../reference/tokens.md).

Two edges, rather than one or many, is a trade-off. With a single edge, labels, ids and text all
crowd against the same line, and a reader cannot separate "what this is" from "what it says". With
many edges, each section invents its own indentation and the page looks assembled. Two edges give a
clear column for identity and state, a clear column for reading, and nothing else. A third edge is
a sign that something has its own layout and has not been brought onto ma's.

## Deliberate breaks

Something may leave the grid only because it is the thing to see. ma has two built in: a page's
headline can start at the section edge while the text below it starts at the reading edge
(`<ma-headline break>`), and a failed row hangs a marker into the gutter, outside the content edge.

These work only because everything else is strictly on the grid. A screen with several breaks has
none: each one weakens the others until nothing reads as exceptional. That is why breaks are rare (a
page has one headline break, and a failure's marker appears only where something failed), why the
structure overlay (`<html data-ma-structure>`) outlines every break, and why
a reviewer should be able to say what each one is pointing at.

## Space: a dense band, then open space

Space is part of what a screen says. ma uses it in one recurring pattern: a band of dense facts in
the machine's voice, exactly two baselines and ruled above and below (`<ma-meta>`), followed by
an open headline with generous space around it. The dense band holds the details a person may need
to check; the open space after it is where their attention comes to rest. Crowding everything to
the same density would make every line look equally important.

The same thinking explains why components align to the top and keep their own height. A row of
figures where one long note stretches every tile makes the gaps uneven and pulls attention to the
wrong place.

## Edges that imply something larger

Patterns and textures in ma stop at a deliberate edge, slightly off the grid, rather than filling
their box. The moiré that marks a conflict is one field beside
the conflicting rows, its top and bottom cut on a slant; the grain behind a headline fades out above and below.

A pattern that fills its box exactly reads as decoration on that box. One that is cut off reads as
part of something that continues beyond what you can see, which is what a screen onto a running
system is: a view of part of it. The edge also gives a sense of scale that an endless pattern does
not have.

## Why components have no breakpoints of their own

ma has one layout breakpoint, in `tokens.css`. Everything that changes in layout between a phone and
a wide screen changes there, by setting tokens: the margin and gutter, display sizes and how many baselines they
span, where a row's columns go, where the sheet appears, where the place nav sits.

Components read those tokens instead of carrying media queries. The usual alternative, each
component deciding for itself when to change, leads to a page where the header switches at one
width, the list at another and the form at a third, so at some widths the page is half in one
layout and half in another. With one breakpoint, the whole page changes together. It also lets an
app change a component's layout without touching its code: set `--ma-row-main` on a container and
every row inside follows.

The cost is coarseness. A component that would look better rearranged at some intermediate width
cannot do that on its own. If an app needs a different layout in one container, it sets the
placement tokens there; if it needs a second breakpoint across the app, that belongs in the app's
tokens, not inside a component.

## Touch size from the same unit

A control's height is `--ma-control` half-baselines: by default three where the pointer is fine,
and four where it is a finger (`pointer: coarse`). It is a count, not a length, and is used as
`calc(var(--ma-h) * var(--ma-control))`.

The usual approach is a fixed minimum such as 44 px. That meets the touch-target guideline but
lands controls off the baseline, so every form on a phone drifts out of rhythm. Counting
half-baselines keeps controls on the rhythm at both sizes, and with the default scale four
half-baselines is comfortably above the 44 px minimum. Filters (`--ma-chip`, the height of `button.ma-filter`) follow the same switch; a `.ma-chip` is a
label, not a target, and stays one baseline.
Because the value is a count, using `--ma-control` directly as a length is silently ignored by the
browser; [the CSS reference](../reference/css.md) shows the controls that read it.

## Where to go next

- [Voices and colour](voices-and-colour.md): what goes on the foundation, and how it says what it
  is.
- [Motion](motion.md): how things move on it, and when they do not.
- [Tokens](../reference/tokens.md) and [CSS](../reference/css.md): every value and class.
- [Your first screen](../tutorials/first-screen.md): build a page on the grid.
