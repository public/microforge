// Drives headless Chromium over its DevTools protocol for the approval-page browser test
// (mf-up6x): enrols a virtual passkey, loads the page from a running mf server at 375 px with
// its real CSP header, checks the full protected diff's colours, wrapping and position in light
// and dark, presses the button for real (a delayed passkey prompt, then success; a removed
// credential, then a cancel with focus back on the button), checks unknown-id and failed-load
// states, and collects console messages (a blocked inline style shows up here).
const { spawn } = require('child_process');
const sleep = ms => new Promise(r => setTimeout(r, ms));
(async () => {
  const [url, chrome, profile, cancelUrl, enrolUrl, endedUrl, lostUrl, heldUrl, dbPath] = process.argv.slice(2);
  if (!url || !chrome || !profile || !cancelUrl || !enrolUrl || !endedUrl || !lostUrl || !heldUrl || !dbPath) throw new Error('usage: approval_page_probe.js URL CHROME PROFILE CANCEL_URL ENROL_URL ENDED_URL LOST_URL HELD_URL DB_PATH');
  const origin = new URL(url).origin;
  const child = spawn(chrome, [
    '--headless', '--no-sandbox', '--disable-gpu', '--disable-dev-shm-usage', '--no-first-run',
    '--user-data-dir=' + profile, '--remote-debugging-port=0', 'about:blank'
  ], { stdio: ['ignore', 'ignore', 'pipe'] });
  let stderr = '';
  try {
    const wsUrl = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('Chromium did not listen: ' + stderr)), 15000);
      child.stderr.on('data', d => {
        stderr += d.toString();
        const m = /DevTools listening on (ws:\/\/[^\s]+)/.exec(stderr);
        if (m) { clearTimeout(timer); resolve(m[1]); }
      });
      child.on('exit', (code, sig) => { clearTimeout(timer); reject(new Error('Chromium exited ' + code + '/' + sig + ': ' + stderr)); });
      child.on('error', err => { clearTimeout(timer); reject(err); });
    });
    const port = new URL(wsUrl).port;
    let target = null;
    for (let i = 0; i < 100 && !target; i++) {
      try {
        const list = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
        target = list.find(t => t.type === 'page');
      } catch (_) {}
      if (!target) await sleep(50);
    }
    if (!target) throw new Error('no page target: ' + stderr);
    const ws = new WebSocket(target.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => { ws.onopen = resolve; ws.onerror = () => reject(new Error('websocket failed')); });
    let seq = 0;
    const pending = new Map();
    const events = [];
    ws.onmessage = ev => {
      const msg = JSON.parse(ev.data);
      if (msg.id && pending.has(msg.id)) {
        const { resolve, reject } = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.method + ': ' + JSON.stringify(msg.error)));
        else resolve(msg.result);
      } else {
        events.push(msg);
      }
    };
    const send = (method, params = {}) => new Promise((resolve, reject) => {
      const id = ++seq;
      pending.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params }));
    });
    const evaluate = async expression => {
      const r = await send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
      if (r.exceptionDetails) throw new Error('evaluate: ' + JSON.stringify(r.exceptionDetails));
      return r.result.value;
    };
    const collectLogs = () => {
      const out = [];
      for (const ev of events) {
        if (ev.method === 'Log.entryAdded') {
          const e = ev.params.entry;
          out.push(`${e.level}: ${e.text}`);
        } else if (ev.method === 'Runtime.consoleAPICalled') {
          const text = (ev.params.args || []).map(a => a.value !== undefined ? String(a.value) : (a.description || '')).join(' ');
          out.push(`${ev.params.type}: ${text}`);
        } else if (ev.method === 'Runtime.exceptionThrown') {
          out.push('exception: ' + (ev.params.exceptionDetails.text || ''));
        }
      }
      return out;
    };
    const waitFor = async (expression, timeout = 10000) => {
      const end = Date.now() + timeout;
      while (Date.now() < end) {
        try { if (await evaluate(expression)) return; } catch (_) {}
        await sleep(50);
      }
      throw new Error('timeout: ' + expression + ' logs=' + JSON.stringify(collectLogs()));
    };
    const textIs = s => `document.getElementById('out').textContent === ${JSON.stringify(s)}`;
    const textStarts = s => `document.getElementById('out').textContent.startsWith(${JSON.stringify(s)})`;
    const awaitReady = async () => {
      await waitFor(`document.readyState === 'complete'`);
      await waitFor(`document.getElementById('diff') && document.querySelector('#diff .add') && document.getElementById('go') && !document.getElementById('go').disabled`);
      await sleep(100);
    };
    const awaitActionReady = async () => {
      await waitFor(`document.readyState === 'complete'`);
      await waitFor(`document.getElementById('action') && document.getElementById('action').textContent && document.getElementById('action').textContent !== '…' && document.getElementById('go') && !document.getElementById('go').disabled`);
      await sleep(100);
    };
    const endApproval = id => {
      const { DatabaseSync } = require('node:sqlite');
      const db = new DatabaseSync(dbPath);
      try {
        db.exec('PRAGMA busy_timeout = 5000');
        db.prepare("UPDATE approvals SET ended = 'withdrawn', ended_why = 'the branch is gone', expires = 1 WHERE id = ?").run(id);
      } finally { db.close(); }
    };
    const centerAndClick = async selector => {
      await evaluate(`(() => { document.querySelector(${JSON.stringify(selector)}).scrollIntoView({ block: 'center' }); return true; })()`);
      await sleep(80);
      await clickSelector(selector);
    };
    const inspect = async () => evaluate(`(() => {
      const root = document.documentElement;
      const diff = document.getElementById('diff');
      const add = document.querySelector('#diff .add');
      const del = document.querySelector('#diff .del');
      const ctx = document.querySelector('#diff span:not(.add):not(.del)');
      const out = document.getElementById('out'), go = document.getElementById('go');
      const color = e => e ? getComputedStyle(e).color : null;
      const rect = e => { if (!e) return null; const b = e.getBoundingClientRect(); return { x: b.x, y: b.y, width: b.width, height: b.height, top: b.top, bottom: b.bottom }; };
      const spans = diff ? Array.from(diff.querySelectorAll('span')) : [];
      const lastLine = spans.slice().reverse().find(s => s.textContent.trim().length);
      const onward = document.querySelector('#onward a');
      const lastBottom = lastLine ? lastLine.getBoundingClientRect().bottom + window.scrollY : null;
      const goTop = go ? go.getBoundingClientRect().top + window.scrollY : null;
      return {
        scrollWidth: root.scrollWidth, clientWidth: root.clientWidth, innerWidth,
        hasDiff: !!diff,
        addColor: color(add), delColor: color(del), ctxColor: color(ctx),
        addDiffers: !!add && !!ctx && color(add) !== color(ctx),
        delDiffers: !!del && !!ctx && color(del) !== color(ctx),
        diffOverflowX: diff ? getComputedStyle(diff).overflowX : null,
        diffOverflowY: diff ? getComputedStyle(diff).overflowY : null,
        diffMaxHeight: diff ? getComputedStyle(diff).maxHeight : null,
        diffScrollHeight: diff ? diff.scrollHeight : null,
        diffClientHeight: diff ? diff.clientHeight : null,
        diffHasTabIndex: diff ? diff.hasAttribute('tabindex') : null,
        lastLineText: lastLine ? lastLine.textContent.trim() : null,
        lastLineDocBottom: lastBottom,
        goDocTop: goTop,
        lastLineAboveButton: lastBottom != null && goTop != null && lastBottom <= goTop,
        diffLines: spans.length,
        outBeforeGo: !!(out && go && (out.compareDocumentPosition(go) & Node.DOCUMENT_POSITION_FOLLOWING)),
        outRole: out ? out.getAttribute('role') : null,
        outLive: out ? out.getAttribute('aria-live') : null,
        outAtomic: out ? out.getAttribute('aria-atomic') : null,
        active: document.activeElement ? document.activeElement.tagName : null,
        styleTags: document.querySelectorAll('style').length,
        styleAttrs: document.querySelectorAll('[style]').length,
        outRect: rect(out), goRect: rect(go), innerHeight,
        bodyClass: document.body.className,
        factsDisplay: document.querySelector('#review dl') ? getComputedStyle(document.querySelector('#review dl')).display : null,
        needsLinkText: onward ? onward.textContent : null,
        needsLinkHref: onward ? onward.getAttribute('href') : null,
      };
    })()`);
    const stateInspect = async () => evaluate(`(() => {
      const out = document.getElementById('out'), go = document.getElementById('go'), action = document.getElementById('action'), who = document.getElementById('who');
      const hidden = e => !!(e && (e.hidden || getComputedStyle(e).display === 'none'));
      return {
        outText: out ? out.textContent : null,
        actionHidden: hidden(action), goHidden: hidden(go), whoHidden: hidden(who),
        goDisabled: go ? go.disabled : null,
        reviewChildren: document.getElementById('review') ? document.getElementById('review').children.length : null,
        active: document.activeElement ? document.activeElement.tagName : null,
        bodyClass: document.body.className,
      };
    })()`);
    const focusInfo = async () => evaluate(`(() => {
      const e = document.activeElement; if (!e) return null;
      const s = getComputedStyle(e);
      return { tag: e.tagName, id: e.id, text: (e.textContent || '').slice(0, 50), href: e.getAttribute ? e.getAttribute('href') : null, outlineWidth: s.outlineWidth, outlineStyle: s.outlineStyle, outlineColor: s.outlineColor, outlineOffset: s.outlineOffset };
    })()`);
    const keyTab = async () => {
      const p = { key: 'Tab', code: 'Tab', windowsVirtualKeyCode: 9, nativeVirtualKeyCode: 9 };
      await send('Input.dispatchKeyEvent', { type: 'keyDown', ...p });
      await send('Input.dispatchKeyEvent', { type: 'keyUp', ...p });
      await sleep(60);
    };
    const placeButton = () => evaluate(`(() => {
      const go = document.getElementById('go');
      go.scrollIntoView({ block: 'end' });
      window.scrollBy(0, go.getBoundingClientRect().bottom - window.innerHeight + 8);
      const b = go.getBoundingClientRect();
      return { top: b.top, bottom: b.bottom, innerHeight: window.innerHeight, scrollY: window.scrollY };
    })()`);
    const installDelay = ms => evaluate(`(() => {
      window.__promptSeen = null;
      const orig = navigator.credentials.get.bind(navigator.credentials);
      navigator.credentials.get = async (...args) => {
        window.__promptSeen = { text: document.getElementById('out').textContent, disabled: document.getElementById('go').disabled };
        await new Promise(r => setTimeout(r, ${ms}));
        return orig(...args);
      };
      return true;
    })()`);
    const clickSelector = async selector => {
      const r = await evaluate(`(() => { const e = document.querySelector(${JSON.stringify(selector)}); const b = e.getBoundingClientRect(); return { x: b.left + b.width / 2, y: b.top + b.height / 2, top: b.top, bottom: b.bottom, innerHeight: window.innerHeight }; })()`);
      if (r.y < 0 || r.y > r.innerHeight) throw new Error('click target is out of view: ' + JSON.stringify(r));
      await send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: r.x, y: r.y });
      await send('Input.dispatchMouseEvent', { type: 'mousePressed', x: r.x, y: r.y, button: 'left', clickCount: 1 });
      await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: r.x, y: r.y, button: 'left', clickCount: 1 });
    };

    await send('Runtime.enable');
    await send('Log.enable');
    await send('Page.enable');
    await send('Network.enable');
    await send('Emulation.setDeviceMetricsOverride', { width: 375, height: 844, deviceScaleFactor: 1, mobile: false });
    await send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: 'light' }] });

    // Enrol a real passkey in the browser's virtual authenticator.
    await send('WebAuthn.enable');
    const auth = await send('WebAuthn.addVirtualAuthenticator', {
      options: { protocol: 'ctap2', transport: 'internal', hasResidentKey: true, hasUserVerification: true, isUserVerified: true, automaticPresenceSimulation: true },
    });
    const authenticatorId = auth.authenticatorId;
    await send('Page.navigate', { url: enrolUrl });
    await waitFor(`document.readyState === 'complete'`);
    await waitFor(`document.getElementById('name') && document.getElementById('go')`);
    await evaluate(`(() => { document.getElementById('name').value = 'laptop'; document.getElementById('go').click(); return true; })()`);
    await waitFor(textStarts('Enrolled '), 15000);
    const enrol = await evaluate(`(() => ({ text: document.getElementById('out').textContent }))()`);

    // Pending approval at phone width, light, with the full protected diff.
    await send('Page.navigate', { url });
    await awaitReady();
    const light = await inspect();
    const tabs = [];
    for (let i = 0; i < 3; i++) { await keyTab(); tabs.push(await focusInfo()); }
    const ring = { tabs };

    await send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: 'dark' }] });
    await send('Page.reload', { ignoreCache: true });
    await awaitReady();
    const dark = await inspect();

    // Press for real on the pending request: waiting, then approved.
    await send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: 'light' }] });
    await send('Page.reload', { ignoreCache: true });
    await awaitReady();
    await placeButton();
    await installDelay(500);
    await clickSelector('#go');
    await waitFor(`window.__promptSeen && document.getElementById('out').textContent === 'Waiting for your passkey…' && document.getElementById('go').disabled`, 3000);
    const waiting = await evaluate(`(() => {
      const out = document.getElementById('out'), go = document.getElementById('go');
      const o = out.getBoundingClientRect(), g = go.getBoundingClientRect();
      const visible = r => r.top >= 0 && r.bottom <= window.innerHeight;
      return { text: out.textContent, disabled: go.disabled, promptSeen: window.__promptSeen, outVisible: visible(o), goVisible: visible(g), goTop: g.top, goBottom: g.bottom, outTop: o.top, outBottom: o.bottom, innerHeight: window.innerHeight };
    })()`);
    await waitFor(textIs('Approved.'), 15000);
    await sleep(300);
    const answer = await evaluate(`(() => {
      const out = document.getElementById('out'), go = document.getElementById('go');
      const o = out.getBoundingClientRect(), g = go.getBoundingClientRect();
      const visible = r => r.top >= 0 && r.bottom <= window.innerHeight;
      return {
        text: out.textContent, goDisabled: go.disabled,
        outTop: o.top, outBottom: o.bottom, goTop: g.top, goBottom: g.bottom, innerHeight: window.innerHeight,
        outVisible: visible(o), goVisible: visible(g), bothVisible: visible(o) && visible(g),
        aboveButton: o.bottom <= g.top,
        active: document.activeElement ? document.activeElement.tagName : null,
        activeId: document.activeElement ? document.activeElement.id : null,
        promptSeen: window.__promptSeen,
      };
    })()`);

    // S2: finish reached mf and approved, but its answer was lost; the page says Approved. once.
    await send('Page.navigate', { url: lostUrl });
    await awaitActionReady();
    await evaluate(`(() => {
      const orig = window.fetch.bind(window);
      window.fetch = async (...args) => {
        const r = await orig(...args);
        if (String(args[0]).includes('/finish')) throw new Error('the reply to finish was lost');
        return r;
      };
      return true;
    })()`);
    await centerAndClick('#go');
    await waitFor(textIs('Approved.'), 15000);
    await sleep(300);
    const lost = await evaluate(`(() => {
      const out = document.getElementById('out'), review = document.getElementById('review'), c = document.querySelector('#review .ma-callout');
      return { outText: out.textContent, reviewChildren: review.children.length, reviewText: review.textContent, calloutText: c ? c.textContent : null, goDisabled: document.getElementById('go').disabled };
    })()`);

    // S4: holding Enter while get() rejects at once must not start more signings when focus returns.
    await send('Page.navigate', { url: heldUrl });
    await awaitActionReady();
    await evaluate(`(() => {
      window.__challenges = 0;
      window.__realGet = navigator.credentials.get.bind(navigator.credentials);
      const orig = window.fetch.bind(window);
      window.fetch = async (...args) => {
        if (String(args[0]).includes('/challenge')) window.__challenges++;
        return orig(...args);
      };
      navigator.credentials.get = () => Promise.reject(new Error('the prompt was dismissed'));
      document.getElementById('go').focus();
      return true;
    })()`);
    const enter = { key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13, text: '\r', unmodifiedText: '\r' };
    await send('Input.dispatchKeyEvent', { type: 'keyDown', ...enter });
    await waitFor(`window.__challenges >= 1 && document.activeElement && document.activeElement.id === 'go' && !document.getElementById('go').disabled`, 5000);
    for (let i = 0; i < 4; i++) {
      await send('Input.dispatchKeyEvent', { type: 'keyDown', ...enter, autoRepeat: true });
      await sleep(120);
    }
    await send('Input.dispatchKeyEvent', { type: 'keyUp', ...enter });
    await sleep(300);
    const held = await evaluate(`(() => ({
      challenges: window.__challenges,
      activeId: document.activeElement ? document.activeElement.id : null,
      activeTag: document.activeElement ? document.activeElement.tagName : null,
      goDisabled: document.getElementById('go').disabled,
      outText: document.getElementById('out').textContent,
    }))()`);
    await evaluate(`(() => { navigator.credentials.get = window.__realGet; delete window.__realGet; return true; })()`);

    // Remove the passkey from the virtual authenticator, then press for real on the other
    // pending request: a refusal, focus back on the button, answer and button both in view.
    const got = await send('WebAuthn.getCredentials', { authenticatorId });
    const removed = [];
    for (const c of (got.credentials || [])) {
      await send('WebAuthn.removeCredential', { authenticatorId, credentialId: c.credentialId });
      removed.push(c.credentialId);
    }
    await send('Page.navigate', { url: cancelUrl });
    await awaitReady();
    await placeButton();
    await installDelay(500);
    await clickSelector('#go');
    await waitFor(`window.__promptSeen && document.getElementById('out').textContent === 'Waiting for your passkey…' && document.getElementById('go').disabled`, 3000);
    const cancelWaiting = await evaluate(`(() => ({ text: document.getElementById('out').textContent, disabled: document.getElementById('go').disabled, promptSeen: window.__promptSeen }))()`);
    await waitFor(textStarts('Not approved:'), 15000);
    await sleep(500);
    const cancel = await evaluate(`(async () => {
      const out = document.getElementById('out'), go = document.getElementById('go');
      const o = out.getBoundingClientRect(), g = go.getBoundingClientRect();
      const visible = r => r.top >= 0 && r.bottom <= window.innerHeight;
      const callout = document.querySelector('#review .ma-callout');
      const scrollBefore = window.scrollY;
      revealAnswer();
      await new Promise(r => setTimeout(r, 120));
      const scrollAfter = window.scrollY;
      return {
        text: out.textContent,
        activeTag: document.activeElement ? document.activeElement.tagName : null,
        activeId: document.activeElement ? document.activeElement.id : null,
        goDisabled: go.disabled,
        outTop: o.top, outBottom: o.bottom, goTop: g.top, goBottom: g.bottom, innerHeight: window.innerHeight,
        outVisible: visible(o), goVisible: visible(g), bothVisible: visible(o) && visible(g),
        aboveButton: o.bottom <= g.top,
        calloutText: callout ? callout.textContent : null,
        reviewHasNotApproved: document.getElementById('review').textContent.includes('Not approved'),
        outHasNotApproved: out.textContent.includes('Not approved'),
        scrollBefore, scrollAfter, noJump: scrollBefore === scrollAfter,
        w3InPage: document.body.textContent.includes('w3.org'),
        credentialsRemoved: ${removed.length},
      };
    })()`);

    // S1: a request that ended while its page was open; pressing it focuses the callout.
    await send('Page.navigate', { url: endedUrl });
    await awaitActionReady();
    const endedId = new URL(endedUrl).pathname.split('/').pop();
    endApproval(endedId);
    await centerAndClick('#go');
    await waitFor(`document.querySelector('#review .ma-callout') && document.getElementById('out').textContent === '' && document.getElementById('go').disabled`, 8000);
    await sleep(200);
    const ended = await evaluate(`(() => {
      const c = document.querySelector('#review .ma-callout');
      return {
        outText: document.getElementById('out').textContent,
        calloutText: c ? c.textContent : null,
        calloutTabIndexAttr: c ? c.getAttribute('tabindex') : null,
        calloutFocused: !!c && document.activeElement === c,
        activeTag: document.activeElement ? document.activeElement.tagName : null,
        activeId: document.activeElement ? document.activeElement.id : null,
        activeClass: document.activeElement ? document.activeElement.className : null,
      };
    })()`);

    // Unknown id: no action box, no usable button, a plain sentence.
    await send('Page.navigate', { url: origin + '/ui/approve/no-such-request' });
    await waitFor(textStarts('No approval has this id.'), 8000);
    const unknown = await stateInspect();

    // Failed load: block the options call; mf looks unreachable, action and button stay hidden.
    await send('Network.setBlockedURLs', { urls: ['*api/approvals/*'] });
    await send('Page.navigate', { url: cancelUrl });
    await waitFor(textStarts('mf could not be reached'), 8000);
    const failed = await stateInspect();
    await send('Network.setBlockedURLs', { urls: [] });

    // S5: a load failure that is not 404 keeps the server's own words after the plain sentence.
    await send('Page.navigate', { url: cancelUrl });
    await awaitActionReady();
    await evaluate(`(() => {
      const orig = window.fetch.bind(window);
      window.fetch = async (...args) => {
        if (String(args[0]).includes('/options')) return new Response(JSON.stringify({ error: 'the approval belongs to another person' }), { status: 403, headers: { 'Content-Type': 'application/json' } });
        return orig(...args);
      };
      return true;
    })()`);
    await evaluate('load()');
    await waitFor(`document.getElementById('out').textContent.includes('the approval belongs to another person')`, 3000);
    await sleep(120);
    const serverError = await stateInspect();

    const logs = collectLogs();
    ws.close();
    console.log(JSON.stringify({ light, dark, ring, enrol, waiting, answer, lost, held, cancelWaiting, cancel, ended, unknown, failed, serverError, logs }));
  } finally {
    child.kill('SIGKILL');
  }
})().catch(e => { console.error(e && e.stack || e); process.exit(1); });
