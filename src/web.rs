//! mf's pages for a signed-in person (mf-ys9): static pages that draw themselves from the same
//! JSON API a token uses, with every value set as text, never as markup.

use crate::passkeys::PAGE_HEAD;

/// The nav's start (mf-gs3): a small inline wordmark, home to what needs the person.
const NAV_LOGO: &str = r#"<a class="mf-logo" href="/ui/needs" aria-label="microforge"><svg viewBox="0 0 30 16" width="30" height="16" aria-hidden="true" focusable="false"><text x="0" y="13" font-size="16" font-weight="700" fill="currentColor">mf</text></svg></a>"#;

/// `GET /ui/static/<path>` (mf-v5v): the pages' stylesheets and fonts, compiled in: ma's (Alex's
/// design system, vendored unchanged in `assets/ma`, see its VENDOR.md) and mf's own look,
/// `assets/mf.css`. Served without a token: the sign-in page needs them too, and nothing in them is
/// private.
pub fn asset(path: &str) -> Option<(&'static [u8], &'static str)> {
    const CSS: &str = "text/css; charset=utf-8";
    const FONT: &str = "font/woff2";
    const JS: &str = "text/javascript; charset=utf-8";
    Some(match path {
        "mf.css" => (include_bytes!("../assets/mf.css"), CSS),
        "highlight.js" => (include_bytes!("../assets/highlight.js"), JS),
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
<nav id="nav">{NAV_LOGO}</nav><h1 id="h">CI</h1><p id="sub"></p><div id="body"></div><p id="logbar" hidden></p><div id="log" class="ma-dark log" hidden></div><div id="out"></div>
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
const when = iso => {{ const w = el('span', ago(iso), 'when'); w.title = iso; return w; }};
const nav = document.getElementById('nav'), body = document.getElementById('body'), sub = document.getElementById('sub'), logEl = document.getElementById('log'), logBar = document.getElementById('logbar');
const here = link('/ui/ci', 'CI'); here.setAttribute('aria-current', 'page');
nav.append(link('/ui/needs', 'What needs you'), link('/ui/queue', 'Queue'), link(repo ? '/ui/branches/' + encodeURIComponent(repo) : '/ui/branches', 'Branches'), link('/ui/packages', 'Packages'), here);
if (repo) nav.append(link('/ui/ci/' + encodeURIComponent(repo), repo));
const warnCount = c => ((c && c.jobs) || []).reduce((n, j) => n + ((j.warnings || []).length), 0);
function status(s, warnings) {{ const warn = s === 'pass' && (warnings || 0) > 0; return el('span', warn ? 'pass with warnings' : (s || 'none'), 's ' + (warn ? 'warn' : (s || ''))); }}
// A job's waiting and running apart, never one total (mf-og6); an old note has only its duration.
// A running job and the run say what is left from the run's own medians (mf-lhk), as the queue page does.
const secsSince = iso => Math.max(0, (Date.now() - Date.parse(iso)) / 1000);
const leftOf = (start, typical) => {{
  if (!start || !typical || typical.run_s == null) return '';
  const left = typical.run_s - secsSince(start);
  return left > 60 ? 'about ' + took(left) + ' left' : 'due now';
}};
// A job's start attempts (mf-pg06.17), when there is something to say: more than one, or one
// whose box never started. And a job a drain holds: who paused CI and until when (mf-zo62).
const attemptsOf = j => {{
  const a = j.attempts || [], out = [];
  if (j.paused) out.push(el('div', j.paused.said, 'when mf-paused'));
  if (a.length < 2 && a.every(x => x.fetched)) return out;
  return out.concat(a.map(x => el('div', 'start ' + x.seq + ' at ' + (x.at || '').slice(11, 19) + (x.node ? ' on ' + x.node : '') + ': ' + x.said, 'when mf-attempt')));
}};
const jobTiming = (j, typical) => {{
  if (j.status === 'running' && (j.box_started || j.started)) {{
    const start = j.box_started || j.started, left = leftOf(start, typical);
    return 'running ' + took(secsSince(start)) + (left ? ' · ' + left : '');
  }}
  if (j.status === 'queued' && j.started) return 'waiting ' + took(secsSince(j.started));
  return j.waited_s != null && j.ran_s != null ? 'ran ' + took(j.ran_s) + ' after waiting ' + took(j.waited_s) : took(j.duration_s);
}};
// A failed run leads with its annotations (mf-i1t): failed test, where, why; the log is a click away.
function annotationBox(ann) {{
  const jobs = (ann && ann.jobs) || {{}}, rows = [];
  for (const [job, j] of Object.entries(jobs)) for (const a of (j.annotations || [])) rows.push([job, a]);
  if (!rows.length) return null;
  const box = el('section', null, 'mf-section'), list = el('ul', null, 'annotations');
  box.append(mfHead('Annotations', rows.length));
  for (const [job, a] of rows) {{
    const li = el('li'), head = el('p', null, 'th-head');
    head.append(el('span', a.level || 'error', 's ' + (a.level === 'error' ? 'fail' : 'waiting')), el('code', job));
    if (a.file) {{
      const place = el('a', a.file + (a.line ? ':' + a.line : ''));
      place.href = '/ui/review/' + encodeURIComponent(repo) + '/' + enc(branch) + '#' + encodeURIComponent(a.file) + (a.line ? ':L' + a.line : '');
      head.append(place);
    }}
    li.append(head);
    if (a.title) li.append(el('strong', a.title));
    if (a.message) li.append(el('p', a.message, 'said'));
    list.append(li);
  }}
  box.append(list); return box;
}}
async function repos() {{
  const rs = await get('/api/repos');
  body.replaceChildren(mfSection('Repos', rs.map(r => ({{ name: link('/ui/ci/' + encodeURIComponent(r), r) }}))));
}}
async function branches() {{
  document.getElementById('h').textContent = repo;
  const bs = await get('/api/repos/' + encodeURIComponent(repo) + '/ci/branches');
  const rows = bs.map(b => ({{
    key: [b.ref, (b.status || '') + ' ' + (b.sha || '')],
    name: link('/ui/ci/' + encodeURIComponent(repo) + '/' + enc(short(b.ref)), short(b.ref)),
    end: status(b.status, b.warning_count),
    sub: [b.summary, b.started ? when(b.started) : ''],
  }}));
  body.replaceChildren(mfSection('Branches', rows));
  settle(body);
  if (bs.some(b => live(b.status))) setTimeout(() => branches().catch(e => say(e.message)), 5000);
}}
let job = null, logTimer = null, runTimer = null, ci = null, sha = '', es = null;
const stopStream = () => {{ if (es) {{ es.close(); es = null; }} }};
// A step folds into its summary line (mf-7n5): a passed step one line with its time, opened on
// click; a failed one open, so its failure is on the first screen. The markers are the job's own.
function renderLog(text) {{
  const frag = document.createDocumentFragment(), lines = text.split('\n');
  let plain = [];
  const flush = () => {{ if (plain.length) {{ frag.append(el('div', plain.join('\n') + '\n', 'log-plain')); plain = []; }} }};
  for (let i = 0; i < lines.length; i++) {{
    const m = /^::: step (\d+): (.*)$/.exec(lines[i]);
    if (!m) {{ plain.push(lines[i]); continue; }}
    let end = -1, code = '', took = '';
    for (let j = i + 1; j < lines.length; j++) {{
      const e = /^::: step (\d+): exit (\d+) after (\d+)s$/.exec(lines[j]);
      if (e && e[1] === m[1]) {{ end = j; code = e[2]; took = e[3]; break; }}
    }}
    if (end < 0) {{ plain.push(lines[i]); continue; }}
    flush();
    const passed = code === '0', d = el('details', null, 'step ' + (passed ? 'pass' : 'fail'));
    if (!passed) d.open = true;
    d.append(el('summary', 'step ' + m[1] + ': ' + m[2] + ' · ' + (passed ? 'passed' : 'failed') + ' in ' + took + 's'));
    const body = lines.slice(i + 1, end).join('\n');
    if (body) d.append(el('pre', body, 'step-log'));
    frag.append(d); i = end;
  }}
  flush();
  logEl.replaceChildren(frag); logEl.hidden = false;
}}
// A running job's log streams in (mf-huo): one EventSource while it runs, each chunk appended;
// the whole log by polling otherwise (every job at once, a finished job, or no stream to be had).
async function showLog() {{
  clearTimeout(logTimer); stopStream(); if (!ci || ci.run == null) return;
  const sj = job ? (ci.jobs || []).find(x => x.job === job) : null;
  if (sj && live(sj.status) && window.EventSource) {{
    let text = '';
    renderLog('');
    es = new EventSource('/api/repos/' + encodeURIComponent(repo) + '/ci/log/' + ci.run + '/stream?job=' + encodeURIComponent(job) + '&sha=' + encodeURIComponent(sha));
    es.onmessage = ev => {{
      const atEnd = logEl.scrollTop + logEl.clientHeight >= logEl.scrollHeight - 20;
      text += JSON.parse(ev.data);
      if (text.length > 400000) text = '… (the start is cut: mf ci log has it all)\n' + text.slice(-400000);
      renderLog(text);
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
  renderLog(text.length > 400000 ? '… (the start is cut: mf ci log has it all)\n' + text.slice(-400000) : text);
  if (atEnd) logEl.scrollTop = logEl.scrollHeight;
  const j = job ? (ci.jobs || []).find(x => x.job === job) : null;
  if (live(j ? j.status : ci.status)) logTimer = setTimeout(pollLog, 2000);
}}
async function run() {{
  clearTimeout(runTimer);
  document.getElementById('h').textContent = branch + (only ? ': merge queue candidate' : '');
  const [st, ann] = await Promise.all([
    get('/api/repos/' + encodeURIComponent(repo) + '/ci?ref=' + encodeURIComponent(branch) + (only ? '&sha=' + encodeURIComponent(only) : '')),
    get('/api/repos/' + encodeURIComponent(repo) + '/ci/annotations?ref=' + encodeURIComponent(only || branch))
  ]);
  ci = st.ci; sha = st.sha || '';
  const parts = [st.sha ? mfId((st.sha || '').slice(0, 12), st.sha) : '', ' ', status(ci && ci.status, ci ? warnCount(ci) : 0), ' ', st.waiting ? 'queued, not started yet: ' + st.waiting.said : ci ? (ci.summary || '') + (ci.run != null ? ' (run ' + ci.run + ')' : '') : 'no CI on this commit'];
  if (ci && ci.status === 'running' && ci.started) {{
    const left = leftOf(ci.started, st.typical);
    parts.push(' · ', el('span', 'running ' + took(secsSince(ci.started)) + (left ? ' · ' + left : ''), 'when'));
  }}
  parts.push(' · ', link('/ui/review/' + encodeURIComponent(repo) + '/' + enc(branch), 'Review'), ' · ', link('/ui/packages/' + encodeURIComponent(repo), 'Packages'));
  sub.replaceChildren(...parts);
  const jobs = ((ci && ci.jobs) || []).map(j => ({{
    cls: 'mf-job', on: job === j.job, click: () => {{ job = j.job; stopStream(); run(); }},
    key: [j.job, (j.status || '') + ' ' + (j.started || j.box_started || '')],
    id: j.job, name: j.summary || j.job, end: status(j.status, (j.warnings || []).length),
    sub: [el('span', jobTiming(j, st.typical), 'when'), ...attemptsOf(j)],
  }}));
  const t = mfSection('Jobs', jobs, {{ count: jobs.length, empty: 'No jobs.' }});
  // The whole log is a link by the log, not a list row pretending to be a job (mf-lhk).
  if (ci && ci.run != null) {{
    const whole = link('#', 'whole log'); whole.onclick = e => {{ e.preventDefault(); job = null; stopStream(); run(); }};
    if (!job) whole.setAttribute('aria-current', 'page');
    logBar.hidden = false; logBar.replaceChildren(whole, el('span', job ? ' · showing ' + job : ' · every job\'s log', 'dim'));
  }} else {{ logBar.hidden = true; logBar.replaceChildren(); }}
  const again = el('button', 'Run CI again'); again.disabled = !!(ci && live(ci.status));
  again.onclick = async () => {{ try {{ const r = await fetch('/api/repos/' + encodeURIComponent(repo) + '/ci/run', {{method: 'POST', headers: {{'content-type': 'application/json', 'X-MF-Page': '1'}}, body: JSON.stringify({{ref: branch}})}}); const j = await r.json(); if (!r.ok) throw new Error(j.error || r.status); say(j.queued ? 'Queued.' : 'It is already queued or running.'); runTimer = setTimeout(run, 1500); }} catch (e) {{ say('Not queued: ' + e.message); }} }};
  // The queue starts its candidate's runs itself.
  const notes = annotationBox(ann);
  body.replaceChildren(...(only ? [notes, t] : [notes, t, el('p'), again]).filter(x => x));
  // An open stream carries on across the run's refreshes; anything else draws the log again.
  if (!es) await showLog();
  if (ci && live(ci.status)) runTimer = setTimeout(() => run().catch(e => say(e.message)), 5000);
}}
(branch ? run() : repo ? branches() : repos()).catch(e => say(e.message));
</script>"#
    )
}

/// `GET /ui/packages`, `/ui/packages/<repo>`, `/<package>` and `/<version>` (mf-2wg): the repos,
/// a repo's packages and their newest versions, one package's versions (when, by whom, which CI
/// run and commit, pinned, signed), and one version's files with their downloads. Read-only: mf
/// package upload, delete and pin stay in the CLI.
pub fn packages_page() -> String {
    PAGE_HEAD.to_string()
        + r#"<nav id="nav">"# + NAV_LOGO + r#"</nav><h1 id="h">Packages</h1><p id="sub"></p><div id="body"></div><div id="out"></div>
<script>
const parts = location.pathname.replace(/^\/ui\/packages\/?/, '').split('/').filter(Boolean).map(decodeURIComponent);
const repo = parts[0] || '', pkg = parts[1] || '', ver = parts.slice(2).join('/');
const enc = s => s.split('/').map(encodeURIComponent).join('/');
const el = (tag, text, cls) => { const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; };
const link = (href, text) => { const a = el('a', text); a.href = href; return a; };
async function get(path) { const r = await fetch(path); if (r.status === 401) { location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); } if (!r.ok) { let m = r.status; try { m = (await r.json()).error || m; } catch (_) {} throw new Error(m); } return r.json(); }
const when = iso => { const w = el('span', ago(iso), 'when'); w.title = iso; return w; };
const short = s => (s || '').slice(0, 12);
const bytes = n => n < 1000 ? n + ' B' : n < 1000000 ? (n / 1000).toFixed(1) + ' KB' : (n / 1000000).toFixed(1) + ' MB';
const who = v => (v.created_by || '?') + (v.on_behalf_of ? ' for ' + v.on_behalf_of : '');
const nav = document.getElementById('nav'), body = document.getElementById('body'), sub = document.getElementById('sub');
const here = link('/ui/packages', 'Packages'); here.setAttribute('aria-current', 'page');
nav.append(link('/ui/needs', 'What needs you'), link('/ui/queue', 'Queue'), link('/ui/branches', 'Branches'), link('/ui/ci', 'CI'), here);
if (repo) nav.append(link('/ui/packages/' + encodeURIComponent(repo), repo));
if (pkg) nav.append(link('/ui/packages/' + encodeURIComponent(repo) + '/' + encodeURIComponent(pkg), pkg));
async function drawRepos() {
  const rs = await get('/api/repos');
  body.replaceChildren(mfSection('Repos', rs.map(r => ({ name: link('/ui/packages/' + encodeURIComponent(r), r) }))));
  sub.textContent = rs.length + (rs.length === 1 ? ' repo.' : ' repos.');
}
async function drawPackages() {
  document.getElementById('h').textContent = 'Packages: ' + repo;
  const ps = await get('/api/repos/' + encodeURIComponent(repo) + '/packages');
  const rows = ps.map(p => ({
    key: [p.package, String(p.versions || 0) + ' ' + (p.pinned || 0)],
    name: link('/ui/packages/' + encodeURIComponent(repo) + '/' + encodeURIComponent(p.package), p.package),
    end: p.newest == null ? '' : link('/ui/packages/' + encodeURIComponent(repo) + '/' + encodeURIComponent(p.package) + '/' + encodeURIComponent(p.newest), p.newest),
    sub: [String(p.versions || 0) + (p.versions === 1 ? ' version' : ' versions'), 'newest', p.pinned ? p.pinned + ' pinned' : 'unpinned'],
  }));
  body.replaceChildren(mfSection('Packages: ' + repo, rows, { empty: 'No packages.' }));
  sub.textContent = ps.length + (ps.length === 1 ? ' package.' : ' packages.');
}
async function drawVersions() {
  document.getElementById('h').textContent = 'Package: ' + repo + '/' + pkg;
  const vs = await get('/api/repos/' + encodeURIComponent(repo) + '/packages/' + encodeURIComponent(pkg));
  const rows = vs.map(v => {
    const commit = v.commit ? link('/ui/ci/' + encodeURIComponent(repo) + '/main?sha=' + encodeURIComponent(v.commit), short(v.commit)) : '';
    return {
      key: [v.version, (v.pinned ? 'pinned ' : '') + (v.signed ? 'signed' : '')],
      id: v.run != null ? 'run ' + v.run : '',
      name: link('/ui/packages/' + encodeURIComponent(repo) + '/' + encodeURIComponent(pkg) + '/' + encodeURIComponent(v.version), v.version),
      end: commit ? [el('span', 'commit '), commit] : '',
      sub: [when(v.created), 'by ' + who(v), v.run != null ? 'run ' + v.run : '', commit ? 'commit' : '', v.pinned ? 'pinned' : 'unpinned', v.signed ? 'signed' : 'unsigned'],
    };
  });
  body.replaceChildren(mfSection('Versions: ' + repo + '/' + pkg, rows, { empty: 'No versions.' }));
  sub.textContent = vs.length + (vs.length === 1 ? ' version, newest first.' : ' versions, newest first.');
}
async function drawVersion() {
  document.getElementById('h').textContent = pkg + ' ' + ver;
  const v = await get('/api/repos/' + encodeURIComponent(repo) + '/packages/' + encodeURIComponent(pkg) + '/' + encodeURIComponent(ver));
  const facts = [mfCodeId(ver, ver), ' ', when(v.created), ' by ' + who(v), v.pinned ? ' · pinned' : '', v.signed ? ' · signed' : ''];
  if (v.run != null) facts.push(' · run ' + v.run);
  if (v.commit) facts.push(' · commit ', link('/ui/ci/' + encodeURIComponent(repo) + '/main?sha=' + encodeURIComponent(v.commit), short(v.commit)));
  sub.replaceChildren(...facts);
  const sigs = new Set((v.files || []).filter(f => f.name.endsWith('.sig')).map(f => f.name));
  const rows = (v.files || []).map(f => {
    const base = '/api/repos/' + encodeURIComponent(repo) + '/packages/' + encodeURIComponent(pkg) + '/' + encodeURIComponent(ver) + '/' + encodeURIComponent(f.name);
    const sig = (v.files || []).find(x => x.name === f.name + '.sig');
    const sigLink = sig ? link('/api/repos/' + encodeURIComponent(repo) + '/packages/' + encodeURIComponent(pkg) + '/' + encodeURIComponent(ver) + '/' + encodeURIComponent(sig.name), sig.name) : (sigs.has(f.name) ? '—' : 'no signature');
    return {
      key: [f.name, f.sha256],
      name: link(base, f.name),
      end: bytes(f.size),
      sub: [mfCodeId(f.sha256, f.sha256), sigLink],
    };
  });
  body.replaceChildren(mfSection('Files', rows, { empty: 'No files.' }));
}
(repo ? (pkg ? (ver ? drawVersion() : drawVersions()) : drawPackages()) : drawRepos()).catch(e => say(e.message));
</script>"#
}

/// `GET /ui/queue` and `/ui/queue/<repo>` (mf-gs3): the repos and the size of each one's merge
/// queue, then one repo's queue. The queue page is only the queue: branches waiting for CI, asked
/// for review, or with CI passed and no one queued them are on `/ui/branches/<repo>`. A repo's
/// queue is the batch under test (its branches in order, each candidate and run, each job's state
/// and time), a failed batch's bisection, then the branches waiting for the next batch; the batch
/// line is once above its table, and each row's state is short so the table fits the page.
pub fn queue_page() -> String {
    let page = PAGE_HEAD.to_string() + r#"<nav id="nav"><!--mf-logo--></nav><h1 id="h">Queue</h1><p id="sub"></p><div id="drain"></div><div id="body"></div><div id="out"></div>
<script>
const parts = location.pathname.replace(/^\/ui\/queue\/?/, '').split('/').filter(Boolean).map(decodeURIComponent);
const repo = parts[0] || '';
const el = (tag, text, cls) => { const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; };
const link = (href, text) => { const a = el('a', text); a.href = href; return a; };
const enc = s => s.split('/').map(encodeURIComponent).join('/');
const short = r => r.replace(/^refs\/heads\//, '');
async function get(path) { const r = await fetch(path); if (r.status === 401) { location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); } if (!r.ok) { let m = r.status; try { m = (await r.json()).error || m; } catch (_) {} throw new Error(m); } return r.json(); }
const status = (s, warnings) => { const warn = s === 'pass' && (warnings || 0) > 0; return el('span', warn ? 'pass with warnings' : (s || 'waiting'), 's ' + (warn ? 'warn' : (s || 'waiting'))); };
// The queue's short states, each with its shape as the page's other states have one (mf-gs3).
const stateWord = s => s === 'testing' || s === 'running' ? 'testing' : s === 'passed' || s === 'pass' ? 'passed' : s === 'failed' || s === 'fail' || s === 'error' ? 'failed' : s === 'in the batch' || s === 'rebased' ? 'in the batch' : 'waiting';
const stateClass = s => { const w = stateWord(s); return w === 'testing' ? 'running' : w === 'passed' ? 'pass' : w === 'failed' ? 'fail' : w === 'in the batch' ? 'batch' : 'waiting'; };
const state = s => el('span', stateWord(s), 's ' + stateClass(s));
// An issue links to the repo's tracker when its .mf/config.toml names issue_url (mf-gs3).
// Only an http(s) address is linked: the template is the repo's config, never a script.
const issueCell = b => { if (!b.issue) return ''; const c = b.issue_url && /^https?:\/\//i.test(b.issue_url) ? link(b.issue_url, b.issue) : el('span', b.issue); c.style.whiteSpace = 'nowrap'; return c; };
// A branch, and its review threads still to act on, when it has any (mf-t50.6).
const branchLink = b => {
  const a = link('/ui/ci/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)), short(b.ref));
  if (!b.threads_open) return a;
  const c = el('span', null, 'branch'); c.append(a, link('/ui/review/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)), b.threads_open + (b.threads_open === 1 ? ' open thread' : ' open threads'))); return c;
};
// A queue entry's CI is its candidate's run: linked there, and merging once it has passed.
const ciOf = b => {
  if (!b.candidate) return status(b.ci, b.warning_count);
  const a = link('/ui/ci/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)) + '?sha=' + b.candidate, '');
  a.append(b.ci === 'pass' && b.warning_count > 0 ? el('span', 'pass with warnings', 's warn') : b.ci === 'pass' ? el('span', 'merging', 's running') : status(b.ci)); a.title = 'the merge queue\'s run of ' + b.candidate.slice(0, 12); return a;
};
const keyOf = b => [b.repo + ' ' + b.ref, (b.ci || '') + ' ' + (b.merge_queue ? b.merge_queue.why || '' : '') + ' ' + (b.threads_open || 0)];
// Each job of a candidate's run: its own state (a running job whose box hasn't started is queued
// for room), and how long it ran or has waited, never one total (mf-og6, mf-jvr).
const jobLine = j => {
  const secs = iso => Math.max(0, (Date.now() - Date.parse(iso)) / 1000);
  let t = '';
  if (j.state === 'running' && j.box_started) t = 'ran ' + took(secs(j.box_started));
  else if (j.state === 'queued for room' && j.started) t = 'waited ' + took(secs(j.started));
  else if (j.ran_s != null) t = 'ran ' + took(j.ran_s) + (j.waited_s != null ? ' after waiting ' + took(j.waited_s) : '');
  else if (j.duration_s != null) t = 'took ' + took(j.duration_s);
  const w = el('span', j.job + ' ' + j.state + (t ? ' ' + t : ''), 'when');
  if (j.summary) w.title = j.summary;
  return w;
};
const jobsOf = e => {
  const w = el('span');
  (e.jobs || []).forEach((j, k) => { if (k) w.append(' · '); w.append(jobLine(j)); });
  return w;
};
// The batch's one line (Alex, 2026-12-12: words about the batch, never commits or "candidates",
// and short for a batch of any size): what is tested, by which run, and while a failed batch is
// searched, how far the search has got. It is above the batch's table, never in a row.
const batchLine = bl => {
  const n = bl.batch.length;
  const size = bl.batch_size || n;
  const at = r => r ? bl.batch.findIndex(e => e.ref === r.ref) + 1 : 0;
  const runOf = r => { const e = r && bl.batch.find(x => x.ref === r.ref); return e && e.run != null ? ': run ' + e.run : ''; };
  if (bl.bisect) {
    // The search so far, by the table's place numbers (Alex, 2026-12-12: "why retest just A and not
    // ABCD?" read "the first 1 of 8" as the first step): each failed stretch, then what is tested now.
    const span = e => e.place === bl.batch[0].place ? '#' + e.place + ' alone' : '#' + bl.batch[0].place + '-#' + e.place;
    const failed = bl.batch.filter(e => /^(failed|fail|error)$/.test(e.state || '')).sort((a, b) => b.place - a.place);
    const now = bl.testing && bl.batch.find(e => e.ref === bl.testing.ref);
    return 'The batch of ' + size + ' failed. ' + (failed.length ? failed.map(e => span(e) + ' failed').join(', ') + '; ' : '')
      + (now ? 'now testing ' + span(now) + runOf(bl.testing) + ', to find which branch broke it.' : 'finding which branch broke it.');
  }
  if (bl.suspect) return short(bl.suspect.ref) + ' broke the batch: it is dropped, and the others are retested without it.';
  const due = bl.batch.map(e => e.why || '').find(w => w.includes('waiting up to'));
  if (due) return 'Batch of ' + size + ': ' + due.slice(due.indexOf(': ') + 2);
  // The runs in flight, not one "batch of N" (Alex, 2026-12-13: two overlapping runs read as one): each
  // with the places it tests and, below the top, that its pass merges them if it comes first.
  const first = bl.batch.length ? bl.batch[0].place : 1;
  const upTo = e => e.place === first ? '#' + e.place + ' alone' : '#' + first + '-#' + e.place;
  const going = bl.batch.filter(e => e.run != null && !/^(passed|pass|failed|fail|error)$/.test(e.state || '')).sort((a, b) => b.place - a.place);
  const cap = ' At most ' + size + ' branches per run.';
  if (going.length) return going.map((e, k) => 'run ' + e.run + ' tests ' + upTo(e) + (k ? ', merges ' + (e.place === first ? 'it' : 'them') + ' if it passes first' : '')).join('; ').replace(/^r/, 'R') + '.' + cap;
  return n === 1 ? 'The next run tests #' + first + ' alone; if it passes it merges.' + cap : 'The next run tests ' + upTo(bl.batch[n - 1]) + ' together; if it passes they merge.' + cap;
};
// The drain line fills in after the queue is drawn (mf-jvr): the merge queue view answers in 0.04 s,
// /api/ci/drain took 0.9-4 s while it read a note per running run, and the page waited for both.
let drawn = 0;
function drainLine(drain, id) {
  const box = document.getElementById('drain');
  if (id !== drawn || !box) return; // a newer draw already replaced it
  const said = [];
  if (drain && (drain.draining || drain.turn != null)) {
    const n = (drain.running || []).length;
    const saidP = el('p', drain.draining ? 'CI is drained: no new runs start until mf restarts (' + n + ' still going).'
      : 'CI is paused for a deploy: runs queued before it go on (' + (drain.before_turn || 0) + ' not started), later ones wait until it is done. Waiting for ' + n + ' run(s) still going.', 'ma-callout');
    saidP.dataset.tone = 'live'; said.push(saidP);
  }
  if (drain && drain.nodes_text) document.getElementById('sub').textContent += ' ' + drain.nodes_text + '.';
  // A warm base over 4 GiB (mf-sa6t): the prune's own report, as the jobs' logs carry it.
  if (drain && drain.warm_sizes) said.push(el('p', 'Warm bases after the last main builds: ' + drain.warm_sizes + '.', 'ma-callout'));
  if (drain && drain.warm_text) { const w = el('p', 'Warning: ' + drain.warm_text + '.', 'ma-callout'); w.dataset.tone = 'warn'; said.push(w); }
  // The line of jobs waiting for a box, in the order they start (mf-8o9.1): class, how long, what it needs and why it waits.
  const line = (drain && drain.waiting) || [];
  if (line.length) {
    // One job a line (mf-8h24): who and how long, then what it needs and why wicket said no, in
    // mf's words (wicket's own text, which the API also gives, isn't shown here).
    const p = el('div', null, 'ma-callout');
    p.append(el('p', 'Waiting for a box, in order:'));
    const ol = el('ol');
    for (const j of line.slice(0, 8)) {
      const li = el('li', (j.job ? j.repo + ' ' + j.run + ' ' + j.job + ' ' : '') + '(' + j.class + '), waiting ' + Math.floor(j.waited_s / 60) + ' min');
      li.append(document.createElement('br'), (j.needs || j.size) + (j.reserve && j.reserve.text ? ', ' + j.reserve.text : '') + (j.refused ? '; ' + j.refused : ''));
      ol.append(li);
    }
    p.append(ol);
    if (line.length > 8) p.append(el('p', 'and ' + (line.length - 8) + ' more.'));
    p.dataset.tone = 'live'; said.push(p);
  }
  box.replaceChildren(...said);
}
const nav = document.getElementById('nav');
const here = link('/ui/queue', 'Queue'); here.setAttribute('aria-current', 'page');
nav.append(link('/ui/needs', 'What needs you'), here, link(repo ? '/ui/branches/' + encodeURIComponent(repo) : '/ui/branches', 'Branches'), link('/ui/ci', 'CI'), link('/ui/packages', 'Packages'));
if (repo) nav.append(link('/ui/queue/' + encodeURIComponent(repo), repo));
async function drawRepos() {
  const [repos, queues] = await Promise.all([get('/api/repos'), get('/api/merge-queue')]);
  const byRepo = new Map(queues.map(q => [q.repo, q]));
  const rows = repos.map(r => {
    const n = ((byRepo.get(r)?.places) || []).filter(p => !/^refs\/heads\/__dolt_/.test(p.ref)).length;
    return { name: link('/ui/queue/' + encodeURIComponent(r), r), end: n + (n === 1 ? ' branch' : ' branches') };
  });
  document.getElementById('sub').textContent = repos.length + (repos.length === 1 ? ' repo.' : ' repos.');
  document.getElementById('body').replaceChildren(mfSection('Repos', rows));
}
async function drawQueue() {
  document.getElementById('h').textContent = 'Queue: ' + repo;
  const q = await get('/api/repos/' + encodeURIComponent(repo) + '/merge-queue');
  const id = ++drawn;
  const live = ((q.places) || []).filter(p => !/^refs\/heads\/__dolt_/.test(p.ref)).sort((a, b) => a.merge_queue.place - b.merge_queue.place);
  const out = [];
  // The merge queue as blocks (mf-jvr): the batch under test, its candidates' runs and each
  // job's state and time, a failed batch's bisection, then what waits for the next batch.
  const block = q.batch && q.batch.batch ? q.batch : null;
  if (!live.length) {
    out.push(mfSection('Merge queue: ' + repo, []));
  } else if (!block) {
    out.push(mfSection('Merge queue: ' + repo, live.map(b => ({
      key: keyOf(b), id: '#' + b.merge_queue.place, name: branchLink(b),
      end: state(b.merge_queue.state), sub: [issueCell(b), ciOf(b)],
    }))));
  } else {
    const byRef = new Map(live.map(b => [b.ref, b]));
    // Which branches the run going now includes (Alex, 2026-12-12: the state column didn't make
    // clear what was actually being run): one run at a time tests the batch's first k branches, so
    // each row says whether it is in that run, cleared by an earlier passing one, or not in it.
    const first = block.batch.length ? block.batch[0].place : 1;
    const span = e => e.place === first ? '#' + e.place + ' alone' : '#' + first + '-#' + e.place;
    const nowAt = block.testing ? block.batch.findIndex(e => e.ref === block.testing.ref) : -1;
    const now = nowAt >= 0 ? block.batch[nowAt] : null;
    const cleared = block.batch.reduce((k, e, i) => /^(passed|pass)$/.test(e.state || '') ? i : k, -1);
    const inRun = i => now && i <= nowAt;
    const rowState = (e, i) => {
      if (inRun(i)) return el('span', now.run != null ? 'in run ' + now.run + ', running now' : 'in the next run, waiting for a CI slot', 's running');
      if (i <= cleared) return el('span', 'cleared: passed in run ' + block.batch[cleared].run, 's pass');
      return el('span', 'not in the current run', 's waiting');
    };
    const rows = block.batch.filter(e => byRef.has(e.ref)).map((e, i) => {
      const b = byRef.get(e.ref);
      return { key: keyOf(b), id: '#' + e.place, name: branchLink(b), sub: [issueCell(b)], end: rowState(e, i) };
    });
    const box = mfSection('Batch under test: ' + repo, rows);
    // The batch's runs, newest first: what each tested and how it ended; the one going now with its jobs.
    const runs = block.batch.filter(e => e.run != null).sort((a, b) => b.run - a.run).map(e => ({
      id: link('/ui/ci/' + encodeURIComponent(repo) + '/' + enc(short(e.ref)) + (e.candidate ? '?sha=' + e.candidate : ''), 'run ' + e.run),
      name: el('span', span(e)), end: state(e.state), sub: [now && e.ref === now.ref ? jobsOf(e) : ''],
    }));
    if (runs.length) box.append(mfSection('Runs of this batch', runs, { level: 'h3' }));
    const line = el('p', batchLine(block), 'ma-meta-line');
    box.querySelector('.ma-section-head').after(line);
    // Just queued, before the first step built a candidate: only the next batch is there yet.
    if (block.batch.length) out.push(box);
    if (block.next.length) {
      const next = block.next.filter(e => byRef.has(e.ref)).map(e => {
        const b = byRef.get(e.ref);
        return { key: keyOf(b), id: '#' + e.place, name: branchLink(b), sub: [issueCell(b)], end: state('waiting') };
      });
      out.push(mfSection('Waiting for the next batch: ' + repo, next));
    }
  }
  // An owner's pause (mf-zy1d): said first, with who and why.
  const paused = q.paused ? ' Paused by ' + q.paused.by + ': ' + q.paused.why : '';
  document.getElementById('sub').textContent = live.length + (live.length === 1 ? ' branch in the merge queue.' : ' branches in the merge queue.') + paused;
  document.getElementById('body').replaceChildren(...out);
  settle(document.getElementById('body'));
  // The drain line is the slow answer: asked for beside the queue, filled in when it comes.
  get('/api/ci/drain').then(d => drainLine(d, id)).catch(() => {});
}
// Live while it's looked at; a hidden tab doesn't poll, and catches up when shown again.
let timer = null;
const draw = () => repo ? drawQueue() : drawRepos();
const tick = () => { clearTimeout(timer); timer = null; if (document.visibilityState !== 'visible') return; draw().then(() => say('')).catch(e => say(e.message)).finally(() => { clearTimeout(timer); timer = setTimeout(tick, 10000); }); };
document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'visible') tick(); });
tick();
</script>"#;
    page.replace("<!--mf-logo-->", NAV_LOGO)
}

/// `GET /ui/branches` and `/ui/branches/<repo>` (mf-gs3): the branches not in a merge queue. A
/// branch waiting for CI, one whose review was asked for, and one whose CI passed that nobody has
/// queued (their agent runs `mf merge --queue <branch>`, or deletes them). Each state has its shape.
pub fn branches_page() -> String {
    let page = PAGE_HEAD.to_string() + r#"<nav id="nav"><!--mf-logo--></nav><h1 id="h">Branches</h1><p id="sub"></p><div id="body"></div><div id="out"></div>
<script>
const parts = location.pathname.replace(/^\/ui\/branches\/?/, '').split('/').filter(Boolean).map(decodeURIComponent);
const repo = parts[0] || '';
const el = (tag, text, cls) => { const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; };
const link = (href, text) => { const a = el('a', text); a.href = href; return a; };
const enc = s => s.split('/').map(encodeURIComponent).join('/');
const short = r => r.replace(/^refs\/heads\//, '');
async function get(path) { const r = await fetch(path); if (r.status === 401) { location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); } if (!r.ok) { let m = r.status; try { m = (await r.json()).error || m; } catch (_) {} throw new Error(m); } return r.json(); }
const status = (s, warnings) => { const warn = s === 'pass' && (warnings || 0) > 0; return el('span', warn ? 'pass with warnings' : (s || 'waiting'), 's ' + (warn ? 'warn' : (s || 'waiting'))); };
const issueCell = b => b.issue ? (b.issue_url ? link(b.issue_url, b.issue) : b.issue) : '';
const branchLink = b => {
  const a = link('/ui/ci/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)), short(b.ref));
  if (!b.threads_open) return a;
  const c = el('span', null, 'branch'); c.append(a, link('/ui/review/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)), b.threads_open + (b.threads_open === 1 ? ' open thread' : ' open threads'))); return c;
};
// How long a branch has waited for CI, and how long its runs usually take (mf-og6).
const timing = b => {
  const secs = iso => (Date.now() - Date.parse(iso)) / 1000, apart = (a, z) => (Date.parse(z) - Date.parse(a)) / 1000;
  const from = b.queued_at || b.ci_started, tw = b.ci_typical_wait_s, tr = b.ci_typical_run_s;
  let said;
  if (b.ci === 'running' && b.ci_running_since) {
    const ran = secs(b.ci_running_since);
    said = 'running ' + took(ran) + (from ? ' · waited ' + took(Math.max(0, apart(from, b.ci_running_since))) : '');
    if (tr) said += ' · ' + (tr - ran > 60 ? 'about ' + took(tr - ran) + ' left' : 'due now');
  } else if (from) {
    said = 'waiting ' + took(secs(from));
    const est = [b.ci === 'running' || !tw ? '' : 'usually waits about ' + took(tw), tr ? 'runs about ' + took(tr) : ''].filter(x => x);
    if (est.length) said += ' · ' + est.join(', then ');
  } else return '';
  const w = el('span', said, 'when'); w.title = [b.queued_at && 'queued ' + b.queued_at, b.ci_started && 'run started ' + b.ci_started, b.ci_running_since && 'box running since ' + b.ci_running_since].filter(x => x).join('\n'); return w;
};
const nav = document.getElementById('nav');
const here = link('/ui/branches', 'Branches'); here.setAttribute('aria-current', 'page');
nav.append(link('/ui/needs', 'What needs you'), link('/ui/queue', 'Queue'), here, link('/ui/ci', 'CI'), link('/ui/packages', 'Packages'));
if (repo) nav.append(link('/ui/branches/' + encodeURIComponent(repo), repo));
async function drawRepos() {
  const repos = await get('/api/repos');
  document.getElementById('sub').textContent = repos.length + (repos.length === 1 ? ' repo.' : ' repos.');
  document.getElementById('body').replaceChildren(mfSection('Repos', repos.map(r => ({ name: link('/ui/branches/' + encodeURIComponent(r), r) }))));
}
async function drawBranches() {
  document.getElementById('h').textContent = 'Branches: ' + repo;
  const queue = await get('/api/queue?repo=' + encodeURIComponent(repo) + '&all=1');
  const live = queue.filter(b => !/^refs\/heads\/__dolt_/.test(b.ref) && !b.merge_queue);
  const ci = live.filter(b => b.waiting_on === 'ci').sort((a, b) => a.repo.localeCompare(b.repo));
  // A request stands for the branch until a verdict answers it (mf-a2w), oldest request first.
  const review = live.filter(b => b.waiting_on === 'review' || b.requested).sort((a, b) => (a.requested_at || '').localeCompare(b.requested_at || ''));
  const green = live.filter(b => b.waiting_on === 'merge');
  const agent = live.filter(b => b.waiting_on === 'agent').length;
  const pending = live.filter(b => b.waiting_on === 'pending').length;
  const out = [];
  // The server's reason says "queues when green" or "needs a passkey" when that is what waits.
  const whyCell = b => b.why ? el('span', b.why, 'when') : '';
  const greenEnd = b => {
    const span = el('span', 'ready to merge', 's pass');
    if (b.why === 'needs a passkey') span.textContent = 'needs a passkey';
    return span;
  };
  out.push(mfSection('Waiting for CI', ci.map(b => ({
    key: [b.repo + ' ' + b.ref, (b.ci || '') + ' ' + (b.threads_open || 0)],
    name: branchLink(b), end: status(b.ci, b.warning_count), sub: [issueCell(b), whyCell(b), timing(b)],
  }))));
  out.push(mfSection('Review requested', review.map(b => ({
    key: [b.repo + ' ' + b.ref, (b.why || '') + ' ' + (b.threads_open || 0)],
    name: branchLink(b), end: el('span', b.why || 'review requested', 's open'), sub: [issueCell(b)],
  }))));
  const greenBox = mfSection('CI passed, not queued', green.map(b => ({
    key: [b.repo + ' ' + b.ref, 'ready to merge ' + (b.threads_open || 0)],
    name: branchLink(b), end: greenEnd(b), sub: [issueCell(b), whyCell(b)],
  })));
  const note = el('p', 'Branches whose CI passed that nobody has queued. Their agent runs mf merge --queue <branch>, or deletes them.', 'dim');
  greenBox.querySelector('.ma-section-head').after(note);
  out.push(greenBox);
  document.getElementById('sub').textContent = live.length + (live.length === 1 ? ' branch' : ' branches') + ' not in a merge queue: ' + ci.length + ' waiting for CI, ' + review.length + ' with review requested, ' + green.length + ' with CI passed; ' + agent + ' other branches wait on their agent' + (pending ? '; ' + pending + ' being worked out against main.' : '.');
  document.getElementById('body').replaceChildren(...out);
  settle(document.getElementById('body'));
}
// Live while it's looked at; a hidden tab doesn't poll, and catches up when shown again.
let timer = null;
const draw = () => repo ? drawBranches() : drawRepos();
const tick = () => { clearTimeout(timer); timer = null; if (document.visibilityState !== 'visible') return; draw().then(() => say('')).catch(e => say(e.message)).finally(() => { clearTimeout(timer); timer = setTimeout(tick, 10000); }); };
document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'visible') tick(); });
tick();
</script>"#;
    page.replace("<!--mf-logo-->", NAV_LOGO)
}

/// `GET /ui/needs` (mf-ys9.2), the front door: what only the signed-in person can do, live.
/// Approvals waiting for their passkey and a red main, from `/api/needs` alone (small and quick);
/// every value set as text. Branches, reviews and failing CI belong to the agents that own them and
/// are on `/ui/queue` (Alex: a long list of failed builds that didn't need him, and slow).
pub fn needs_page() -> String {
    PAGE_HEAD.to_string()
        + r#"<nav id="nav">"# + NAV_LOGO + r#"<a href="/ui/needs" aria-current="page">What needs you</a><a href="/ui/queue">Queue</a><a href="/ui/branches">Branches</a><a href="/ui/ci">CI</a><a href="/ui/packages">Packages</a></nav><h1>What needs you</h1><p id="sub"></p><div id="body"></div><div id="out"></div>
<script>
const el = (tag, text, cls) => { const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; };
const link = (href, text) => { const a = el('a', text); a.href = href; return a; };
async function get(path) { const r = await fetch(path); if (r.status === 401) { location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); } if (!r.ok) { let m = r.status; try { m = (await r.json()).error || m; } catch (_) {} throw new Error(m); } return r.json(); }
const status = (s, warnings) => { const warn = s === 'pass' && (warnings || 0) > 0; return el('span', warn ? 'pass with warnings' : (s || 'none'), 's ' + (warn ? 'warn' : (s || ''))); };
async function draw() {
  const needs = await get('/api/needs');
  const approve = needs.approvals.map(a => {
    const go = link(a.url, 'Approve'); go.className = 'ma-btn';
    return { name: a.action, sub: ['asked by ' + a.asked_by], actions: [go] };
  });
  const red = needs.mains.filter(m => m.status === 'fail' || m.status === 'error').map(m => ({
    name: link('/ui/ci/' + encodeURIComponent(m.repo) + '/main', m.repo + ' main'),
    end: status(m.status, m.warning_count),
    sub: [m.summary || '', m.run != null ? 'run ' + m.run : ''],
  }));
  const n = approve.length + red.length;
  document.getElementById('sub').textContent = 'Signed in as ' + needs.user + '. ' + (n ? n + (n === 1 ? ' thing needs you.' : ' things need you.') : 'Nothing needs you.');
  document.getElementById('body').replaceChildren(
    mfSection('Approve with your passkey', approve, { empty: 'Nothing.' }),
    mfSection('Main is red', red, { empty: 'Nothing.' }));
}
// Live while it's looked at; a hidden tab doesn't poll, and catches up when shown again.
let timer = null;
const tick = () => { clearTimeout(timer); timer = null; if (document.visibilityState !== 'visible') return; draw().then(() => say('')).catch(e => say(e.message)).finally(() => { clearTimeout(timer); timer = setTimeout(tick, 10000); }); };
document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'visible') tick(); });
tick();
</script>"#
}

/// `GET /ui/review/<repo>/<branch>` (mf-t50.6): a branch's review. Its verdict and whether review
/// is asked for; its threads, filtered by state, each with what everyone said; and its changes
/// against main with each thread at the lines it is on now. A signed-in owner opens a thread from
/// a line (mf-mn8); answering and verdicts stay with `mf review`. From `/api/repos/<r>/review`,
/// `.../review/threads` and `.../diff`; the diff is fetched again only when the branch moves.
pub fn review_page() -> String {
    // Not format!: nothing here is filled in, so the script's braces stay as written.
    PAGE_HEAD.to_string()
        + r#"<nav id="nav">"# + NAV_LOGO + r#"</nav><h1 id="h"></h1><p id="sub"></p><p id="reason" class="ma-quote" hidden></p><div id="body"></div><div id="out"></div>
<script src="/ui/static/highlight.js"></script>
<script>
const parts = location.pathname.replace(/^\/ui\/review\/?/, '').split('/').filter(Boolean).map(decodeURIComponent);
const repo = parts[0] || '', branch = parts.slice(1).join('/');
const enc = s => s.split('/').map(encodeURIComponent).join('/');
const el = (tag, text, cls) => { const e = document.createElement(tag); if (text != null) e.textContent = text; if (cls) e.className = cls; return e; };
const link = (href, text) => { const a = el('a', text); a.href = href; return a; };
async function get(path) { const r = await fetch(path); if (r.status === 401) { location.href = '/ui/signin?next=' + encodeURIComponent(location.pathname); throw new Error('signed out'); } if (!r.ok) { let m = r.status; try { m = (await r.json()).error || m; } catch (_) {} throw new Error(m); } return r.json(); }
// The page's own acts (mf-mn8): a signed-in owner opens a review thread here. The header is one a
// cross-site form cannot send, and the session cookie is SameSite=Strict besides.
async function post(path, body) { const r = await fetch(path, { method: 'POST', headers: { 'content-type': 'application/json', 'X-MF-Page': '1' }, body: JSON.stringify(body) }); let v = null; try { v = await r.json(); } catch (_) {} if (!r.ok) throw new Error((v && v.error) || r.status); return v; }
const api = '/api/repos/' + encodeURIComponent(repo), q = '?ref=' + encodeURIComponent(branch);
document.body.classList.add('review');
const nav = document.getElementById('nav'), body = document.getElementById('body');
nav.append(link('/ui/needs', 'What needs you'), link('/ui/queue', 'Queue'), link('/ui/branches/' + encodeURIComponent(repo), 'Branches'), link('/ui/ci', 'CI'), link('/ui/packages', 'Packages'), link('/ui/ci/' + encodeURIComponent(repo), repo));
document.getElementById('h').textContent = branch;

// The page's parts, made once: the thread list with its filters, the threads on the whole branch,
// those with no place in the diff, and the diff.
const listBox = el('section', null, 'mf-section'), branchBox = el('section', null, 'mf-section'), elseBox = el('section', null, 'mf-section'), changes = el('section', null, 'diff mf-section');
const filters = el('div', null, 'ma-filters'), threadList = el('div', null, 'threads'), threadCount = el('span', null, 'ma-n');
const threadHead = mfHead('Threads', null); threadHead.append(threadCount);
const branchList = el('div'), elseList = el('div');
listBox.append(threadHead, filters, threadList);
branchBox.append(mfHead('On the whole branch', null), branchList);
elseBox.append(mfHead('Not on the changed lines', null), elseList);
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
  const head = el('p', null, 'th-head'); head.append(state(t.state), el('code', t.id, 'ma-id'));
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
    if (m.commit) meta.append(mfCodeId(m.commit.slice(0, 12), m.commit));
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
// Syntax by file type, in the vendored highlighter (mf-mn8): tokens are spans of text, never HTML.
const langOf = path => window.mfLanguage ? window.mfLanguage(path) : '';
function highlighted(text, path) {
  const box = el('span', null, 'tx');
  const parts = window.mfHighlightLine ? window.mfHighlightLine(text, langOf(path)) : [[text, '']];
  for (const [t, c] of parts) { if (c) box.append(el('span', t, c)); else box.append(t); }
  return box;
}
const lineId = (path, n) => path + ':L' + n;
const oldLineId = (path, n) => path + ':old:L' + n;
// A thread is opened right where the line is (mf-mn8): one form, under that line.
function openComment(path, n, row) {
  const old = changes.querySelector('.comment-form'); if (old) old.remove();
  const form = el('form', null, 'ma-form comment-form');
  const label = el('label', 'Comment on ' + path + ':' + n); label.htmlFor = 'comment-body';
  const text = el('textarea'); text.id = 'comment-body'; text.required = true; text.placeholder = 'Comment on ' + path + ':' + n;
  const actions = el('div', null, 'ma-form-actions'), said = el('span', null, 'dim');
  const send = el('button', 'Comment'); send.type = 'submit';
  const cancel = el('button', 'Cancel', 'ma-quiet'); cancel.type = 'button';
  said.textContent = 'A comment opens a thread on this line; it does not change the code.';
  actions.append(send, cancel, said);
  form.append(label, text, actions);
  cancel.onclick = () => form.remove();
  form.onsubmit = async e => {
    e.preventDefault(); send.disabled = true;
    try { const r = await post(api + '/review/threads' + q, { act: 'open', path, from: n, to: n, body: text.value }); said.textContent = 'Posted ' + (r && r.thread ? r.thread.id : 'the thread') + '.'; await load(); }
    catch (err) { said.textContent = 'Not posted: ' + err.message; send.disabled = false; }
  };
  row.after(form); text.focus();
}
// #path and #path:L12 in the URL scroll to the file or line (mf-mn8).
function jumpToHash() {
  const hash = location.hash.slice(1);
  if (!hash) return '';
  let id = hash;
  try { id = decodeURIComponent(hash); } catch (_) {}
  const at = document.getElementById(id);
  if (at) at.scrollIntoView({ block: 'center' });
  return id;
}
function drawDiff() {
  const files = diff.files || [], add = files.reduce((n, f) => n + (f.added || 0), 0), rem = files.reduce((n, f) => n + (f.removed || 0), 0);
  const h = el('h2', 'Changes against main'), sum = el('p', null, 'dim');
  const commit = (sha, label) => {
    const a = link('/ui/ci/' + encodeURIComponent(repo) + '/' + enc(branch) + '?sha=' + encodeURIComponent(sha), '');
    a.append(mfCodeId((sha || '').slice(0, 12), sha || ''));
    a.title = label + ' commit ' + sha + ', with its CI run'; return a;
  };
  sum.append(files.length + (files.length === 1 ? ' file, ' : ' files, '), el('code', '+' + add + ' -' + rem), ', base ', commit(diff.base, 'base'), ' → head ', commit(diff.head, 'head'));
  const out = [h, sum];
  if (diff.truncated) out.push(el('p', 'Only the first ' + diff.limit_lines + ' lines are shown; files after them are named, without their lines. git diff main...' + branch + ' has it all.', 'ma-callout'));
  if (!files.length) out.push(el('p', 'No changes against main.', 'none'));
  for (const f of files) {
    const box = el('section', null, 'file'); box.dataset.path = f.path;
    const head = el('h3', null, 'fhead'); head.id = f.path;
    const path = el('a', null, 'fpath'); path.href = '#' + f.path; path.append(el('code', f.old_path && f.old_path !== f.path ? f.old_path + ' → ' + f.path : f.path));
    head.append(path, el('span', f.status, 'dim'));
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
        const num = n != null ? n : o;
        r.id = n != null ? lineId(f.path, n) : (o != null ? oldLineId(f.path, o) : '');
        const lo = o == null ? el('span', '', 'lo') : link('#' + (n != null ? lineId(f.path, n) : oldLineId(f.path, o)), String(o)); lo.className = 'lo';
        const ln = n == null ? el('span', '', 'ln') : link('#' + lineId(f.path, n), String(n)); ln.className = 'ln';
        r.append(lo, ln);
        if (n != null) r.dataset.n = n;
        r.append(highlighted(k + text, f.path));
        if (num != null) {
          const c = el('button', 'comment', 'line-comment'); c.type = 'button';
          c.title = 'Comment on ' + f.path + ':' + num; c.setAttribute('aria-label', 'Comment on ' + f.path + ' line ' + num);
          c.onclick = () => openComment(f.path, num, r); r.append(c);
        }
        box.append(r);
      }
    }
    if (f.cut) box.append(el('p', 'Cut here: the rest of this file is past the limit.', 'none'));
    out.push(box);
  }
  changes.replaceChildren(...out);
  jumpToHash();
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
  threadCount.textContent = String(rows.length);
  if (rows.length) threadList.replaceChildren(mfList(rows.map(t => {
    const first = (t.messages[0] && t.messages[0].body || '').split('\n')[0], last = t.messages[t.messages.length - 1];
    return {
      key: [t.id, t.state + ' ' + t.messages.length],
      id: link('#t-' + t.id, t.id),
      name: first,
      end: [state(t.state), last ? when(last.at) : ''],
      sub: [el('code', where(t))],
    };
  })));
  else threadList.replaceChildren(el('p', threads.length ? 'None shown: ' + threads.length + ' hidden by the filters.' : 'No threads yet. A line number in the changes opens one.', 'none'));
  settle(threadList);
  for (const t of threads) { const e = document.getElementById('t-' + t.id); if (e) e.hidden = !visible(t); }
  elseBox.hidden = ![...elseList.children].some(e => !e.hidden);
  jumpToHash();
}

function drawTop() {
  const sub = document.getElementById('sub'), reason = document.getElementById('reason'), rv = show.review;
  const verdict = rv ? state(rv.verdict === 'approve' ? 'approved' : 'changes requested') : el('span', 'no verdict yet', 'dim');
  if (rv) verdict.className = 's ' + (rv.verdict === 'approve' ? 'pass' : 'fail');
  const parts = [show.head ? mfId((show.head || '').slice(0, 12), show.head) : '', verdict];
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
window.addEventListener('hashchange', jumpToHash);
tick();
</script>"#
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_run_page_shows_a_jobs_start_attempts_and_a_drains_pause() {
        // mf-pg06.17, mf-zo62: under each job, its starts in words and who paused CI.
        let page = super::ci_page();
        assert!(page.contains("const attemptsOf = j =>") && page.contains("...attemptsOf(j)"), "each job row has its attempts");
        assert!(page.contains("x.said") && page.contains("j.paused.said"), "in the API's words");
    }

    #[test]
    fn the_packages_pages_list_versions_files_and_their_downloads() {
        // mf-2wg: a repo's packages with newest and pins, a package's versions newest first with
        // when/by/run/commit/pin/signature, and a version's files with size, sha256 and download.
        let page = super::packages_page();
        assert!(page.contains("/ui/packages/") && page.contains("api/repos/' + encodeURIComponent(repo) + '/packages"), "the pages read the package API");
        assert!(page.contains("mfSection('Packages: ' + repo, rows"), "a repo's packages");
        assert!(page.contains("mfSection('Versions: ' + repo + '/' + pkg, rows"), "a package's versions, newest first");
        assert!(page.contains("mfSection('Files', rows"), "a version's files");
        assert!(page.contains("/packages/' + encodeURIComponent(pkg) + '/' + encodeURIComponent(ver) + '/' + encodeURIComponent(f.name)"), "each file downloads");
        assert!(page.contains("v.pinned") && page.contains("v.signed") && page.contains("v.run") && page.contains("v.commit"), "pinned, signed, run and commit show");
        for page in [super::ci_page(), super::queue_page(), super::branches_page(), super::needs_page(), super::review_page()] {
            assert!(page.contains("'/ui/packages'") || page.contains("\"/ui/packages\""), "the nav links packages");
        }
        assert!(super::ci_page().contains("link('/ui/packages/' + encodeURIComponent(repo), 'Packages')"), "a run links its repo's packages");
    }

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
    fn the_review_page_highlights_links_its_lines_and_opens_a_thread_from_a_line() {
        // mf-mn8: a vendored highlighter, base/head commit links, a comment control on every line
        // that posts a thread with the page's own header, and anchors for files and lines.
        let page = super::review_page();
        assert!(page.contains("<script src=\"/ui/static/highlight.js\"></script>"), "a vendored highlighter, not a CDN");
        assert!(page.contains("mfHighlightLine") && page.contains("mfLanguage"), "the page highlights by file type");
        assert!(page.contains("highlighted(k + text, f.path)"), "each diff line is highlighted");
        assert!(page.contains("head.id = f.path") && page.contains("lineId(f.path, n)") && page.contains("jumpToHash"), "files and lines have anchors that scroll");
        assert!(page.contains("commit(diff.base, 'base')") && page.contains("commit(diff.head, 'head')"), "the ids say base and head, and link to their CI runs");
        assert!(page.contains("openComment(path, n, row)") && page.contains("'X-MF-Page': '1'"), "a line opens a thread from the page");
        assert!(page.contains("document.body.classList.add('review')"), "the page's mono is set at the line's size");
        let (js, kind) = super::asset("highlight.js").expect("the highlighter is served");
        assert_eq!(kind, "text/javascript; charset=utf-8");
        assert!(String::from_utf8_lossy(js).contains("mfHighlightLine"));
    }

    #[test]
    fn the_ci_page_shows_a_jobs_waiting_and_running_apart_never_one_total() {
        // mf-og6: the "took" column says "ran ... after waiting ..." from the job's own box start,
        // and an older note's single duration still reads.
        let page = super::ci_page();
        assert!(page.contains("j.waited_s") && page.contains("j.ran_s"), "the job table reads the split");
        assert!(page.contains("jobTiming(j, st.typical)"), "the job table uses the split, and the run's medians");
        assert!(!page.contains("el('span', took(j.duration_s), 'when')"), "the job table never shows one combined total");
        let branches = super::branches_page();
        assert!(branches.contains("ci_running_since"), "a waiting branch's timing starts with the job box");
        // mf-30k: the sub line says which nodes CI is kept off, from the drain's own words.
        let queue = super::queue_page();
        assert!(queue.contains("drain.nodes_text"), "the queue's sub line shows the avoided nodes");
        assert!(queue.contains("drain.warm_text"), "the queue page warns of a warm base over 4 GiB (mf-sa6t)");
        // mf-8h24: the waiting list is one job a line, in mf's words, never wicket's raw text.
        assert!(queue.contains("j.needs") && queue.contains("'; ' + j.refused"), "each waiting job says what it needs and why");
        assert!(!queue.contains("refused_raw"), "wicket's raw text isn't shown");
        assert!(!queue.contains("j.refused.slice("), "no cut-off refusal");
    }

    #[test]
    fn the_ci_run_page_says_time_left_per_job_and_run_and_links_the_whole_log() {
        // mf-lhk: the queue page's medians estimate a running job and the run; the "every job" row
        // that looked like a job is gone, and a link by the log shows all jobs' logs.
        let page = super::ci_page();
        assert!(page.contains("st.typical"), "the run page reads the medians the queue page uses");
        assert!(page.contains("leftOf(") && page.contains("'about ' + took(left) + ' left'"), "a running job and run say what is left");
        assert!(page.contains("jobTiming(j, st.typical)"), "each job's timing includes its estimate");
        assert!(page.contains("'running ' + took(secsSince(ci.started))"), "the run line says how long it has run");
        assert!(page.contains("id=\"logbar\"") && page.contains("link('#', 'whole log')"), "the whole log is a link by the log");
        assert!(!page.contains("'every job', '', ''") && !page.contains("all.className = 'job'"), "no row pretending to be a job");
    }

    #[test]
    fn the_ci_log_folds_a_passed_step_and_opens_a_failed_one() {
        // mf-7n5: a passed step is one summary line with its time, expanded on click; a failed
        // step is open, so its failure is on the first screen.
        let page = super::ci_page();
        assert!(page.contains("function renderLog(text)"), "the log is drawn from the step markers");
        assert!(page.contains("const passed = code === '0'") && page.contains("if (!passed) d.open = true"), "passed folds, failed opens");
        assert!(page.contains("' · ' + (passed ? 'passed' : 'failed') + ' in ' + took + 's'"), "the step line says pass or fail and its time");
        assert!(page.contains("d.append(el('pre', body, 'step-log'))"), "the step's own lines are under it");
        assert!(!page.contains("logEl.textContent = text"), "the log is no longer one undifferentiated block");
    }

    #[test]
    fn the_ci_page_leads_with_a_failed_runs_annotations() {
        // mf-i1t: the run page reads the commit's annotations and draws them above the jobs, with
        // the failed test's place linking to its line in the review.
        let page = super::ci_page();
        assert!(page.contains("annotationBox(ann)") && page.contains("/ci/annotations?ref="), "the run page reads annotations");
        assert!(page.contains("mfHead('Annotations', rows.length)") && page.contains("if (a.file)"), "each annotation says its test and place");
        assert!(page.contains("'#' + encodeURIComponent(a.file) + (a.line ? ':L' + a.line : '')"), "its place deep-links to the review");
        assert!(page.contains("[notes, t]") && page.contains(".filter(x => x)"), "the annotations lead the body, before the jobs");
    }

    #[test]
    fn the_pages_show_a_passing_run_with_warnings_as_pass_with_warnings() {
        // mf-wqy.1: branches, queue and main need the count to label it, never treat it as a fail.
        for page in [super::ci_page(), super::queue_page(), super::branches_page()] {
            assert!(page.contains("pass with warnings"), "a page names the warning state");
            assert!(page.contains("warning_count"), "a page reads warning_count");
            assert!(page.contains("'s ' + (warn ? 'warn'"), "the warning word keeps a state shape");
        }
        let needs = super::needs_page();
        assert!(needs.contains("status(m.status, m.warning_count)"), "{needs}");
        let css = super::asset("mf.css").unwrap().0;
        assert!(String::from_utf8_lossy(css).contains(".s.warn"));
    }

    #[test]
    fn the_queue_page_draws_the_batch_its_jobs_and_bisection_and_each_branchs_own_state() {
        // mf-jvr: the batch under test as one block with each candidate and its jobs, a failed
        // batch's bisection, the next batch, and per branch only its own state.
        let page = super::queue_page();
        // A failed batch's search reads as its steps (Alex, 2026-12-12), and an issue links only
        // to an http(s) address.
        assert!(page.contains("' failed').join(', ')") && page.contains("'now testing '"), "the search's steps");
        assert!(page.contains("/^https?:\\/\\//i.test(b.issue_url)"), "only http(s) issue links");
        assert!(page.contains("block.batch"), "the batch under test is one block, in order");
        assert!(page.contains("jobsOf(e)") && page.contains("j.state"), "each job's state and time");
        assert!(page.contains("batchLine(block)"), "the batch's one line: what is tested, and a failed batch's search");
        assert!(page.contains("bl.batch_size") && page.contains("' branches per run.'") && page.contains("merges ' + (e.place"), "the line lists the runs in flight with what each tests and what its pass merges, and the repo's adaptive size (mf-dd7, mf-49m)");
        assert!(page.contains("block.next"), "the branches waiting for the next batch");
        assert!(page.contains("waiting up to"), "the batch line says when it lingers for a due branch (mf-wbi.5)");
        assert!(page.contains("state(e.state)") && page.contains("stateWord"), "each branch's own state, short and with a shape");
        assert!(!page.contains("'s candidate") && !page.contains("Bisecting") && !page.contains("'candidate'"), "words about the batch, not commits or candidates");
        assert!(page.contains("?sha="), "its run linked");
    }

    #[test]
    fn the_queue_page_shows_only_the_queue_and_the_batch_line_is_once_above_its_table() {
        // mf-gs3 (a, c, d, e): waiting for CI, review requested and green-not-queued left the
        // queue page; the batch line is above the table, never a row; its count is added once; and
        // the "for" and "doing" columns are gone.
        let page = super::queue_page();
        for gone in ["Waiting for CI", "Review requested", "Green, not queued", "'for'", "'doing'"] {
            assert!(!page.contains(gone), "{gone} left the queue page: {page}");
        }
        assert_eq!(page.matches("batchLine(block)").count(), 1, "the batch line is drawn once, above the table");
        assert!(page.contains("box.querySelector('.ma-section-head').after(line)"), "above the list, not in a row");
        assert!(page.contains("mfSection('Batch under test: ' + repo, rows)"), "the section adds the count, once");
        assert!(!page.contains("block.batch.length + ')'"), "the title doesn't add the count a second time");
        assert!(page.contains("rowState(e, i)") && page.contains("id: '#' + e.place"), "short records only");
        // Alex, 2026-12-12: what is actually being run. Each row says whether the run going now
        // includes it; the batch's runs are listed apart, each with what it tested and its result.
        assert!(page.contains("', running now'") && page.contains("'not in the current run'") && page.contains("'cleared: passed in run '"), "each row: in the run now, cleared, or not in it");
        assert!(page.contains("mfSection('Runs of this batch', runs, { level: 'h3' })") && page.contains("'run ' + e.run"), "the batch's runs, apart");
    }

    #[test]
    fn the_queue_page_lists_repos_and_one_repo_asks_for_its_own_queue() {
        // mf-gs3 (b): /ui/queue lists the repos with their queue's size, each linking to its page;
        // /ui/queue/<repo> asks the API for that repo.
        let page = super::queue_page();
        assert!(page.contains("'/ui/queue/' + encodeURIComponent(r)"), "each repo links to its own queue page");
        assert!(page.contains("byRepo.get(r)?.places") && page.contains("' branch'"), "with its queue's size");
        assert!(page.contains("await get('/api/repos/' + encodeURIComponent(repo) + '/merge-queue')"), "one repo asks for its merge queue");
        assert!(page.contains("get('/api/merge-queue')"), "the list reads each repo's merge queue size");
        assert!(!page.contains("/api/queue"), "the queue page never asks for the whole branch board (mf-cv9)");
    }

    #[test]
    fn the_queue_page_heads_what_waits_behind_the_batch_waiting_for_the_next_batch() {
        // mf-gs3 (f): the next batch is everything queued behind the batch under test.
        let page = super::queue_page();
        assert!(page.contains("mfSection('Waiting for the next batch: ' + repo, next)"), "{page}");
        assert!(!page.contains("mfSection('Next batch:"), "not just 'Next batch'");
    }

    #[test]
    fn the_branches_page_moves_what_left_the_queue_page_and_says_what_to_do() {
        // mf-gs3 (a, g): the branches page is per repo, headed as the review asked, says what
        // green-not-queued is and what to do about it, and gives each state a common shape and
        // plain words ("ready to merge", never "green: ready to merge").
        let page = super::branches_page();
        assert!(page.contains("'/ui/branches/' + encodeURIComponent(r)"), "repos link to their branches page");
        assert!(page.contains("await get('/api/queue?repo=' + encodeURIComponent(repo) + '&all=1')"), "one repo asks for its branches");
        assert!(page.contains("mfSection('Waiting for CI'") && page.contains("mfSection('Review requested'"));
        assert!(page.contains("mfSection('CI passed, not queued'"), "green, not queued is headed as asked");
        assert!(page.contains("Branches whose CI passed that nobody has queued."), "what it is");
        assert!(page.contains("mf merge --queue <branch>, or deletes them."), "what to do");
        assert!(page.contains("el('span', 'ready to merge', 's pass')"), "plain words, with the passed shape");
        assert!(!page.contains("green: ready to merge"), "not the queue answer's internal words");
        assert!(page.contains("const stateWord") || page.contains("el('span', b.why || 'review requested', 's open')"), "states have the page's shapes");
    }

    #[test]
    fn the_queue_and_branches_pages_link_an_issue_when_the_repo_says_where_it_lives() {
        // mf-gs3 (h): the API's issue_url (from .mf/config.toml) is what the issue column links to.
        for page in [super::queue_page(), super::branches_page()] {
            assert!(page.contains("b.issue_url"), "the answer's link is read");
            assert!(page.contains("link(b.issue_url, b.issue)"), "the issue, when the repo names a template");
        }
    }

    #[test]
    fn every_nav_starts_with_the_mf_logo_home() {
        // mf-gs3 (i): a small wordmark at the nav's start, linking to what needs the person.
        for page in [super::queue_page(), super::branches_page(), super::needs_page(), super::ci_page(), super::review_page()] {
            assert!(page.contains("class=\"mf-logo\" href=\"/ui/needs\""), "the logo links home");
            assert!(page.contains("<svg"), "an inline SVG wordmark");
        }
    }

    #[test]
    fn the_queue_page_says_what_each_waiting_job_reserves_beside_its_size() {
        // mf-xpgf: "8g/4 cpus, reserves 3.1g/0.25"; a job with none says it reserves its limit.
        let page = super::queue_page();
        assert!(page.contains("(j.needs || j.size) + (j.reserve && j.reserve.text ? ', ' + j.reserve.text : '')"), "the reservation follows the size on each waiting job's line");
    }

    #[test]
    fn the_queue_page_draws_the_queue_before_the_drain_line_answers() {
        // mf-jvr: /api/queue?known=1 answers in 0.04 s, /api/ci/drain took 0.9-4 s, and the page
        // waited for both before drawing anything.
        let page = super::queue_page();
        assert!(!page.contains("Promise.all([get('/api/repos/'"), "one repo's queue waits for nothing else");
        assert!(page.contains("const q = await get('/api/repos/' + encodeURIComponent(repo) + '/merge-queue');"), "drawn from its own merge queue answer");
        assert!(page.contains("get('/api/ci/drain').then(d => drainLine(d, id))"), "the drain line fills in when its answer comes");
        assert!(page.contains("id !== drawn"), "a late drain answer doesn't draw into a newer page");
    }

    #[test]
    fn the_pages_use_ma_parts_and_its_stylesheet_is_shorter() {
        // mf-d5b: the re-vendored ma supplies the section heads, record lists, ids, quote and
        // form; mf's own table and phone CSS is gone, and its stylesheet got shorter.
        let css = include_str!("../assets/mf.css");
        assert!(css.lines().count() < 150, "mf.css is {} lines, down from 164", css.lines().count());
        assert!(!css.contains("table") && !css.contains("@media (max-width: 40rem)"), "rows wrap with ma's .ma-list, not mf's tables");
        let parts = include_str!("../assets/ma/styles/parts.css");
        for part in [".ma-section-head", ".ma-list", ".ma-row-actions", ".ma-id", ".ma-usage", ".ma-form"] {
            assert!(parts.contains(part), "vendored ma has {part}");
        }
        assert!(super::review_page().contains("id=\"reason\" class=\"ma-quote\""), "the thread reason uses ma's quote");
        for page in [super::ci_page(), super::queue_page(), super::branches_page(), super::needs_page(), super::packages_page(), super::review_page()] {
            assert!(page.contains("mfList(") && page.contains("mfSection(") && page.contains("mfId("), "a page draws ma lists, section heads and ids");
            assert!(page.contains("<body class=\"ma-grid\">"), "the page sits on ma's grid");
            assert!(page.contains("copyIds()"), "ma-id buttons copy");
        }
        assert!(crate::passkeys::enrol_page().contains("class=\"ma-form\""), "the enrol form is on ma's subgrid");
    }

    #[test]
    fn of_assets_ma_only_the_stylesheets_and_fonts_are_served() {
        // mf-vgpf: ma's docs, skill and licence lie beside the styles; none of them is a web page.
        fn files(dir: &std::path::Path, under: &str, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let name = format!("{under}{}", e.file_name().to_string_lossy());
                if e.file_type().unwrap().is_dir() {
                    files(&e.path(), &format!("{name}/"), out);
                } else {
                    out.push(name);
                }
            }
        }
        let mut all = Vec::new();
        files(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/ma")), "", &mut all);
        assert!(all.iter().any(|f| f == "skills/ma-design-review/SKILL.md"), "the skill is in the copy: {all:?}");
        for f in &all {
            let style_or_font = f == "ma.css" || (f.starts_with("styles/") && f.ends_with(".css")) || (f.starts_with("fonts/") && f.ends_with(".woff2"));
            assert_eq!(super::asset(&format!("ma/{f}")).is_some(), style_or_font, "served: {f}");
        }
    }
}
