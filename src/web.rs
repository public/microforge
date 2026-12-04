//! mf's pages for a signed-in person (mf-ys9): static pages that draw themselves from the same
//! JSON API a token uses, with every value set as text, never as markup.

use crate::passkeys::PAGE_HEAD;

/// `GET /ui/ci`, `/ui/ci/<repo>` and `/ui/ci/<repo>/<branch>` (mf-ys9.4): the repos; a repo's
/// branches with their CI; a branch's run, its jobs and their live logs, and a rerun.
pub fn ci_page() -> String {
    format!(
        r#"{PAGE_HEAD}
<style>body{{max-width:64em}}table{{border-collapse:collapse;width:100%}}td,th{{text-align:left;padding:.3em .6em;border-bottom:1px solid #ddd;vertical-align:top}}
.s{{font-weight:600;white-space:nowrap}}.pass{{color:#1a7f37}}.fail,.error{{color:#cf222e}}.running,.queued{{color:#9a6700}}
pre#log{{max-height:70vh;overflow:auto;font-size:13px}}nav a{{margin-right:.5em}}.job{{cursor:pointer}}.job.on{{background:#eef}}</style>
<nav id="nav"></nav><h1 id="h">CI</h1><p id="sub"></p><div id="body"></div><pre id="log" hidden></pre><div id="out"></div>
<script>
const parts = location.pathname.replace(/^\/ui\/ci\/?/, '').split('/').filter(Boolean).map(decodeURIComponent);
const repo = parts[0], branch = parts.slice(1).join('/');
const enc = s => s.split('/').map(encodeURIComponent).join('/');
const el = (tag, text, cls) => {{ const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; }};
const link = (href, text) => {{ const a = el('a', text); a.href = href; return a; }};
async function get(path, asText) {{ const r = await fetch(path); if (r.status === 401) {{ location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); }} if (!r.ok) {{ let m = r.status; try {{ m = (await r.json()).error || m; }} catch (_) {{}} throw new Error(m); }} return asText ? r.text() : r.json(); }}
const live = s => s === 'running' || s === 'queued';
const short = r => r.replace(/^refs\/heads\//, '');
const nav = document.getElementById('nav'), body = document.getElementById('body'), sub = document.getElementById('sub'), logEl = document.getElementById('log');
nav.append(link('/ui/needs', 'What needs you'), ' · ', link('/ui/ci', 'CI'));
if (repo) nav.append('/ ', link('/ui/ci/' + encodeURIComponent(repo), repo));
function row(cells) {{ const tr = el('tr'); for (const c of cells) {{ const td = el('td'); if (c instanceof Node) td.append(c); else td.textContent = c ?? ''; tr.append(td); }} return tr; }}
function status(s) {{ return el('span', s || 'none', 's ' + (s || '')); }}
async function repos() {{
  const rs = await get('/api/repos'); const t = el('table');
  for (const r of rs) t.append(row([link('/ui/ci/' + encodeURIComponent(r), r)]));
  body.replaceChildren(t);
}}
async function branches() {{
  document.getElementById('h').textContent = repo;
  const bs = await get('/api/repos/' + encodeURIComponent(repo) + '/ci/branches'); const t = el('table');
  t.append(row(['', 'branch', 'CI', 'started']));
  for (const b of bs) t.append(row([status(b.status), link('/ui/ci/' + encodeURIComponent(repo) + '/' + enc(short(b.ref)), short(b.ref)), b.summary, (b.started || '').replace('T', ' ').slice(0, 19)]));
  body.replaceChildren(t);
  if (bs.some(b => live(b.status))) setTimeout(() => branches().catch(e => say(e.message)), 5000);
}}
let job = null, logTimer = null, runTimer = null, ci = null, sha = '', es = null;
const stopStream = () => {{ if (es) {{ es.close(); es = null; }} }};
// A running job's log streams in (mf-huo): one EventSource while it runs, each chunk appended;
// the whole log by polling otherwise (every job at once, a finished job, or no stream to be had).
async function showLog() {{
  clearTimeout(logTimer); stopStream(); if (!ci || ci.run == null) return;
  const sj = job ? (ci.jobs || []).find(x => x.job === job) : null;
  if (sj && live(sj.status) && window.EventSource) {{
    let text = '';
    logEl.hidden = false; logEl.textContent = '';
    es = new EventSource('/api/repos/' + encodeURIComponent(repo) + '/ci/log/' + ci.run + '/stream?job=' + encodeURIComponent(job) + '&sha=' + encodeURIComponent(sha));
    es.onmessage = ev => {{
      const atEnd = logEl.scrollTop + logEl.clientHeight >= logEl.scrollHeight - 20;
      text += JSON.parse(ev.data);
      if (text.length > 400000) text = '… (the start is cut: mf ci log has it all)\n' + text.slice(-400000);
      logEl.textContent = text;
      if (atEnd) logEl.scrollTop = logEl.scrollHeight;
    }};
    es.addEventListener('end', () => {{ stopStream(); run().catch(e => say(e.message)); }});
    es.addEventListener('timeout', () => {{ stopStream(); pollLog(); }});
    // EventSource reconnects by itself, resuming from the last chunk; one that never got going polls.
    es.onerror = () => {{ if (!text) {{ stopStream(); pollLog(); }} }};
    return;
  }}
  await pollLog();
}}
async function pollLog() {{
  clearTimeout(logTimer); if (!ci || ci.run == null) return;
  const q = job ? '?job=' + encodeURIComponent(job) : '';
  let text; try {{ text = await get('/api/repos/' + encodeURIComponent(repo) + '/ci/log/' + ci.run + q, true); }} catch (e) {{ text = e.message; }}
  const atEnd = logEl.scrollTop + logEl.clientHeight >= logEl.scrollHeight - 20;
  logEl.hidden = false; logEl.textContent = text.length > 400000 ? '… (the start is cut: mf ci log has it all)\n' + text.slice(-400000) : text;
  if (atEnd) logEl.scrollTop = logEl.scrollHeight;
  const j = job ? (ci.jobs || []).find(x => x.job === job) : null;
  if (live(j ? j.status : ci.status)) logTimer = setTimeout(pollLog, 2000);
}}
async function run() {{
  clearTimeout(runTimer);
  document.getElementById('h').textContent = branch;
  const st = await get('/api/repos/' + encodeURIComponent(repo) + '/ci?ref=' + encodeURIComponent(branch));
  ci = st.ci; sha = st.sha || ''; sub.replaceChildren(el('code', (st.sha || '').slice(0, 12)), ' ', status(ci && ci.status), ' ', ci ? (ci.summary || '') + (ci.run != null ? ' (run ' + ci.run + ')' : '') : 'no CI on this commit');
  const t = el('table'); t.append(row(['', 'job', 'summary', 'took']));
  const all = row(['', 'every job', '', '']); all.className = 'job' + (job ? '' : ' on'); all.onclick = () => {{ job = null; stopStream(); run(); }}; t.append(all);
  for (const j of (ci && ci.jobs) || []) {{ const r = row([status(j.status), j.job, j.summary, j.duration_s != null ? j.duration_s + ' s' : '']); r.className = 'job' + (job === j.job ? ' on' : ''); r.onclick = () => {{ job = j.job; stopStream(); run(); }}; t.append(r); }}
  const again = el('button', 'Run CI again'); again.disabled = !!(ci && live(ci.status));
  again.onclick = async () => {{ try {{ const r = await fetch('/api/repos/' + encodeURIComponent(repo) + '/ci/run', {{method: 'POST', headers: {{'content-type': 'application/json', 'X-MF-Page': '1'}}, body: JSON.stringify({{ref: branch}})}}); const j = await r.json(); if (!r.ok) throw new Error(j.error || r.status); say(j.queued ? 'Queued.' : 'It is already queued or running.'); runTimer = setTimeout(run, 1500); }} catch (e) {{ say('Not queued: ' + e.message); }} }};
  body.replaceChildren(t, el('p'), again);
  // An open stream carries on across the run's refreshes; anything else draws the log again.
  if (!es) await showLog();
  if (ci && live(ci.status)) runTimer = setTimeout(() => run().catch(e => say(e.message)), 5000);
}}
(branch ? run() : repo ? branches() : repos()).catch(e => say(e.message));
</script>"#
    )
}

/// `GET /ui/needs` (mf-ys9.2), the front door: what needs the signed-in person, live. Approvals
/// waiting for their passkey, a red main, review requests, branches ready to merge and failing CI,
/// from `/api/needs` and `/api/queue`, every value set as text.
pub fn needs_page() -> String {
    format!(
        r#"{PAGE_HEAD}
<style>body{{max-width:64em}}table{{border-collapse:collapse;width:100%}}td,th{{text-align:left;padding:.3em .6em;border-bottom:1px solid #ddd;vertical-align:top}}
.s{{font-weight:600;white-space:nowrap}}.pass{{color:#1a7f37}}.fail,.error{{color:#cf222e}}.running,.queued,.pending{{color:#9a6700}}
h2{{margin-top:1.4em;font-size:1.1em}}.none{{color:#666}}nav a{{margin-right:.5em}}</style>
<nav><a href="/ui/needs">What needs you</a> · <a href="/ui/ci">CI</a></nav><h1>What needs you</h1><p id="sub"></p><div id="body"></div><div id="out"></div>
<script>
const el = (tag, text, cls) => {{ const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; }};
const link = (href, text) => {{ const a = el('a', text); a.href = href; return a; }};
const enc = s => s.split('/').map(encodeURIComponent).join('/');
const short = r => r.replace(/^refs\/heads\//, '');
async function get(path) {{ const r = await fetch(path); if (r.status === 401) {{ location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); }} if (!r.ok) {{ let m = r.status; try {{ m = (await r.json()).error || m; }} catch (_) {{}} throw new Error(m); }} return r.json(); }}
function row(cells) {{ const tr = el('tr'); for (const c of cells) {{ const td = el('td'); if (c instanceof Node) td.append(c); else td.textContent = c ?? ''; tr.append(td); }} return tr; }}
const status = s => el('span', s || 'none', 's ' + (s || ''));
const branchLink = b => link('/ui/ci/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)), b.repo + ' ' + short(b.ref));
function section(title, rows, head) {{
  const box = el('div'); box.append(el('h2', title + (rows.length ? ' (' + rows.length + ')' : '')));
  if (!rows.length) {{ box.append(el('p', 'Nothing.', 'none')); return box; }}
  const t = el('table'); if (head) t.append(row(head)); for (const r of rows) t.append(row(r)); box.append(t); return box;
}}
async function draw() {{
  const [needs, queue] = await Promise.all([get('/api/needs'), get('/api/queue')]);
  const approve = needs.approvals.map(a => [link(a.url, 'Approve'), a.action, 'asked by ' + a.asked_by]);
  const red = needs.mains.filter(m => m.status === 'fail' || m.status === 'error')
    .map(m => [status(m.status), link('/ui/ci/' + encodeURIComponent(m.repo) + '/main', m.repo + ' main'), m.summary || '', m.run != null ? 'run ' + m.run : '']);
  const review = queue.filter(b => b.requested).map(b => [branchLink(b), b.issue || '', b.why]);
  const ready = queue.filter(b => b.waiting_on === 'merge').map(b => [branchLink(b), b.issue || '', b.merge_queue ? 'merge queue #' + b.merge_queue.place + ': ' + (b.merge_queue.why || b.merge_queue.state) : 'green']);
  const failing = queue.filter(b => b.ci === 'fail' || b.ci === 'error').map(b => [status(b.ci), branchLink(b), b.issue || '']);
  const running = queue.filter(b => b.waiting_on === 'ci').length + needs.mains.filter(m => m.status === 'running' || m.status === 'queued' || m.status === 'pending').length;
  document.getElementById('sub').textContent = 'Signed in as ' + needs.user + '. ' + running + ' CI run(s) going. Updated ' + new Date().toLocaleTimeString() + '.';
  document.getElementById('body').replaceChildren(
    section('Approve with your passkey', approve),
    section('Main is red', red),
    section('Review requested', review, ['branch', 'issue', 'state']),
    section('Ready to merge', ready, ['branch', 'issue', 'state']),
    section('CI failing', failing, ['', 'branch', 'issue']));
}}
// Live while it's looked at; a hidden tab doesn't poll, and catches up when shown again.
let timer = null;
const tick = () => {{ clearTimeout(timer); timer = null; if (document.visibilityState !== 'visible') return; draw().then(() => say('')).catch(e => say(e.message)).finally(() => {{ clearTimeout(timer); timer = setTimeout(tick, 10000); }}); }};
document.addEventListener('visibilitychange', () => {{ if (document.visibilityState === 'visible') tick(); }});
tick();
</script>"#
    )
}
