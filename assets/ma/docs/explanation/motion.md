# Motion

When does something move on a screen built on ma, and what is the movement meant to tell the
person? This page explains ma's rule that motion happens only on events, the small set of
movements ma uses and what each means, why how often a person meets a movement decides how much it
moves, and why durations and reduced motion live in one place.

## Motion only on events

In ma, nothing moves unless something happened. There is no animation on load, no movement on a
timer, and no hover lifts or decorative transitions. Something that loops, such as the arc of a
running job, loops only while the thing is really running.

The reason is attention. Movement is hard to ignore: people tend to notice it before colour or
size. If things move for their own sake, the person learns to ignore
movement, and then misses the one that matters. If movement is rare and always means something, it
becomes reliable: when something moves, something changed. And movement should end in stillness,
so the screen comes to rest and the person can read it.

The usual alternative is to treat motion as polish, adding entrance animations and transitions
wherever they look pleasant. Each one is harmless alone; together they make a screen that never
settles.

## What each movement means

ma has a small set of movements. Each one is tied to a kind of event, and components
declare their state while shared controllers decide how it moves, so the same event looks the same
everywhere.

### Settle and converge

Things that are not final sit slightly apart; when they settle, they come together.
`SettleController` gives a component this behaviour: while unsettled, the component carries
`data-unsettled` and an offset its styles use to set its parts apart; settling animates the offset
back to zero. `<ma-mix>` moves through it for display type (its `unsettled` attribute): a draft headline or an unsaved edit shows its colour layers apart, and saving brings
them together into one colour.

This gives "not final yet" a visible form without a label or a badge, and the moment of settling
is itself the confirmation that the change was saved.

### A refusal jolts once, and says why

When something the person did is refused, the control jolts sideways once, briefly, and a message
says why. `<ma-field>` does this for invalid input, and native controls can do the same with
`aria-invalid` and the `.ma-jolt` class. `SettleController` offers the same refusal for any
component.

The jolt happens once, not repeatedly, and never without words. A shake on its own tells the person
that something is wrong but not what; the message tells them what to do about it. Because the
field's message line is always there, the message appears without moving anything below it.

### Conflict: moiré

When two things conflict (two runs that would deploy to the same place, two changes to the same
value), ma shows it with `<ma-moire>`: two fine screens laid over each other, one in the live
colour and one in colour A, beside the conflicting rows and never under their text. When the
conflict starts, the second screen turns a few degrees (or, for rings, shifts a few pixels) and the
interference forms, by the expressive tokens; then it holds still. When the conflict ends it fades
out. Every instance in the same container draws one field, so two conflicting rows show one field
beside both, its ends cut on a slant, rather than two competing ones.

The start of a movement is what draws the eye; continuing it adds little but distraction. So the
moiré moves once, at the moment the conflict appears, and then stays as a quiet, still mark that
the conflict is unresolved. It is kept in the form the evidence on uncomfortable patterns allows:
faint (under 2:1 on the page), with both its fine screen (about 10 cycles per degree at 60 cm) and
its fringes (about 0.6) away from the 1.5 to 7 cycles per degree that people find hardest to look
at, and drawn from a profile no sharper than the device's pixels, so it does not beat against the
pixel grid at 1x.

### A mark drawn by hand, once

When a person approves, revokes or must check something, `<ma-coachmark>` can draw its tick, strike,
loop or underline. It is drawn once, when that happens, at the speed a pen moves: the timing comes
from the stroke model itself (each stroke starts fast and tails off, a tick pauses at its vertex),
not from an easing curve, and one second of the model's time is `--ma-t4`. Then it stays still: a
page that loads later shows the finished mark, and a resize refits it without drawing it again.
Under reduced motion the finished mark appears at once. ma computes the mark and keeps its clock;
the app's [ink renderer](../reference/core.md#ink-renderer) draws it, frame by frame.

### Dwell before going inside

Some views have an "inside": a section that takes over when the person has really entered it, with
the rest of the page receding. ma decides that someone is inside only when they have settled
there: the thing covers the middle of the viewport, scrolling has stopped for `--ma-dwell`, and, on
devices with a cursor, the cursor is over it. Leaving waits `--ma-leave`, so a nudge or a cursor
slipping out does not make it flicker. `DwellController` provides this to any component; it sets
`data-inside` and fires an `ma-inside` event, and the component decides what changes.

The usual alternative is to switch on scroll position alone. That makes a view take over while the
person is only scrolling past it, which is exactly the half-entered state where people lose track
of what they are looking at. Dwell separates passing through from arriving. What the person leaves
behind is dimmed, not darkened or hidden, so it stays part of the context.

### Moving between pages

ma's names for page navigation are rooms, doors and the corridor. A **room** is a page, or a view
in a single-page app. The **corridor** is the part marked `data-ma-corridor`, typically the top
bar and navigation, which stays put when the page changes. A **door** is a link marked
`data-ma-door`. When the page changes:

- The corridor does not move.
- The page being left dims and fades; the new page comes up out of the same dim, mostly after the
  old one has gone, so the two are never half-visible on top of each other and there is no flash
  between a light page and a dark one.
- Each page states its depth (`data-ma-depth`). Going deeper, the new page rises half a baseline
  into place; going back, it settles down into place. The direction tells the person which way
  they went without them reading anything.
- Through a door, the door's label moves to become the next page's title (`data-ma-title`); going
  back out the same way, the title returns to the door. What they chose visibly carries through to
  where it took them.
- Going deeper from an item, a marker in the margin (a band of dots beside it) moves to the same
  thing in the next room, and back to the item they went through when they return. It moves with
  the room, over the same time, and does not overshoot, because going in and out of things is
  frequent. Under reduced motion it is simply there. The person never has to search for what they
  followed.

Titles move only through doors. Between ordinary pages, the whole page changes and no title moves,
because a morph between two unrelated titles (a long headline into a short word) reads as a glitch.

This uses cross-document view transitions for separate pages, and `transition()` for a single-page
app. In a single-page app, `transition()` is for navigation only, never for a data refresh: if new
data arriving made the page dim and rise, the person would think they had gone somewhere. Browsers
without view transitions simply navigate, with no movement; nothing depends on it.

## How often decides how much

The more often a person meets a movement, the less it should move. Opening a row, switching a tab
or filtering a list may happen a hundred times a day; it moves little or not at all. Keyboard
actions never animate. Rare events, such as a refusal, a first approval or entering a new
page, can carry more movement, because they happen seldom enough to be worth noticing.

This is why a row's hover is only a background change, while a refusal is allowed a visible jolt.

ma's tokens name the two ends. **Productive** motion (`--ma-productive`, with
`--ma-productive-spatial` and `--ma-productive-effects`) is short and never overshoots: it is met too
often to bounce, and anything met a hundred times a day that bounces soon feels slow. **Expressive**
motion (`--ma-expressive`, with `--ma-expressive-spatial` and `--ma-expressive-effects`) is longer,
and its spatial curve may overshoot a little and come to rest, because the moment is rare enough to
be worth that.

Across both, what moves decides the curve. A **spatial** change moves something (its position, size
or rotation) and may overshoot, as a physical thing coming to rest does. An **effects** change
alters opacity or colour and never overshoots: a colour that goes past its value and back reads as
a flicker, not as arrival.

The **afterglow** (`--ma-afterglow`) is the one long duration: something that just changed stays
lit and fades out over a few seconds, so a person who looks back sees what changed without having
watched it happen. It only fades, and never moves anything.
When reviewing motion, list each animation with the event that
starts it, how often a person meets it, and why it moves; the frequency usually settles the
question.

## Durations from tokens

Every duration and easing comes from a token: four durations (`--ma-t1` to `--ma-t4`), the time to
move between pages (`--ma-through`), a running indicator's turn (`--ma-spin`),
dwell and leave times, the afterglow, two curves (`--ma-settle`, which overshoots slightly and comes
back, and `--ma-glide`, which slows smoothly into place), and the frequency tokens above, which
name which of these suits a movement. A component never writes a duration of its own.

Keeping them in tokens means the pace of an app can be changed in one place, and it means motion
across ma's parts and an app's own parts is consistent: things that mean the same take the same
time. Values are in [the token reference](../reference/tokens.md).

## Reduced motion, in one place

ma handles `prefers-reduced-motion` in `tokens.css` and nowhere else. When it is set, every
duration that moves something becomes almost instant and anything that loops (the running arc)
stops. Components need no reduced-motion code of their own, because their durations
come from the tokens that change.

One duration is kept: the afterglow. Reduced motion is about movement, and a fade in place moves
nothing; collapsing it to an instant would take away the cue that something changed, which is what a
person who asked for less movement still needs. So the afterglow must only ever fade opacity: using
it for movement would bring back exactly what the setting asked to remove.

The alternative, each component checking the preference itself, is easy to forget in one place,
and a single forgotten animation is enough to make a screen uncomfortable for someone who asked for
less movement. Handling it once, where the durations are defined, makes it a property of the
system. It is a floor rule: an app's own motion must take its durations from ma's tokens so that it
follows the same setting.

## Where to go next

- [Outcomes](outcomes.md): what these movements are for.
- [Core](../reference/core.md): `SettleController`, `DwellController` and the rooms functions.
- [Tokens](../reference/tokens.md): the motion tokens and their defaults.
- [Components](../reference/components.md): which components use which movement.
