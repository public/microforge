# Light ink (ma/ink/lite)

Light ink is an ink renderer for ma's hand-drawn marks: the coachmarks' strokes (`ma-coachmark`),
the highlighter band (`ma-mark`) and a row's progress stroke (`ma-row mark`). It is made of SVG
filters, with no WebGL, and answers with pixels from a 2D canvas (the default) or with SVG. It is
the light ink of [Wet Ink](https://github.com/public/pen) (the `wet-ink` package, MIT, a dependency
of ma), set to ma's marks: bands and progress strokes are only ever their finished picture. No ma
component imports it. An app installs it once, for every mark on the page:

```js
import { setInkRenderer } from 'ma/core/ink-renderer.js';
import { inkLite } from 'ma/ink/lite';
setInkRenderer(inkLite());
```

`ma/ink/lite` imports `wet-ink/svg`. A bundler resolves it from `node_modules`; a page that loads ma through an
import map must map it too, to the installed package's `src/renderer/svg/lite.js`.

It implements `MaInkRenderer` (see [Core: ink-renderer](core.md#ink-renderer)), so any renderer an
app has can hand a mark to it instead, for example when its own needs a GPU the page does not have.

## What it draws

Each mark is drawn with one pen, chosen by its kind and sized from ma's widest and narrowest line:

| Kind | Pen | Width |
| --- | --- | --- |
| `stroke` (light surface) | fountain pen, dye ink | nib at the middle of ma's range, flexing with ma's pressure across it |
| `stroke` (dark surface) | gel pen, covering ink | 0.9 of that nib, barely changing with pressure |
| `band` | chisel highlighter, as tall as the band | the same height whatever the pressure, laid as narrow lanes |
| `progress` | rollerball (gel pen on dark) | the nib, barely changing with pressure |

Ink on a light surface is a dye: a filter over the surface, so a thin pass shifts hue as dye does
and thick ink goes deeper. On a dark surface the ink covers, as a pigment pen's does. Every colour
comes from the mark's `colour` (its role's colour) and `surface`; light ink has no colours of its own.

Inside a line: shading that follows the pen (deeper where it slows, presses, starts, stops or
crosses the line; paler where it runs fast), a dried ring where a fountain pen lifts, texture that
runs along the stroke, grain at one or two device pixels, sparse darker specks, and the paper's
grain lit from one side. A band has fine streaks along it, each lane holding a little less or more
ink, and a darker block at each end where the tip rested. The edge follows the paper, a device
pixel or two wide, with a faint halo where ink wicked into it and a rim where dye collected.

While a coachmark is drawn in, the newest ink is wet: deeper than it will dry, by a share of its
own density. Thin, fast film dries within a few tenths of a second behind the pen; thick ink stays
wet while the pen moves. After the pen lifts the ink settles: it stays wet for about a quarter of a
second and is dry by about 0.6 s. Light ink's `settle` is 1 s, so ma goes on asking for frames that long and the
finished frame follows on from the last of them. Covering ink on a dark surface looks the same wet.

In forced colours a mark is a plain line in the system colour, with no texture, and a band is a
thin line under its text. With reduced motion ma asks only for the finished mark.

## Options

`inkLite({ output })`:

| Option | Values | Default | What it does |
| --- | --- | --- | --- |
| `output` | `'canvas'`, `'svg'` | `'canvas'` | What each frame is: pixels composited on a canvas from the mark's kept picture, or SVG with no canvas. |

Both outputs draw the same picture (one builder makes it) and reveal and settle it the same way;
they differ in where the work is done:

- **`'canvas'`**: the mark's SVG is made in a worker (on the main thread where there is none), and,
  at the frame's device-pixel size, goes through an `<img>` (a `data:` URL) into a canvas once,
  which is kept. Each reveal frame masks that picture to the part of each stroke the
  pen has reached, on a canvas, and multiplies the wet ink in pixel by pixel. The browser only shows
  the finished pixels.
- **`'svg'`**: every frame is SVG and no canvas is made. Each stroke's picture is an `<image>` of its
  own SVG (a `data:` URL); the reveal is a mask of paths along the drawn-so-far centreline, one per
  stroke (so a later stroke cannot show early); the wet ink is a copy of what is shown, its colour
  multiplied by more of the same dye (a colour matrix), in place of it where the wet runs are (each
  pixel the runs touch, as on the canvas). A coachmark is answered with one `<svg>` element per mark,
  changed in place each frame; a band or progress stroke with its picture's SVG markup. The browser
  draws the filters when it paints the frame.

One renderer is enough for a page: it keeps each mark's picture while the mark is shown, and lets
it go when ma calls `release(mark)`.

The returned renderer also has `output`, `timings(mark)`, how long the mark's picture took
(`{ ms }`, once made), and `svgOf(mark)`, the mark's picture as SVG, for inspection.

## Cost

Measured on ma's own light ink before it became Wet Ink's, and not measured again since, so take
them as a guide: Wet Ink's draws more of each picture's detail, and makes the `'canvas'` output's
picture in a worker rather than on the main thread. In headless Chrome 158 on a desktop (a GTX 1060 for WebGL; the page itself was rasterised
and composited in software, which is what headless Chrome does here even with GPU flags), at dpr 1
and 2, light and dark, on a coachmark's loop (172 by 56 CSS px) and a two-line strike:

| | `'canvas'` | `'svg'` |
| --- | --- | --- |
| A mark's picture, main thread | 3 to 6 ms to make, ready in 6 to 15 ms (the filters run on the main thread, drawn into the canvas) | 4 to 7 ms to make and decode; then 3 to 10 ms of raster to show it, off the main thread |
| A reveal frame, main thread | 0.2 to 0.5 ms (dark), 0.4 to 0.9 ms (light, with the wet ink); 0.5 to 1.5 ms of tasks in all | about 0.1 ms to answer and 0.5 to 0.9 ms of tasks in all (dark); 1 to 1.4 ms to answer and 3 to 5 ms in all, with style and paint (light) |
| A reveal frame, raster | none: the canvas is shown as it is | 2 to 8 ms (dark), 15 to 60 ms (light): the browser runs the picture's filters again each frame the mask changes |
| Frame rate during a reveal | 60 fps throughout | 60 fps dark; 23 to 48 fps light |
| A dpr change with no refit (measured as CSS zoom 2 on a mark drawn at dpr 1) | the pixels are scaled | drawn again at the new resolution, but the picture's grain and edges were made for the old ratio: about as soft as the scaled pixels |
| Canvases | one kept per mark (and one per stroke for a reveal of several), plus two or three made for each reveal frame | none |

A band or a progress stroke is drawn once, still: in `'svg'` it costs a little more on the main
thread (the SVG is set as a background) and its raster happens off it.

So `'canvas'` is the default: in `'svg'`, the browser does not keep the filtered picture of an
`<image>` as pixels while a mask over it changes, so each reveal frame rasterises the filters again,
which costs more than the canvas's whole frame (2 to 8 ms a frame for the picture alone, on a dark
surface), and on a light surface the wet ink draws it again once per wetness, which drops frames.
GPU raster was not measured. Use `'svg'` where a canvas is not wanted (SVG all the way through) and
marks are mostly still.

`timeout` is 3000 ms. The pictures are made one after another, and the time starts again as each arrives, so a page
of many marks fills in as they are made; a mark fails only when light ink has answered nothing for 3000 ms. Before its first answer, which waits for the
worker file to download and start, it has 60 s. The first mark on a page takes longer while the browser warms up. With
software rendering a large mark can take several times as long.

## Content Security Policy

Light ink needs `img-src data:`: the picture is a `data:` image, drawn into a canvas
(`'canvas'`) or shown as an SVG `<image>` (`'svg'`, which uses no `style` attributes). Images from
`data:` URLs do not taint a canvas, so ma's `inkImage` (which the band uses) can read it. The
`'canvas'` output's worker is a script from the page's own origin (`worker-src`, or else `script-src`, `'self'`); a
bundler must copy `wet-ink/svg/mark-worker.js` beside the bundled code (ma's site does), and where
the worker cannot load, the pictures are made on the main thread. See [Serve under a strict CSP](../how-to/serve-under-a-strict-csp.md).

## Limits

- Nothing flows. Shading, pools and rims follow the pen's speed and pressure; ink does not run
  into corners or bridge gaps, and a crossing is darkened where the line truly crosses itself.
- The wet ink is a deeper colour only: there is no shine, and nothing runs while it is wet.
- There is no light beyond the paper's grain: no gloss, no light through the sheet, no fluorescence.
- One ink per mark: a band over another mark does not mix with it.
