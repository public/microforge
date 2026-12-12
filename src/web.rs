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
// A job's waiting and running apart, never one total (mf-og6); an old note has only its duration.
const jobTiming = j => j.waited_s != null && j.ran_s != null ? 'ran ' + took(j.ran_s) + ' after waiting ' + took(j.waited_s) : took(j.duration_s);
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
  ci = st.ci; sha = st.sha || ''; sub.replaceChildren(el('code', (st.sha || '').slice(0, 12)), ' ', status(ci && ci.status), ' ', ci ? (ci.summary || '') + (ci.run != null ? ' (run ' + ci.run + ')' : '') : 'no CI on this commit', ' · ', link('/ui/review/' + encodeURIComponent(repo) + '/' + enc(branch), 'Review'));
  const t = el('table'); t.append(head(['', 'job', 'summary', 'took']));
  const all = row(['', 'every job', '', '']); all.className = 'job' + (job ? '' : ' on'); all.onclick = () => {{ job = null; stopStream(); run(); }}; t.append(all);
  for (const j of (ci && ci.jobs) || []) {{ const r = row([status(j.status), j.job, j.summary, el('span', jobTiming(j), 'when')]); r.className = 'job' + (job === j.job ? ' on' : ''); r.onclick = () => {{ job = j.job; stopStream(); run(); }}; t.append(r); }}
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

/// `GET /ui/queue`: what each repo's queues hold, in order, live. The merge queue as blocks: the
/// batch under test (its branches in order, each candidate and run, each job's state and time), a
/// failed batch's bisection, then the branches waiting for the next batch (mf-jvr); branches whose
/// CI is running or waiting, green branches not queued, and whether CI is paused for a deploy, from
/// `/api/queue` and `/api/ci/drain`: the queue as soon as its own answer arrives, the drain line
/// filled in when that slower one does.
/// Branches waiting on their agent are only counted.
pub fn queue_page() -> String {
    format!(
        r#"{PAGE_HEAD}
<nav><a href="/ui/needs">What needs you</a><a href="/ui/queue" aria-current="page">Queue</a><a href="/ui/ci">CI</a></nav><h1>Queue</h1><p id="sub"></p><div id="drain"></div><div id="body"></div><div id="out"></div>
<script>
const el = (tag, text, cls) => {{ const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; }};
const link = (href, text) => {{ const a = el('a', text); a.href = href; return a; }};
const enc = s => s.split('/').map(encodeURIComponent).join('/');
const short = r => r.replace(/^refs\/heads\//, '');
async function get(path) {{ const r = await fetch(path); if (r.status === 401) {{ location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); }} if (!r.ok) {{ let m = r.status; try {{ m = (await r.json()).error || m; }} catch (_) {{}} throw new Error(m); }} return r.json(); }}
function row(cells, tag) {{ const tr = el('tr'); for (const c of cells) {{ const td = el(tag || 'td'); if (c instanceof Node) td.append(c); else td.textContent = c ?? ''; tr.append(td); }} return tr; }}
const status = s => el('span', s || 'waiting', 's ' + (s || 'queued'));
// A branch, and its review threads still to act on, when it has any (mf-t50.6).
const branchLink = b => {{
  const a = link('/ui/ci/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)), short(b.ref));
  if (!b.threads_open) return a;
  const c = el('span', null, 'branch'); c.append(a, link('/ui/review/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)), b.threads_open + (b.threads_open === 1 ? ' open thread' : ' open threads'))); return c;
}};
// A queue entry's CI is its candidate's run: linked there, and merging once it has passed.
const ciOf = b => {{
  if (!b.candidate) return status(b.ci);
  const a = link('/ui/ci/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)) + '?sha=' + b.candidate, '');
  a.append(b.ci === 'pass' ? el('span', 'merging', 's running') : status(b.ci)); a.title = 'the merge queue\'s run of ' + b.candidate.slice(0, 12); return a;
}};
// How long it's been at it: running since its run started, or waiting since it was queued.
// How long it has waited and run, never as one total (Alex, 2026-12-06), and the estimates for
// each from the repo's recent passed runs: waiting is in the queue, room for its fetch box, the
// fetch box itself and room for its job box; running is from its job box's own start (mf-og6).
// Exact times on hover.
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
const keyOf = b => [b.repo + ' ' + b.ref, (b.ci || '') + ' ' + (b.merge_queue ? b.merge_queue.why || '' : '') + ' ' + (b.threads_open || 0)];
// Each job of a candidate's run: its own state (a running job whose box hasn't started is queued
// for room), and how long it ran or has waited, never one total (mf-og6, mf-jvr).
const jobLine = j => {{
  const secs = iso => Math.max(0, (Date.now() - Date.parse(iso)) / 1000);
  let t = '';
  if (j.state === 'running' && j.box_started) t = 'ran ' + took(secs(j.box_started));
  else if (j.state === 'queued for room' && j.started) t = 'waited ' + took(secs(j.started));
  else if (j.ran_s != null) t = 'ran ' + took(j.ran_s) + (j.waited_s != null ? ' after waiting ' + took(j.waited_s) : '');
  else if (j.duration_s != null) t = 'took ' + took(j.duration_s);
  const w = el('span', j.job + ' ' + j.state + (t ? ' ' + t : ''), 'when');
  if (j.summary) w.title = j.summary;
  return w;
}};
const jobsOf = e => {{
  const w = el('span');
  (e.jobs || []).forEach((j, k) => {{ if (k) w.append(' · '); w.append(jobLine(j)); }});
  return w;
}};
// The batch's one line (Alex, 2026-12-12: words about the batch, never commits or "candidates",
// and short for a batch of any size): what is tested, by which run, and while a failed batch is
// searched, how far the search has got.
const batchLine = bl => {{
  const n = bl.batch.length;
  const at = r => r ? bl.batch.findIndex(e => e.ref === r.ref) + 1 : 0;
  const runOf = r => {{ const e = r && bl.batch.find(x => x.ref === r.ref); return e && e.run != null ? ': run ' + e.run : ''; }};
  if (bl.bisect) {{
    const k = at(bl.testing);
    return 'The batch failed. ' + (k ? 'Retesting the first ' + k + ' of ' + n + ' to find which branch broke it' + runOf(bl.testing) + '.' : 'Finding which branch broke it.')
      + (bl.suspect ? ' Suspect so far: ' + short(bl.suspect.ref) + '.' : '');
  }}
  if (bl.suspect) return short(bl.suspect.ref) + ' broke the batch: it is dropped, and the others are retested without it.';
  return 'Testing these ' + n + ' branches together' + runOf(bl.testing) + '. If it passes, all ' + n + ' merge.';
}};
// The drain line fills in after the queue is drawn (mf-jvr): /api/queue?known=1 answers in 0.04 s,
// /api/ci/drain took 0.9-4 s while it read a note per running run, and the page waited for both.
let drawn = 0;
function drainLine(drain, id) {{
  const box = document.getElementById('drain');
  if (id !== drawn || !box) return; // a newer draw already replaced it
  const said = [];
  if (drain && (drain.draining || drain.turn != null)) {{
    const n = (drain.running || []).length;
    said.push(el('p', drain.draining ? 'CI is drained: no new runs start until mf restarts (' + n + ' still going).'
      : 'CI is paused for a deploy: runs queued before it go on (' + (drain.before_turn || 0) + ' not started), later ones wait until it is done. Waiting for ' + n + ' run(s) still going.', 'paused'));
  }}
  if (drain && drain.nodes_text) document.getElementById('sub').textContent += ' ' + drain.nodes_text + '.';
  box.replaceChildren(...said);
}}
async function draw() {{
  const queue = await get('/api/queue?known=1');
  const id = ++drawn;
  const live = queue.filter(b => !/^refs\/heads\/__dolt_/.test(b.ref));
  const repos = [...new Set(live.map(b => b.repo))].sort();
  const out = [];
  for (const repo of repos) {{
    const mq = live.filter(b => b.repo === repo && b.merge_queue).sort((a, b) => a.merge_queue.place - b.merge_queue.place);
    if (!mq.length) continue;
    const byRef = new Map(mq.map(b => [b.ref, b]));
    // The merge queue as blocks (mf-jvr): the batch under test, its candidates' runs and each
    // job's state and time, a failed batch's bisection, then what waits for the next batch.
    const block = mq.map(b => b.batch).find(x => x && x.batch);
    if (!block) {{
      out.push(section('Merge queue: ' + repo, mq.map(b => [String(b.merge_queue.place), branchLink(b), b.issue || '', ciOf(b), timing(b), b.merge_queue.why || b.merge_queue.state]), ['#', 'branch', 'issue', 'CI', 'for', 'doing'], mq.map(keyOf)));
      continue;
    }}
    const rows = block.batch.filter(e => byRef.has(e.ref)).map(e => {{
      const b = byRef.get(e.ref);
      return [String(e.place), branchLink(b), b.issue || '', ciOf(b), jobsOf(e), e.state === 'testing' || e.state === 'running' ? timing(b) : '', b.merge_queue.why || e.state];
    }});
    const box = section('Batch under test: ' + repo + ' (' + block.batch.length + ')', rows, ['#', 'branch', 'issue', 'CI', 'jobs', 'for', 'state'], block.batch.filter(e => byRef.has(e.ref)).map(e => keyOf(byRef.get(e.ref))));
    const line = el('p', batchLine(block), 'when');
    const head = box.querySelector('h2, h3');
    if (head) head.after(line); else box.prepend(line);
    // Just queued, before the first step built a candidate: only the next batch is there yet.
    if (block.batch.length) out.push(box);
    if (block.next.length) {{
      const next = block.next.filter(e => byRef.has(e.ref)).map(e => {{ const b = byRef.get(e.ref); return [String(e.place), branchLink(b), b.issue || '', b.merge_queue.why || 'waiting for the next batch']; }});
      out.push(section('Next batch: ' + repo, next, ['#', 'branch', 'issue', 'state'], block.next.filter(e => byRef.has(e.ref)).map(e => keyOf(byRef.get(e.ref)))));
    }}
  }}
  if (!live.some(b => b.merge_queue)) out.push(section('Merge queue', []));
  const ci = live.filter(b => !b.merge_queue && b.waiting_on === 'ci').sort((a, b) => a.repo.localeCompare(b.repo));
  out.push(section('Waiting for CI', ci.map(b => [b.repo, branchLink(b), b.issue || '', status(b.ci), timing(b)]), ['repo', 'branch', 'issue', 'CI', 'for'], ci.map(keyOf)));
  // A request stands for the branch until a verdict answers it (mf-a2w), oldest request first.
  const review = live.filter(b => b.waiting_on === 'review' || b.requested).sort((a, b) => (a.requested_at || '').localeCompare(b.requested_at || ''));
  out.push(section('Review requested', review.map(b => [b.repo, branchLink(b), b.issue || '', b.why || '']), ['repo', 'branch', 'issue', 'state']));
  const green = live.filter(b => !b.merge_queue && b.waiting_on === 'merge');
  out.push(section('Green, not queued', green.map(b => [b.repo, branchLink(b), b.issue || '', b.why || '']), ['repo', 'branch', 'issue', 'state']));
  const agent = live.filter(b => b.waiting_on === 'agent').length;
  // Branches mf hasn't yet worked out against main (just pushed, or main just moved): shown by the next refresh.
  const pending = live.filter(b => b.waiting_on === 'pending').length;
  const queued = live.filter(b => b.merge_queue).length;
  document.getElementById('sub').textContent = queued + ' in merge queues, ' + ci.length + ' waiting for CI, ' + green.length + ' green and not queued; ' + agent + ' other branches wait on their agent' + (pending ? '; ' + pending + ' being worked out against main.' : '.');
  document.getElementById('body').replaceChildren(...out);
  settle(document.getElementById('body'));
  // The drain line is the slow answer: asked for beside the queue, filled in when it comes.
  get('/api/ci/drain').then(d => drainLine(d, id)).catch(() => {{}});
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

/// `GET /ui/review/<repo>/<branch>` (mf-t50.6): a branch's review. Its verdict and whether review
/// is asked for; its threads, filtered by state, each with what everyone said; and its changes
/// against main with each thread at the lines it is on now. Read-only (Alex, 2026-12-09): threads
/// are opened and answered with `mf review`. From `/api/repos/<r>/review`,
/// `.../review/threads` and `.../diff`; the diff is fetched again only when the branch moves.
pub fn review_page() -> String {
    // Not format!: nothing here is filled in, so the script's braces stay as written.
    PAGE_HEAD.to_string()
        + r#"
<nav id="nav"></nav><h1 id="h"></h1><p id="sub"></p><p id="reason" class="ma-reason" hidden></p><div id="body"></div><div id="out"></div>
<script>
const parts = location.pathname.replace(/^\/ui\/review\/?/, '').split('/').filter(Boolean).map(decodeURIComponent);
const repo = parts[0] || '', branch = parts.slice(1).join('/');
const enc = s => s.split('/').map(encodeURIComponent).join('/');
const el = (tag, text, cls) => { const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; };
const link = (href, text) => { const a = el('a', text); a.href = href; return a; };
async function get(path) { const r = await fetch(path); if (r.status === 401) { location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); } if (!r.ok) { let m = r.status; try { m = (await r.json()).error || m; } catch (_) {} throw new Error(m); } return r.json(); }
const api = '/api/repos/' + encodeURIComponent(repo), q = '?ref=' + encodeURIComponent(branch);
const nav = document.getElementById('nav'), body = document.getElementById('body');
nav.append(link('/ui/needs', 'What needs you'), link('/ui/queue', 'Queue'), link('/ui/ci', 'CI'), link('/ui/ci/' + encodeURIComponent(repo), repo));
document.getElementById('h').textContent = branch;

// The page's parts, made once: the thread list with its filters, the threads on the whole branch,
// those with no place in the diff, and the diff.
const listBox = el('section'), branchBox = el('section'), elseBox = el('section'), changes = el('section', null, 'diff');
const filters = el('div', null, 'ma-filters'), table = el('table', null, 'threads');
const branchList = el('div'), elseList = el('div');
listBox.append(el('h2', 'Threads'), filters, table);
branchBox.append(el('h2', 'On the whole branch'), branchList);
elseBox.append(el('h2', 'Not on the changed lines'), elseList);
body.append(listBox, branchBox, elseBox, changes);

// What the filters show: these states, and (with outdated) every outdated thread besides.
const KINDS = ['open', 'addressed', 'resolved', 'dismissed', 'outdated'];
const shown = new Set(['open', 'addressed']);
let diff = null, show = null, threads = [], sig = '';
const outdated = t => !!(t.now && t.now.outdated);
const visible = t => shown.has(t.state) || (shown.has('outdated') && outdated(t));
const where = t => t.anchor ? (t.now && t.now.path && !t.now.outdated ? (t.now.lines ? t.now.path + ':' + span(t.now.lines) : t.now.path) : (t.anchor.lines ? t.anchor.path + ':' + span(t.anchor.lines) : t.anchor.path)) : 'whole branch';
const span = ls => ls[0] === ls[1] ? String(ls[0]) : ls[0] + '-' + ls[1];
const when = iso => { const w = el('span', ago(iso), 'when'); w.title = iso; return w; };
const state = s => el('span', s, 's ' + s);
const VERB = { open: 'opened it', reply: 'replied', addressed: 'marked it addressed', resolve: 'resolved it', dismiss: 'dismissed it', reopen: 'reopened it' };

function threadEl(t, apart) {
  const box = el('article', null, 'thread'); box.id = 't-' + t.id; box.hidden = !visible(t);
  const head = el('p', null, 'th-head'); head.append(state(t.state), el('code', t.id));
  if (apart) head.append(el('code', where(t), 'dim'));
  if (outdated(t)) head.append(el('span', 'outdated', 'dim'));
  box.append(head);
  // Away from the diff, the lines it was opened on, as they were; a thread on the whole file
  // (mf-1l2.4) has no lines to show.
  if (apart && t.anchor && t.anchor.lines) box.append(el('pre', t.anchor.snippet.split('\n').map((l, i) => String(t.anchor.lines[0] + i).padStart(5) + '  ' + l).join('\n'), 'snippet'));
  const ol = el('ol', null, 'msgs');
  for (const m of t.messages) {
    const li = el('li'), meta = el('p', null, 'meta');
    meta.append(el('span', m.by + (m.on_behalf_of ? ' for ' + m.on_behalf_of : ''), 'who'), el('span', VERB[m.kind] || m.kind, 'dim'));
    if (m.commit) meta.append(el('code', m.commit.slice(0, 12), 'dim'));
    meta.append(when(m.at)); li.append(meta);
    if (m.body) li.append(el('p', m.body, 'said'));
    ol.append(li);
  }
  box.append(ol);
  return box;
}

const fileEl = path => [...changes.querySelectorAll('.file')].find(f => f.dataset.path === path);
const rowAt = (path, n) => { const f = fileEl(path); return f ? f.querySelector('.dl[data-n="' + n + '"]') : null; };
// A thread on a whole file, or on an LFS object whose pointer has no lines on the page (mf-1l2.4),
// sits under the file's own head, with the file it is about.
const fileHead = path => { const f = fileEl(path); return f ? f.querySelector('.fhead') : null; };
// An object's size as people say it (mf-1l2.4): bytes, KB or MB.
const bytes = n => n < 1000 ? n + ' B' : n < 1000000 ? (n / 1000).toFixed(1) + ' KB' : (n / 1000000).toFixed(1) + ' MB';
// An LFS file as what it is (mf-1l2.4): an object, its old and new size and short oid, and the new
// object's own download. The pointer's lines are not the change; the object is.
function lfsEl(f) {
  const l = f.lfs, box = el('div', null, 'lfs'), line = el('p');
  const side = (o, none) => { if (!o) { line.append(none); return; } line.append(bytes(o.size) + ' ', el('code', o.oid.slice(0, 12))); };
  line.append(el('strong', 'LFS object'), ' ');
  side(l.old, 'new file'); line.append(' → '); side(l.new, 'deleted');
  // The page is signed in by its cookie, so the object's own GET is the link (mf-1l2.4).
  if (l.new) line.append(' · ', link('/git/' + encodeURIComponent(repo) + '.git/info/lfs/objects/' + l.new.oid, 'Download'));
  box.append(line);
  return box;
}
function drawDiff() {
  const files = diff.files || [], add = files.reduce((n, f) => n + (f.added || 0), 0), rem = files.reduce((n, f) => n + (f.removed || 0), 0);
  const h = el('h2', 'Changes against main'), sum = el('p', null, 'dim');
  sum.append(files.length + (files.length === 1 ? ' file, ' : ' files, '), el('code', '+' + add + ' -' + rem), ', from ', el('code', (diff.base || '').slice(0, 12)), ' to ', el('code', diff.head.slice(0, 12)));
  const out = [h, sum];
  if (diff.truncated) out.push(el('p', 'Only the first ' + diff.limit_lines + ' lines are shown; files after them are named, without their lines. git diff main...' + branch + ' has it all.', 'ma-callout'));
  if (!files.length) out.push(el('p', 'No changes against main.', 'none'));
  for (const f of files) {
    const box = el('section', null, 'file'); box.dataset.path = f.path;
    const head = el('h3', null, 'fhead'); head.append(el('code', f.old_path && f.old_path !== f.path ? f.old_path + ' → ' + f.path : f.path), el('span', f.status, 'dim'));
    if (!f.omitted && !f.binary && !f.lfs) head.append(el('code', '+' + f.added + ' -' + f.removed, 'dim'));
    box.append(head);
    if (f.omitted) box.append(el('p', 'Not shown: past the limit.', 'none'));
    else if (f.lfs) box.append(lfsEl(f));
    else if (f.binary) box.append(el('p', 'A binary file: not shown.', 'none'));
    else if (!f.hunks.length) box.append(el('p', 'No lines changed (its mode or name only).', 'none'));
    for (const hk of f.hunks || []) {
      box.append(el('div', hk.header, 'hunk'));
      for (const [k, o, n, text] of hk.lines) {
        const r = el('div', null, 'dl' + (k === '+' ? ' add' : k === '-' ? ' del' : ''));
        r.append(el('span', o == null ? '' : String(o), 'lo'));
        r.append(el('span', n == null ? '' : String(n), 'ln'));
        if (n != null) r.dataset.n = n;
        r.append(el('span', k + text, 'tx'));
        box.append(r);
      }
    }
    if (f.cut) box.append(el('p', 'Cut here: the rest of this file is past the limit.', 'none'));
    out.push(box);
  }
  changes.replaceChildren(...out);
}

function drawThreads() {
  for (const t of changes.querySelectorAll('.thread')) t.remove();
  const onBranch = [], apart = [];
  for (const t of threads) {
    if (!t.anchor) { onBranch.push(threadEl(t, false)); continue; }
    // At its lines now, when they are in the diff; else (outdated, unchanged lines, past the
    // limit) in the list away from it, with the lines it was opened on. A thread on the file
    // itself goes under the file's head.
    let row = null;
    if (!outdated(t) && t.now && t.now.path) row = t.now.lines ? rowAt(t.now.path, t.now.lines[1]) : fileHead(t.now.path);
    if (!row) { apart.push(threadEl(t, true)); continue; }
    let at = row; while (at.nextElementSibling && at.nextElementSibling.classList.contains('thread')) at = at.nextElementSibling;
    at.after(threadEl(t, false));
  }
  branchList.replaceChildren(...onBranch); elseList.replaceChildren(...apart);
  filter();
}

// The filters hide and show what is drawn; nothing is drawn again, so nothing being written is lost.
function filter() {
  const counts = Object.fromEntries(KINDS.map(k => [k, threads.filter(t => k === 'outdated' ? outdated(t) : t.state === k).length]));
  filters.replaceChildren(...KINDS.map(k => {
    const b = el('button', k[0].toUpperCase() + k.slice(1) + ' ', 'ma-filter'); b.type = 'button'; b.append(el('span', String(counts[k]), 'ma-n'));
    b.setAttribute('aria-pressed', String(shown.has(k)));
    b.onclick = () => { shown.has(k) ? shown.delete(k) : shown.add(k); filter(); };
    return b;
  }));
  const rows = threads.filter(visible);
  table.replaceChildren(...rows.map(t => {
    const tr = el('tr'), first = (t.messages[0] && t.messages[0].body || '').split('\n')[0], last = t.messages[t.messages.length - 1];
    const cells = [state(t.state), link('#t-' + t.id, t.id), el('code', where(t)), el('span', first, 'gist'), last ? when(last.at) : ''];
    for (const c of cells) { const td = el('td'); td.append(c); tr.append(td); }
    tr.dataset.key = t.id; tr.dataset.state = t.state + ' ' + t.messages.length; return tr;
  }));
  if (!rows.length) table.replaceChildren(el('caption', threads.length ? 'None shown: ' + threads.length + ' hidden by the filters.' : 'No threads yet. A line number in the changes opens one.', 'none'));
  settle(table);
  for (const t of threads) { const e = document.getElementById('t-' + t.id); if (e) e.hidden = !visible(t); }
  elseBox.hidden = ![...elseList.children].some(e => !e.hidden);
}

function drawTop() {
  const sub = document.getElementById('sub'), reason = document.getElementById('reason'), rv = show.review;
  const verdict = rv ? state(rv.verdict === 'approve' ? 'approved' : 'changes requested') : el('span', 'no verdict yet', 'dim');
  if (rv) verdict.className = 's ' + (rv.verdict === 'approve' ? 'pass' : 'fail');
  const parts = [el('code', (show.head || '').slice(0, 12)), verdict];
  if (rv) { const by = el('span', 'by ' + rv.actor + ' '); by.append(when(rv.at)); if (!show.for_head) by.append(', ' + show.commits_since + (show.commits_since === 1 ? ' commit' : ' commits') + ' before the head'); parts.push(by); }
  parts.push(el('span', show.requested ? 'review requested' : 'review not requested', show.requested ? null : 'dim'));
  parts.push(link('/ui/ci/' + encodeURIComponent(repo) + '/' + enc(branch), 'CI'));
  sub.className = 'facts'; sub.replaceChildren(...parts);
  reason.hidden = !(rv && rv.comments); reason.textContent = rv && rv.comments || '';
}

async function load() {
  const [th, sh] = await Promise.all([get(api + '/review/threads' + q), get(api + '/review' + q)]);
  show = sh; drawTop();
  if (!diff || th.head !== diff.head) {
    diff = await get(api + '/diff' + q); sig = ''; drawDiff();
  }
  const s = JSON.stringify(th.threads);
  if (s !== sig) {
    threads = th.threads; sig = s; drawThreads();
  }
  say('');
}
// Live while it's looked at; a hidden tab doesn't poll, and catches up when shown again.
let timer = null;
const tick = () => { clearTimeout(timer); timer = null; if (document.visibilityState !== 'visible') return; load().catch(e => say(e.message)).finally(() => { clearTimeout(timer); timer = setTimeout(tick, 10000); }); };
document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'visible') tick(); });
tick();
</script>"#
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_review_page_shows_an_lfs_object_with_its_sizes_and_download_not_its_pointer_lines() {
        // mf-1l2.4: the file's lines are the object, not the pointer; a thread on the whole file
        // (which has no lines on the page) sits under the file's head.
        let page = super::review_page();
        assert!(page.contains("LFS object"), "the file says what it is");
        assert!(page.contains("f.lfs") && page.contains("bytes(o.size)"), "its old and new size, as people say them");
        assert!(page.contains("o.oid.slice(0, 12)"), "short oids");
        assert!(page.contains(".git/info/lfs/objects/' + l.new.oid"), "the new object's own download");
        assert!(page.contains("else if (f.lfs) box.append(lfsEl(f))"), "an LFS file draws its object, not hunks");
        assert!(page.contains("fileHead(t.now.path)"), "a thread on the file sits at the file");
    }

    #[test]
    fn the_ci_page_shows_a_jobs_waiting_and_running_apart_never_one_total() {
        // mf-og6: the "took" column says "ran ... after waiting ..." from the job's own box start,
        // and an older note's single duration still reads.
        let page = super::ci_page();
        assert!(page.contains("j.waited_s") && page.contains("j.ran_s"), "the job table reads the split");
        assert!(page.contains("jobTiming(j)"), "the job table uses the split");
        assert!(!page.contains("el('span', took(j.duration_s), 'when')"), "the job table never shows one combined total");
        let queue = super::queue_page();
        assert!(queue.contains("ci_running_since"), "the queue's timing starts with the job box");
        // mf-30k: the sub line says which nodes CI is kept off, from the drain's own words.
        assert!(queue.contains("drain.nodes_text"), "the queue's sub line shows the avoided nodes");
    }

    #[test]
    fn the_queue_page_draws_the_batch_its_jobs_and_bisection_and_each_branchs_own_state() {
        // mf-jvr: the batch under test as one block with each candidate and its jobs, a failed
        // batch's bisection, the next batch, and per branch only its own state.
        let page = super::queue_page();
        assert!(page.contains("block.batch"), "the batch under test is one block, in order");
        assert!(page.contains("jobsOf(e)") && page.contains("j.state"), "each job's state and time");
        assert!(page.contains("batchLine(block)"), "the batch's one line: what is tested, and a failed batch's search");
        assert!(page.contains("block.next"), "the branches waiting for the next batch");
        assert!(page.contains("e.state"), "each branch's own state, not another's");
        assert!(!page.contains("'s candidate") && !page.contains("Bisecting") && !page.contains("'candidate'"), "words about the batch, not commits or candidates");
        assert!(page.contains("?sha="), "its run linked");
    }

    #[test]
    fn the_queue_page_draws_the_queue_before_the_drain_line_answers() {
        // mf-jvr: /api/queue?known=1 answers in 0.04 s, /api/ci/drain took 0.9-4 s, and the page
        // waited for both before drawing anything.
        let page = super::queue_page();
        assert!(!page.contains("Promise.all([get('/api/queue"), "the queue waits for nothing else");
        assert!(page.contains("const queue = await get('/api/queue?known=1');"), "drawn from its own answer");
        assert!(page.contains("get('/api/ci/drain').then(d => drainLine(d, id))"), "the drain line fills in when its answer comes");
        assert!(page.contains("id !== drawn"), "a late drain answer doesn't draw into a newer page");
    }
}
