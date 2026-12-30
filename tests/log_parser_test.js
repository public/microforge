// The CI page's log parser (assets/log-parser.js, mf-ypd7). Run by tests/log_viewer.rs.
'use strict';
const assert = require('node:assert/strict');
const { Parser, PLAIN, rgb, readable, contrast } = require('../assets/log-parser.js');

const E = '\x1b[';
const parse = (...chunks) => {
  const p = new Parser();
  for (const c of chunks) p.write(c);
  return p.end().lines;
};
const texts = (...chunks) => parse(...chunks).map(l => l.t);
// [[text, the style's non-default fields], …]
const runs = line => {
  const out = [], r = line.r || [];
  const starts = [[0, PLAIN]];
  for (let i = 0; i < r.length; i += 2) starts.push([r[i], r[i + 1]]);
  starts.forEach(([from, style], i) => {
    const to = i + 1 < starts.length ? starts[i + 1][0] : line.t.length;
    if (to > from) out.push([line.t.slice(from, to), Object.fromEntries(Object.entries(style).filter(([k, v]) => v !== PLAIN[k]))]);
  });
  return out;
};
const styled = input => runs(parse(input)[0]);

const tests = {
  'plain lines, with and without a last newline'() {
    assert.deepEqual(texts('a\nb\n'), ['a', 'b']);
    assert.deepEqual(texts('a\n\nb'), ['a', '', 'b']);
    assert.equal(parse('plain')[0].r, null);
  },
  '16 colours, bright ones, backgrounds and resets'() {
    assert.deepEqual(styled(`${E}31mred${E}0m no ${E}92;44mok${E}39m bg${E}49m${E}mx`), [
      ['red', { fg: 1 }], [' no ', {}], ['ok', { fg: 10, bg: 4 }], [' bg', { bg: 4 }], ['x', {}],
    ]);
  },
  'bold, dim, italic, underline, inverse, strike and their ends'() {
    assert.deepEqual(styled(`${E}1;2;3;4;7;9ma${E}22mb${E}23;24;27;29mc`), [
      ['a', { bold: true, dim: true, italic: true, underline: true, inverse: true, strike: true }],
      ['b', { italic: true, underline: true, inverse: true, strike: true }],
      ['c', {}],
    ]);
  },
  '256 colours and truecolor, with semicolons and colons'() {
    assert.deepEqual(styled(`${E}38;5;208ma${E}48;2;1;2;3mb${E}0m${E}38:5:33mc${E}38:2::255:128:0md${E}38:2:9:8:7me`), [
      ['a', { fg: 208 }], ['b', { fg: 208, bg: '#010203' }], ['c', { fg: 33 }], ['d', { fg: '#ff8000' }], ['e', { fg: '#090807' }],
    ]);
    assert.deepEqual(styled(`${E}38;5;1;1mx`), [['x', { fg: 1, bold: true }]]);
    assert.deepEqual(styled(`${E}38;2;1mx`), [['x', {}]], 'a colour cut short sets nothing');
  },
  'a style carries to the next line'() {
    assert.deepEqual(parse(`${E}32ma\nb${E}0m\n`).map(runs), [[['a', { fg: 2 }]], [['b', { fg: 2 }]]]);
  },
  'CR and progress lines overwrite as a terminal does'() {
    assert.deepEqual(texts('50%\r100%\ndone\r\n'), ['100%', 'done']);
    assert.deepEqual(texts('abcdef\rxy\n'), ['xycdef']);
    assert.deepEqual(texts(`Compiling a v1\r${E}KFinished\n`), ['Finished']);
    assert.deepEqual(texts(`half${E}2K\rall\n`), ['all']);
    assert.deepEqual(texts(`abc${E}1Gx\n`), ['xbc']);
    assert.deepEqual(texts(`abcd\b\bXY\n`), ['abXY']);
    assert.deepEqual(texts(`abcd${E}2D${E}1K\n`), ['   d']);
    assert.deepEqual(texts(`a${E}3Cb\n`), ['a   b']);
    assert.deepEqual(styled(`${E}31mred\r${E}32mg`), [['g', { fg: 2 }], ['ed', { fg: 1 }]]);
    assert.deepEqual(texts('🦀🦀x\ry\n'), ['y🦀x']);
    assert.deepEqual(runs(parse(`🦀${E}31mab\r.`)[0]), [['.ab', { fg: 1 }]]);
  },
  'any split into chunks gives the same lines'() {
    const log = `${E}1;38;2;10;20;30mhead${E}0m\r\n::: step 1: build\n10%\r50%\r${E}2K100% 🦀\n\x1b]8;;https://example.com\x1b\\text\x1b]8;;\x07\n${E}31mopen`;
    const whole = JSON.stringify(parse(log));
    for (let a = 0; a <= log.length; a++) {
      // a split inside a surrogate pair can't happen: chunks are decoded text
      if (/[\udc00-\udfff]/.test(log[a] || '')) continue;
      assert.equal(JSON.stringify(parse(log.slice(0, a), log.slice(a))), whole, 'split at ' + a);
    }
    assert.equal(JSON.stringify(parse(...Array.from(log))), whole, 'a character at a time');
  },
  'the open line can be read and only it changes'() {
    const p = new Parser().write('one\ntwo 10%');
    assert.equal(p.lines.length, 1);
    assert.equal(p.partial().t, 'two 10%');
    const first = p.lines[0];
    p.write('\rtwo 90%');
    assert.equal(p.partial().t, 'two 90%');
    p.write('\n');
    assert.equal(p.partial(), null);
    assert.equal(p.lines[0], first);
  },
  'other sequences leave no trace'() {
    assert.deepEqual(texts(`${E}2J${E}H${E}?25l${E}10A${E}>0qa\x1b(Bb\x1bcc\x07d\x00e\x7ff\x1b7g\n`), ['abcdefg']);
    assert.deepEqual(texts('\x1b]0;title\x07x\x1bPdcs\x1b\\y\x1b_apc\x1b\\z\x9b31mw\x9d0;t\x9cv\n'), ['xyzwv']);
    assert.deepEqual(texts('a\tb\n'), ['a\tb']);
  },
  'private CSI cannot change style or erase output'() {
    assert.deepEqual(styled(`a${E}?31mb${E}>1mc`), [['abc', {}]]);
    assert.deepEqual(texts(`keep\r${E}?2K\n`), ['keep']);
  },
  'a URL in an escape sequence never reaches the text'() {
    const line = parse('\x1b]8;;javascript:alert(1)\x07click\x1b]8;;\x07\n')[0];
    assert.deepEqual(line, { t: 'click', r: null });
  },
  'a broken or endless sequence hides no line'() {
    assert.deepEqual(texts('\x1b]0;never ended\nnext\n'), ['', 'next']);
    assert.deepEqual(texts(`a${E}31\nb\n`), ['a', 'b']);
    assert.deepEqual(texts(`${E}${'1;'.repeat(100000)}mx\n`), ['x']);
    assert.deepEqual(texts(`\x1b]${'y'.repeat(100000)}\x07x\n`), ['x']);
    assert.deepEqual(texts(`a\x1b[1\x18b\x1b\x1b[31mc\n`), ['abc']);
    assert.deepEqual(texts(`end\x1b`), ['end']);
    assert.deepEqual(texts(`end${E}3`), ['end']);
  },
  'HTML stays text'() {
    assert.deepEqual(texts('<img src=x onerror=alert(1)>&amp;\n'), ['<img src=x onerror=alert(1)>&amp;']);
  },
  'colours past the sixteen, and text kept readable on a dark log'() {
    assert.deepEqual([rgb(16), rgb(196), rgb(231), rgb(232), rgb(255), rgb('#0a0b0c')], [[0, 0, 0], [255, 0, 0], [255, 255, 255], [8, 8, 8], [238, 238, 238], [10, 11, 12]]);
    const dark = [18, 18, 23];
    for (let i = 16; i < 256; i++) assert.ok(contrast(readable(i, dark).match(/\d+/g).map(Number), dark) >= 4.5, 'colour ' + i);
    for (const on of [[255, 255, 255], [128, 128, 128], dark]) assert.ok(contrast(readable('#7f7f7f', on).match(/\d+/g).map(Number), on) >= 4.5, String(on));
    assert.equal(readable('#ffffff', dark), 'rgb(255, 255, 255)');
  },
  'hostile logs are bounded'() {
    const started = Date.now();
    const long = parse('x'.repeat(5_000_000))[0];
    assert.equal(long.t.length, 5_000_000);
    assert.equal(parse(`${E}31ma${E}32mb`.repeat(100_000))[0].t.length, 200_000);
    assert.equal(parse('a\r'.repeat(1_000_000))[0].t, 'a');
    assert.equal(parse('x'.repeat(100_000) + `\r${E}1C${E}1K`.repeat(100_000))[0].t.length, 100_000);
    const far = parse(`${E}999999999Cx\n`.repeat(100_000));
    assert.ok(far.reduce((n, l) => n + l.t.length, 0) < 5_000_000, 'cursor moves pad only so much');
    const p = new Parser();
    for (let i = 0; i < 100_000; i++) p.write(`${E}38;2;${i % 256};${(i >> 8) % 256};0mz`);
    assert.ok(p.styles.size <= 4096);
    assert.ok(Date.now() - started < 30_000, 'took ' + (Date.now() - started) + ' ms');
  },
};

let failed = 0;
for (const [name, test] of Object.entries(tests)) {
  try { test(); } catch (e) { failed++; console.error('FAIL ' + name + '\n' + e.stack); }
}
console.log(`${Object.keys(tests).length - failed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
