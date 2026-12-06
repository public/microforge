//! mf's pages for a signed-in person (mf-ys9): static pages that draw themselves from the same
//! JSON API a token uses, with every value set as text, never as markup.

use crate::passkeys::PAGE_HEAD;

/// `GET /ui/static/<path>` (mf-v5v): the pages' stylesheets and fonts, compiled in: ma's (Alex's
/// design system, vendored unchanged in `assets/ma`, see its VENDOR.md) and mf's own look,
/// `assets/mf.css`. Served without a token: the sign-in page needs them too, and nothing in them is
/// private.
pub fn asset(path: &str) -> Option<(&'static [u8], &'static str)> {
    const CSS: &str = "text/css; charset=utf-8";
    const FONT: &str = "font/woff2";
    Some(match path {
        "mf.css" => (include_bytes!("../assets/mf.css"), CSS),
        "ma/ma.css" => (include_bytes!("../assets/ma/ma.css"), CSS),
        "ma/styles/fonts.css" => (include_bytes!("../assets/ma/styles/fonts.css"), CSS),
        "ma/styles/tokens.css" => (include_bytes!("../assets/ma/styles/tokens.css"), CSS),
        "ma/styles/base.css" => (include_bytes!("../assets/ma/styles/base.css"), CSS),
        "ma/styles/layout.css" => (include_bytes!("../assets/ma/styles/layout.css"), CSS),
        "ma/styles/controls.css" => (include_bytes!("../assets/ma/styles/controls.css"), CSS),
        "ma/styles/parts.css" => (include_bytes!("../assets/ma/styles/parts.css"), CSS),
        "ma/styles/rooms.css" => (include_bytes!("../assets/ma/styles/rooms.css"), CSS),
        "ma/fonts/Fraunces.woff2" => (include_bytes!("../assets/ma/fonts/Fraunces.woff2"), FONT),
        "ma/fonts/Fraunces-Italic.woff2" => (include_bytes!("../assets/ma/fonts/Fraunces-Italic.woff2"), FONT),
        "ma/fonts/InstrumentSans.woff2" => (include_bytes!("../assets/ma/fonts/InstrumentSans.woff2"), FONT),
        _ => return None,
    })
}

/// `GET /ui/ci`, `/ui/ci/<repo>` and `/ui/ci/<repo>/<branch>` (mf-ys9.4): the repos; a repo's
/// branches with their CI; a branch's run, its jobs and their live logs, and a rerun.
pub fn ci_page() -> String {
    format!(
        r#"{PAGE_HEAD}
<nav id="nav"></nav><h1 id="h">CI</h1><p id="sub"></p><div id="body"></div><pre id="log" class="ma-dark" hidden></pre><div id="out"></div>
<script>
const parts = location.pathname.replace(/^\/ui\/ci\/?/, '').split('/').filter(Boolean).map(decodeURIComponent);
const repo = parts[0], branch = parts.slice(1).join('/');
// ?sha=: one commit's run, as the merge queue's candidate for this branch, not the branch's own.
const only = new URLSearchParams(location.search).get('sha') || '';
const enc = s => s.split('/').map(encodeURIComponent).join('/');
const el = (tag, text, cls) => {{ const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; }};
const link = (href, text) => {{ const a = el('a', text); a.href = href; return a; }};
async function get(path, asText) {{ const r = await fetch(path); if (r.status === 401) {{ location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); }} if (!r.ok) {{ let m = r.status; try {{ m = (await r.json()).error || m; }} catch (_) {{}} throw new Error(m); }} return asText ? r.text() : r.json(); }}
const live = s => s === 'running' || s === 'queued';
const short = r => r.replace(/^refs\/heads\//, '');
const nav = document.getElementById('nav'), body = document.getElementById('body'), sub = document.getElementById('sub'), logEl = document.getElementById('log');
const here = link('/ui/ci', 'CI'); here.setAttribute('aria-current', 'page');
nav.append(link('/ui/needs', 'What needs you'), link('/ui/queue', 'Queue'), here);
if (repo) nav.append(link('/ui/ci/' + encodeURIComponent(repo), repo));
function row(cells) {{ const tr = el('tr'); for (const c of cells) {{ const td = el('td'); if (c instanceof Node) td.append(c); else td.textContent = c ?? ''; tr.append(td); }} return tr; }}
function status(s) {{ return el('span', s || 'none', 's ' + (s || '')); }}
const head = cells => {{ const tr = row(cells); tr.className = 'head'; return tr; }};
async function repos() {{
  const rs = await get('/api/repos'); const t = el('table');
  for (const r of rs) t.append(row([link('/ui/ci/' + encodeURIComponent(r), r)]));
  body.replaceChildren(t);
}}
async function branches() {{
  document.getElementById('h').textContent = repo;
  const bs = await get('/api/repos/' + encodeURIComponent(repo) + '/ci/branches'); const t = el('table');
  t.append(head(['', 'branch', 'CI', 'started']));
  for (const b of bs) {{ const w = el('span', ago(b.started), 'when'); if (b.started) w.title = b.started; const tr = row([status(b.status), link('/ui/ci/' + encodeURIComponent(repo) + '/' + enc(short(b.ref)), short(b.ref)), b.summary, w]); tr.dataset.key = b.ref; tr.dataset.state = (b.status || '') + ' ' + (b.sha || ''); t.append(tr); }}
  body.replaceChildren(t);
  settle(body);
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
  document.getElementById('h').textContent = branch + (only ? ': merge queue candidate' : '');
  const st = await get('/api/repos/' + encodeURIComponent(repo) + '/ci?ref=' + encodeURIComponent(branch) + (only ? '&sha=' + encodeURIComponent(only) : ''));
  ci = st.ci; sha = st.sha || ''; sub.replaceChildren(el('code', (st.sha || '').slice(0, 12)), ' ', status(ci && ci.status), ' ', ci ? (ci.summary || '') + (ci.run != null ? ' (run ' + ci.run + ')' : '') : 'no CI on this commit');
  const t = el('table'); t.append(head(['', 'job', 'summary', 'took']));
  const all = row(['', 'every job', '', '']); all.className = 'job' + (job ? '' : ' on'); all.onclick = () => {{ job = null; stopStream(); run(); }}; t.append(all);
  for (const j of (ci && ci.jobs) || []) {{ const r = row([status(j.status), j.job, j.summary, el('span', took(j.duration_s), 'when')]); r.className = 'job' + (job === j.job ? ' on' : ''); r.onclick = () => {{ job = j.job; stopStream(); run(); }}; t.append(r); }}
  const again = el('button', 'Run CI again'); again.disabled = !!(ci && live(ci.status));
  again.onclick = async () => {{ try {{ const r = await fetch('/api/repos/' + encodeURIComponent(repo) + '/ci/run', {{method: 'POST', headers: {{'content-type': 'application/json', 'X-MF-Page': '1'}}, body: JSON.stringify({{ref: branch}})}}); const j = await r.json(); if (!r.ok) throw new Error(j.error || r.status); say(j.queued ? 'Queued.' : 'It is already queued or running.'); runTimer = setTimeout(run, 1500); }} catch (e) {{ say('Not queued: ' + e.message); }} }};
  // The queue starts its candidate's runs itself.
  body.replaceChildren(...(only ? [t] : [t, el('p'), again]));
  // An open stream carries on across the run's refreshes; anything else draws the log again.
  if (!es) await showLog();
  if (ci && live(ci.status)) runTimer = setTimeout(() => run().catch(e => say(e.message)), 5000);
}}
(branch ? run() : repo ? branches() : repos()).catch(e => say(e.message));
</script>"#
    )
}

/// `GET /ui/queue`: what each repo's queues hold, in order, live. The merge queue (place, branch,
/// issue, what it's testing on which main), branches whose CI is running or waiting, green branches
/// not queued, and whether CI is paused for a deploy, from `/api/queue` and `/api/ci/drain`.
/// Branches waiting on their agent are only counted.
pub fn queue_page() -> String {
    format!(
        r#"{PAGE_HEAD}
<nav><a href="/ui/needs">What needs you</a><a href="/ui/queue" aria-current="page">Queue</a><a href="/ui/ci">CI</a></nav><h1>Queue</h1><p id="sub"></p><div id="body"></div><div id="out"></div>
<script>
const el = (tag, text, cls) => {{ const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; }};
const link = (href, text) => {{ const a = el('a', text); a.href = href; return a; }};
const enc = s => s.split('/').map(encodeURIComponent).join('/');
const short = r => r.replace(/^refs\/heads\//, '');
async function get(path) {{ const r = await fetch(path); if (r.status === 401) {{ location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); }} if (!r.ok) {{ let m = r.status; try {{ m = (await r.json()).error || m; }} catch (_) {{}} throw new Error(m); }} return r.json(); }}
function row(cells, tag) {{ const tr = el('tr'); for (const c of cells) {{ const td = el(tag || 'td'); if (c instanceof Node) td.append(c); else td.textContent = c ?? ''; tr.append(td); }} return tr; }}
const status = s => el('span', s || 'waiting', 's ' + (s || 'queued'));
const branchLink = b => link('/ui/ci/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)), short(b.ref));
// A queue entry's CI is its candidate's run: linked there, and merging once it has passed.
const ciOf = b => {{
  if (!b.candidate) return status(b.ci);
  const a = link('/ui/ci/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)) + '?sha=' + b.candidate, '');
  a.append(b.ci === 'pass' ? el('span', 'merging', 's running') : status(b.ci)); a.title = 'the merge queue\'s run of ' + b.candidate.slice(0, 12); return a;
}};
// How long it's been at it: running since its run started, or waiting since it was queued.
// How long it has waited and run, never as one total (Alex, 2026-12-06), and the estimates for
// each from the repo's recent passed runs: waiting is in the queue and for room for its boxes;
// running is from its first box starting. Exact times on hover.
const timing = b => {{
  const secs = iso => (Date.now() - Date.parse(iso)) / 1000, apart = (a, z) => (Date.parse(z) - Date.parse(a)) / 1000;
  const from = b.queued_at || b.ci_started, tw = b.ci_typical_wait_s, tr = b.ci_typical_run_s;
  let said;
  if (b.ci === 'running' && b.ci_running_since) {{
    const ran = secs(b.ci_running_since);
    said = 'running ' + took(ran) + (from ? ' · waited ' + took(Math.max(0, apart(from, b.ci_running_since))) : '');
    if (tr) said += ' · ' + (tr - ran > 60 ? 'about ' + took(tr - ran) + ' left' : 'due now');
  }} else if (from) {{
    said = 'waiting ' + took(secs(from));
    const est = [b.ci === 'running' || !tw ? '' : 'usually waits about ' + took(tw), tr ? 'runs about ' + took(tr) : ''].filter(x => x);
    if (est.length) said += ' · ' + est.join(', then ');
  }} else return '';
  const w = el('span', said, 'when'); w.title = [b.queued_at && 'queued ' + b.queued_at, b.ci_started && 'run started ' + b.ci_started, b.ci_running_since && 'box running since ' + b.ci_running_since].filter(x => x).join('\n'); return w;
}};
function section(title, rows, head, keys) {{
  const box = el('div'); box.append(el('h2', title + (rows.length ? ' (' + rows.length + ')' : '')));
  if (!rows.length) {{ box.append(el('p', 'Empty.', 'none')); return box; }}
  const t = el('table'); if (head) t.append(row(head, 'th'));
  rows.forEach((r, k) => {{ const tr = row(r); if (keys && keys[k]) {{ tr.dataset.key = keys[k][0]; tr.dataset.state = keys[k][1]; }} t.append(tr); }});
  box.append(t); return box;
}}
const keyOf = b => [b.repo + ' ' + b.ref, (b.ci || '') + ' ' + (b.merge_queue ? b.merge_queue.why || '' : '')];
async function draw() {{
  const [queue, drain] = await Promise.all([get('/api/queue'), get('/api/ci/drain').catch(() => null)]);
  const live = queue.filter(b => !/^refs\/heads\/__dolt_/.test(b.ref));
  const repos = [...new Set(live.map(b => b.repo))].sort();
  const out = [];
  if (drain && (drain.draining || drain.turn != null)) {{
    const n = (drain.running || []).length;
    out.push(el('p', drain.draining ? 'CI is drained: no new runs start until mf restarts (' + n + ' still going).'
      : 'CI is paused for a deploy: runs queued before it go on (' + (drain.before_turn || 0) + ' not started), later ones wait until it is done. Waiting for ' + n + ' run(s) still going.', 'paused'));
  }}
  for (const repo of repos) {{
    const mq = live.filter(b => b.repo === repo && b.merge_queue).sort((a, b) => a.merge_queue.place - b.merge_queue.place);
    if (mq.length) out.push(section('Merge queue: ' + repo, mq.map(b => [String(b.merge_queue.place), branchLink(b), b.issue || '', ciOf(b), b.candidate && b.ci === 'pass' ? '' : timing(b), b.merge_queue.why || b.merge_queue.state]), ['#', 'branch', 'issue', 'CI', 'for', 'doing'], mq.map(keyOf)));
  }}
  if (!live.some(b => b.merge_queue)) out.push(section('Merge queue', []));
  const ci = live.filter(b => !b.merge_queue && b.waiting_on === 'ci').sort((a, b) => a.repo.localeCompare(b.repo));
  out.push(section('Waiting for CI', ci.map(b => [b.repo, branchLink(b), b.issue || '', status(b.ci), timing(b)]), ['repo', 'branch', 'issue', 'CI', 'for'], ci.map(keyOf)));
  const review = live.filter(b => b.requested);
  out.push(section('Review requested', review.map(b => [b.repo, branchLink(b), b.issue || '', b.why || '']), ['repo', 'branch', 'issue', 'state']));
  const green = live.filter(b => !b.merge_queue && b.waiting_on === 'merge');
  out.push(section('Green, not queued', green.map(b => [b.repo, branchLink(b), b.issue || '', b.why || '']), ['repo', 'branch', 'issue', 'state']));
  const agent = live.filter(b => b.waiting_on === 'agent').length;
  const queued = live.filter(b => b.merge_queue).length;
  document.getElementById('sub').textContent = queued + ' in merge queues, ' + ci.length + ' waiting for CI, ' + green.length + ' green and not queued; ' + agent + ' other branches wait on their agent.';
  document.getElementById('body').replaceChildren(...out);
  settle(document.getElementById('body'));
}}
// Live while it's looked at; a hidden tab doesn't poll, and catches up when shown again.
let timer = null;
const tick = () => {{ clearTimeout(timer); timer = null; if (document.visibilityState !== 'visible') return; draw().then(() => say('')).catch(e => say(e.message)).finally(() => {{ clearTimeout(timer); timer = setTimeout(tick, 10000); }}); }};
document.addEventListener('visibilitychange', () => {{ if (document.visibilityState === 'visible') tick(); }});
tick();
</script>"#
    )
}

/// `GET /ui/needs` (mf-ys9.2), the front door: what only the signed-in person can do, live.
/// Approvals waiting for their passkey and a red main, from `/api/needs` alone (small and quick);
/// every value set as text. Branches, reviews and failing CI belong to the agents that own them and
/// are on `/ui/queue` (Alex: a long list of failed builds that didn't need him, and slow).
pub fn needs_page() -> String {
    format!(
        r#"{PAGE_HEAD}
<nav><a href="/ui/needs" aria-current="page">What needs you</a><a href="/ui/queue">Queue</a><a href="/ui/ci">CI</a></nav><h1>What needs you</h1><p id="sub"></p><div id="body"></div><div id="out"></div>
<script>
const el = (tag, text, cls) => {{ const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; }};
const link = (href, text) => {{ const a = el('a', text); a.href = href; return a; }};
async function get(path) {{ const r = await fetch(path); if (r.status === 401) {{ location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); }} if (!r.ok) {{ let m = r.status; try {{ m = (await r.json()).error || m; }} catch (_) {{}} throw new Error(m); }} return r.json(); }}
function row(cells) {{ const tr = el('tr'); for (const c of cells) {{ const td = el('td'); if (c instanceof Node) td.append(c); else td.textContent = c ?? ''; tr.append(td); }} return tr; }}
const status = s => el('span', s || 'none', 's ' + (s || ''));
function section(title, rows, head) {{
  const box = el('div'); box.append(el('h2', title + (rows.length ? ' (' + rows.length + ')' : '')));
  if (!rows.length) {{ box.append(el('p', 'Nothing.', 'none')); return box; }}
  const t = el('table'); if (head) t.append(row(head)); for (const r of rows) t.append(row(r)); box.append(t); return box;
}}
async function draw() {{
  const needs = await get('/api/needs');
  const approve = needs.approvals.map(a => [link(a.url, 'Approve'), a.action, 'asked by ' + a.asked_by]);
  const red = needs.mains.filter(m => m.status === 'fail' || m.status === 'error')
    .map(m => [status(m.status), link('/ui/ci/' + encodeURIComponent(m.repo) + '/main', m.repo + ' main'), m.summary || '', m.run != null ? 'run ' + m.run : '']);
  const n = approve.length + red.length;
  document.getElementById('sub').textContent = 'Signed in as ' + needs.user + '. ' + (n ? n + (n === 1 ? ' thing needs you.' : ' things need you.') : 'Nothing needs you.');
  document.getElementById('body').replaceChildren(
    section('Approve with your passkey', approve),
    section('Main is red', red));
}}
// Live while it's looked at; a hidden tab doesn't poll, and catches up when shown again.
let timer = null;
const tick = () => {{ clearTimeout(timer); timer = null; if (document.visibilityState !== 'visible') return; draw().then(() => say('')).catch(e => say(e.message)).finally(() => {{ clearTimeout(timer); timer = setTimeout(tick, 10000); }}); }};
document.addEventListener('visibilitychange', () => {{ if (document.visibilityState === 'visible') tick(); }});
tick();
</script>"#
    )
}
