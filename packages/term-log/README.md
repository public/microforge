# term-log

Terminal output as a terminal would leave it: lines of text with style runs. It reads a log that
is still being written, a chunk at a time, split anywhere. One file, `log-parser.js`, with no
dependencies and no build step; not published.

The output may be hostile. The parser only produces strings and plain style objects (no markup,
no links), no sequence can hide a line, and the padding and styles a log can ask for are bounded.

## API

Loaded as a script it sets the global `TermLog`; in node, `require` returns the same object.

```js
const { Parser } = require('./log-parser.js');
const p = new Parser();
p.write('\x1b[31mred\x1b[0m\nhalf');
p.lines;     // the finished lines: [{ t: 'red', r: [0, { fg: 1, … }] }]
p.partial(); // the line still being written, or null: { t: 'half', r: null }
p.end();     // the log is over: the last line joins `lines`
```

A line is `{ t, r }`: its text, and `null` or `[start, style, start, style, …]`, each run lasting
to the next one's start (in UTF-16 units). A style has `fg`, `bg` (null, 0 to 255, or
`'#rrggbb'`), `bold`, `dim`, `italic`, `underline`, `inverse` and `strike`. `PLAIN` is the style
with none of them.

For drawing: `rgb(colour)` gives `[r, g, b]` (the sixteen named colours as a dark theme has them),
`css(colour)` the CSS for it, `contrast(a, b)` the contrast ratio of two `rgb` values, and
`readable(colour, on)` the colour, moved towards white or black until it reads on `on` (4.5:1).

## What it understands

Line feed, carriage return, backspace and tab; colours and weights (SGR: 16, 256 and truecolor);
moving along a line (CSI `G`, `` ` ``, `C`, `D`); erasing in a line (CSI `K`). Every other
sequence is swallowed.

## Where it differs from a terminal, on purpose

| It | Because |
|---|---|
| ignores cursor moves to other lines | a log is read from top to bottom; no output may overwrite an earlier line |
| ends any sequence at a newline | an unfinished sequence must not hide what follows |
| keeps a tab as a tab | the page lays it out, and copying keeps it |
| starts a line only at a line feed: not VT, FF, IND or NEL | logs don't use them |
| gives a wide character one column, and a combining mark its own | no width tables; only overwriting such a line differs |
| ignores saving and restoring the cursor, reset, and deleting, inserting or erasing characters in place | logs don't need them, and each is a way to hide text |
| doesn't switch character sets | logs are UTF-8 |
| doesn't underline a link's text | there are no links |
| shows hidden text | no sequence may hide anything |
| doesn't blink | the page doesn't |
| gives erased cells no background | it keeps no cells that nothing wrote |
| sets nothing for a colour cut short | what is left can't be told from the colour's numbers |
| reads `38:2:r:g:b` without a colour space too | some programs write it |
| lets a cursor move reach column 4096, whatever the screen's width | a log has no screen |

A terminal also gives a line scrolled in the background set at the time; the parser has no screen.

## Tests

```sh
npm ci --ignore-scripts
npm test
```

`log-parser.test.js` holds the parser's own cases. `compare.test.js` compares it with
[`@xterm/headless`](https://www.npmjs.com/package/@xterm/headless) on odd and random logs from a
fixed seed, and checks that each difference above still is one. A failure prints the seed, the log
and where its chunks were cut.

In microforge's CI, `package.json` names the jobs that run these tests
(`microforge.fetchJobs`): only they fetch the packages, so other jobs don't depend on the npm
registry. A job that runs the suite must be on the list.
