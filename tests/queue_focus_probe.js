// Queue refresh against controlled synthetic data, in real Chromium. No live forge or model.
// node queue_focus_probe.js PAGE.html ASSETS_DIR CHROME PROFILE [SHOTS_DIR]
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const {spawn} = require('node:child_process');
const [page, assets, chrome, profile, shots] = process.argv.slice(2);
const rows = count => Array.from({length: count}, (_, i) => ({repo:'r', ref:'refs/heads/agent/branch-' + i, ci:'pass', merge_queue:{place:i+1}, threads_open:i===12?1:0}));
let data = {places:rows(30), branches:[]};
const server = http.createServer((req,res) => {
  const u = new URL(req.url,'http://localhost');
  if (u.pathname === '/test/data') { let b=''; req.on('data', x=>b+=x); req.on('end',()=>{data=JSON.parse(b);res.end('ok')}); return; }
  if (u.pathname === '/api/repos/r/merge-queue') { res.setHeader('content-type','application/json'); return res.end(JSON.stringify(data)); }
  if (u.pathname === '/api/repos') {res.setHeader('content-type','application/json'); return res.end(JSON.stringify(['r']));}
  if (u.pathname === '/api/merge-queue') {res.setHeader('content-type','application/json'); return res.end(JSON.stringify([{repo:'r',places:data.places}]));}
  if (u.pathname.startsWith('/ui/static/')) {
    const file=path.join(assets,u.pathname.slice('/ui/static/'.length));
    if (!fs.existsSync(file)) {res.writeHead(404);return res.end();}
    res.setHeader('content-type',file.endsWith('.css')?'text/css':file.endsWith('.js')?'text/javascript':'font/woff2'); return res.end(fs.readFileSync(file));
  }
  res.setHeader('content-type','text/html');res.setHeader('content-security-policy',"default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self'; font-src 'self'; connect-src 'self'");res.end(fs.readFileSync(page));
});
(async()=>{
  await new Promise(r=>server.listen(0,'127.0.0.1',r));
  const origin='http://127.0.0.1:'+server.address().port;
  const child=spawn(chrome,['--headless','--no-sandbox','--disable-gpu','--disable-dev-shm-usage','--user-data-dir='+profile,'--remote-debugging-port=0','about:blank'],{stdio:['ignore','ignore','pipe']});
  let ws, stderr='';
  try {
    const addr=await new Promise((resolve,reject)=>{const timeout=setTimeout(()=>reject(new Error('Chromium did not start: '+stderr)),90000);child.stderr.on('data',d=>{stderr+=d;const m=/DevTools listening on (ws:\/\/\S+)/.exec(stderr);if(m){clearTimeout(timeout);resolve(m[1]);}});child.on('exit',c=>reject(new Error('Chromium exited '+c)));child.on('error',reject);});
    const targets=await (await fetch('http://127.0.0.1:'+new URL(addr).port+'/json/list')).json();
    ws=new WebSocket(targets.find(t=>t.type==='page').webSocketDebuggerUrl);
    await new Promise((resolve,reject)=>{ws.onopen=resolve;ws.onerror=reject});
    let id=0;const pending=new Map(), errors=[];
    ws.onmessage=e=>{const m=JSON.parse(e.data);if(m.id){const p=pending.get(m.id);pending.delete(m.id);m.error?p.reject(Error(JSON.stringify(m.error))):p.resolve(m.result)}else if(m.method==='Runtime.exceptionThrown')errors.push(m.params.exceptionDetails.text)};
    const call=(method,params={})=>new Promise((resolve,reject)=>{pending.set(++id,{resolve,reject});ws.send(JSON.stringify({id,method,params}));});
    for(const d of ['Runtime','Page'])await call(d+'.enable');
    const run=async expression=>{const r=await call('Runtime.evaluate',{expression,returnByValue:true,awaitPromise:true});if(r.exceptionDetails)throw Error(r.exceptionDetails.exception?.description||r.exceptionDetails.text);return r.result.value;};
    await call('Emulation.setDeviceMetricsOverride',{width:1200,height:600,deviceScaleFactor:1,mobile:false});
    const loaded=new Promise(resolve=>{const f=ws.onmessage;ws.onmessage=e=>{const m=JSON.parse(e.data);f(e);if(m.method==='Page.loadEventFired')resolve();};});
    await call('Page.navigate',{url:origin+'/ui/queue/r'});await loaded;
    await run('drawQueue()');
    await run(`clearTimeout(timer); window.observed=[]; window.observer=new MutationObserver(ms=>observed.push(...ms)); observer.observe(document.body,{subtree:true,childList:true,attributes:true,characterData:true}); window.kept=[...document.querySelectorAll('[data-key]')][12].querySelector('a'); kept.focus(); kept.scrollIntoView({block:'center'}); window.pos=kept.getBoundingClientRect().top;`);
    await run('drawQueue()');
    assert.deepEqual(await run('({same:document.activeElement===kept, connected:kept.isConnected, mutations:observed.length})'),{same:true,connected:true,mutations:0},'unchanged poll leaves the DOM and focus alone');
    const set=async d=>run(`fetch('/test/data',{method:'POST',body:${JSON.stringify(JSON.stringify(d))}})`);
    // Shrinking above a focused, visible row clamps scroll before focus is restored.
    if (process.env.QUEUE_FOCUS_CASE !== 'offscreen') {
      const many=rows(59); await set({places:many,branches:[]}); await run('drawQueue()');
      const before=await run(`(()=>{let a=[...document.querySelectorAll('[data-key]')].find(r=>r.dataset.key.endsWith('branch-45')).querySelector('a');a.focus({preventScroll:true});window.scrollBy(0,a.getBoundingClientRect().top-60);return a.getBoundingClientRect().top})()`);
      const fewer=many.slice(21);fewer.forEach((r,i)=>r.merge_queue.place=i+1);await set({places:fewer,branches:[]});await run('drawQueue()');
      const after=await run('document.activeElement.getBoundingClientRect().top');
      assert.ok(Math.abs(after-before)<2,`visible focused row after shrink: was ${before}px, now ${after}px`);
      console.log('visible row after shrink:', before, '→', after, 'px from viewport top');
    }
    // Focus can be deliberately left above the viewport while the reader scrolls elsewhere.
    if (process.env.QUEUE_FOCUS_CASE !== 'shrink') {
      const many=rows(59);await set({places:many,branches:[]});await run('drawQueue()');
      const before=await run(`(()=>{let a=[...document.querySelectorAll('[data-key]')].find(r=>r.dataset.key.endsWith('branch-3')).querySelector('a');a.focus({preventScroll:true});document.querySelectorAll('[data-key]')[12].scrollIntoView({block:'start'});return window.scrollY})()`);
      const moved=[...many.slice(0,3),...many.slice(4),many[3]];moved.forEach((r,i)=>r.merge_queue.place=i+1);await set({places:moved,branches:[]});await run('drawQueue()');
      assert.equal(await run('document.activeElement.textContent'),'agent/branch-3','offscreen link retains focus');
      const after=await run('window.scrollY');assert.ok(Math.abs(after-before)<2,`offscreen focus must not move viewport: was ${before}, now ${after}`);
      console.log('offscreen focus viewport:', before, '→', after, 'px');
    }
    await set({places:rows(30),branches:[]});await run('drawQueue()');
    await run(`window.kept=[...document.querySelectorAll('[data-key]')][12].querySelector('a');kept.focus();kept.scrollIntoView({block:'center'});window.pos=kept.getBoundingClientRect().top;`);
    let changed={places:rows(31),branches:[]};changed.places.reverse();changed.places.forEach((r,i)=>r.merge_queue.place=i+1);
    await set(changed);await run('drawQueue()');
    assert.equal(await run('document.activeElement.getAttribute("href")===kept.getAttribute("href")'),true,'same keyed link after reorder');
    assert.ok(Math.abs(await run('document.activeElement.getBoundingClientRect().top-pos')) < 2,'focused link remains at the same scroll position');
    await run(`window.thread=[...document.querySelectorAll('[data-key]')].find(x=>x.dataset.key.endsWith('branch-12')).querySelectorAll('a')[1];thread.focus();`);
    changed.places[0].ci='running';await set(changed);await run('drawQueue()');
    assert.equal(await run('document.activeElement.getAttribute("href")'),await run('thread.getAttribute("href")'),'the thread link, not just the row, is restored');
    // Inject a fold into each synthetic row before the next draw. This exercises the generic
    // keyed-fold handling without adding a new fold to the actual queue interface.
    await run(`window.realList=mfList; mfList=rs=>{const list=realList(rs);for(const r of list.children){const d=document.createElement('details'),s=document.createElement('summary');s.textContent='Details';d.append(s,document.createTextNode('Example'));r.append(d)}return list}; queueMarkup=null; drawQueue()`);
    await run(`window.fold=[...document.querySelectorAll('[data-key]')].find(x=>x.dataset.key.endsWith('branch-12')).querySelector('details');fold.open=true;fold.querySelector('summary').focus();`);
    changed.places[0].ci='fail';await set(changed);await run('drawQueue()');
    assert.deepEqual(await run(`(()=>{const d=[...document.querySelectorAll('[data-key]')].find(x=>x.dataset.key.endsWith('branch-12')).querySelector('details');return {open:d.open,focus:document.activeElement===d.querySelector('summary')}})()`),{open:true,focus:true},'focused fold remains open on its keyed row');
    changed.places=changed.places.filter(r=>!r.ref.endsWith('branch-12'));await set(changed);await run('drawQueue()');
    assert.equal(await run('document.activeElement.closest("#body") !== null'),true,'removed row moves focus to a nearby row');
    changed.places=[];await set(changed);await run('drawQueue()');
    assert.equal(await run('document.activeElement.id'), 'h', 'empty queue moves focus to the heading');
    assert.equal(errors.length,0,errors.join('\n'));
    // Restore data and measure the actual interface at desktop and phone widths.
    await run('mfList=realList; queueMarkup=null');await set({places:rows(5),branches:[]});await run('drawQueue()');
    for(const width of [1200,375]){await call('Emulation.setDeviceMetricsOverride',{width,height:800,deviceScaleFactor:1,mobile:false});const m=await run('({width:innerWidth,scroll:document.documentElement.scrollWidth})');assert.ok(m.scroll<=m.width,'no page overflow at '+width);if(shots){const image=await call('Page.captureScreenshot',{format:'png',captureBeyondViewport:true});fs.writeFileSync(path.join(shots,'queue-'+width+'.png'),Buffer.from(image.data,'base64'));}console.log('queue browser width',width,'scroll',m.scroll)}
    const loadedOverview=new Promise(resolve=>{const f=ws.onmessage;ws.onmessage=e=>{const m=JSON.parse(e.data);f(e);if(m.method==='Page.loadEventFired')resolve();};});
    await call('Page.navigate',{url:origin+'/ui/queue'});await loadedOverview;await run('drawRepos()');
    await run(`clearTimeout(timer); window.observed=[]; window.observer=new MutationObserver(ms=>observed.push(...ms)); observer.observe(document.body,{subtree:true,childList:true,attributes:true,characterData:true}); window.kept=document.querySelector('#body a'); kept.focus();`);
    await run('drawRepos()');
    assert.deepEqual(await run('({same:document.activeElement===kept,connected:kept.isConnected,mutations:observed.length})'),{same:true,connected:true,mutations:0},'unchanged overview poll leaves the DOM alone');
    await set({places:rows(4),branches:[]});await run('drawRepos()');
    assert.equal(await run('document.activeElement.getAttribute("href")'),'/ui/queue/r','changed overview preserves the repo link');
    console.log('queue focus: unchanged, changed, folded, removed and overview cases passed');
  } finally {if(ws)ws.close();child.kill();server.close();}
})().catch(e=>{console.error(e);process.exitCode=1});
