// The CI page's log in headless Chromium (mf-ypd7), run by src/web.rs's tests: the real page and
// assets under mf's CSP, with a scripted API and stream in place of mf.
//   node log_viewer_probe.js PAGE.html ASSETS_DIR CHROME PROFILE [SHOTS_DIR]
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const { spawn } = require('node:child_process');
const sleep = ms => new Promise(r => setTimeout(r, ms));
const CSP = "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self'; font-src 'self'; connect-src 'self'; frame-ancestors 'none'";
const E = '\x1b[';

const [pageFile, assets, chrome, profile, workflowLog] = process.argv.slice(2);

// What the fake mf holds: one run, its jobs, their logs, and the open stream.
const state = { status: 'running', jobs: { 'ci/test': { status: 'running', log: '' } }, streams: [], resumed: [], polls: 0 };
function send(text) {
  const job = state.jobs['ci/test'];
  job.log += text;
  const id = Buffer.byteLength(job.log);
  for (const res of state.streams) res.write(`id: ${id}\ndata: ${JSON.stringify(text)}\n\n`);
}
function json(res, body) {
  res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify(body));
}
const server = http.createServer((req, res) => {
  const url = new URL(req.url, 'http://x');
  if (url.pathname.startsWith('/ui/static/')) {
    const name = url.pathname.slice('/ui/static/'.length);
    // mf serves the parser from its package.
    const file = name === 'log-parser.js' ? path.join(assets, '../packages/term-log/log-parser.js') : path.join(assets, path.normalize(name));
    const type = file.endsWith('.js') ? 'text/javascript' : file.endsWith('.css') ? 'text/css' : 'font/woff2';
    if (!fs.existsSync(file)) { res.writeHead(404); return res.end(); }
    res.writeHead(200, { 'content-type': type });
    return res.end(fs.readFileSync(file));
  }
  if (url.pathname.startsWith('/ui/ci/')) {
    res.writeHead(200, { 'content-type': 'text/html; charset=utf-8', 'content-security-policy': CSP });
    return res.end(fs.readFileSync(pageFile));
  }
  if (url.pathname === '/api/repos/r/ci') {
    const jobs = Object.entries(state.jobs).map(([job, j]) => ({ job, status: j.status, started: new Date().toISOString() }));
    return json(res, { sha: 'a'.repeat(40), ci: { run: 7, status: state.status, jobs, summary: 'x' } });
  }
  if (url.pathname.endsWith('/annotations')) return json(res, { jobs: {} });
  let m = /^\/api\/repos\/r\/ci\/log\/(\d+)(\/stream)?$/.exec(url.pathname);
  if (m) {
    const job = url.searchParams.get('job');
    const logs = m[1] === '7' ? state.jobs : {};
    if (m[2]) {
      res.writeHead(200, { 'content-type': 'text/event-stream' });
      const from = Number(req.headers['last-event-id'] || 0);
      state.resumed.push(from);
      res.write('retry: 100\n\n');
      const rest = Buffer.from(logs[job].log).subarray(from).toString();
      if (rest) res.write(`id: ${Buffer.byteLength(logs[job].log)}\ndata: ${JSON.stringify(rest)}\n\n`);
      state.streams.push(res);
      req.on('close', () => { state.streams = state.streams.filter(s => s !== res); });
      return;
    }
    state.polls++;
    if (state.pollError) { res.writeHead(503, { 'content-type': 'application/json' }); return res.end(JSON.stringify({ error: 'temporary log error' })); }
    const text = job ? logs[job] && logs[job].log : Object.entries(logs).sort().map(([name, j]) => `===== ${name}\n${j.log}`).join('');
    if (text === undefined || (!job && !text)) {
      res.writeHead(404, { 'content-type': 'application/json' });
      return res.end(JSON.stringify({ error: `no log for job ${job} of run ${m[1]}` }));
    }
    res.writeHead(200, { 'content-type': 'text/plain; charset=utf-8' });
    return res.end(text);
  }
  res.writeHead(404);
  res.end();
});

async function browser() {
  const child = spawn(chrome, ['--headless', '--no-sandbox', '--disable-gpu', '--disable-dev-shm-usage', '--no-first-run',
    '--user-data-dir=' + profile, '--remote-debugging-port=0', 'about:blank'], { stdio: ['ignore', 'ignore', 'pipe'] });
  let stderr = '';
  const wsUrl = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('Chromium did not listen: ' + stderr)), 90000);
    child.stderr.on('data', d => {
      stderr += d;
      const m = /DevTools listening on (ws:\/\/\S+)/.exec(stderr);
      if (m) { clearTimeout(timer); resolve(m[1]); }
    });
    child.on('exit', code => { clearTimeout(timer); reject(new Error('Chromium exited ' + code + ': ' + stderr)); });
    child.on('error', err => { clearTimeout(timer); reject(err); });
  });
  const port = new URL(wsUrl).port;
  let target;
  for (let i = 0; i < 200 && !target; i++) {
    try { target = (await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()).find(t => t.type === 'page'); } catch (_) {}
    if (!target) await sleep(50);
  }
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => { ws.onopen = resolve; ws.onerror = () => reject(new Error('websocket failed')); });
  let seq = 0;
  const pending = new Map(), problems = [];
  ws.onmessage = ev => {
    const msg = JSON.parse(ev.data);
    if (msg.id) {
      const p = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) p.reject(new Error(JSON.stringify(msg.error)));
      else p.resolve(msg.result);
    } else if (msg.method === 'Runtime.exceptionThrown') {
      problems.push(msg.params.exceptionDetails.exception?.description || msg.params.exceptionDetails.text);
    } else if (msg.method === 'Log.entryAdded' && /Content Security Policy/.test(msg.params.entry.text)) {
      problems.push(msg.params.entry.text);
    }
  };
  const cdp = (method, params = {}) => new Promise((resolve, reject) => {
    pending.set(++seq, { resolve, reject });
    ws.send(JSON.stringify({ id: seq, method, params }));
  });
  for (const domain of ['Runtime', 'Log', 'Page']) await cdp(domain + '.enable');
  const run = async expression => {
    const r = await cdp('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
    if (r.exceptionDetails) throw new Error(expression + ': ' + (r.exceptionDetails.exception?.description || r.exceptionDetails.text));
    return r.result.value;
  };
  const until = async (expression, what, ms = 20000) => {
    const end = Date.now() + ms;
    for (;;) {
      if (await run(expression).catch(() => false)) return;
      if (Date.now() > end) throw new Error('never: ' + what + '\n' + await run('document.body.innerText.slice(0, 2000)') + '\n' + problems.join('\n'));
      await sleep(20);
    }
  };
  const size = (width, height) => cdp('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 1, mobile: false });
  return { child, cdp, run, until, size, problems };
}

const text = 'document.getElementById("log").innerText';
const has = s => `${text}.includes(${JSON.stringify(s)})`;

(async () => {
  await new Promise(r => server.listen(0, '127.0.0.1', r));
  const origin = 'http://127.0.0.1:' + server.address().port;
  const b = await browser();
  const { cdp, run, until } = b;
  const open = async url => {
    await cdp('Page.navigate', { url: 'about:blank' });
    await cdp('Page.navigate', { url: origin + url });
    await until('!!document.getElementById("log") && !document.getElementById("log").hidden', 'the log shows ' + url);
  };
  try {
    await b.size(1200, 800);

    // A running job: output is added, and what the reader has done stays.
    send(`::: step 1: build\n${E}32mok line${E}0m\n${E}2;30mdim dark${E}0m\n${E}2;38;2;255;0;0;44mdim on colour${E}0m\n::: step 1: exit 0 after 3s\n::: step 2: tests\n`);
    for (let i = 0; i < 200; i++) send(`test line ${i}\n`);
    await open('/ui/ci/r/main?job=ci%2Ftest');
    await until(has('test line 199'), 'the stream arrives');
    assert.equal(await run('[...document.querySelectorAll("#log details")].map(d => d.open).join()'), 'false,true');
    assert.equal(await run('(() => { const l = document.getElementById("log"); return l.scrollHeight - l.scrollTop - l.clientHeight < 40; })()'), true, 'the end is followed');
    // The reader opens the first step, selects in the second, and scrolls up.
    await run('document.getElementById("log").scrollTop = 0');
    await run('document.querySelector("#log details summary .name").click()');
    await until(has('ok line'), 'the opened step draws');
    assert.equal(await run('getComputedStyle([...document.querySelectorAll("#log .tx span")].find(s => s.textContent === "ok line")).color'), 'rgb(111, 208, 140)');
    const contrast = ([fg, bg]) => {
      const lum = c => c.map(x => { x /= 255; return x <= .03928 ? x / 12.92 : ((x + .055) / 1.055) ** 2.4; }).reduce((a, v, i) => a + v * [.2126, .7152, .0722][i], 0);
      const [a, b] = [lum(fg), lum(bg)].sort((x, y) => y - x);
      return (a + .05) / (b + .05);
    };
    for (const text of ['dim dark', 'dim on colour']) {
      const colours = await run(`(() => { const s = [...document.querySelectorAll('#log .tx span')].find(x => x.textContent === ${JSON.stringify(text)}), css = getComputedStyle(s); return [css.color, css.backgroundColor === 'rgba(0, 0, 0, 0)' ? getComputedStyle(document.getElementById('log')).backgroundColor : css.backgroundColor].map(c => c.match(/\\d+/g).slice(0,3).map(Number)); })()`);
      assert.ok(contrast(colours) >= 4.5, text + ' has readable contrast');
    }
    await run('(() => { const l = document.getElementById("log"); l.scrollTop = 100; })()');
    await sleep(200);
    await run(`(() => { const t = [...document.querySelectorAll('#log .tx')].find(x => x.textContent === 'test line 3'); const r = new Range(); r.selectNodeContents(t); getSelection().removeAllRanges(); getSelection().addRange(r); window.kept = t; })()`);
    const at = await run('document.getElementById("log").scrollTop');
    const kept = async when => {
      assert.equal(await run('getSelection().toString()'), 'test line 3', when + ': selection');
      assert.equal(await run('document.getElementById("log").scrollTop'), at, when + ': scroll');
      assert.equal(await run('document.querySelector("#log details").open'), true, when + ': the opened step');
      assert.equal(await run('window.kept.isConnected'), true, when + ': the row');
    };
    send('\x1b[1mcompiling 10%');
    send('\rcompiling 60%\r');
    send(`compiling ${E}1;31m100%${E}0m\n<img src=x onerror=alert(1)>\n`);
    await sleep(300);
    await kept('new output');
    assert.equal(await run('[...document.querySelectorAll("#logtools button")].find(x => x.textContent === "Latest").hidden'), false, 'Latest shows');
    // The stream drops and resumes, and the page refreshes itself.
    const streams = state.resumed.length;
    for (const s of state.streams) s.end();
    await until('true', 'x');
    for (let i = 0; i < 200 && state.resumed.length === streams; i++) await sleep(20);
    assert.ok(state.resumed.at(-1) > 0, 'resumed where it was: ' + state.resumed);
    send('after the drop\n');
    await sleep(500);
    await sleep(5500);
    await kept('a dropped stream and a refresh');
    await run('[...document.querySelectorAll("#logtools button")].find(x => x.textContent === "Latest").click()');
    assert.equal(await run('(() => { const l = document.getElementById("log"); return l.scrollHeight - l.scrollTop - l.clientHeight < 40; })()'), true, 'Latest goes to the end');
    await until(has('after the drop'), 'what came while the reader was away');
    assert.equal(await run(`${text}.split('after the drop').length`), 2, 'nothing twice');
    assert.equal(await run(has('compiling 100%')), true, 'progress overwrites');
    assert.equal(await run(`${text}.includes('10%') || !!document.querySelector('#log img')`), false, 'one progress line, and HTML is text');
    assert.equal(await run(has('<img src=x onerror=alert(1)>')), true);
    // It fails.
    send(`${E}31merror: it broke${E}0m\n::: step 2: exit 1 after 9s\n`);
    state.jobs['ci/test'].status = state.status = 'fail';
    for (const s of state.streams) { s.write('event: end\ndata: {}\n\n'); s.end(); }
    await until('document.querySelectorAll("#log details.fail").length === 1 && document.querySelectorAll("#log details.fail[open]").length === 1', 'the failed step stays open');

    // Opened afresh, the failure is what is in view; the whole log has each job's part.
    state.jobs['ci/lint'] = { status: 'pass', log: '::: step 1: lint\nclean\n::: step 1: exit 0 after 1s\n' };
    await open('/ui/ci/r/main');
    await until(has('error: it broke'), 'jumped to the failure');
    const inView = s => `(() => { const l = document.getElementById('log').getBoundingClientRect(), n = [...document.querySelectorAll('#log .tx')].find(x => x.textContent === ${JSON.stringify(s)}); if (!n) return false; const r = n.getBoundingClientRect(); return r.top >= l.top && r.bottom <= l.bottom; })()`;
    assert.equal(await run(inView('error: it broke')), true, 'the failure is in view');
    assert.equal(await run(`(() => { const box=document.getElementById('log').getBoundingClientRect(), head=document.querySelector('#log details.fail > summary').getBoundingClientRect(); return head.top>=box.top && head.bottom<=box.bottom; })()`), true, 'the failed step remains visible at its error');
    assert.equal(await run('[...document.querySelectorAll("#log .log-job")].map(x => x.textContent).join()'), 'ci/lint,ci/test');
    assert.equal(await run('[...document.querySelectorAll("#logtools button")].find(x => x.textContent === "First failure").disabled'), false);
    await run('[...document.querySelectorAll("#logtools button")].find(x => x.textContent === "First failure").click()');
    assert.equal(await run(inView('error: it broke')), true, 'the first failure button');
    // Exit markers remain real lines, searchable and linkable, not only their summary.
    await run(`(() => { const i = document.querySelector('#logtools input[type=search]'); i.value = 'exit 1 after 9s'; i.dispatchEvent(new Event('input')); })()`);
    await until('document.querySelector("#logtools .count").textContent === "1 of 1" && document.querySelector("#log .hit .tx")?.textContent.includes("exit 1 after 9s")', 'the exit marker is a line');
    // Search reaches a folded step, and a line's number is a link to it.
    await run(`(() => { const i = document.querySelector('#logtools input[type=search]'); i.value = 'CLEAN'; i.dispatchEvent(new Event('input')); })()`);
    await until('document.querySelector("#logtools .count").textContent === "1 of 1" && document.querySelector("#log .hit .tx")?.textContent === "clean"', 'search counts');
    const cleanGeometry = await run(`(() => { const l = document.getElementById('log'), n = [...l.querySelectorAll('.tx')].find(x => x.textContent === 'clean'); const a = l.getBoundingClientRect(), b = n?.getBoundingClientRect(); return {scrollTop:l.scrollTop, clientHeight:l.clientHeight, scrollHeight:l.scrollHeight, box:[a.top,a.bottom], line:b && [b.top,b.bottom]}; })()`);
    assert.equal(await run(inView('clean')), true, 'the match is opened and in view: ' + JSON.stringify(cleanGeometry));
    await run(`[...document.querySelectorAll('#log .ln')].find(r => r.textContent === 'clean').querySelector('a').click()`);
    assert.equal(await run('location.search + location.hash'), '?run=7&job=ci%2Flint#L2');
    assert.equal(await run('getSelection().removeAllRanges(), getSelection().selectAllChildren(document.querySelector("#log .ln.target")), getSelection().toString().trim()'), 'clean', 'no number in what is copied');
    // The link, followed later: the same line, though its step is folded.
    await open('/ui/ci/r/main?run=7&job=ci%2Flint#L2');
    await until('document.querySelector("#log .ln.target") && document.querySelector("#log .ln.target .tx").textContent === "clean"', 'the linked line');
    await open('/ui/ci/r/main?run=3&job=ci%2Flint#L2');
    await until('document.getElementById("out").textContent === "Run 3\'s log is no longer kept."', 'a log no longer kept');

    // 5 MB, 50,000 lines: all of it, drawn as it is read.
    const lines = [];
    for (let i = 1; i <= 50000; i++) lines.push(`${E}32m   Compiling${E}0m crate-${i} v0.1.0 (/work/crates/${'x'.repeat(50)}) n${i}`);
    state.jobs = { big: { status: 'pass', log: lines.join('\n') + '\n' } };
    state.status = 'pass';
    const timed = async (what, start, done) => {
      const t = Date.now();
      await start();
      await until(done, what, 60000);
      console.log(`${what}: ${Date.now() - t} ms`);
    };
    await timed(`open ${(state.jobs.big.log.length / 1e6).toFixed(1)} MB`, () => open('/ui/ci/r/main?job=big'), has('n1\n'));
    const nodes = await run('document.getElementById("log").getElementsByTagName("*").length');
    assert.ok(nodes < 5000, 'drawn as scrolled to: ' + nodes + ' nodes');
    // Use browser key events, not selectAllChildren: Chromium may end a real Select All in an
    // empty placeholder rather than on the log or page root.
    await run(`(() => { document.activeElement.blur(); document.addEventListener('copy', e => { if (!e.isTrusted || !e.clipboardData) return; const s=e.clipboardData.getData('text/plain'); window.nativeCopy={prevented:e.defaultPrevented, first:s.includes(' n1\\n'), last:s.includes(' n50000'), count:s.split('\\n').filter(Boolean).length}; }); })()`);
    const ctrlKey = async (code, key, windowsVirtualKeyCode) => {
      await cdp('Input.dispatchKeyEvent', {type:'keyDown', modifiers:2, code, key, windowsVirtualKeyCode});
      await cdp('Input.dispatchKeyEvent', {type:'keyUp', modifiers:2, code, key, windowsVirtualKeyCode});
    };
    await ctrlKey('KeyA','a',65);
    const selectEnd = await run(`(() => { const r=getSelection().getRangeAt(0), e=r.endContainer.nodeType===1?r.endContainer:r.endContainer.parentElement, c=e.closest('.log-chunk')?.mfChunk; return {node:e.className, offset:r.endOffset, chunkFirst:c?.rows[0], chunkLast:c?.rows.at(-1), drawn:c?.drawn}; })()`);
    await ctrlKey('KeyC','c',67);
    await until('!!window.nativeCopy', 'real Ctrl+C delivered a copy event');
    const nativeCopy = await run('window.nativeCopy');
    assert.deepEqual(nativeCopy, {prevented:true, first:true, last:true, count:50000}, 'real Ctrl+A/C copies every log line; boundary=' + JSON.stringify(selectEnd));
    for (const width of [1200, 375, 320]) {
      await b.size(width, 800);
      await run(`getSelection().selectAllChildren(document.getElementById('log'))`);
      await sleep(50); // the preceding selectionchange has settled before the copy action
      await run(`document.dispatchEvent(new Event('copy',{bubbles:true,cancelable:true}))`);
      const failureLayout = await run(`(() => {const t=document.querySelector('#logtools'), e=t.querySelector('.copy-error'), i=t.querySelector('input[type=search]').getBoundingClientRect(), n=t.querySelector('[aria-label="next match"]').getBoundingClientRect(), w=t.querySelector('.wrap-switch').getBoundingClientRect(), er=e.getBoundingClientRect(), others=[...t.children].filter(x=>x!==e && getComputedStyle(x).display!=='none').map(x=>x.getBoundingClientRect()); return {message:e.textContent, width:i.width, overlap:n.right>w.left && n.left<w.right && n.top<w.bottom && n.bottom>w.top, ownRow:others.every(r=>er.top>=r.bottom-1), page:document.documentElement.scrollWidth<=innerWidth};})()`);
      assert.ok(failureLayout.message && failureLayout.width > 100 && !failureLayout.overlap && failureLayout.ownRow && failureLayout.page, width + ': copy refusal has its own row without crushing controls: ' + JSON.stringify(failureLayout));
      await run('getSelection().removeAllRanges()');
      await until('!document.querySelector("#logtools .copy-error").textContent', 'copy refusal clears with the next selection');
    }
    await b.size(1200, 800);
    // Select through chunks which have been undrawn, as a reader shift-clicking after a long
    // scroll can. The copied text must contain the missing middle, not only the visible ends.
    await until(`!!document.querySelector('#log .n[data-n="99"]')`, 'first selection row mounted');
    await run(`(() => { const t=document.querySelector('#log .n[data-n="99"]').nextSibling, w=document.createTreeWalker(t, NodeFilter.SHOW_TEXT), first=w.nextNode(), s=getSelection(), r=new Range(); r.setStart(first,0); r.collapse(true); s.removeAllRanges(); s.addRange(r); window.copyFirst=first; const l=document.getElementById('log'); l.scrollTop=1090*parseFloat(getComputedStyle(l).lineHeight); })()`);
    await until(`!!document.querySelector('#log .n[data-n="1094"]')`, 'last selection row mounted');
    assert.equal(await run('window.copyFirst.isConnected'), true, 'the clicked caret remains mounted before shift-selection');
    const copy = `(() => { const e=new ClipboardEvent('copy',{bubbles:true,cancelable:true,clipboardData:new DataTransfer()}); document.dispatchEvent(e); return {text:e.clipboardData.getData('text/plain'), prevented:e.defaultPrevented}; })()`;
    await run(`(() => { const t=document.querySelector('#log .n[data-n="1094"]').nextSibling, w=document.createTreeWalker(t, NodeFilter.SHOW_TEXT); let last, x; while ((x=w.nextNode())) last=x; getSelection().extend(last,last.length); window.copyLast=last; })()`);
    assert.equal(await run('document.querySelectorAll("#log .ln").length < 1000'), true, 'the selected middle was not all mounted');
    let copied = await run(copy);
    const copyState = await run(`(() => { const s=getSelection(), r=s.rangeCount && s.getRangeAt(0), l=document.getElementById('log'); return {collapsed:s.isCollapsed, anchor:s.anchorNode?.parentElement?.closest('.ln')?.querySelector('.n')?.dataset.n, focus:s.focusNode?.parentElement?.closest('.ln')?.querySelector('.n')?.dataset.n, missing:r && [...l.querySelectorAll('.log-chunk')].filter(c=>!c.children.length && r.intersectsNode(c)).length, first:window.copyFirst.isConnected}; })()`);
    assert.equal(copied.prevented, true, 'virtual range uses complete parsed text: ' + JSON.stringify(copyState));
    assert.deepEqual(copied.text.split('\n').map(x => Number(/ n(\d+)$/.exec(x)?.[1])), Array.from({length:996},(_,i)=>i+99), 'copy includes every line, in order, with no numbers from the gutter');
    await run('getSelection().setBaseAndExtent(window.copyLast, window.copyLast.length, window.copyFirst, 0)');
    copied = await run(copy);
    assert.equal(copied.text.split('\n').length, 996, 'backwards selection copies the same range');
    await run('getSelection().setBaseAndExtent(window.copyFirst, 3, window.copyLast, window.copyLast.length - 2)');
    copied = await run(copy);
    assert.ok(copied.text.startsWith('Compiling') && copied.text.endsWith(' n10'), 'partial endpoint offsets survive reconstruction');
    await run('getSelection().selectAllChildren(document.getElementById("log"))');
    copied = await run(copy);
    assert.equal(copied.text.split('\n').filter(Boolean).length, 50000, 'select all includes every undrawn line');
    await run('getSelection().selectAllChildren(document.body)');
    copied = await run(copy);
    assert.ok(!copied.text.includes('Jobs') && copied.text.includes(' n1\n') && copied.text.includes(' n50000\n'), 'page select-all copies the entire log without gluing page chrome');
    await run('getSelection().removeAllRanges(); document.getElementById("log").scrollTop = 0');
    await until(`!!document.querySelector('#log .n[data-n="1"]')`, 'first row mounted again');
    await run(`(() => { const t=document.querySelector('#log .tx'); const r=new Range(); r.selectNodeContents(t); getSelection().removeAllRanges(); getSelection().addRange(r); window.kept=t; })()`);
    for (let i = 1; i <= 30; i++) {
      await run(`(() => { const l=document.getElementById('log'); l.scrollTop=(l.scrollHeight-l.clientHeight)*${i}/30; })()`);
      await sleep(50);
    }
    await sleep(300);
    assert.equal(await run('window.kept.isConnected && getSelection().toString().includes("Compiling")'), true, 'a selected offscreen row is retained');
    assert.ok(await run('document.querySelectorAll("#log .ln").length') < 1000, 'rows remain bounded after traversing 50,000 lines');
    assert.ok(await run('[...document.querySelectorAll("#log .ln")].filter(r => { const b=r.getBoundingClientRect(), l=document.getElementById("log").getBoundingClientRect(); return b.bottom>l.top && b.top<l.bottom && r.querySelector(".tx span"); }).length') > 0, 'visible late lines retain ANSI colour');
    await run('getSelection().removeAllRanges()');
    await until('!window.kept.isConnected', 'unselected offscreen chunk is released');
    await run(`(() => { const l=document.getElementById('log'), b=l.getBoundingClientRect(); const row=[...l.querySelectorAll('.ln')].find(r=>{const x=r.getBoundingClientRect();return x.bottom>b.top && x.top<b.bottom}); window.focusedRow=row; row.querySelector('a').focus({preventScroll:true}); l.scrollTop=0; })()`);
    await sleep(300);
    assert.equal(await run('window.focusedRow.isConnected && window.focusedRow.contains(document.activeElement)'), true, 'focused offscreen row stays mounted');
    await run('document.querySelector("#logtools input[type=search]").focus({preventScroll:true})');
    await until('!window.focusedRow.isConnected', 'unfocused offscreen chunk is released');
    await timed('search all of it', () => run(`(() => { const i = document.querySelector('#logtools input[type=search]'); i.value = 'n50000'; i.dispatchEvent(new Event('input')); })()`),
      'document.querySelector("#logtools .count").textContent === "1 of 1" && !!document.querySelector("#log .hit")');
    await run('document.getElementById("log").scrollTop = 0');
    await timed('jump to line 40000', () => open('/ui/ci/r/main?run=7&job=big#L40000'), 'document.querySelector("#log .ln.target .tx")?.textContent.endsWith(" n40000")');
    await run(`(() => { const i = document.querySelector('#logtools input[type=search]'); i.value = 'Compiling'; i.dispatchEvent(new Event('input')); })()`);
    await until('document.querySelector("#logtools .count").textContent === "1 of 50000"', 'the exact count, beyond 10,000');
    await run('[...document.querySelectorAll("#logtools button")].find(x => x.getAttribute("aria-label") === "previous match").click()');
    assert.equal(await run('document.querySelector("#logtools .count").textContent'), '50000 of 50000', 'previous wraps to last match');

    // Real Ctrl+A/C in a multi-step log at the failure jump and again at the top. Empty
    // placeholders and details containers can become selection endpoints in Chromium.
    const twoSteps = ['::: step 1: first'];
    for (let i = 1; i <= 1650; i++) twoSteps.push('first output ' + i);
    twoSteps.push('::: step 1: exit 1 after 1s', '::: step 2: second');
    for (let i = 1; i <= 1650; i++) twoSteps.push('second output ' + i);
    twoSteps.push('::: step 2: exit 1 after 1s');
    state.jobs = { big: { status: 'fail', log: twoSteps.join('\n') + '\n' } };
    state.status = 'fail';
    await open('/ui/ci/r/main?job=big');
    await until('document.querySelectorAll("#log details.fail").length === 2', 'both failed steps');
    await run(`document.addEventListener('copy', e => {if (!e.isTrusted || !e.clipboardData) return; const s=e.clipboardData.getData('text/plain'); window.twoCopy={prevented:e.defaultPrevented, first:s.includes('first output 1\\n'), last:s.includes('second output 1650\\n'), lines:s.split('\\n').filter(Boolean).length, chrome:s.includes('Jobs')};})`);
    for (const where of ['failure jump', 'top']) {
      if (where === 'top') await run('document.getElementById("log").scrollTop = 0');
      await sleep(100);
      await run('document.activeElement.blur(); window.twoCopy = null');
      await ctrlKey('KeyA','a',65); await ctrlKey('KeyC','c',67);
      await until('!!window.twoCopy', where + ': native copy event');
      assert.deepEqual(await run('window.twoCopy'), {prevented:true, first:true, last:true, lines:twoSteps.length, chrome:false}, where + ': both steps copied without page chrome');
      await run('getSelection().removeAllRanges()');
    }

    // Chromium ends page Select All at the final summary's title when all steps are folded.
    // It must not reconstruct earlier folded output but silently omit the final step.
    const passingSteps = twoSteps.map(line => line.replace(/exit 1 after/, 'exit 0 after'));
    for (const fixture of [passingSteps, passingSteps.slice(1652)]) {
      state.jobs = { big: { status: 'pass', log: fixture.join('\n') + '\n' } };
      state.status = 'pass';
      await open('/ui/ci/r/main?job=big');
      await until('document.querySelectorAll("#log details.pass:not([open])").length === ' + (fixture === passingSteps ? 2 : 1), 'passing steps folded');
      await run(`document.addEventListener('copy', e => {if (!e.isTrusted || !e.clipboardData) return; const s=e.clipboardData.getData('text/plain'); window.foldCopy={prevented:e.defaultPrevented, lines:s.split('\\n').filter(Boolean).length, last:s.includes('second output 1650\\n'), exit:s.includes('::: step 2: exit 0 after 1s\\n'), chrome:s.includes('Jobs')};})`);
      await run('document.activeElement.blur(); window.foldCopy = null');
      await ctrlKey('KeyA','a',65); await ctrlKey('KeyC','c',67);
      await until('!!window.foldCopy', 'native copy of folded steps');
      assert.deepEqual(await run('window.foldCopy'), {prevented:true, lines:fixture.length, last:true, exit:true, chrome:false}, 'native Select All copies every folded step');
      // Selecting only a heading is not a request to copy its hidden output.
      await run(`(() => {const t=document.querySelector('#log details:last-of-type summary .name').firstChild, r=new Range(); r.selectNodeContents(t); const s=getSelection(); s.removeAllRanges(); s.addRange(r);})()`);
      assert.equal((await run(copy)).prevented, false, 'a title-only selection keeps native copy');
      if (fixture === passingSteps) {
        await run(`(() => {const ds=[...document.querySelectorAll('#log details')], a=ds[0].querySelector('summary .name').firstChild, b=ds.at(-1).querySelector('summary .name').firstChild; getSelection().setBaseAndExtent(a,0,b,b.length);})()`);
        let rangeCopy = await run(copy);
        assert.equal(rangeCopy.prevented, true, 'a complete multi-step range is reconstructed');
        assert.equal(rangeCopy.text.split('\n').filter(Boolean).length, fixture.length, 'both folded bodies are included consistently');
        await run(`(() => {const ds=[...document.querySelectorAll('#log details')], a=ds[0].querySelector('summary .name').firstChild, b=ds.at(-1).querySelector('summary .name').firstChild; getSelection().setBaseAndExtent(b,b.length,a,0);})()`);
        rangeCopy = await run(copy);
        assert.equal(rangeCopy.text.split('\n').filter(Boolean).length, fixture.length, 'reverse selection includes both folded bodies');
        await run(`(() => {const ds=[...document.querySelectorAll('#log details')], a=ds[0].querySelector('summary .name').firstChild, b=ds.at(-1).querySelector('summary .name').firstChild; getSelection().setBaseAndExtent(a,0,b,5);})()`);
        rangeCopy = await run(copy);
        assert.ok(!rangeCopy.text.includes('second output 1\n') && rangeCopy.text.endsWith('::: s'), 'a partial final heading does not include its hidden output');
        await run(`(() => {const ds=[...document.querySelectorAll('#log details')], a=ds[0].querySelector('summary .name').firstChild, b=ds.at(-1).querySelector('summary .state').firstChild; getSelection().setBaseAndExtent(a,0,b,b.length);})()`);
        rangeCopy = await run(copy);
        assert.ok(!rangeCopy.text.includes('second output 1\n'), 'ending on status before the title does not include its hidden output');
      }
      await run('getSelection().removeAllRanges()');
    }

    // A phone, and narrower: the page never scrolls sideways, the log does unless it wraps.
    state.jobs = { big: { status: 'pass', log: 'short\n' + 'wide '.repeat(100) + '\n' + 'y'.repeat(25000) + '\n' } };
    state.status = 'pass';
    for (const width of [375, 320]) {
      await b.size(width, 700);
      await open('/ui/ci/r/main?job=big');
      await until(has('short'), 'the narrow log');
      assert.equal(await run('document.documentElement.scrollWidth <= innerWidth'), true, width + ': no sideways page scroll');
      assert.equal(await run('(() => { const l = document.getElementById("log"); return l.scrollWidth > l.clientWidth; })()'), true, width + ': the log scrolls');
      await run('document.querySelector("#logtools input[type=checkbox]").click()');
      assert.equal(await run('(() => { const l = document.getElementById("log"); return document.documentElement.scrollWidth <= innerWidth && l.scrollWidth <= l.clientWidth; })()'), true, width + ': wrapped');
    }
    await run('document.querySelector("#log .more").click()');
    assert.equal(await run('[...document.querySelectorAll("#log .tx")].some(t => t.textContent.length >= 25000)'), true, 'the rest of a long line');
    // Live search refresh is not navigation, even when the first match arrives or a progress
    // rewrite removes it. Focus in a live step also survives its completion.
    await b.size(1200, 800);
    state.status = 'running';
    state.jobs = { 'ci/test': { status: 'running', log: '::: step 1: live\n' + Array.from({length: 300}, (_, i) => `line ${i}\n`).join('') } };
    await open('/ui/ci/r/main?job=ci%2Ftest');
    await until(has('line 299'), 'new live log');
    await run(`(() => { const i = document.querySelector('#logtools input[type=search]'); i.value = 'needle-z'; i.dispatchEvent(new Event('input')); })()`);
    await until('document.querySelector("#logtools .count").textContent === "no matches"', 'no initial matches');
    await run('document.getElementById("log").scrollTop = 100');
    await sleep(100);
    const searchTop = await run('document.getElementById("log").scrollTop');
    send('needle-z');
    await until('document.querySelector("#logtools .count").textContent === "1 matches"', 'live match counted without navigating');
    assert.equal(await run('document.getElementById("log").scrollTop'), searchTop, 'new live match does not jump');
    send('\rXXXXXXXX');
    await until('document.querySelector("#logtools .count").textContent === "no matches"', 'rewritten match removed');
    assert.equal(await run('document.getElementById("log").scrollTop'), searchTop, 'rewritten live match does not jump');
    let sent = 0;
    const stream = setInterval(() => { send('\nneedle-z'); sent++; }, 100);
    try {
      await until('parseInt(document.querySelector("#logtools .count").textContent, 10) >= 3', 'count updates during a sustained stream', 3000);
      assert.ok(sent >= 3, 'updates occurred before the stream stopped');
    } finally { clearInterval(stream); }
    await run('[...document.querySelectorAll("#logtools button")].find(x => x.textContent === "Latest").click()');
    await run('[...document.querySelectorAll("#log details[open] .ln a")].at(-1).focus({preventScroll:true})');
    send('\n::: step 999: looks like a runner marker\n::: step 1: exit 0 after 1s\n');
    await until('document.querySelector("#log details.pass")', 'real step exit');
    assert.equal(await run('document.querySelector("#log details.pass").open && document.activeElement.matches("#log .ln a")'), true, 'focused step does not fold');
    assert.equal(await run('document.querySelectorAll("#log details.fail").length'), 0, 'output marker did not invent a failure');
    assert.equal(await run('document.querySelectorAll("#log details").length'), 1, 'nested-looking marker is ordinary output');

    // The real generated workflow has one no-newline step and one long CR progress line.
    // Both runner exits must close their own step and leave the following step independent.
    if (workflowLog) {
      state.status = 'pass';
      state.jobs = { 'ci/test': { status: 'pass', log: fs.readFileSync(workflowLog, 'utf8') } };
      await open('/ui/ci/r/main?job=ci%2Ftest');
      await until('document.querySelectorAll("#log details.pass").length === 3', 'real workflow steps close');
      assert.equal(await run('document.querySelectorAll("#log details.fail").length'), 0, 'no-newline and CR exits do not invent failure');
      // Only "echo done" ends in a newline, so only its marker follows an empty line, shown
      // and numbered like any other line of the log.
      await run('document.querySelectorAll("#log details").forEach(d => d.open = true)');
      await until(has('done'), 'the steps draw');
      assert.equal(await run('[...document.querySelectorAll("#log .ln")].filter(r => r.offsetParent && !r.querySelector(".tx").textContent).length'), 1, 'one separator line shows');
    }
    // An older log's own empty line before a marker stays, on screen and in the numbering.
    state.status = 'pass';
    state.jobs = { 'ci/test': { status: 'pass', log: '::: step 1: old\nkept\n\n::: step 1: exit 0 after 1s\n' } };
    await open('/ui/ci/r/main?job=ci%2Ftest');
    await until('!!document.querySelector("#log details.pass")', 'the old log draws');
    await run('document.querySelector("#log details").open = true');
    await until(has('kept'), 'the old step draws');
    assert.deepEqual(await run('[...document.querySelectorAll("#log .ln")].filter(r => r.offsetParent).map(r => r.querySelector("a.n").dataset.n + ":" + r.querySelector(".tx").textContent)'), ['2:kept', '3:', '4:::: step 1: exit 0 after 1s']);
    // Quoted marker-like output is not a runner exit or a retry notice.
    state.status = 'fail';
    state.jobs = { 'ci/test': { status: 'fail', log: '::: step 1: check\nassertion failed: log was "::: step 1: exit 0 after 3s" here\nchecking that the log says microforge: retried: its box ended\nmore output\n::: step 1: exit 101 after 4s\n' } };
    await open('/ui/ci/r/main?job=ci%2Ftest');
    await until('document.querySelector("#log details.fail .state")?.textContent === "failed (exit 101) in 4s"', 'quoted text cannot flip an outcome');
    assert.equal(await run('document.querySelectorAll("#log details").length'), 1, 'a quoted retry cannot open or end a step');
    assert.equal(await run('[...document.querySelectorAll("#logtools button")].find(b => b.textContent === "First failure").disabled'), false, 'the real failure remains reachable');
    // A quoted marker at end-of-line can look exactly like an exit. A later marker for the
    // same step corrects it; with no final newline, prefer the last marker at the line's end.
    for (const output of [
      'expected line: ::: step 1: exit 0 after 3s\n::: step 1: exit 101 after 4s\n',
      'saw ::: step 1: exit 0 after 3s here::: step 1: exit 101 after 4s\n',
    ]) {
      state.jobs = { 'ci/test': { status: 'fail', log: '::: step 1: check\n' + output } };
      await open('/ui/ci/r/main?job=ci%2Ftest');
      await until('document.querySelector("#log details.fail .state")?.textContent === "failed (exit 101) in 4s"', 'last boundary marker reports failure');
      assert.equal(await run('[...document.querySelectorAll("#logtools button")].find(b => b.textContent === "First failure").disabled'), false, 'the corrected failure is reachable');
    }
    // A child can continue writing after its parent exits. A lower-confidence quoted success
    // in that late output must never overwrite the already recognized failing exit.
    state.jobs = { 'ci/test': { status: 'fail', log: '::: step 1: check\nerror\n::: step 1: exit 101 after 4s\nlate child says ::: step 1: exit 0 after 9s\n' } };
    await open('/ui/ci/r/main?job=ci%2Ftest');
    await until('document.querySelector("#log details.fail .state")?.textContent === "failed (exit 101) in 4s"', 'late quoted success cannot conceal a failure');
    assert.equal(await run('[...document.querySelectorAll("#logtools button")].find(b => b.textContent === "First failure").disabled'), false, 'the original failure remains reachable');
    // A failed box can leave a step open before mf's actual retry notice and a fresh attempt.
    state.status = 'fail';
    state.jobs = { 'ci/test': { status: 'fail', log: '::: step 3: old attempt\nunfinished\nmicroforge: retried on node-a: box lost\n::: step 1: retry first\nok\n::: step 1: exit 0 after 0s\n::: step 2: retry failed\nerror\n::: step 2: exit 1 after 1s\n' } };
    await open('/ui/ci/r/main?job=ci%2Ftest');
    await until('document.querySelectorAll("#log details").length === 3', 'retry begins its own steps');
    assert.deepEqual(await run('[...document.querySelectorAll("#log details")].map(d => d.querySelector(".state").textContent)'), ['did not finish', 'passed in 0s', 'failed (exit 1) in 1s']);

    // Following survives wrap's reflow and continues on subsequent output.
    state.status = 'running';
    state.jobs = { 'ci/test': { status: 'running', log: '::: step 1: long\n' + Array.from({length: 200}, (_, i) => `line-${i} ` + 'long line '.repeat(35) + '\n').join('') } };
    await open('/ui/ci/r/main?job=ci%2Ftest');
    await until('document.querySelectorAll("#log .ln").length > 10', 'wrap fixture');
    await run('[...document.querySelectorAll("#logtools button")].find(x => x.textContent === "Latest").click()');
    await run('document.querySelector("#logtools input[type=checkbox]").click()');
    await sleep(300);
    const endDistance = '(() => {const l=document.getElementById("log"); return l.scrollHeight-l.clientHeight-l.scrollTop})()';
    assert.ok(await run(endDistance) < 40, 'wrap keeps the end followed');
    send('new after wrap\n');
    await until(has('new after wrap'), 'output after wrap');
    assert.ok(await run(endDistance) < 40, 'new output remains followed after wrap');
    await b.size(375, 700);
    await run('(() => { const l=document.getElementById("log"); l.scrollTop=l.scrollHeight/2; })()');
    await sleep(300);
    const firstVisible = `(() => { const l=document.getElementById('log'), b=l.getBoundingClientRect(); let top=b.top; for(const s of l.querySelectorAll('summary')) { const x=s.getBoundingClientRect(); if(x.height && x.top<=b.top+2 && x.bottom>b.top) top=Math.max(top,x.bottom); } return [...l.querySelectorAll('.ln')].find(r=>{const x=r.getBoundingClientRect();return x.height && x.bottom>top && x.top<b.bottom})?.querySelector('.n')?.dataset.n; })()`;
    const anchored = await run(firstVisible);
    assert.ok(anchored, 'a visible row anchors the unfollowed reader');
    await run('document.querySelector("#logtools input[type=checkbox]").click()');
    await sleep(300);
    assert.equal(await run(firstVisible), anchored, 'unwrapping keeps the first visible line');
    await run('document.querySelector("#logtools input[type=checkbox]").click()');
    await sleep(300);
    assert.equal(await run(firstVisible), anchored, 'wrapping keeps the first visible line');
    // A long heading still shows its outcome, without an uncovered strip above its sticky row.
    state.status = 'fail';
    const longStep = 'check the very long generated dependency and integration test suite name';
    state.jobs = { 'ci/test': { status: 'fail', log: '::: step 1: ' + longStep + '\n' + Array.from({length: 100}, (_, i) => `output ${i}\n`).join('') + '::: step 1: exit 1 after 3s\n' } };
    for (const width of [320, 375, 1280]) {
      await b.size(width, 800);
      await open('/ui/ci/r/main?job=ci%2Ftest');
      await until('document.querySelector("#log details.fail")', 'long failed step');
      await run('document.getElementById("log").scrollTop = 250');
      await sleep(150);
      const layout = await run(`(() => { const l=document.getElementById('log'), s=l.querySelector('summary'), b=l.getBoundingClientRect(), h=s.getBoundingClientRect(), v=s.querySelector('.state').getBoundingClientRect(), name=s.querySelector('.name'), nr=name.getBoundingClientRect(), pad=parseFloat(getComputedStyle(name).paddingLeft), probe=document.createElement('div'); probe.style.height='var(--ma-h)'; document.body.append(probe); const unit=probe.getBoundingClientRect().height; probe.remove(); return {contained:v.left>=b.left && v.right<=b.right, height:h.height, unit, gap:h.top-b.top, page:document.documentElement.scrollWidth<=innerWidth, nameTop:nr.top, statusBottom:v.bottom, nameEdge:nr.left+pad, textEdge:v.left}; })()`);
      assert.equal(layout.contained, true, width + ': failure status is in view');
      if (width < 700) {
        assert.ok(layout.nameTop >= layout.statusBottom - 1, width + ': long name gets a full row');
        assert.ok(Math.abs(layout.nameEdge - layout.textEdge) < 2, width + ': wrapped name aligns to the text edge');
      }
      assert.ok(layout.height < 180, width + ': ordinary long heading does not become a tall tower');
      assert.ok(layout.unit > 0 && Math.abs(layout.height / layout.unit - Math.round(layout.height / layout.unit)) < .02, width + ': heading height follows the half-baseline');
      assert.equal(await run('document.querySelector("#log summary .name").title'), longStep, width + ': full step name remains available');
      assert.ok(layout.gap <= 2, width + ': no strip exposes rows above the sticky heading');
      assert.equal(layout.page, true, width + ': no sideways page scroll');
    }
    // Extreme names remain fully readable, but are not stuck over the viewport while scrolling.
    const extreme = 'long test name '.repeat(80);
    state.jobs = { 'ci/test': { status: 'fail', log: '::: step 1: ' + extreme + '\noutput\n::: step 1: exit 1 after 1s\n' } };
    await b.size(375, 700);
    await open('/ui/ci/r/main?job=ci%2Ftest');
    await sleep(300);
    const extremeGeometry = await run(`(() => {const s=document.querySelector('#log summary'),l=document.querySelector('#log'); return {height:s.getBoundingClientRect().height, viewport:l.clientHeight, cls:s.className, position:getComputedStyle(s).position};})()`);
    await until('!!document.querySelector("#log summary.tall")', 'extreme heading unsticks: ' + JSON.stringify(extremeGeometry));
    await run('document.getElementById("log").scrollTop = 0');
    const longLayout = await run(`(() => {const s=document.querySelector('#log summary'), n=s.querySelector('.name'), v=s.querySelector('.state'), l=document.querySelector('#log').getBoundingClientRect(), r=v.getBoundingClientRect();return {overflow:n.scrollHeight>n.clientHeight, position:getComputedStyle(s).position, status:r.left>=l.left && r.right<=l.right && r.top>=l.top && r.bottom<=l.bottom}})()`);
    assert.equal(longLayout.overflow, false, 'extreme name is not clipped');
    assert.equal(longLayout.position, 'relative', 'extreme heading does not stick over the log');
    assert.equal(longLayout.status, true, 'outcome is visible at the start of an extreme heading');
    await b.size(1200, 800);

    // The whole-log path uses polling, not EventSource. A repeated and then shorter stale
    // snapshot must not replace the selected node; an appended progress rewrite must not either.
    state.status = 'running';
    state.jobs = { 'ci/test': { status: 'running', log: '::: step 1: poll\nkeep this line\nprogress 1' } };
    await open('/ui/ci/r/main');
    await until(has('progress 1'), 'polled log');
    await run(`(() => {const t=[...document.querySelectorAll('#log .tx')].find(x=>x.textContent==='keep this line'); const r=new Range();r.selectNodeContents(t);getSelection().removeAllRanges();getSelection().addRange(r);window.pollKept=t})()`);
    let polls = state.polls;
    for (let i = 0; i < 100 && state.polls === polls; i++) await sleep(100);
    assert.ok(state.polls > polls, 'polled the same snapshot');
    assert.equal(await run('window.pollKept.isConnected && getSelection().toString()==="keep this line"'), true, 'repeated snapshot preserves selected node');
    const full = state.jobs['ci/test'].log;
    state.jobs['ci/test'].log = full.slice(0, 20);
    polls = state.polls;
    for (let i = 0; i < 100 && state.polls === polls; i++) await sleep(100);
    assert.ok(state.polls > polls, 'polled a stale snapshot');
    await sleep(100);
    assert.equal(await run('window.pollKept.isConnected && getSelection().toString()==="keep this line"'), true, 'stale shorter snapshot preserves selected node');
    state.jobs['ci/test'].log = full + '\rprogress 2\nnew polled line\n';
    await until(has('new polled line'), 'polled append');
    assert.equal(await run('window.pollKept.isConnected && getSelection().toString()==="keep this line"'), true, 'polled append and progress rewrite preserve selected node');
    state.pollError = true;
    await until('document.getElementById("out").textContent.includes("temporary log error")', 'poll error is visible');
    assert.equal(await run('document.querySelector("#log .log-note")?.textContent.includes("No output yet.") || false'), false, 'an error does not deny already displayed output');
    assert.equal(await run('window.pollKept.isConnected && getSelection().toString()==="keep this line"'), true, 'poll failure keeps selection');
    state.pollError = false;
    await until('!document.getElementById("out").textContent.includes("temporary log error")', 'poll error clears on recovery');

    // A burst of small progress rewrites is coalesced; the final text is still correct.
    state.jobs = { 'ci/test': { status: 'running', log: '::: step 1: progress\n' + 'p'.repeat(25000) } };
    await open('/ui/ci/r/main?job=ci%2Ftest');
    await until('document.querySelector("#log .more")', 'long progress line');
    const progressAt = Date.now();
    for (let i = 0; i < 80; i++) send('\r' + String(i).padStart(2, '0'));
    await until('document.querySelector("#log .tx")?.textContent.startsWith("79")', 'last progress rewrite', 30000);
    console.log('80 long progress rewrites: ' + (Date.now() - progressAt) + ' ms');
    assert.ok(Date.now() - progressAt < 30000, 'progress burst remains responsive');

    // Many style changes per line do not create an unbounded number of spans.
    const styled = Array.from({length: 1000}, (_, i) => Array.from({length: 80}, (_, j) => `${E}${31 + j % 6}mX`).join('') + i + '\n').join('');
    state.status = 'pass'; state.jobs = { big: { status: 'pass', log: styled } };
    await open('/ui/ci/r/main?job=big');
    await until('document.querySelectorAll("#log .ln").length > 0', 'style-dense log');
    assert.ok(await run('document.querySelectorAll("#log .tx span").length') < 5000, 'style-dense visible output has bounded nodes');
    for (let i = 1; i <= 10; i++) {
      await run(`(() => { const l=document.getElementById('log'); l.scrollTop=(l.scrollHeight-l.clientHeight)*${i}/10 })()`);
      await sleep(100);
    }
    assert.ok(await run('document.querySelectorAll("#log .tx span").length') <= 8000, 'styling stays bounded as the whole log is scrolled');
    await b.size(320, 700);
    await run(`(() => {const i=document.querySelector('#logtools input[type=search]');i.value='X';i.dispatchEvent(new Event('input'))})()`);
    await until('document.querySelector("#logtools .count").textContent.includes("80000")', 'long match count');
    assert.ok(await run('document.querySelector("#logtools input[type=search]").getBoundingClientRect().width') >= 150, 'phone search retains usable width');
    assert.equal(await run('document.documentElement.scrollWidth <= innerWidth'), true, 'long count does not overflow phone page');
    await b.size(640, 800);
    await run('document.documentElement.style.zoom = "2"');
    assert.ok(await run('document.querySelector("#logtools input[type=search]").getBoundingClientRect().width') >= 300, 'search at 200% remains at least 150 CSS pixels wide');
    assert.equal(await run('document.documentElement.getBoundingClientRect().width <= innerWidth'), true, '200% does not overflow the page');
    await run('document.documentElement.style.zoom = ""');

    state.jobs = { big: { status: 'pass', log: `${E}38;2;111;111;111mraised-colour${E}0m\n` } };
    await open('/ui/ci/r/main?job=big');
    await until(has('raised-colour'), 'truecolour fixture');
    await run(`(() => {const i=document.querySelector('#logtools input[type=search]');i.value='raised-colour';i.dispatchEvent(new Event('input'))})()`);
    await until('!!document.querySelector("#log .hit .tx span")', 'highlighted truecolour');
    const raised = await run(`(() => {const s=document.querySelector('#log .hit .tx span'), row=s.closest('.hit');return [getComputedStyle(s).color,getComputedStyle(row).backgroundColor].map(c=>c.match(/\\d+/g).slice(0,3).map(Number))})()`);
    assert.ok(contrast(raised) >= 4.5, 'truecolour remains readable on the raised hit');
    assert.deepEqual(b.problems, []);
    console.log('ok');
  } finally {
    b.child.kill();
    server.close();
    for (const s of state.streams) s.end();
    server.closeAllConnections();
  }
})().catch(e => { console.error(e.stack || e); process.exitCode = 1; });
