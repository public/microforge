// The CI page's log (mf-ypd7), over log-parser.js. New output is appended: a row already on the
// page is rewritten only when the log itself rewrote it (a progress line), so opened steps, the
// selection and the reader's place stay. Lines are kept whole in memory and drawn a chunk at a time
// as the reader scrolls to them. Everything from the log is set as text, never as markup.
(function () {
  'use strict';
  const CHUNK = 50; // limit the work done in one viewport drawing
  const SHOWN = 10000; // characters of one line drawn at first
  const MORE = 100000; // and with each "show more"
  const SPANS = 16; // styled runs per line; hostile styling beyond these is rendered as text
  const STYLE_BUDGET = 8000; // styled nodes across the view; preserve all text after it is spent
  const OPEN = /^::: step (\d+): (?!exit \d+ after \d+s$)(.*)$/;
  // A step may end without a newline, or with CR (which can leave old characters after the
  // marker). Runner markers are plain text and cannot authenticate their origin.
  const EXIT = /::: step (\d+): exit (\d+) after (\d+)s/;
  const EXIT_END = /::: step (\d+): exit (\d+) after (\d+)s$/;
  const RETRY = /^microforge: retried(?: on [^:\n]+)?: /;
  const MARKER = '::: ';

  const el = (tag, cls, text) => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  };
  const sameLine = (a, b) => a.t === b.t && (a.r === b.r || (!!a.r && !!b.r && a.r.length === b.r.length && a.r.every((x, i) => x === b.r[i])));
  const endsStep = (m, text, step) => !!m && !!step && step.n === m[1] && (m.index === 0 || m.index + m[0].length === text.length);

  // One job's log (or the run's own notices): its parser and its rows.
  class Section {
    constructor(view, job, title) {
      this.view = view;
      this.job = job;
      this.root = el('div', 'log-section');
      if (title) this.root.append(el('div', 'log-job', title));
      this.body = el('div');
      this.root.append(this.body);
      this.reset();
    }

    reset() {
      for (const step of this.steps || []) this.view.headings.unobserve(step.summary);
      for (const c of this.chunks || []) {
        this.view.watcher.unobserve(c.el);
        this.view.deferred.delete(c);
        if (c.drawn) this.view.forgetStyles(c.el);
      }
      if (this.frame) cancelAnimationFrame(this.frame);
      this.frame = 0;
      this.raw = '';
      this.parser = new TermLog.Parser();
      this.chunks = []; // {el, first, rows: [line index], drawn}
      this.steps = []; // {n, open line, exit line, code, el, body, status, touched}
      this.stepAt = new Map(); // line index of a marker -> step
      this.shown = new Map(); // long lines expanded by the reader, retained when undrawn
      this.placed = 0; // finished lines placed
      this.tail = null; // {index, line}: the open line's row
      this.open = null; // the step being filled
      this.lastClosed = null; // a later marker before the next step can correct a quoted one
      this.over = false;
      this.body.replaceChildren();
    }

    get container() { return this.open ? this.open.body : this.body; }

    line(i) {
      return i < this.parser.lines.length ? this.parser.lines[i] : this.parser.partial();
    }

    // The log as fetched whole: what is new is fed; a log that isn't the one we had starts over.
    set(text) {
      if (text === this.raw) return;
      // A response for this same section can arrive after a newer one. Its raw log is append-only;
      // never let a stale or inconsistent snapshot replace text the reader has already seen.
      if (!text.startsWith(this.raw)) return;
      this.feed(text.slice(this.raw.length));
    }

    feed(delta, defer = false) {
      if (!delta) return;
      this.raw += delta;
      this.parser.write(delta);
      // A noisy progress line may be rewritten hundreds of times in a frame. Its last state is
      // all a reader can see; coalesce its DOM work without dropping any raw or parsed output.
      if (defer) {
        if (!this.frame) this.frame = requestAnimationFrame(() => { this.frame = 0; this.place(); });
      } else {
        if (this.frame) cancelAnimationFrame(this.frame);
        this.frame = 0;
        this.place();
      }
    }

    finish() {
      if (this.over) return;
      this.over = true;
      if (this.frame) cancelAnimationFrame(this.frame);
      this.frame = 0;
      this.parser.end();
      this.place();
      if (this.open) {
        this.open.status.textContent = 'did not finish';
        this.open.status.className = 'state s fail';
        this.open.el.className = 'step fail';
        this.open.failed = true;
        this.open = null;
      }
    }

    place() {
      const lines = this.parser.lines;
      while (this.placed < lines.length) {
        const i = this.placed++, line = lines[i];
        const provisional = this.tail && this.tail.index === i ? this.tail : null;
        this.tail = null;
        // Prefer a marker at the end: untrusted output may have quoted another one earlier
        // on a line without a newline before the runner's own marker.
        let m = EXIT_END.exec(line.t) || EXIT.exec(line.t);
        if (endsStep(m, line.t, this.open)) {
          if (provisional) this.unplace(i);
          this.close(i, m[2], m[3]);
          continue;
        }
        if (this.correctExit(i, line, m, provisional)) continue;
        // A box loss can leave a step open before mf appends a retry notice and starts the
        // steps again in the same log. Keep the notice as text and end the abandoned step.
        if (this.open && RETRY.test(line.t)) {
          if (!provisional) this.add(i);
          else if (!sameLine(provisional.line, line)) this.redraw(i);
          this.open.exit = i;
          this.open.status.textContent = 'did not finish';
          this.open.status.className = 'state s fail';
          this.open.el.className = 'step fail';
          this.open.failed = true;
          this.open = null;
          continue;
        }
        m = OPEN.exec(line.t);
        if (m && !this.open) {
          if (provisional) this.unplace(i);
          this.begin(i, m[1], m[2]);
          continue;
        }
        if (!provisional) this.add(i);
        else if (!sameLine(provisional.line, line)) this.redraw(i);
      }
      const part = this.over ? null : this.parser.partial();
      // A line that may turn out to be a step's marker waits for its end.
      const maybe = part && (part.t.startsWith(MARKER) || MARKER.startsWith(part.t));
      if (part && !maybe) {
        const i = lines.length;
        if (!this.tail) this.add(i);
        else if (!sameLine(this.tail.line, part)) this.redraw(i);
        this.tail = { index: i, line: part };
      }
    }

    correctExit(i, line, marker, provisional) {
      if (this.open || !endsStep(marker, line.t, this.lastClosed)) return false;
      // Runner markers are plain text and a child can write even after its parent exits. A
      // later quoted success must never turn an already observed failure into a pass. A false
      // earlier failure can remain failed: the job's own result is the authoritative verdict.
      if (this.lastClosed.failed && marker[2] === '0') return false;
      if (!provisional) this.add(i);
      else if (!sameLine(provisional.line, line)) this.redraw(i);
      this.setOutcome(this.lastClosed, i, marker[2], marker[3]);
      return true;
    }

    add(i) {
      const box = this.container;
      let c = this.chunks[this.chunks.length - 1];
      if (!c || c.el.parentNode !== box || box.lastChild !== c.el || c.rows.length >= CHUNK) {
        c = { el: el('div', 'log-chunk'), rows: [], drawn: false, section: this };
        c.el.mfChunk = c;
        this.chunks.push(c);
        box.append(c.el);
        this.view.watcher.observe(c.el);
      }
      c.rows.push(i);
      if (c.drawn) c.el.append(this.view.row(this, i));
      else c.el.style.height = c.rows.length * this.view.lineHeight + 'px';
    }

    unplace(i) {
      const c = this.chunks[this.chunks.length - 1];
      if (!c || c.rows[c.rows.length - 1] !== i) return;
      c.rows.pop();
      if (c.drawn) {
        this.view.forgetStyles(c.el.lastChild);
        c.el.lastChild.remove();
      } else c.el.style.height = c.rows.length * this.view.lineHeight + 'px';
    }

    redraw(i) {
      const c = this.chunkOf(i);
      if (c && c.drawn) this.view.fill(c.el.children[i - c.rows[0]].lastChild, this, i);
    }

    // The chunk a line is drawn in (its rows are consecutive lines).
    chunkOf(i) {
      let lo = 0, hi = this.chunks.length - 1;
      while (lo <= hi) {
        const mid = (lo + hi) >> 1, c = this.chunks[mid];
        if (!c.rows.length || i < c.rows[0]) hi = mid - 1;
        else if (i > c.rows[c.rows.length - 1]) lo = mid + 1;
        else return c;
      }
      return null;
    }

    begin(i, n, name) {
      if (this.open) { this.open.status.textContent = 'did not finish'; this.open.status.className = 'state s fail'; this.open.el.className = 'step fail'; this.open.failed = true; }
      const d = el('details', 'step running');
      d.open = true;
      const summary = el('summary'), status = el('span', 'state s running', 'running');
      summary.mfLine = { section: this, i };
      const title = el('span', 'name', '::: step ' + n + ': ' + name);
      title.title = name;
      summary.append(this.view.number(this, i), status, title);
      const body = el('div', 'step-log');
      d.append(summary, body);
      const step = { n, first: i, exit: null, el: d, body, status, summary, touched: false, failed: false };
      summary.addEventListener('click', () => { step.touched = true; });
      this.steps.push(step);
      this.stepAt.set(i, step);
      this.body.append(d);
      this.view.headings.observe(summary);
      this.open = step;
      this.lastClosed = null;
    }

    close(i, code, seconds) {
      const step = this.open;
      // The exit marker is still a line of the log, with its own number and searchable text.
      this.add(i);
      this.open = null;
      this.lastClosed = step;
      this.setOutcome(step, i, code, seconds);
    }

    setOutcome(step, i, code, seconds) {
      const passed = code === '0';
      step.exit = i;
      step.failed = !passed;
      this.stepAt.set(i, step);
      step.el.className = 'step ' + (passed ? 'pass' : 'fail');
      step.status.className = 'state s ' + (passed ? 'pass' : 'fail');
      step.status.textContent = (passed ? 'passed' : 'failed (exit ' + code + ')') + ' in ' + seconds + 's';
      // A passed step folds, unless the reader is reading it. A later failure corrects a
      // premature quoted success and must be visible unless the reader explicitly folded it.
      if (passed && !step.touched && (!this.view.live || this.view.following) && !this.view.selecting(step.el) && !step.el.contains(document.activeElement)) step.el.open = false;
      else if (!passed && !step.touched) step.el.open = true;
    }

    // The step a line is in, if any.
    stepOf(i) {
      const marked = this.stepAt.get(i);
      if (marked) return marked;
      for (let s = this.steps.length - 1; s >= 0; s--) {
        const step = this.steps[s];
        if (step.first < i) return step.exit === null || i <= step.exit ? step : null;
      }
      return null;
    }
  }

  // tools: where the search and switches go; box: the scrolling log.
  class View {
    constructor(box, tools, href) {
      this.box = box;
      this.href = href; // (job, line number) -> the link to it
      this.sections = [];
      this.following = true;
      this.live = false;
      this.hits = [];
      this.total = 0;
      this.current = null;
      this.at = -1;
      this.target = null; // {job, n}: the linked line
      this.styledSpans = 0;
      this.rgb = null;
      this.lineHeight = parseFloat(getComputedStyle(box).lineHeight) || 16;
      this.deferred = new Set(); // offscreen chunks held for selection, focus or a target
      this.headings = new ResizeObserver(entries => {
        const changedBox = entries.some(e => e.target === this.box);
        const summaries = changedBox ? this.box.querySelectorAll('summary') : entries.map(e => e.target);
        for (const heading of summaries) heading.classList.toggle('tall', heading.getBoundingClientRect().height > this.box.clientHeight / 3);
      });
      this.headings.observe(box);
      this.watcher = new IntersectionObserver(seen => {
        for (const e of seen) {
          const c = e.target.mfChunk;
          c.visible = e.isIntersecting;
          if (c.visible) { this.deferred.delete(c); this.draw(c); }
          else this.undraw(c);
        }
      }, { root: box, rootMargin: '1000px 0px' });
      document.addEventListener('selectionchange', () => { this.prune(); if (this.copyError) this.copyError.textContent = ''; });
      document.addEventListener('copy', e => this.copy(e));
      box.addEventListener('focusout', () => requestAnimationFrame(() => this.prune()));
      this.build(tools);
      // Only the reader's own scroll changes whether the end is followed.
      box.addEventListener('scroll', () => {
        const atEnd = box.scrollTop + box.clientHeight >= box.scrollHeight - 2 * this.lineHeight;
        if (this.reflowing || box.scrollTop === this.put) return;
        this.following = atEnd;
        this.latestButton.hidden = atEnd || !this.live;
      });
    }

    build(tools) {
      const search = el('input');
      search.type = 'search';
      search.placeholder = 'Search the log';
      search.setAttribute('aria-label', 'Search the log');
      const count = el('span', 'count');
      count.setAttribute('role', 'status');
      const button = (text, label, click) => {
        const b = el('button', 'ma-quiet', text);
        b.type = 'button';
        if (label) b.setAttribute('aria-label', label);
        b.onclick = click;
        return b;
      };
      const prev = button('↑', 'previous match', () => this.step(-1));
      const next = button('↓', 'next match', () => this.step(1));
      const wrap = el('input');
      wrap.type = 'checkbox';
      const label = el('label', 'wrap-switch');
      label.append(wrap, ' Wrap lines');
      wrap.onchange = () => {
        const follow = this.following, anchor = follow ? null : this.firstVisibleLine();
        // A wrapped row can be partly above the viewport and taller than an unwrapped row.
        // Align its start with the readable area rather than preserving a negative pixel offset.
        const top = anchor ? Math.max(anchor.getBoundingClientRect().top, this.readableTop() - 1) : 0;
        this.anchorChunk = anchor && anchor.closest('.log-chunk')?.mfChunk;
        this.reflowing = true;
        this.box.classList.toggle('wrap', wrap.checked);
        requestAnimationFrame(() => {
          if (follow) this.toEnd();
          else if (anchor && anchor.isConnected) {
            this.box.scrollTop += anchor.getBoundingClientRect().top - top;
            this.put = this.box.scrollTop;
          }
          this.following = follow;
          requestAnimationFrame(() => { this.anchorChunk = null; this.reflowing = false; this.prune(); });
        });
      };
      this.failureButton = button('First failure', null, () => this.jumpToFailure());
      this.failureButton.disabled = true;
      this.latestButton = button('Latest', null, () => this.latest());
      this.latestButton.hidden = true;
      let timer = null;
      search.oninput = () => { clearTimeout(timer); timer = setTimeout(() => this.search(search.value), 150); };
      search.onkeydown = e => {
        if (e.key !== 'Enter') return;
        e.preventDefault();
        if (search.value !== this.query) this.search(search.value);
        else this.step(e.shiftKey ? -1 : 1);
      };
      this.input = search;
      this.count = count;
      this.copyError = el('span', 'copy-error');
      this.copyError.setAttribute('role', 'status');
      this.query = '';
      const find = el('span', 'find');
      find.append(search, count, prev, next);
      tools.replaceChildren(find, label, this.failureButton, this.latestButton, this.copyError);
    }

    clear() {
      for (const s of this.sections) { s.reset(); s.root.remove(); }
      this.sections = [];
      this.box.replaceChildren();
      this.following = true;
      this.target = null;
      this.hits = [];
      this.total = 0;
      this.current = null;
      this.at = -1;
      this.count.textContent = '';
      this.copyError.textContent = '';
      clearTimeout(this.again); this.again = null;
      this.failureButton.disabled = true;
      this.styledSpans = 0;
      this.deferred.clear();
    }

    // A line in place of a log that has nothing to show: loading, or no output.
    note(text) {
      if (!this.noteLine) this.noteLine = el('div', 'log-note');
      this.noteLine.textContent = text;
      if (text) this.box.prepend(this.noteLine);
      else this.noteLine.remove();
    }

    section(job, title) {
      let s = this.sections.find(x => x.job === job);
      if (!s) {
        s = new Section(this, job, title);
        this.sections.push(s);
        this.box.append(s.root);
      }
      return s;
    }

    // What has changed is on the page: follow the end, keep the search's count right.
    changed() {
      this.failureButton.disabled = !this.sections.some(s => s.steps.some(step => step.failed));
      if (this.live && this.following) this.toEnd();
      this.latestButton.hidden = this.following || !this.live;
      if (this.query && !this.again) {
        this.again = setTimeout(() => { this.again = null; this.search(this.query, true); }, 500);
      }
    }

    readableTop() {
      const bounds = this.box.getBoundingClientRect();
      let top = bounds.top;
      for (const heading of this.box.querySelectorAll('summary')) {
        const r = heading.getBoundingClientRect();
        if (r.height && r.top <= bounds.top + 2 && r.bottom > bounds.top) top = Math.max(top, r.bottom);
      }
      return top;
    }

    // The first readable row, excluding one hidden behind a sticky step heading.
    firstVisibleLine() {
      const bounds = this.box.getBoundingClientRect(), top = this.readableTop();
      for (const row of this.box.querySelectorAll('.ln')) {
        const r = row.getBoundingClientRect();
        if (r.height && r.bottom > top && r.top < bounds.bottom) return row;
      }
      return null;
    }

    toEnd() {
      this.box.scrollTop = this.box.scrollHeight;
      this.put = this.box.scrollTop;
    }

    latest() {
      this.following = true;
      this.latestButton.hidden = true;
      const last = this.sections[this.sections.length - 1];
      if (last && last.open) last.open.el.open = true;
      for (const s of this.sections) if (s.open) s.open.el.open = true;
      this.toEnd();
    }

    selecting(node) {
      const s = getSelection();
      if (!s) return false;
      // A click leaves a collapsed selection; keep its anchor so a later shift-click can extend
      // it across virtualized chunks without silently starting at a different line.
      if (s.isCollapsed) return !!s.anchorNode && node.contains(s.anchorNode);
      for (let i = 0; i < s.rangeCount; i++) if (s.getRangeAt(i).intersectsNode(node)) return true;
      return false;
    }

    number(section, i) {
      const a = el('a', 'n');
      a.href = this.href(section.job, i + 1);
      a.dataset.n = i + 1;
      a.setAttribute('aria-label', 'line ' + (i + 1));
      a.onclick = e => {
        e.preventDefault();
        e.stopPropagation();
        history.replaceState(history.state, '', a.href);
        if (this.onPin) this.onPin();
        this.mark({ job: section.job, n: i + 1 });
      };
      return a;
    }

    draw(c) {
      if (c.drawn) return;
      c.drawn = true;
      const frag = document.createDocumentFragment();
      for (const i of c.rows) frag.append(this.row(c.section, i));
      c.el.style.height = '';
      c.el.append(frag);
    }

    // Keep selected or focused DOM nodes, and a linked or current search target, even if a
    // reader scrolls them out of view. Everything else returns to a measured placeholder.
    pinned(c) {
      if (c === this.anchorChunk || c.el.contains(document.activeElement) || this.selecting(c.el)) return true;
      const includes = (s, n) => c.section === s && c.rows.length && n >= c.rows[0] && n <= c.rows[c.rows.length - 1];
      const target = this.target && this.sections.find(s => s.job === this.target.job);
      if (target && includes(target, this.target.n - 1)) return true;
      return !!this.current && includes(this.current.s, this.current.i);
    }

    forgetStyles(node) {
      this.styledSpans = Math.max(0, this.styledSpans - node.querySelectorAll('.tx span').length);
    }

    undraw(c) {
      if (!c.drawn) return;
      if (this.pinned(c)) { this.deferred.add(c); return; }
      this.deferred.delete(c);
      const height = c.el.getBoundingClientRect().height || c.rows.length * this.lineHeight;
      this.forgetStyles(c.el);
      c.el.style.height = height + 'px';
      c.el.replaceChildren();
      c.drawn = false;
    }

    prune() {
      for (const c of this.deferred) if (!c.visible) this.undraw(c);
    }

    row(section, i) {
      const row = el('div', 'ln'), text = el('span', 'tx');
      row.mfLine = { section, i };
      row.append(this.number(section, i), text);
      this.fill(text, section, i);
      if (this.target && this.target.job === section.job && this.target.n === i + 1) row.classList.add('target');
      return row;
    }

    // Map a DOM range boundary back to its parser line and character offset.
    copyEndpoint(node, offset, first) {
      const element = node.nodeType === Node.ELEMENT_NODE ? node : node.parentElement;
      const item = element && element.closest('.ln, summary');
      if (item && item.mfLine && this.box.contains(item)) {
        const { section, i } = item.mfLine, line = section.line(i);
        if (!line) return null;
        const text = item.querySelector('.tx, .name');
        let at = first ? 0 : line.t.length;
        if (text && text.contains(node)) {
          const r = new Range(); r.selectNodeContents(text); r.setEnd(node, offset);
          at = Math.min(r.toString().length, line.t.length);
        }
        // A fully selected folded heading represents the whole step when the selection spans
        // beyond that heading. Chrome's page Select All can end at the final summary's name.
        const step = item.tagName === 'SUMMARY' && section.stepAt.get(i);
        let throughName = false;
        if (text) {
          const r = new Range(); r.selectNodeContents(text);
          const relation = r.comparePoint(node, offset);
          throughName = relation > 0 || (relation === 0 && at === line.t.length);
        }
        if (!first && step && !step.el.open && step.exit !== null && throughName) {
          const last = section.line(step.exit);
          if (last) return { section, i: step.exit, at: last.t.length, folded: step };
        }
        return { section, i, at };
      }
      // Select all children of the log, including undrawn chunks and folded steps.
      if (node === this.box && ((first && offset === 0) || (!first && offset === this.box.childNodes.length))) return this.copyBoxEdge(first);
      return this.copyContainerEndpoint(node, offset, first);
    }

    copyBoxEdge(first) {
      const sections = first ? this.sections : [...this.sections].reverse();
      for (const section of sections) {
        const n = section.parser.lines.length + (section.parser.partial() ? 1 : 0);
        if (n) { const i = first ? 0 : n - 1; return { section, i, at: first ? 0 : section.line(i).t.length }; }
      }
      return null;
    }

    copyContainerEndpoint(node, offset, first) {
      // Browser Select All and drags can stop at container boundaries or inside an undrawn
      // placeholder. Map the boundary to the closest parser-backed unit in document order.
      const units = [];
      for (const section of this.sections) {
        for (const step of section.steps) units.push({ section, first: step.first, last: step.first, node: step.summary });
        for (const chunk of section.chunks) if (chunk.rows.length) units.push({ section, first: chunk.rows[0], last: chunk.rows[chunk.rows.length - 1], node: chunk.el, chunk });
      }
      const ordered = first ? units : units.reverse();
      // A step summary and its chunks are separate DOM units, even when their parents nest.
      ordered.sort((a, b) => {
        const sa = this.sections.indexOf(a.section), sb = this.sections.indexOf(b.section);
        return (first ? 1 : -1) * (sa - sb || a.first - b.first);
      });
      for (const unit of ordered) {
        const r = new Range(); r.selectNode(unit.node);
        const relation = r.comparePoint(node, offset);
        if ((first && relation > 0) || (!first && relation < 0)) continue;
        let i = first ? unit.first : unit.last;
        if (relation === 0 && unit.chunk?.drawn && node === unit.node) {
          const index = first ? Math.min(offset, unit.chunk.rows.length - 1) : Math.max(0, offset - 1);
          i = unit.chunk.rows[index];
        }
        const line = unit.section.line(i);
        return line ? { section: unit.section, i, at: first ? 0 : line.t.length } : null;
      }
      return null;
    }

    // A selection can span placeholder chunks that have no DOM rows. Reconstruct those ranges
    // from the parser instead of letting the browser silently copy only the mounted fragments.
    copy(event) {
      const selected = getSelection();
      if (!selected || selected.rangeCount !== 1 || selected.isCollapsed) return;
      const range = selected.getRangeAt(0);
      const startInside = this.box.contains(range.startContainer), endInside = this.box.contains(range.endContainer);
      if (!startInside && !endInside && !range.intersectsNode(this.box)) return;
      const end = endInside ? this.copyEndpoint(range.endContainer, range.endOffset, false) : this.copyEndpoint(this.box, this.box.childNodes.length, false);
      // A title-only selection remains native. A range extending to a complete folded heading
      // includes its lines, even if the browser range ends before the hidden body in the DOM.
      const folded = end?.folded && !end.folded.summary.contains(range.startContainer);
      const missing = folded || this.sections.some(s => s.chunks.some(c => !c.drawn && range.intersectsNode(c.el)));
      if (!missing) return;
      const start = startInside ? this.copyEndpoint(range.startContainer, range.startOffset, true) : this.copyEndpoint(this.box, 0, true);
      const a = start && this.sections.indexOf(start.section), b = end && this.sections.indexOf(end.section);
      if (!event.clipboardData || !start || !end || a < 0 || b < a) {
        event.preventDefault();
        this.copyError.textContent = 'To copy all lines, select from one log line to another.';
        return;
      }
      const lines = [];
      for (let n = a; n <= b; n++) {
        const section = this.sections[n], size = section.parser.lines.length + (section.parser.partial() ? 1 : 0);
        const lo = n === a ? start.i : 0, hi = n === b ? end.i : size - 1;
        for (let i = lo; i <= hi; i++) {
          let text = section.line(i).t;
          if (n === b && i === end.i) text = text.slice(0, end.at);
          if (n === a && i === start.i) text = text.slice(start.at);
          lines.push(text);
        }
      }
      // Outside page chrome has no reliable text/plain block separators in Range.toString().
      // When reconstructing a virtualized range, copy only the log instead of gluing page text.
      event.clipboardData.setData('text/plain', lines.join('\n') + this.copyFinalNewline(end, endInside, range));
      event.preventDefault();
    }

    copyFinalNewline(end, endInside, range) {
      if (!end.section.raw.endsWith('\n')) return '';
      const wholeEnd = !endInside || (range.endContainer === this.box && range.endOffset === this.box.childNodes.length)
        || (end.folded && end.i === end.section.parser.lines.length - 1 && !end.section.parser.partial());
      return wholeEnd ? '\n' : '';
    }

    ground() {
      // Both ordinary and highlighted rows share these foreground spans. Target the lighter of
      // the two dark surfaces so text remains readable if the row becomes a search hit or link.
      if (!this.rgb) this.rgb = TermLog.rgb(getComputedStyle(this.box).getPropertyValue('--ma-raised').trim() || '#1b1b22');
      return this.rgb;
    }

    colour(value, on) {
      return TermLog.readable(value, on === undefined ? this.ground() : on);
    }

    span(text, style) {
      let fg = style.fg, bg = style.bg;
      if (style.inverse) [fg, bg] = [bg === null ? 'bg' : bg, fg === null ? 'fg' : fg];
      const classes = [];
      if (style.bold) classes.push('b');
      if (style.dim) classes.push('d');
      if (style.italic) classes.push('i');
      if (style.underline) classes.push('u');
      if (style.strike) classes.push('x'); // .s is a state's mark
      // The sixteen are the stylesheet's; the rest are worked out, and kept readable.
      const named = v => v === 'fg' || v === 'bg' || (typeof v === 'number' && v < 16);
      if (bg !== null) {
        if (named(bg)) classes.push('bg-' + bg);
        if (fg === null) fg = 'bg';
      }
      if (fg !== null && named(fg)) classes.push('fg-' + fg);
      const span = el('span', classes.join(' '), text);
      if (bg !== null && !named(bg)) span.style.backgroundColor = TermLog.css(bg);
      // Every foreground/background combination must remain legible, including inverse and
      // truecolour on one of the sixteen. The log's ground is always ma-dark.
      const actual = value => value === 'bg' ? '#121217' : value === 'fg' ? '#e9e6dd' : value;
      const ground = bg === null ? this.ground() : TermLog.rgb(actual(bg));
      if (style.dim) {
        // Dim towards the ground, but not past the contrast floor. The two greys on dark have
        // lighter foreground than background palette entries.
        const colour = fg === 0 ? '#8b8994' : fg === 8 ? '#a5a3b0' : actual(fg === null ? 'fg' : fg);
        const rgb = TermLog.rgb(colour).map((v, i) => Math.round(v * .75 + ground[i] * .25));
        const hex = '#' + rgb.map(v => v.toString(16).padStart(2, '0')).join('');
        span.style.color = TermLog.readable(hex, ground);
      } else if (bg !== null) span.style.color = this.colour(actual(fg), ground);
      else if (fg !== null && !named(fg)) span.style.color = this.colour(fg);
      return span;
    }

    // A line's text into its row: its runs as spans; a very long one's start, with the rest asked
    // for.
    fill(into, section, i) {
      const line = section.line(i);
      const shown = Math.max(into.mfShown || section.shown.get(i) || SHOWN, SHOWN);
      this.styledSpans = Math.max(0, this.styledSpans - into.querySelectorAll('span').length);
      into.replaceChildren();
      if (!line) return;
      const t = line.t, r = line.r, end = Math.min(t.length, shown);
      let at = 0, style = TermLog.PLAIN, run = 0, spans = 0;
      while (at < end) {
        if (this.styledSpans >= STYLE_BUDGET) { into.append(t.slice(at, end)); break; }
        let to = end;
        if (r && run < r.length && spans < SPANS) {
          if (r[run] <= at) { style = r[run + 1]; run += 2; continue; }
          to = Math.min(end, r[run]);
        }
        if (spans >= SPANS) style = TermLog.PLAIN;
        const piece = t.slice(at, to);
        if (style === TermLog.PLAIN) into.append(piece);
        else { into.append(this.span(piece, style)); this.styledSpans++; }
        spans++;
        at = to;
      }
      if (!t) into.append(el('br'));
      if (t.length > end) {
        const more = el('button', 'ma-link more', 'show ' + Math.min(MORE, t.length - end) + ' more characters');
        more.type = 'button';
        more.onclick = () => { into.mfShown = shown + MORE; section.shown.set(i, into.mfShown); this.fill(into, section, i); };
        into.append(more);
      }
    }

    // The row (or step heading) of a line, opened and drawn.
    reveal(section, i) {
      const step = section.stepOf(i);
      if (step) {
        if (step.first === i) return step.summary;
        step.el.open = true;
      }
      const c = section.chunkOf(i);
      if (!c) return null;
      this.draw(c);
      return c.el.children[i - c.rows[0]];
    }

    scrollTo(node) {
      this.following = false;
      const box = this.box;
      box.scrollLeft = 0;
      box.scrollTop += node.getBoundingClientRect().top - box.getBoundingClientRect().top - box.clientHeight / 3;
      this.put = box.scrollTop;
      this.latestButton.hidden = !this.live;
    }

    // The linked line: marked and brought into view. False when the log has no such line (yet).
    mark(target) {
      const section = this.sections.find(s => s.job === target.job);
      for (const n of this.box.querySelectorAll('.target')) n.classList.remove('target');
      this.target = target;
      this.prune();
      if (!section || target.n < 1 || target.n > section.parser.lines.length + (section.parser.partial() ? 1 : 0)) return false;
      const node = this.reveal(section, target.n - 1);
      if (!node) return false;
      node.classList.add('target');
      this.scrollTo(node);
      return true;
    }

    jumpToFailure() {
      for (const s of this.sections) {
        const step = s.steps.find(x => x.failed);
        if (!step) continue;
        step.el.open = true;
        // Its end is what says why: the last lines, with the heading above them if they are few.
        const last = (step.exit === null ? s.parser.lines.length : step.exit) - 1;
        const node = last - step.first > 5 ? this.reveal(s, last) : step.summary;
        if (node) this.scrollTo(node);
        return true;
      }
      return false;
    }

    search(query, again) {
      const was = again && this.current;
      this.query = query;
      this.hits = [];
      this.total = 0;
      this.at = -1;
      this.current = null;
      const q = query.toLowerCase();
      if (q) {
        for (const s of this.sections) {
          const lines = s.parser.lines, n = lines.length + (s.parser.partial() ? 1 : 0);
          for (let i = 0; i < n; i++) {
            const t = s.line(i).t.toLowerCase();
            let count = 0;
            for (let at = t.indexOf(q); at >= 0; at = t.indexOf(q, at + q.length)) count++;
            if (count) {
              const start = this.total;
              this.hits.push({ s, i, start, count });
              this.total += count;
              if (was && was.s === s && was.i === i && was.ordinal < count) {
                this.at = start + was.ordinal;
                this.current = was;
              }
            }
          }
        }
      }
      if (again) {
        // Updating the count is not a navigation action. Reconcile an existing match without
        // opening a folded step, drawing rows, or moving the reader in either direction.
        if (this.current) {
          const h = this.current, text = h.s.line(h.i).t.toLowerCase();
          let at = -q.length;
          for (let n = 0; n <= h.ordinal; n++) at = text.indexOf(q, at + q.length);
          h.at = at;
          const step = h.s.stepAt.get(h.i), c = h.s.chunkOf(h.i);
          const node = step && step.first === h.i ? step.summary : c && c.drawn ? c.el.children[h.i - c.rows[0]] : null;
          this.highlight(node, h, node && node.querySelector('.tx'), false);
        } else this.highlight(null);
        this.tell();
      } else if (this.total) this.step(1);
      else { this.highlight(null); this.tell(); }
      this.prune();
    }

    tell() {
      this.count.textContent = !this.query ? '' : !this.total ? 'no matches' : this.at < 0 ? this.total + ' matches' : (this.at + 1) + ' of ' + this.total;
    }

    step(by) {
      if (!this.total) return;
      this.at = this.at < 0 ? (by > 0 ? 0 : this.total - 1) : (this.at + by + this.total) % this.total;
      let lo = 0, hi = this.hits.length - 1;
      while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (this.hits[mid].start + this.hits[mid].count <= this.at) lo = mid + 1;
        else hi = mid;
      }
      const row = this.hits[lo], ordinal = this.at - row.start, q = this.query.toLowerCase();
      const t = row.s.line(row.i).t.toLowerCase();
      let at = -q.length;
      for (let n = 0; n <= ordinal; n++) at = t.indexOf(q, at + q.length);
      const hit = this.current = { s: row.s, i: row.i, at, ordinal };
      this.prune();
      const node = this.reveal(hit.s, hit.i);
      this.tell();
      if (!node) return;
      const text = node.querySelector('.tx');
      if (text && hit.at + this.query.length > (text.mfShown || SHOWN)) {
        text.mfShown = hit.at + this.query.length + MORE;
        hit.s.shown.set(hit.i, text.mfShown);
        this.fill(text, hit.s, hit.i);
      }
      this.scrollTo(node);
      this.highlight(node, hit, text);
    }

    // The match shown: its row marked, and the words themselves where the browser can highlight a
    // range without touching the page.
    highlight(node, hit, text, reveal = true) {
      for (const n of this.box.querySelectorAll('.hit')) n.classList.remove('hit');
      if (window.CSS && CSS.highlights) CSS.highlights.delete('mf-hit');
      if (!node) return;
      node.classList.add('hit');
      if (!text || !window.Highlight || !CSS.highlights) return;
      const range = new Range(), walk = document.createTreeWalker(text, NodeFilter.SHOW_TEXT);
      let at = 0, started = false;
      for (let t = walk.nextNode(); t; t = walk.nextNode()) {
        if (!started && hit.at < at + t.length) { range.setStart(t, hit.at - at); started = true; }
        if (started && hit.at + this.query.length <= at + t.length) {
          range.setEnd(t, hit.at + this.query.length - at);
          CSS.highlights.set('mf-hit', new Highlight(range));
          // Sideways too: a match far along a long line.
          const r = range.getBoundingClientRect(), b = this.box.getBoundingClientRect();
          if (reveal && (r.right > b.right || r.left < b.left)) this.box.scrollLeft += r.left - b.left - b.width / 2;
          this.put = this.box.scrollTop;
          return;
        }
        at += t.length;
      }
    }
  }

  window.MfLogView = View;
})();
