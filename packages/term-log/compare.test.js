// The parser against a real terminal emulator, @xterm/headless: both read the same odd and random
// logs, and text or style that differ fail, but for the differences listed here and in README.md.
'use strict';
const assert = require('node:assert/strict');
const { Terminal } = require('@xterm/headless');
const { Parser, PLAIN } = require('./log-parser.js');

const COLS = 2000; // wide enough that nothing wraps
const SEED = 20260101;
const LOGS = 400;
const TOKENS = 200;
// Taller than any of these logs: what a screen scrolls in takes the background set then.
const ROWS = 300;

// A line as both are compared: each character with its style, trailing unstyled blanks left off.
const cell = (ch, style) => ch + (style ? '{' + style + '}' : '');
const trimmed = cells => {
  while (cells.length && cells[cells.length - 1] === ' ') cells.pop();
  return cells.join('');
};
const withoutLastEmpty = lines => {
  while (lines.length && lines[lines.length - 1] === '') lines.pop();
  return lines;
};
const FLAGS = ['bold', 'dim', 'italic', 'underline', 'inverse', 'strike'];
const styleOf = (fg, bg, flags) => [fg === null ? null : 'fg=' + fg, bg === null ? null : 'bg=' + bg, ...flags].filter(Boolean).join(' ');

function ours(chunks) {
  const p = new Parser();
  for (const c of chunks) p.write(c);
  return withoutLastEmpty(p.end().lines.map(({ t, r }) => {
    const cells = [];
    let unit = 0, run = 0, style = PLAIN;
    for (const ch of t) {
      while (r && run < r.length && r[run] <= unit) { style = r[run + 1]; run += 2; }
      cells.push(cell(ch, styleOf(style.fg, style.bg, FLAGS.filter(f => style[f]))));
      unit += ch.length;
    }
    return trimmed(cells);
  }));
}

async function xterm(log) {
  const term = new Terminal({ cols: COLS, rows: ROWS, scrollback: 10000, convertEol: true, allowProposedApi: true, logLevel: 'off' });
  await new Promise(done => term.write(log, done));
  const buffer = term.buffer.active, lines = [];
  const colour = (c, side) => {
    if (c['is' + side + 'Default']()) return null;
    const v = c['get' + side + 'Color']();
    return c['is' + side + 'RGB']() ? '#' + v.toString(16).padStart(6, '0') : v;
  };
  for (let y = 0; y <= buffer.baseY + buffer.cursorY; y++) {
    const line = buffer.getLine(y), cells = [];
    for (let x = 0; x < line.length; x++) {
      const c = line.getCell(x);
      if (c.getWidth() === 0) continue; // the second half of a wide character
      const set = [c.isBold(), c.isDim(), c.isItalic(), c.isUnderline(), c.isInverse(), c.isStrikethrough()];
      const flags = FLAGS.filter((_, i) => set[i]);
      // What the parser has no style for: never set on its side.
      if (c.isInvisible()) flags.push('hidden');
      if (c.isBlink()) flags.push('blink');
      cells.push(cell(c.getChars() || ' ', styleOf(colour(c, 'Fg'), colour(c, 'Bg'), flags)));
    }
    lines.push(trimmed(cells));
  }
  term.dispose();
  return withoutLastEmpty(lines);
}

// The intended differences: [why, a log that shows it, the parser's lines, xterm's]. Both sides
// are pinned, so nothing else can change behind a difference.
const DIFFERENCES = [
  ['cursor moves to other lines are ignored', 'a\nb\x1b[1Ac',
    ['a', 'bc'], ['ac']],
  ['a newline ends any sequence, so none hides a line', 'a\x1b]0;t\nb\x07c',
    ['a', 'bc'], ['ac']],
  ['a tab is kept as a tab', 'a\tb\rxx',
    ['xxb'], ['xx      b']],
  ['only a line feed starts a line: not VT, FF, IND or NEL', 'a\x0bb\x0cc\x84d\x85e',
    ['abcde'], ['a', 'b', 'c', ' d', 'e']],
  ['a wide character takes one column', '漢x\ry',
    ['yx'], ['y x']],
  ['a combining mark takes a column of its own', 'e\u0301x\ry',
    ['ýx'], ['yx']],
  ['the cursor is not saved and restored', 'abc\x1b7\rz\x1b8q',
    ['zqc'], ['zbcq']],
  ['a reset does not clear', 'abc\x1bcz',
    ['abcz'], ['z']],
  ['characters are not deleted, inserted or erased in place', 'abc\r\x1b[2Pz',
    ['zbc'], ['z']],
  ['character sets are not switched', '\x1b(0qqq',
    ['qqq'], ['───']],
  ['a link is text like any other, not underlined', '\x1b]8;;http://example.com\x1b\\a',
    ['a'], ['a{underline}']],
  ['hidden text is shown', '\x1b[8mz',
    ['z'], ['z{hidden}']],
  ['nothing blinks', '\x1b[5mz',
    ['z'], ['z{blink}']],
  ['erased cells take no background', '\x1b[41mab\x1b[K',
    ['a{bg=1}b{bg=1}'], ['a{bg=1}b{bg=1}' + ' {bg=1}'.repeat(1998)]],
  ['a colour cut short sets nothing', '\x1b[38;2;1mz',
    ['z'], ['z{fg=#010000}']],
  ['38:2:r:g:b is read without a colour space too', '\x1b[38:2:9:8:7mz',
    ['z{fg=#090807}'], ['z{fg=#080700}']],
  ['a cursor move goes past the width of the screen, up to 4096', '\x1b[5000Cx',
    [' '.repeat(4096) + 'x'], [' '.repeat(1999) + 'x']],
];

// mulberry32: the same logs on every run.
let state = SEED;
const random = () => {
  state = (state + 0x6d2b79f5) | 0;
  let t = Math.imul(state ^ (state >>> 15), 1 | state);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
};
const below = n => Math.floor(random() * n);
const pick = list => list[below(list.length)];

const WORDS = ['a', 'ok', 'error:', 'Compiling', 'app v0.1.0', ' ', '    ', '100%', '<b>', 'é', 'λ─✓', '🦀', ';', '[31m'];
const IGNORED = ['\x1b]0;title\x07', '\x1b]8;;\x07', '\x1bPdcs\x1b\\', '\x1b_apc\x1b\\', '\x1b[?25l', '\x1b[?2004h', '\x1b[>0q', '\x1b(B', '\x07', '\x00', '\x7f'];
const byte = () => below(256);
const PARAMS = [
  () => '', () => pick([0, 1, 2, 3, 4, 7, 9, 21, 22, 23, 24, 27, 29, 39, 49]),
  () => 30 + below(8), () => 40 + below(8), () => 90 + below(8), () => 100 + below(8),
  () => `38;5;${byte()}`, () => `48;5;${byte()}`,
  () => `38;2;${byte()};${byte()};${byte()}`, () => `48;2;${byte()};${byte()};${byte()}`,
  () => `38:5:${byte()}`, () => `48:2::${byte()}:${byte()}:${byte()}`,
];
const sgr = () => `\x1b[${Array.from({ length: 1 + below(3) }, () => pick(PARAMS)()).join(';')}m`;
const column = () => pick(['', 0, 1, 2, 5, 12, 30]);
const COMMON = [[10, () => pick(WORDS)], [5, sgr], [2, () => '\n'], [1, () => '\r\n'], [2, () => pick(IGNORED)]];
// What moves the cursor or erases. Erasing resets the background first (see DIFFERENCES).
const MOVES = [[2, () => '\r'], [1, () => '\b'], [1, () => `\x1b[${column()}${pick(['G', 'C', 'D', '`'])}`], [2, () => `\x1b[49m\x1b[${pick(['', 0, 1, 2])}K`]];
// A tab can only be compared where nothing is written over it.
const TABS = [[3, () => '\t']];

function randomLog(tabs) {
  const kinds = COMMON.concat(tabs ? TABS : MOVES);
  const total = kinds.reduce((n, [weight]) => n + weight, 0);
  let log = '', since = 0;
  for (let i = 0; i < TOKENS; i++) {
    let at = below(total);
    const [, make] = kinds.find(([weight]) => (at -= weight) < 0);
    let token = make();
    if (++since > 40) token = '\n';
    if (token.endsWith('\n')) since = 0;
    log += token;
  }
  return log;
}

// Cut anywhere but inside a surrogate pair: chunks are decoded text.
function chunks(log) {
  const out = [];
  let from = 0;
  while (from < log.length) {
    let to = from + 1 + below(pick([3, 30, 300]));
    if (/[\udc00-\udfff]/.test(log[to] || '')) to++;
    out.push(log.slice(from, to));
    from = to;
  }
  return out;
}

// What xterm makes of a tab: the cursor moves to the next eighth column and writes nothing.
const expandTabs = lines => withoutLastEmpty(lines.map(line => {
  const cells = [];
  for (const [whole, ch] of line.matchAll(/([\s\S])(?:\{[^}]*\})?/gu)) {
    if (ch !== '\t') cells.push(whole);
    else do cells.push(' '); while (cells.length % 8);
  }
  return trimmed(cells);
}));

function same(mine, theirs, what) {
  const n = Math.max(mine.length, theirs.length);
  for (let i = 0; i < n; i++) {
    assert.equal(mine[i], theirs[i], `${what}\nline ${i + 1}: the parser (actual) and xterm (expected) differ`);
  }
}

async function main() {
  let failed = 0;
  const check = async (name, test) => {
    try { await test(); } catch (e) { failed++; console.error('FAIL ' + name + '\n' + e.message); }
  };
  for (const [why, log, mine, theirs] of DIFFERENCES) {
    await check('intended difference: ' + why, async () => {
      assert.notDeepEqual(mine, theirs, 'not a difference: ' + JSON.stringify(log));
      assert.deepEqual(ours([log]), mine, 'the parser: ' + JSON.stringify(log));
      assert.deepEqual(await xterm(log), theirs, 'xterm (if it now agrees, take this off the list and README.md): ' + JSON.stringify(log));
    });
  }
  await check('odd logs', async () => {
    for (const log of [
      '50%\r100%\ndone\r\n', 'abcdef\rxy\n', 'Compiling\r\x1b[KFinished\n', 'half\x1b[2K\rall\n', 'abcd\x1b[2D\x1b[1K\n',
      '\x1b[31mred\r\x1b[32mg', '\x1b[32ma\nb\x1b[0m\n', '🦀🦀x\ry\n', '\x1b]0;title\x07x\x9b31mw\x9d0;t\x9cv', 'a\x1b[1\x18b\x1b\x1b[31mc\n',
      'x\n\n\n', 'end\x1b', 'end\x1b[3',
    ]) same(ours([log]), await xterm(log), JSON.stringify(log));
  });
  for (let i = 0; i < LOGS && !failed; i++) {
    const tabs = i % 5 === 4;
    const log = randomLog(tabs);
    const cut = chunks(log);
    await check('random log', async () => {
      const mine = ours(cut);
      same(tabs ? expandTabs(mine) : mine, await xterm(log), `seed ${SEED}, log ${i}: ${JSON.stringify(log)}\nchunks: ${JSON.stringify(cut.map(c => c.length))}`);
    });
  }
  console.log(failed ? `${failed} comparison(s) with xterm failed` : `agrees with xterm on ${LOGS} random logs and the odd ones; ${DIFFERENCES.length} intended differences`);
  process.exit(failed ? 1 : 0);
}

main().catch(e => { console.error(e); process.exit(1); });
