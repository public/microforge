// A CI log as a terminal would leave it (mf-ypd7): lines of text with style runs, fed a chunk at
// a time. A chunk may end anywhere, inside a line or a control sequence. The log is written by
// whatever a branch runs, so this only ever produces strings and plain style objects: no markup,
// no links, and no sequence can hide a line (a newline ends any sequence).
(function (root) {
  'use strict';
  const MAX_COL = 4096; // the furthest a cursor move reaches
  const WORK = 4 * 1024 * 1024; // padding and blanking the whole log may ask for
  const MAX_PARAMS = 64;
  const MAX_STYLES = 4096;
  const SPECIAL = /[\x00-\x08\x0a-\x1f\x7f-\x9f]/g; // every control but the tab

  const PLAIN = Object.freeze({ fg: null, bg: null, bold: false, dim: false, italic: false, underline: false, inverse: false, strike: false });
  const keyOf = s => [s.fg, s.bg, s.bold, s.dim, s.italic, s.underline, s.inverse, s.strike].join();
  const PLAIN_KEY = keyOf(PLAIN);

  const byte = n => Math.max(0, Math.min(255, n | 0));
  const hex = (r, g, b) => '#' + [r, g, b].map(n => byte(n).toString(16).padStart(2, '0')).join('');

  // One SGR sequence's parameters applied to a style. A colour is 0..255 (the terminal's own
  // palette) or '#rrggbb'.
  function sgr(style, params) {
    const s = Object.assign({}, style);
    const parts = params.split(';');
    for (let i = 0; i < parts.length; i++) {
      const sub = parts[i].split(':').map(Number);
      const c = sub[0];
      if (c === 38 || c === 48 || c === 58) {
        let colour = null;
        if (sub.length > 1) {
          if (sub[1] === 5 && sub.length > 2) colour = byte(sub[2]);
          else if (sub[1] === 2 && sub.length >= 5) colour = hex(...sub.slice(-3));
        } else {
          const mode = Number(parts[i + 1]);
          if (mode === 5 && i + 2 < parts.length) { colour = byte(Number(parts[i + 2])); i += 2; }
          else if (mode === 2 && i + 4 < parts.length) { colour = hex(Number(parts[i + 2]), Number(parts[i + 3]), Number(parts[i + 4])); i += 4; }
          else break; // cut short: what follows can't be told apart from the colour's numbers
        }
        if (colour !== null && c !== 58) s[c === 38 ? 'fg' : 'bg'] = colour;
      } else if (c === 0) Object.assign(s, PLAIN);
      else if (c === 1) s.bold = true;
      else if (c === 2) s.dim = true;
      else if (c === 3) s.italic = true;
      else if (c === 4) s.underline = sub[1] !== 0;
      else if (c === 7) s.inverse = true;
      else if (c === 9) s.strike = true;
      else if (c === 21) s.underline = true;
      else if (c === 22) s.bold = s.dim = false;
      else if (c === 23) s.italic = false;
      else if (c === 24) s.underline = false;
      else if (c === 27) s.inverse = false;
      else if (c === 29) s.strike = false;
      else if (c >= 30 && c <= 37) s.fg = c - 30;
      else if (c === 39) s.fg = null;
      else if (c >= 40 && c <= 47) s.bg = c - 40;
      else if (c === 49) s.bg = null;
      else if (c >= 90 && c <= 97) s.fg = c - 90 + 8;
      else if (c >= 100 && c <= 107) s.bg = c - 100 + 8;
    }
    return s;
  }

  // A line is { t: its text, r: null or [start, style, start, style, …] }, a run lasting to the
  // next one's start; null when all of it is plain.
  class Parser {
    constructor() {
      this.lines = [];
      this.style = PLAIN;
      this.styles = new Map([[PLAIN_KEY, PLAIN]]);
      this.work = WORK;
      this.state = 'text';
      this.params = '';
      this.fresh();
    }

    // The line being written: a string and its runs while it only grows; one cell per character
    // (`cells`, `marks`) once something writes over it.
    fresh() {
      this.text = '';
      this.runs = [];
      this.len = 0; // in characters, not UTF-16 units
      this.cells = null;
      this.marks = null;
      this.col = 0;
      this.any = false;
    }

    write(chunk) {
      let i = 0;
      const n = chunk.length;
      while (i < n) {
        if (this.state === 'text') {
          SPECIAL.lastIndex = i;
          const found = SPECIAL.exec(chunk);
          const end = found ? found.index : n;
          if (end > i) this.put(chunk.slice(i, end));
          if (found) this.control(found[0]);
          i = end + 1;
        } else {
          this.sequence(chunk[i]);
          i++;
        }
      }
      return this;
    }

    control(c) {
      this.any = true;
      if (c === '\n') this.newline();
      else if (c === '\r') this.col = 0;
      else if (c === '\b') this.col = Math.max(0, this.col - 1);
      else if (c === '\x1b') this.state = 'escape';
      else if (c === '\x9b') { this.state = 'csi'; this.params = ''; }
      else if (c === '\x90' || c === '\x98' || c === '\x9d' || c === '\x9e' || c === '\x9f') this.state = 'string';
    }

    // Inside a control sequence, a character at a time: what is ignored is never stored.
    sequence(c) {
      const code = c.charCodeAt(0);
      if (c === '\n' || c === '\r') { this.state = 'text'; this.control(c); return; }
      if (code === 0x18 || code === 0x1a) { this.state = 'text'; return; }
      if (c === '\x1b') { this.state = this.state === 'string' ? 'string-escape' : 'escape'; return; }
      switch (this.state) {
        case 'escape':
          if (c === '[') { this.state = 'csi'; this.params = ''; }
          else if (c === ']' || c === 'P' || c === 'X' || c === '^' || c === '_') this.state = 'string';
          else if (code >= 0x20 && code <= 0x2f) this.state = 'intermediate';
          else this.state = 'text';
          break;
        case 'intermediate':
          if (!(code >= 0x20 && code <= 0x2f)) this.state = 'text';
          break;
        case 'csi':
          if (code >= 0x20 && code <= 0x3f) { if (this.params.length <= MAX_PARAMS) this.params += c; }
          else {
            this.state = 'text';
            if (code >= 0x40 && code <= 0x7e && this.params.length <= MAX_PARAMS) this.csi(c);
          }
          break;
        case 'string': // OSC, DCS and the like: a title or a link's address, up to BEL or ST
          if (code === 0x07 || code === 0x9c) this.state = 'text';
          break;
        case 'string-escape':
          if (c === '\\') this.state = 'text';
          else { this.state = 'escape'; this.sequence(c); }
          break;
      }
    }

    csi(final) {
      const p = this.params;
      if (!/^[0-9;:]*$/.test(p)) return; // private or with intermediates: none of them is ours
      const n = Math.min(MAX_COL, parseInt(p, 10) || 0);
      if (final === 'm') this.restyle(sgr(this.style, p));
      else if (final === 'G' || final === '`') this.col = Math.max(0, n - 1);
      else if (final === 'C') this.col = Math.min(Math.max(this.col, MAX_COL), this.col + (n || 1));
      else if (final === 'D') this.col = Math.max(0, this.col - (n || 1));
      else if (final === 'K') this.erase(n);
    }

    restyle(s) {
      const key = keyOf(s);
      let kept = this.styles.get(key);
      if (!kept) {
        kept = Object.freeze(s);
        if (this.styles.size < MAX_STYLES) this.styles.set(key, kept);
      }
      this.style = kept;
    }

    spend(n) {
      if (n > this.work) return false;
      this.work -= n;
      return true;
    }

    toCells() {
      if (this.cells) return;
      this.cells = Array.from(this.text);
      this.marks = new Array(this.cells.length).fill(PLAIN);
      let at = 0, run = 0, style = PLAIN;
      for (let unit = 0; at < this.cells.length; unit += this.cells[at].length, at++) {
        while (run < this.runs.length && this.runs[run] <= unit) { style = this.runs[run + 1]; run += 2; }
        this.marks[at] = style;
      }
      this.text = '';
      this.runs = [];
    }

    put(s) {
      this.any = true;
      if (this.col > this.len) {
        const gap = this.col - this.len;
        const col = this.col;
        this.col = this.len;
        if (this.spend(gap)) {
          const style = this.style;
          this.style = PLAIN;
          this.put(' '.repeat(gap));
          this.style = style;
          this.col = col;
        }
      }
      if (!this.cells && this.col < this.len) this.toCells();
      if (this.cells) {
        for (const ch of s) {
          this.cells[this.col] = ch;
          this.marks[this.col] = this.style;
          this.col++;
        }
        this.len = this.cells.length;
        return;
      }
      const last = this.runs.length ? this.runs[this.runs.length - 1] : PLAIN;
      if (last !== this.style) this.runs.push(this.text.length, this.style);
      this.text += s;
      // Count characters only where there can be fewer of them than units.
      const count = /[\ud800-\udfff]/.test(s) ? Array.from(s).length : s.length;
      this.len += count;
      this.col += count;
    }

    // ESC[K: 0 from the cursor to the end, 1 from the start to the cursor, 2 the whole line.
    erase(mode) {
      this.any = true;
      if (mode === 0 && this.col >= this.len) return;
      if (mode === 2 || (mode === 1 && this.col >= this.len)) {
        const col = this.col;
        this.fresh();
        this.any = true;
        this.col = col;
        return;
      }
      if (mode === 0) {
        if (this.col === 0) { this.fresh(); this.any = true; return; }
        this.toCells();
        this.cells.length = this.marks.length = this.len = this.col;
      } else if (mode === 1 && this.spend(this.col + 1)) {
        this.toCells();
        this.cells.fill(' ', 0, this.col + 1);
        this.marks.fill(PLAIN, 0, this.col + 1);
      }
    }

    line() {
      if (!this.cells) return { t: this.text, r: this.runs.length ? this.runs.slice() : null };
      const runs = [];
      let unit = 0, last = PLAIN;
      for (let i = 0; i < this.cells.length; i++) {
        if (this.marks[i] !== last) { last = this.marks[i]; runs.push(unit, last); }
        unit += this.cells[i].length;
      }
      return { t: this.cells.join(''), r: runs.length ? runs : null };
    }

    newline() {
      this.lines.push(this.line());
      this.fresh();
    }

    // The line still being written, or null: the only one more output can change.
    partial() {
      return this.any ? this.line() : null;
    }

    // The log is over: the last line is a line, newline or not.
    end() {
      if (this.any) this.newline();
      this.state = 'text';
      return this;
    }
  }

  // The colours past the terminal's sixteen: the 216 of its cube and its 24 greys.
  function rgb(value) {
    if (typeof value === 'string') return [1, 3, 5].map(i => parseInt(value.slice(i, i + 2), 16));
    const palette = ['#000000', '#ff7b72', '#6fd08c', '#e3b95b', '#7aa7ff', '#d797f0', '#5fd0d8', '#d6d3ca', '#55535e', '#ffa198', '#94e6ad', '#f4d27a', '#a5c4ff', '#e8baff', '#8ce8ee', '#ffffff'];
    if (value < 16) return rgb(palette[value]);
    if (value >= 232) return [0, 0, 0].fill(8 + (value - 232) * 10);
    const n = value - 16, level = v => (v ? 55 + v * 40 : 0);
    return [level(Math.floor(n / 36)), level(Math.floor(n / 6) % 6), level(n % 6)];
  }

  const css = value => 'rgb(' + rgb(value).join(', ') + ')';

  const luminance = c => {
    const [r, g, b] = c.map(v => { const x = v / 255; return x <= 0.03928 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4; });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  const contrast = (a, b) => {
    const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
    return (hi + 0.05) / (lo + 0.05);
  };

  // A colour as text on `on`: its own where that reads (4.5:1), else moved towards white or black
  // until it does.
  function readable(value, on) {
    const c = rgb(value), to = contrast([255, 255, 255], on) > contrast([0, 0, 0], on) ? 255 : 0;
    let out = c;
    for (let k = 1; k <= 20 && contrast(out, on) < 4.5; k++) out = c.map(v => Math.round(v + (to - v) * k / 20));
    return 'rgb(' + out.join(', ') + ')';
  }

  const api = { Parser, PLAIN, rgb, css, readable, contrast };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  else root.MfLog = api;
})(typeof self !== 'undefined' ? self : this);
