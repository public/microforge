# What belongs in ma

Which parts of an interface should live in ma, and which in the app built on it? This page
explains where ma draws that line, when something moves from an app into ma, why ma's examples use
neutral content, and why ma is built to be configured, composed and extended rather than forked.

## ma holds the system, the app holds the rest

ma holds what any app on it needs: the tokens, the browser's own controls set on the baseline, the
shared behaviour (settling, dwell, moving between pages), and the parts that apps draw again and
again: sections, facts, chips, rows, status shapes, sheets, callouts.

A part shaped by one app stays in that app. Its decision cards, its own wording, its domain's
states (a "quarantined" build, an "awaiting signature" deploy) belong to the app, built from ma's
tokens and parts. When reviewing a screen, a missing app-specific part is not a finding that ma is
lacking something; it is a part the app should build for itself on ma's foundation.

The reason is that a design system grows to fit its first user if nothing stops it. Each
app-specific part that enters ma brings that app's assumptions with it, and the next app finds parts
that are almost right and has to work around them. Keeping ma to what is genuinely shared keeps it
small enough to learn and general enough to fit apps it has not met yet.

## When a part graduates into ma

A part comes into ma once a second use shows what is general about it. One app's version shows
what that app needs; a second app's need shows which of those details were the app's and which
were the part's. At that point the part is renamed in plain terms and described by what it does,
without the first app's vocabulary.

Waiting for a second use is slower than adding a part as soon as it seems reusable. The cost of
adding too early is higher, though: a part designed around one case has the wrong options, the
wrong names and the wrong defaults, and once other code depends on it those are hard to change.
Reviews of ma itself flag app-specific parts, names or example content inside ma for the same
reason.

## Neutral examples

ma's docs, examples and stories use neutral content: a CI service's runs, its branches, its
runners. They do not use any one app's domain. Neutral content makes it clear which behaviour is
ma's and which would be an app's, and it keeps a reader from assuming ma is meant for one product.
A CI service is a useful neutral example because it has everything ma is designed for: things
running, things settled, problems, conflicts, exact machine values and decisions a person makes.
The same applies to ma's own docs and skills: they describe roles and tokens, not one
configuration or one app's needs.

## Configurable

Every value in ma is a token: fonts, colours, surfaces, the scale, the grid, motion, and where
components place their parts. An app can set any of them on `:root` or on any element, where they
apply to that part of the page. Light and dark follow the system, and `.ma-light` or `.ma-dark`
forces either on any part of the page.

This is why configuration is never a finding in a review (see
[outcomes](outcomes.md#configuration-is-not-a-finding)): a different typeface, palette, ratio or
column count is the app using ma as intended. What is a finding is a value that goes around the
tokens: a hard-coded colour, size, gap, duration, font or breakpoint, or a token used for a role it
is not meant for.

Making layout configurable through tokens rather than through component options also means the
layout of a whole page can change in one place, which is how ma's single breakpoint works (see
[foundation](foundation.md#why-components-have-no-breakpoints-of-their-own)).

## Composable

Components are made to nest: a headline can hold a two-colour layer, which can hold a hand-drawn
stroke. Rows place themselves on whatever subgrid they are in, so a list in an app's own layout
still lines up with the page. The behaviour lives in controllers (`SettleController`,
`DwellController`, the rooms functions) that an app can use in its own components, so the app's
parts move the same way ma's do. The details are in [the core reference](../reference/core.md).

## Extendable

ma keeps its classes and their registration separate. Importing a component's class does not
register a tag; an app can subclass a component, add or replace styles, and register it under its
own name, and ma's `define()` skips a tag that is already taken and accepts a custom registry. This
lets an app adjust a component without forking ma, and lets a variant sit beside the original on the
same page. [The components reference](../reference/components.md) lists what each component reads
and exposes.

On the CSS side, everything ma ships is in cascade layers and at zero specificity, so an app's own
CSS always wins without `!important` or selector tricks. An app never has to fight ma to override
it.

## Native controls stay native

ma styles the browser's own buttons, inputs, selects, textareas, checkboxes, radios and dialogs.
It does not replace them with custom elements that imitate them. A sheet is a native `<dialog>`
opened with `showModal()`; a field refuses input through native validation and `aria-invalid`.

Native controls already do a great deal that custom ones must reimplement and often get wrong:
taking part in forms, keyboard handling, focus, labels and ids, assistive technology, autofill. The
browser traps focus in a modal dialog, closes it on Escape, makes the page behind inert and returns
focus afterwards. Keeping native controls, with their ids and labels, is a floor rule in ma. Where
ma does provide a component, such as `<ma-field>`, it wraps a native input and takes part in its
form rather than replacing what the browser does.

## Where to go next

- [Outcomes](outcomes.md): what every screen on ma is for.
- [Components](../reference/components.md), [CSS](../reference/css.md) and
  [core](../reference/core.md): what ma provides today.
- [Your first screen](../tutorials/first-screen.md): build a page from ma's parts.
