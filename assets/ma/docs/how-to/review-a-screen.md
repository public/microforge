# Review a screen

Check a screen built on ma, or meant to be on ma, before you show it to anyone or merge it. At the
end you have a written review with a verdict, at most eight findings and the checks you ran, with
screenshots beside it.

The review procedure is the [ma-design-review skill](../../skills/ma-design-review/SKILL.md), which
comes with ma. This page is how to run it; the skill is the bar, with every check and failure
mode. What the screen should give the person using it is in
[the outcomes](../explanation/outcomes.md).

## Before you start

- **Give your agent the skill**: [link it into the project's skills
  folder](use-ma-in-an-app.md#show-the-skill-in-an-agents-skill-list), then ask for it by name
  ("review this screen with ma-design-review"). Without such an agent, read `SKILL.md` and follow it
  by hand.
- **Know the screen's configuration.** Review against the tokens the app sets, not ma's defaults:
  a different font, palette, ratio or column count is not a finding. A value that bypasses the
  tokens is.

## Steps

1. **Take the screenshots.** For each theme the app offers (light and dark), take one at the
   narrowest phone width it supports (390 px) and one at a wide desktop width (1440 px), so both
   sides of ma's breakpoint are covered. Take them with scrollbars visible: a scrollbar that comes
   and goes shifts the page, and headless screenshots hide it.
2. **Take the same screenshots with the structure overlay.** Add `data-ma-structure` to `<html>`
   (in DevTools, or the Storybook's **Structure** switch). The overlay draws the columns, every
   baseline and half-baseline, and outlines each deliberate break.
3. **First pass: judge.** Look at the screenshots, and only at them, and form the verdict before
   reading any code. Does the screen give the person each outcome? Is the thing that matters most
   the thing seen first? Is anything there without a job? This pass is best done by someone who
   did not build the screen, such as a fresh session given only the screenshots and the skill. If
   you built it, mark the review **self-reviewed**.
4. **Second pass: the evidence.** Work through the skill's "How to check" list on the real
   screen: the outcomes, the overlay, rhythm tests (`onRhythm()`), the screens, the purpose pass,
   the island pass, the token pass, a contrast matrix per theme, a motion table, controls and
   genericity. Evidence can overturn the first pass's judgement; it never replaces it.
5. **Check the floor.** These are never waived: text contrast, whole half-baselines, native
   controls with ids and labels, reduced motion handled in tokens, no sideways scroll, no console
   error, no CSP violation. A screen that fails one is not ready, whatever else it does well.
6. **Write the review** in the skill's output format:
   1. **Verdict**, one word and one line: **ship**, **fix**, **rebuild** or **recapture**, plus
      **self-reviewed** if you built it.
   2. **Must not be diluted:** one line naming what works and must survive the fixes.
   3. **Findings**, at most eight, ranked by what they cost the person using the screen: what,
      where (selector or file and line), which principle, floor or reflex, and the smallest fix.
      More than eight means the verdict is **rebuild**.
   4. **Waivers:** each reflex rule broken on purpose, with its reason for this page.
   5. **Checks run**, with results.
   6. **What you did not check**, and why.

   Put the screenshots beside the findings.

## Check it worked

- The review has a verdict, at most eight findings each with a smallest fix, and a list of the
  checks run and not run.
- Screenshots exist for every theme at both widths, with and without the overlay.
- After the fixes, a second review of new screenshots says **ship**.

For a part added to ma itself, review its Storybook story the same way:
[Add a part to ma](add-a-part-to-ma.md).
