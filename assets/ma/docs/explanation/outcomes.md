# Outcomes: what a screen on ma is for

What should a screen built on ma do for the person using it, and how does ma help it get there?
Start here. This page sets out the eight outcomes ma is designed around, why each matters, and
which of ma's mechanisms serve it, with links to the pages that explain those mechanisms. It also
explains the two kinds of rule ma keeps and why configuration is never counted against a screen.

## Outcomes before rules

ma is for screens where a person is trusting a machine with real decisions: approving a deploy,
noticing a failed run, resolving a conflict. Its grid, voices, colours and motion are means, not
ends. A screen can follow every rule in ma and still fail the person using it; such a screen is
not finished. So ma's own design review judges a screen against these outcomes first, and only
then looks at the detail.

The outcomes are about the person, not the page. Each is followed by why it matters and what in
ma serves it.

## 1. They always know where they are, and how to get back

Each view is a distinct place. Going into something feels like going deeper, coming back feels
like coming back, and what they chose carries through to where it took them.

**Why.** People move between views all day. Losing their place costs more than any single screen
saves, and it is a cost they pay every time.

**How ma serves it.** Moving between pages: the navigation (the corridor) stays still, the page
being left dims, and the new one rises when going deeper and settles when going back. Through a
door, the label they chose becomes the next page's title. See
[motion](motion.md#moving-between-pages).

## 2. They can glance in, act and leave

Most visits are short. A view they are only passing through stays part of what is around it; one
they have really entered takes over, and the rest recedes. Never half and half.

**Why.** Half-entered views are where people lose track of what they are looking at.

**How ma serves it.** Dwell decides when someone has really arrived (centred, still, and the
cursor over it) rather than reacting to scroll position, and what they leave behind is dimmed, not
hidden. Native controls and sheets let them act without leaving the page. See
[motion](motion.md#dwell-before-going-inside) and
[what belongs in ma](what-belongs-in-ma.md#native-controls-stay-native).

## 3. Their attention lands on the one thing that matters, first

What leads up to it is quiet, and it gets the space. What they have moved away from fades rather
than disappears.

**Why.** The person is here to make a decision or notice a problem, and everything else competes
with that.

**How ma serves it.** A strict grid, so that the one deliberate break (a headline at the section
edge, a failure's marker in the gutter) stands out. Colour reserved for roles, so colour A means
"this needs you". Only problems tinted. See [foundation](foundation.md#deliberate-breaks) and
[voices and colour](voices-and-colour.md#colour-by-role).

## 4. Space is part of the message

The gaps and pauses are deliberate, so the important thing has space around it, and movement ends
in stillness.

**Why.** Crowding makes everything look equally important, and constant motion makes nothing look
important.

**How ma serves it.** One scale and a half-baseline rhythm, so every gap is chosen from the same
series. A dense band of facts followed by open space. Motion only on events, ending at rest. See
[foundation](foundation.md#space-a-dense-band-then-open-space) and
[motion](motion.md#motion-only-on-events).

## 5. They see what the machine actually says

Exact values, ids and requests appear in the machine's own voice. The structure is visible, not
dressed up.

**Why.** They are trusting the machine with real decisions, and a friendly paraphrase hides what
they need to check.

**How ma serves it.** The machine voice for ids, hashes, timings and counts; counts as numbers
after their word, not badges; ruled sections that show structure plainly. See
[voices and colour](voices-and-colour.md#three-voices).

## 6. It feels made by people, but only just

One hand-made or natural touch, at the thing that matters most, in an otherwise exact screen.

**Why.** A little warmth makes a screen humane. More turns into decoration and stops meaning
anything.

**How ma serves it.** The one organic moment per page (grain, uneven colour, or the hand-drawn
stroke), framed by flat colour, squircles and the grid. See
[voices and colour](voices-and-colour.md#the-one-organic-moment).

## 7. It feels part of something larger

Edges cut things off, and there are glimpses of what is beyond the frame.

**Why.** The screen is a view into a running system, not the whole of it, and it should feel that
way.

**How ma serves it.** Patterns that stop at a deliberate edge rather than filling their box, such
as the moiré that marks a conflict: one field beside the rows in conflict, its ends cut on a
slant, as if seen through a slot. See
[foundation](foundation.md#edges-that-imply-something-larger) and
[motion](motion.md#conflict-moiré).

## 8. Nothing is there for its own sake

Every mark either leads their attention where it needs to go, or tells them something that matters
to them.

**Why.** Everything else is noise they have to read past.

**How ma serves it.** Every colour, shape, line, motion and gap in ma has a stated job: a squircle
means "act on it", a triangle means a problem, a jolt means a refusal. No floating boxes, shadows,
glows or decorative motion. When a screen has a problem, ma's habit is to remove something or
change a value before adding a new mechanism. See
[voices and colour](voices-and-colour.md#no-islands-ruled-sections) and
[motion](motion.md#what-each-movement-means).

## Floor and reflex

ma's rules are of two kinds, and the difference matters for anyone adopting it.

**Floor rules are never waived.** Text contrast of at least 4.5:1 (or the app's own higher floor);
the rhythm of whole half-baselines; native controls with their ids and labels; reduced motion
handled in the tokens; no sideways scroll; no console errors; no Content Security Policy
violations. A screen that fails one is not ready to ship, however good it is otherwise. These are
the rules where a failure harms someone directly (they cannot read the text, they cannot use the
control, the motion makes them unwell) or where a small error spreads across every screen (an
off-rhythm height pushes everything below it off the baseline).

**Reflex rules can be waived, with a written reason.** Everything else: one organic moment per
page, where a break goes, which voice a piece of text takes, a sheet or a section. These are good
defaults, but a particular page can have a reason to differ. The reason must be specific to that
page, and it is recorded in the review. ma itself has one: on a page of running jobs, each running
row may draw its progress as a hand-drawn stroke, repeating the organic moment, because there
progress is the thing to see.

The distinction keeps rules from turning into either dogma or suggestions. If every rule were a
floor, people would work around the ones that did not fit their page, and the floor would lose its
force. If every rule were a suggestion, the ones that protect people would be skipped under
pressure. There is also a feedback loop: if the same reflex rule is waived three times on different
screens, the rule is probably wrong, and it should be raised against ma rather than waived again.

## Configuration is not a finding

ma's fonts, colours, surfaces, scale, grid and motion are all tokens, and an app may set them to
anything. A screen is judged against the values it is configured with, never against ma's defaults
or a reviewer's taste. A different typeface, palette, ratio or column count is the app using ma as
designed.

What is a finding is a value that goes around the tokens: a hard-coded colour, size, gap, duration,
font or breakpoint. So is a token used for a role it is not meant for, such as colour A on
information. The outcomes and principles hold in every configuration; the particular look does not
have to. [What belongs in ma](what-belongs-in-ma.md#configurable) explains why ma is built this way.

## Checking a screen against the outcomes

ma's [design review skill](../../skills/ma-design-review/SKILL.md) turns these
outcomes into a review: judge the screen as a person meets it first, then gather evidence with the
structure overlay, rhythm tests, a contrast table and a motion table. It also lists the failures
seen so far, the most common being a screen that takes ma's colours and fonts but keeps its own
grid, cards and spacing.

## Where to go next

- [Foundation](foundation.md): the scale, rhythm and grid.
- [Voices, colour and shape](voices-and-colour.md): who is speaking, what needs the person, what
  state things are in.
- [Motion](motion.md): when things move and what each movement means.
- [What belongs in ma](what-belongs-in-ma.md): the line between ma and the app.
- [Your first screen](../tutorials/first-screen.md): put the outcomes into practice.
