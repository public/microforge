//! mf's pages for a signed-in person (mf-ys9): static pages that draw themselves from the same
//! JSON API a token uses, with every value set as text, never as markup.

use crate::passkeys::PAGE_HEAD;

/// The nav's start (mf-gs3): a small inline wordmark, home to what needs the person.
const NAV_LOGO: &str = r#"<a class="mf-logo" href="/ui/needs" aria-label="microforge"><svg viewBox="0 0 30 16" width="30" height="16" aria-hidden="true" focusable="false"><text x="0" y="13" font-size="16" font-weight="700" fill="currentColor">mf</text></svg></a>"#;

/// ma's font files we serve (mf-pftq): every woff2 in `assets/ma/fonts`, and only those. ma's
/// `styles/fonts.css` names each; a test holds the three to each other.
macro_rules! ma_fonts {
    ($($f:literal),* $(,)?) => {
        #[cfg(test)]
        pub(crate) const FONTS: &[&str] = &[$($f),*];
        fn ma_font(name: &str) -> Option<(&'static [u8], &'static str)> {
            const FONT: &str = "font/woff2";
            Some(match name {
                $($f => (include_bytes!(concat!("../assets/ma/fonts/", $f)), FONT),)*
                _ => return None,
            })
        }
    };
}
ma_fonts![
    "IBMPlexMono-Medium-Latin1.woff2", "IBMPlexMono-Regular-Latin1.woff2", "IBMPlexMono-Regular-Pi.woff2",
    "IBMPlexMono-SemiBold-Latin1.woff2", "IBMPlexSans-Medium-Latin1.woff2", "IBMPlexSans-Regular-Latin1.woff2",
    "IBMPlexSans-Regular-Pi.woff2", "IBMPlexSans-SemiBold-Latin1.woff2", "IBMPlexSerif-Bold-Latin1.woff2",
    "IBMPlexSerif-Italic-Latin1.woff2", "IBMPlexSerif-Regular-Latin1.woff2", "IBMPlexSerif-Regular-Pi.woff2",
];

/// `GET /ui/static/<path>` (mf-v5v): the pages' stylesheets and fonts, compiled in: ma's (Alex's
/// design system, vendored unchanged in `assets/ma`, see its VENDOR.md) and mf's own look,
/// `assets/mf.css`. Served without a token: the sign-in page needs them too, and nothing in them is
/// private.
pub fn asset(path: &str) -> Option<(&'static [u8], &'static str)> {
    const CSS: &str = "text/css; charset=utf-8";
    const JS: &str = "text/javascript; charset=utf-8";
    if let Some(f) = path.strip_prefix("ma/fonts/") {
        return ma_font(f);
    }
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
    let page = PAGE_HEAD.to_string() + r#"<nav id="nav"><!--mf-logo--></nav><h1 id="h">Queue</h1><p id="sub" hidden></p><div id="body" class="mf-flush"></div><div id="out"></div>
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
// A job of a run going now, as its own row (Oval, 2026-12-24): "ci/test" and "running, 8 min". Each
// job has its own state and time, never one total (mf-og6, mf-jvr); a job whose box hasn't started
// is queued for room.
const jobRow = (j, w) => {
  const secs = iso => Math.max(0, (Date.now() - Date.parse(iso)) / 1000);
  let t = '';
  if (/^running\b/.test(j.state || '') && j.box_started) t = took(secs(j.box_started));
  else if (j.state === 'queued for room' && j.started) t = 'waited ' + took(secs(j.started));
  else if (j.ran_s != null) t = took(j.ran_s) + (j.waited_s != null ? ' after waiting ' + took(j.waited_s) : '');
  else if (j.duration_s != null) t = took(j.duration_s);
  // A state that says where it runs ("running on GitHub", mf-91te) keeps the running shape.
  // A number stays with its unit where the state wraps.
  const s = el('span', j.state + (t ? ', ' + t.replace(/(\d) (s|min|h|d)\b/g, '$1\u00a0$2') : ''), 's ' + (/^running\b/.test(j.state || '') ? 'running' : stateClass(j.state)));
  if (j.summary) s.title = j.summary;
  // Its machine, usual time and limit (mf-pg06.8), unless the top of the page says them already.
  const said = w && !w.listed ? waitText(w).replace(j.job + ' ', '') : '';
  const about = said.charAt(0).toUpperCase() + said.slice(1);
  // A long name breaks after a "/" or "-" before it breaks inside a word (mf-pg06.8).
  const name = el('span');
  name.append(...j.job.split('/').flatMap((part, i, all) => i < all.length - 1 ? [part + '/', el('wbr')] : [part]));
  return { name, end: s, cls: 'mf-jobrow', sub: [about] };
};
// A queue row's issue, unless the branch's name already says it (Oval, 2026-12-24): agent/mf-1-a
// needs no "mf-1" under it. The queue's answer has no issue titles, so nothing in its place.
const named = b => { const i = (b.issue || '').replace(/[.*+?^${}()|[\]\\]/g, '\\$&'); return !!i && new RegExp('(^|[/_-])' + i + '($|[^A-Za-z0-9.])').test(short(b.ref)); };
const issueOf = b => named(b) ? '' : issueCell(b);
const final = s => /^(passed|pass|failed|fail|error)$/.test(s || '');
// The batch's one sentence when the batch is out of the ordinary (Alex, 2026-12-12: words about the
// batch, never commits or "candidates"): a failed batch's search so far, a branch that broke it, or
// a batch lingering for a due branch. An ordinary batch needs none: its run's line says it.
const batchLine = bl => {
  const size = bl.batch_size || bl.batch.length;
  // The search's runs say what was tested and how it ended: not said again here.
  if (bl.bisect) return 'The batch of ' + size + ' failed; mf is finding which branch broke it.';
  if (bl.suspect) return short(bl.suspect.ref) + ' broke the batch: it is dropped, and the others are retested without it.';
  const due = bl.batch.map(e => e.why || '').find(w => w.includes('waiting up to'));
  if (due) return 'Batch of ' + size + ': ' + due.slice(due.indexOf(': ') + 2);
  return '';
};
// A clock time, in the reader's own zone: "12:16".
const clock = secs => new Date(secs * 1000).toTimeString().slice(0, 5);
// "Why isn't this moving?" (mf-pg06.8), at the top: the server's sentences, as `mf queue` prints
// them. The queue's own and main's, then each held-up branch, the longest wait first; past five,
// the rest behind one line. A branch the queue's sentence already speaks for isn't said again.
const STUCK_SHOWN = 5;
const since = w => took(Math.max(0, (Date.now() - Date.parse(w.since)) / 1000));
const waitSince = w => w.since ? (() => { const e = el('span', since(w), 'when'); e.title = 'since ' + w.since; return e; })() : '';
const waitUntil = w => w.until ? 'Until ' + clock(Date.parse(w.until) / 1000) + '.' : '';
const waitText = w => [w.text, waitUntil(w)].filter(Boolean).join(' ');
const sentence = (text, link, mark) => { const s = el('span', null); if (mark) s.append(mark, ' '); s.append(link ? text + ' ' : text); if (link) s.append(link); return s; };
// "Nothing is stuck." only when nothing the page shows waits: no branch behind the batch, no
// search of a failed one, no job without its box.
function quiet(q) {
  const bl = q.batch && q.batch.batch ? q.batch : null;
  const places = (q.places || []).filter(p => !/^refs\/heads\/__dolt_/.test(p.ref));
  if (!places.length || !bl || bl.bisect || bl.suspect || (bl.next || []).length) return false;
  const going = bl.batch.filter(e => e.run != null && !final(e.state));
  if (!going.length || going.some(e => (e.jobs || []).some(j => /^(queued|waiting)/.test(j.state || '')))) return false;
  const on = new Set(places.map(p => p.ref));
  return (q.branches || []).every(b => !on.has(b.ref) || b.waits.every(w => ['running', 'github', 'in_batch'].includes(w.kind)));
}
function stuckSection(q) {
  const queue = (q.waits || []).map(w => {
    const main = /^main: /.test(w.text);
    const run = main && w.run != null ? link('/ui/ci/' + encodeURIComponent(repo) + '/main', 'Run ' + w.run) : '';
    return { w, name: el('span', main ? 'main' : 'The queue'), href: run, text: waitText(w).replace(/^main: /, '') };
  });
  const said = new Set((q.waits || []).map(w => w.text));
  const places = new Map((q.places || []).map(p => [p.ref, p]));
  const held = [];
  for (const b of q.branches || []) {
    const waits = b.waits.filter(w => w.listed && !said.has(w.text));
    if (!waits.length) continue;
    const p = places.get(b.ref) || {};
    const lines = waits.map((w, i) => {
      const commit = w.commit || p.candidate;
      const log = '/ui/ci/' + encodeURIComponent(repo) + '/' + enc(short(b.ref)) + (commit ? '?sha=' + commit : '');
      // The branches page's triangle before "Dropped".
      const mark = w.kind === 'dropped' ? el('span', null, 's fail') : null;
      if (mark) mark.setAttribute('aria-hidden', 'true');
      // The row's time is its first sentence's; a later one says its own.
      const line = sentence(waitText(w) + (i && w.since ? ' For ' + since(w) + '.' : ''), w.run != null ? link(log, 'Run ' + w.run) : '', mark);
      line.className = 'mf-said';
      return line;
    });
    held.push({ w: waits[0], name: branchLink({ repo, ref: b.ref, threads_open: p.threads_open }), sub: lines, text: waits.map(w => w.text).join(' ') });
  }
  // The longest held branch first, by the time its row says.
  const at = x => x.w.since ? Date.parse(x.w.since) : Infinity;
  held.sort((a, b) => at(a) - at(b));
  const rows = queue.map(x => ({ ...x, sub: [sentence(x.text, x.href)] })).concat(held).map(x => ({
    key: ['stuck ' + x.w.kind + ' ' + x.name.textContent, x.text], name: x.name, end: waitSince(x.w), cls: 'mf-stuck', sub: x.sub,
  }));
  // Until the board has been built once, mf knows the queue's part only and claims no more.
  if (!rows.length && !q.branches) return null;
  // A rebuild that failed leaves the last copy: said, with since when (mf-pg06.8).
  const old = q.stale_since ? el('p', oldWords(q.stale_since), 'mf-line') : null;
  if (!rows.length) return old || (quiet(q) ? el('p', 'Nothing is stuck.', 'mf-line') : null);
  const box = el('section', null, 'mf-section');
  box.append(mfHead('Why isn\'t this moving?', rows.length));
  if (old) box.append(old);
  box.append(mfList(rows.slice(0, STUCK_SHOWN)));
  if (rows.length > STUCK_SHOWN) {
    const more = el('details', null, 'mf-more'); more.open = moreOpen;
    more.addEventListener('toggle', () => { moreOpen = more.open; });
    more.append(el('summary', (rows.length - STUCK_SHOWN) + ' more'), mfList(rows.slice(STUCK_SHOWN)));
    box.append(more);
  }
  return box;
}
let moreOpen = false;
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
  const sub = document.getElementById('sub');
  sub.textContent = repos.length + (repos.length === 1 ? ' repo.' : ' repos.'); sub.hidden = false;
  document.getElementById('body').replaceChildren(mfSection('Repos', rows));
}
async function drawQueue() {
  document.getElementById('h').textContent = 'Queue: ' + repo;
  const q = await get('/api/repos/' + encodeURIComponent(repo) + '/merge-queue');
  const live = ((q.places) || []).filter(p => !/^refs\/heads\/__dolt_/.test(p.ref)).sort((a, b) => a.merge_queue.place - b.merge_queue.place);
  const out = [];
  // What is tested now and since when, then what waits (mf-jvr, mf-vkss; Oval, 2026-12-24: each
  // thing said once). The repo is in the title, so not in the headings; the sections have counts.
  const block = q.batch && q.batch.batch ? q.batch : null;
  const runHref = e => '/ui/ci/' + encodeURIComponent(repo) + '/' + enc(short(e.ref)) + (e.candidate ? '?sha=' + e.candidate : '');
  if (!live.length) {
    out.push(el('p', 'Nothing in the queue.', 'none'));
  } else if (!block) {
    out.push(mfSection('In the queue', live.map(b => ({
      key: keyOf(b), id: '#' + b.merge_queue.place, name: branchLink(b),
      end: state(b.merge_queue.state), sub: [issueOf(b), ciOf(b)],
    }))));
  } else {
    const byRef = new Map(live.map(b => [b.ref, b]));
    // Just queued, before the first step built a candidate (mf-7sx1): branches wait and none is
    // under test, so there is nothing to draw as tested, only what waits.
    if (block.batch.length) {
      const first = block.batch[0].place;
      const span = e => e.place === first ? '#' + e.place + ' alone' : '#' + first + '-#' + e.place;
      // The runs going now, each one line: "Run 10234, since 12:19 (8 min)", the run its link,
      // since its first job started; then its jobs, each its own row.
      const going = block.batch.filter(e => e.run != null && !final(e.state)).sort((a, b) => b.place - a.place);
      const said = [];
      // Held over main, nothing is dropped and no next run is coming: the hold says it, above.
      const held = (q.waits || []).some(w => w.kind === 'main');
      const sentence = held ? '' : batchLine(block);
      if (sentence) said.push(el('p', sentence, 'mf-line'));
      for (const e of going) {
        const since = (e.jobs || []).map(j => Date.parse(j.started || '')).filter(t => t > 0).sort((a, b) => a - b)[0];
        const p = el('p', null, 'mf-line');
        p.append(link(runHref(e), 'Run ' + e.run), block.bisect ? ', testing ' + span(e) : '', since ? ', since ' + clock(since / 1000) + ' (' + took((Date.now() - since) / 1000) + ')' : '');
        said.push(p);
        const waits = ((q.branches || []).find(b => b.ref === e.ref) || {}).waits || [];
        if ((e.jobs || []).length) said.push(mfList(e.jobs.map(j => jobRow(j, waits.find(w => w.job === j.job)))));
      }
      if (!going.length && !held) said.push(el('p', 'The next run waits for a CI slot.', 'mf-line'));
      // The branches as plain rows: one run tests the batch's first k branches, so a branch in the
      // run going now needs no state. Only one that differs says how: cleared by an earlier run's
      // pass, or not in this run (Alex, 2026-12-12: what is actually being run).
      const top = going.length ? block.batch.findIndex(e => e.ref === going[0].ref) : block.batch.length - 1;
      const cleared = block.batch.reduce((k, e, i) => /^(passed|pass)$/.test(e.state || '') ? i : k, -1);
      const rowState = i => i <= cleared ? el('span', 'cleared, passed in run ' + block.batch[cleared].run, 's pass')
        : i > top ? el('span', 'not in this run', 's waiting') : '';
      const rows = block.batch.map((e, i) => [e, i]).filter(([e]) => byRef.has(e.ref)).map(([e, i]) => {
        const b = byRef.get(e.ref);
        const end = rowState(i);
        return { key: keyOf(b), id: '#' + e.place, name: branchLink(b), sub: [issueOf(b)], end, cls: end ? '' : 'mf-plain' };
      });
      const box = el('section', null, 'mf-section');
      box.append(mfHead(held && !going.length ? 'In the queue' : 'Testing now', rows.length), ...said, mfList(rows));
      // A failed batch's search: its runs, newest first, each with what it tested and how it ended.
      if (block.bisect) {
        // Those that ended: the one still going is the run's own line above.
        const runs = block.batch.filter(e => e.run != null && final(e.state)).sort((a, b) => b.run - a.run).map(e => {
          const n = el('span'); n.append(link(runHref(e), 'Run ' + e.run), ' tested ' + span(e));
          return { name: n, end: state(e.state) };
        });
        if (runs.length) box.append(mfSection('The search', runs, { level: 'h3' }));
      }
      out.push(box);
    }
    if (block.next.length) {
      const next = block.next.filter(e => byRef.has(e.ref)).map(e => {
        const b = byRef.get(e.ref);
        return { key: keyOf(b), id: '#' + e.place, name: branchLink(b), sub: [issueOf(b)], cls: 'mf-plain' };
      });
      out.push(mfSection('Waiting', next));
    }
  }
  const stuck = stuckSection(q);
  if (stuck) out.unshift(stuck);
  document.getElementById('body').replaceChildren(...out);
  settle(document.getElementById('body'));
}
// Live while it's looked at; a hidden tab doesn't poll, and catches up when shown again.
let timer = null;
const draw = () => repo ? drawQueue() : drawRepos();
const tick = () => { clearTimeout(timer); timer = null; if (document.visibilityState !== 'visible') return; draw().then(() => say('')).catch(e => say('Couldn\'t load the queue: ' + e.message + '. This page tries again every 10 seconds.')).finally(() => { clearTimeout(timer); timer = setTimeout(tick, 10000); }); };
document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'visible') tick(); });
tick();
</script>"#;
    page.replace("<!--mf-logo-->", NAV_LOGO)
}

/// `GET /ui/branches` and `/ui/branches/<repo>` (mf-gs3): the branches not in a merge queue. A
/// branch waiting for CI, one whose review was asked for, and one whose CI passed that nobody has
/// queued. Each state has its shape.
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
  // Queued when green and green already, a passkey holds it: its CI is over (mf-pg06.8).
  const passed = b => b.waiting_on === 'ci' && b.ci === 'pass' && (b.waits || []).some(w => w.kind === 'passkey');
  // A request stands for the branch until a verdict answers it (mf-a2w), oldest request first:
  // requested_at is set only while unanswered, requested for any request on the head.
  const review = live.filter(b => b.waiting_on === 'review' || b.requested_at).sort((a, b) => (a.requested_at || '').localeCompare(b.requested_at || ''));
  // One row a branch (mf-pg06.8): one asked for review is listed there and nowhere else.
  const others = live.filter(b => !review.includes(b));
  const ci = others.filter(b => b.waiting_on === 'ci' && !passed(b)).sort((a, b) => a.repo.localeCompare(b.repo));
  const green = others.filter(b => b.waiting_on === 'merge' || passed(b));
  const agent = others.filter(b => b.waiting_on === 'agent').length;
  const pending = others.filter(b => b.waiting_on === 'pending').length;
  const out = [];
  // The server's reason says "queues when green" or "needs a passkey" when that is what waits;
  // its "green" is its own word, never shown (mf-pg06.8).
  const word = b => (b.why || '').replace(/^green[:,] /, '');
  const whyCell = b => b.why ? el('span', word(b), 'when') : '';
  // What it waits for, in the server's sentences (mf-pg06.8), where there is one, each a line.
  const waitCell = b => {
    if (!b.waits || !b.waits.length) return [whyCell(b)];
    return b.waits.map(w => {
      const s = el('span', [w.text, w.since ? 'For ' + took(Math.max(0, (Date.now() - Date.parse(w.since)) / 1000)) + '.' : ''].filter(Boolean).join(' '), 'mf-said');
      // A run that isn't the branch's own (a dropped candidate's): its link.
      if (w.commit) s.append(' ', link('/ui/ci/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)) + '?sha=' + w.commit, 'Run ' + w.run));
      return s;
    });
  };
  // What the queue did with it, or what holds it, over what else its state says (mf-pg06.8).
  const has = (b, kind) => (b.waits || []).some(w => w.kind === kind);
  const held = b => has(b, 'dropped') ? el('span', 'dropped', 's fail') : has(b, 'threads') ? el('span', 'threads open', 's open') : null;
  const ready = b => b.why === 'needs a passkey' || has(b, 'passkey') ? el('span', 'needs a passkey', 's open') : el('span', 'ready to merge', 's pass');
  // The sentence says who and since when; the state beside it is only its word.
  const stateCell = b => {
    const over = held(b) || (b.waiting_on === 'merge' ? ready(b) : null);
    if (over) return over;
    const why = word(b) || 'review requested';
    const said = has(b, 'passkey') ? 'needs a passkey' : why.replace(/ \(asked by .*$/, '').replace(/^(review requested) .*$/, '$1');
    const span = el('span', said, 's open');
    if (said !== why) span.title = why;
    return span;
  };
  const greenEnd = b => held(b) || ready(b);
  out.push(mfSection('Waiting for CI', ci.map(b => ({
    key: [b.repo + ' ' + b.ref, (b.ci || '') + ' ' + (b.threads_open || 0)],
    name: branchLink(b), end: status(b.ci, b.warning_count), sub: [issueCell(b), ...waitCell(b), timing(b)],
  }))));
  out.push(mfSection('Review requested', review.map(b => ({
    key: [b.repo + ' ' + b.ref, (b.why || '') + ' ' + (b.threads_open || 0)],
    name: branchLink(b), end: stateCell(b), sub: [issueCell(b), ...((b.waits || []).length ? waitCell(b) : []), b.waiting_on === 'ci' && !passed(b) ? timing(b) : ''],
  }))));
  const greenBox = mfSection('CI passed, not queued', green.map(b => ({
    key: [b.repo + ' ' + b.ref, 'ready to merge ' + (b.threads_open || 0)],
    name: branchLink(b), end: greenEnd(b), sub: [issueCell(b), ...waitCell(b)],
  })));
  const note = el('p', 'CI passed, and not in a queue.', 'dim');
  greenBox.querySelector('.ma-section-head').after(note);
  out.push(greenBox);
  document.getElementById('sub').textContent = live.length + (live.length === 1 ? ' branch' : ' branches') + ' not in a merge queue: ' + ci.length + ' waiting for CI, ' + review.length + ' with review requested, ' + green.length + ' with CI passed; ' + agent + ' other branches wait on their agent' + (pending ? '; ' + pending + ' being worked out against main.' : '.');
  // A rebuild that failed leaves the last copy: said, with since when (mf-pg06.8).
  const stale = queue.find(b => b.stale_since);
  if (stale) out.unshift(el('p', oldWords(stale.stale_since), 'dim'));
  document.getElementById('body').replaceChildren(...out);
  settle(document.getElementById('body'));
}
// Live while it's looked at; a hidden tab doesn't poll, and catches up when shown again.
let timer = null;
const draw = () => repo ? drawBranches() : drawRepos();
const tick = () => { clearTimeout(timer); timer = null; if (document.visibilityState !== 'visible') return; draw().then(() => say('')).catch(e => say('Couldn\'t load the branches: ' + e.message + '. This page tries again every 10 seconds.')).finally(() => { clearTimeout(timer); timer = setTimeout(tick, 10000); }); };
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
        // mf-vkss: the avoided nodes (mf-30k), the warm bases (mf-sa6t) and the list of jobs waiting
        // for a box (mf-8h24) left the queue page; a wait for a box is a sentence the server writes
        // (mf-pg06.8), never wicket's raw text.
        let queue = super::queue_page();
        for gone in ["nodes_text", "warm_text", "warm_sizes", "refused_raw", "j.refused.slice("] {
            assert!(!queue.contains(gone), "{gone} left the queue page");
        }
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
        assert!(page.contains("mf is finding which branch broke it.") && page.contains("', testing ' + span(e)"), "what a failed batch's search tests now");
        assert!(page.contains("/^https?:\\/\\//i.test(b.issue_url)"), "only http(s) issue links");
        assert!(page.contains("block.batch"), "the batch under test is one block, in order");
        assert!(page.contains("jobRow(j, waits.find(w => w.job === j.job))") && page.contains("j.state + (t ? ', ' + t.replace("), "each job its own row, with its state and time");
        assert!(page.contains("batchLine(block)"), "the batch's one line: what is tested, and a failed batch's search");
        assert!(!page.contains("' branches per run.'"), "mf's batch size is its inside, not the reader's (Oval, 2026-12-24)");
        assert!(page.contains("block.next"), "the branches waiting for the next batch");
        assert!(page.contains("waiting up to"), "the batch line says when it lingers for a due branch (mf-wbi.5)");
        assert!(page.contains("state(e.state)") && page.contains("stateWord"), "each search run's own state, short and with a shape");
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
        assert!(page.contains("'Testing now', rows.length), ...said, mfList(rows))"), "the lines above the rows, the count once");
        assert!(page.contains("rowState(i)") && page.contains("id: '#' + e.place"), "short records only");
        // Alex, 2026-12-12: what is actually being run; Oval, 2026-12-24: said once. A row in the
        // run going now has no state; only one cleared or not in it says so.
        assert!(page.contains("'not in this run'") && page.contains("'cleared, passed in run '") && !page.contains("running now"), "a row's state only where it differs");
        assert!(page.contains("if (block.bisect)") && page.contains("mfSection('The search', runs, { level: 'h3' })"), "the runs apart only for a failed batch's search");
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
        assert!(page.contains("mfSection('Waiting', next)"), "the repo is in the title (Oval, 2026-12-24): {page}");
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
        assert!(page.contains("CI passed, and not in a queue."), "what it is");
        assert!(page.contains("el('span', 'ready to merge', 's pass')"), "plain words, with the passed shape");
        assert!(!page.contains("green: ready to merge"), "not the queue answer's internal words");
        assert!(page.contains("el('span', said, 's open')"), "states have the page's shapes");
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
    fn the_queue_page_draws_from_one_answer() {
        // mf-jvr: the page waited for /api/ci/drain (0.9-4 s) before drawing. What holds the queue
        // is now in its own answer (mf-pg06.8).
        let page = super::queue_page();
        assert!(!page.contains("Promise.all([get('/api/repos/'") && !page.contains("/api/ci/drain"), "one repo's queue waits for nothing else");
        assert!(page.contains("const q = await get('/api/repos/' + encodeURIComponent(repo) + '/merge-queue');"), "drawn from its own merge queue answer");
    }

    #[test]
    fn the_pages_use_ma_parts_and_its_stylesheet_is_shorter() {
        // mf-d5b: the re-vendored ma supplies the section heads, record lists, ids, quote and
        // form; mf's own table and phone CSS is gone, and its stylesheet got shorter.
        let css = include_str!("../assets/mf.css");
        assert!(css.lines().count() < 170, "mf.css is {} lines, still small", css.lines().count());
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
    fn no_page_mf_serves_uses_inline_styles_the_csp_would_block() {
        // mf-up6x: every page's response carries style-src 'self', so an inline <style> or style=
        // attribute is blocked in the browser. This runs everywhere, including CI without Chromium.
        let pages = [
            ("ci", super::ci_page()),
            ("packages", super::packages_page()),
            ("queue", super::queue_page()),
            ("branches", super::branches_page()),
            ("needs", super::needs_page()),
            ("review", super::review_page()),
            ("enrol", crate::passkeys::enrol_page()),
            ("approve", crate::passkeys::approve_page()),
            ("signin", crate::passkeys::signin_page()),
        ];
        for (name, page) in pages {
            let tight: String = page.to_ascii_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
            assert!(!tight.contains("<style"), "the {name} page has an inline <style>, blocked by style-src 'self'");
            assert!(!tight.contains("style="), "the {name} page sets a style attribute (quoted or unquoted), blocked by style-src 'self'");
            assert!(!tight.contains("setattribute('style'") && !tight.contains("setattribute(\"style\"") && !tight.contains("setattribute(`style`"), "the {name} page sets a style attribute from script, blocked by style-src 'self'");
        }
    }

    /// A small DOM for running a page's own scripts in node (mf-7sx1): elements with children,
    /// text, classes, dataset and the few queries the pages use; `fetch` answers from `ANSWERS`.
    /// After the page's first draw it prints `#body`'s and `#sub`'s text and `#out`'s (its error).
    const FAKE_DOM: &str = r#"
class Node {}
class El extends Node {
  constructor(tag) { super(); this.tag = tag; this.kids = []; this.className = ''; this.dataset = {}; this.style = {}; this.text = null; this.parent = null; }
  get classList() { const e = this; return { add: c => { e.className = (e.className + ' ' + c).trim(); }, contains: c => e.className.split(' ').includes(c) }; }
  set textContent(t) { this.kids = []; this.text = String(t); }
  get textContent() { return (this.text || '') + this.kids.map((k, i) => (i && k.tag !== 'wbr' && this.kids[i - 1].tag !== 'wbr' ? ' ' : '') + k.textContent).join(''); }
  append(...xs) { for (const x of xs) { const n = typeof x === 'string' ? new Text(x) : x; n.parent = this; this.kids.push(n); } }
  replaceChildren(...xs) { this.kids = []; this.text = null; this.append(...xs); }
  after(x) { const k = this.parent.kids; x.parent = this.parent; k.splice(k.indexOf(this) + 1, 0, x); }
  setAttribute(k, v) { this[k] = v; }
  addEventListener() {}
  all() { return this.kids.flatMap(k => k instanceof El ? [k, ...k.all()] : []); }
  querySelector(q) { return this.querySelectorAll(q)[0] || null; }
  querySelectorAll(q) {
    if (q === '[data-key]') return this.all().filter(e => e.dataset.key !== undefined);
    if (q.startsWith('.')) return this.all().filter(e => e.className.split(' ').includes(q.slice(1)));
    throw new Error('the fake DOM has no query ' + q);
  }
}
class Text extends Node { constructor(t) { super(); this.t = t; } get textContent() { return this.t; } }
// The drawn page as HTML (mf-vkss), for a snapshot someone can open in a browser.
const esc = t => String(t).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
El.prototype.inner = function () { return (this.text != null ? esc(this.text) : '') + this.kids.map(k => k instanceof El ? k.html() : esc(k.t)).join(''); };
El.prototype.html = function () {
  const a = [this.className && 'class="' + esc(this.className) + '"', ...Object.entries(this.dataset).map(([k, v]) => 'data-' + k + '="' + esc(v) + '"'),
    ...['href', 'title', 'aria-current'].filter(k => this[k] != null).map(k => k + '="' + esc(this[k]) + '"'), this.hidden && 'hidden'].filter(Boolean);
  return '<' + this.tag + (a.length ? ' ' + a.join(' ') : '') + '>' + this.inner() + '</' + this.tag + '>';
};
const byId = new Map();
globalThis.Node = Node;
globalThis.window = globalThis;
globalThis.addEventListener = () => {};
globalThis.sessionStorage = { getItem: () => null, setItem: () => {} };
globalThis.navigator = {};
globalThis.location = { pathname: PATH, href: PATH };
globalThis.document = {
  visibilityState: 'visible',
  getElementById: id => { if (!byId.has(id)) byId.set(id, new El('div')); return byId.get(id); },
  createElement: t => new El(t),
  createTextNode: t => new Text(t),
  addEventListener: () => {},
};
globalThis.fetch = async path => {
  const a = ANSWERS[path.split('?')[0]];
  return a === undefined ? { ok: false, status: 404, json: async () => ({ error: 'no ' + path }) } : { ok: true, status: 200, json: async () => a };
};
const later = globalThis.setTimeout;
globalThis.setTimeout = (f, ms) => ms ? 0 : later(f, 0);
process.on('unhandledRejection', e => { console.log('UNHANDLED ' + e); });
later(() => {
  const text = id => document.getElementById(id).textContent.replace(/\s+/g, ' ').trim();
  const html = Object.fromEntries([...byId].map(([k, e]) => [k, { inner: e.inner(), hidden: !!e.hidden }]));
  console.log(JSON.stringify({ body: text('body'), sub: text('sub'), out: text('out'), html }));
}, 200);
"#;

    /// Runs `page`'s scripts in node on FAKE_DOM at `path`, with `answers` for its API calls.
    fn run_page(page: &str, path: &str, answers: serde_json::Value) -> serde_json::Value {
        let mut js = format!("const PATH = {};\nconst ANSWERS = {answers};\n{FAKE_DOM}\n", serde_json::json!(path));
        for part in page.split("<script>").skip(1) {
            js.push_str(part.split("</script>").next().unwrap());
            js.push('\n');
        }
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("page.js");
        std::fs::write(&f, js).unwrap();
        let o = std::process::Command::new("node").env("TZ", "UTC").arg(&f).output().expect("node runs the page's scripts (it is in mf's CI image)");
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success(), "node: {}\n{out}", String::from_utf8_lossy(&o.stderr));
        let last = out.lines().last().unwrap_or_default();
        assert!(!out.contains("UNHANDLED"), "{out}");
        serde_json::from_str(last).unwrap_or_else(|e| panic!("{e}: {out}"))
    }

    #[test]
    fn the_queue_page_with_branches_waiting_and_none_under_test_draws_them_without_an_error() {
        // mf-7sx1: just queued, before the first step built a candidate, the batch is empty and
        // the branch waits for the next one: batchLine read the empty batch's last place and threw,
        // and the page drew nothing.
        let b = serde_json::json!({ "repo": "microforge", "ref": "refs/heads/agent/mf-1-x", "issue": "mf-1", "ci": "pass", "merge_queue": { "place": 1, "state": "waiting" } });
        let q = serde_json::json!({
            "places": [b],
            "batch": { "batch": [], "next": [{ "ref": "refs/heads/agent/mf-1-x", "place": 1 }], "batch_size": 4 },
            "waits": [{ "kind": "paused", "text": "The queue is paused by alex: a deploy. An owner resumes it.", "listed": true }],
        });
        let got = run_page(&super::queue_page(), "/ui/queue/microforge", serde_json::json!({ "/api/repos/microforge/merge-queue": q, "/api/ci/drain": {} }));
        let (body, sub, out) = (got["body"].as_str().unwrap(), got["sub"].as_str().unwrap(), got["out"].as_str().unwrap());
        assert_eq!(out, "", "no error: {got}");
        assert!(body.contains("The queue is paused by alex: a deploy."), "the pause, at the top: {got}");
        assert!(body.contains("Waiting 1 #1 agent/mf-1-x"), "the waiting branch, with no state and no issue its name says: {got}");
        assert!(!body.contains("Testing now") && !body.contains("waiting"), "nothing under test: {got}");
        assert!(sub.is_empty() && super::queue_page().contains("<p id=\"sub\" hidden></p>"), "the sections have the counts: {got}");
        snapshot("waiting-only", &super::queue_page(), &got);
    }

    /// The finished page as one self-contained HTML file (mf-vkss), for someone with a browser to
    /// look at or photograph: the drawn DOM in place of the page's empty elements, no scripts, and
    /// ma's and mf's CSS with the fonts inlined. Only when MF_PAGE_SNAPSHOTS names a directory.
    fn snapshot(name: &str, page: &str, got: &serde_json::Value) {
        let Ok(dir) = std::env::var("MF_PAGE_SNAPSHOTS") else { return };
        let mut html = page.to_string();
        while let Some(i) = html.find("<script>") {
            let j = html[i..].find("</script>").unwrap() + i + "</script>".len();
            html.replace_range(i..j, "");
        }
        for (id, e) in got["html"].as_object().unwrap() {
            let Some(at) = html.find(&format!(" id=\"{id}\"")) else { continue };
            let tag: String = html[html[..at].rfind('<').unwrap() + 1..at].to_string();
            let open = html[at..].find('>').unwrap() + at + 1;
            let close = html[open..].find(&format!("</{tag}>")).unwrap() + open;
            let inner = if id == "nav" { html[open..close].to_string() + e["inner"].as_str().unwrap() } else { e["inner"].as_str().unwrap().to_string() };
            html.replace_range(open..close, &inner);
            if !e["hidden"].as_bool().unwrap() {
                html = html.replacen(&format!(" id=\"{id}\" hidden>"), &format!(" id=\"{id}\">"), 1);
            }
        }
        let css = |path: &str| String::from_utf8(super::asset(path).unwrap().0.to_vec()).unwrap();
        let font = |f: &str| format!("url(\"data:font/woff2;base64,{}\")", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, super::asset(&format!("ma/fonts/{f}")).unwrap().0));
        let mut fonts = css("ma/styles/fonts.css");
        for &f in super::FONTS {
            fonts = fonts.replace(&format!("url(\"../fonts/{f}\")"), &font(f));
        }
        let ma = ["tokens", "base", "layout", "controls", "parts"].map(|f| css(&format!("ma/styles/{f}.css"))).join("\n");
        for (link, with) in [("ma/ma.css", format!("@layer ma.tokens, ma.base, ma.layout, ma.controls, ma.parts, ma.rooms;\n{fonts}\n{ma}")), ("ma/styles/rooms.css", css("ma/styles/rooms.css")), ("mf.css", css("mf.css"))] {
            let tag = format!("<link rel=\"stylesheet\" href=\"/ui/static/{link}\">");
            assert_eq!(html.matches(&tag).count(), 1, "{tag}");
            html = html.replace(&tag, &format!("<style>{with}</style>"));
        }
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(std::path::Path::new(&dir).join(format!("queue-{name}.html")), html).unwrap();
    }

    /// A queue answer for the page's tests (mf-vkss): `batch` under test (the last of them testing,
    /// in run 10234 since `since`), `next` waiting, each "agent/<name>".
    fn queue_answer(batch: &[&str], next: &[&str], since: &str) -> serde_json::Value {
        let full = |n: &str| format!("refs/heads/agent/{n}");
        let places: Vec<serde_json::Value> = batch.iter().chain(next).enumerate().map(|(i, n)| serde_json::json!({ "repo": "microforge", "ref": full(n), "issue": format!("mf-{}", i + 1), "ci": "pass", "threads_open": if n.len() > 40 { 2 } else { 0 }, "merge_queue": { "place": i + 1, "state": if i < batch.len() { "testing" } else { "waiting" } } })).collect();
        let k = batch.len();
        let in_batch: Vec<serde_json::Value> = batch.iter().enumerate().map(|(i, n)| {
            let testing = i + 1 == k;
            serde_json::json!({ "place": i + 1, "ref": full(n), "candidate": format!("{:040}", i + 1), "ci": null, "run": if testing { serde_json::json!(10234) } else { serde_json::json!(null) }, "state": if testing { "testing" } else { "in the batch" },
                "jobs": if testing { serde_json::json!([{ "job": "ci/test", "state": "running", "started": since, "box_started": since }, { "job": "ci/clippy", "state": "passed", "duration_s": 212 }]) } else { serde_json::json!([]) }, "why": "" })
        }).collect();
        let next: Vec<serde_json::Value> = next.iter().enumerate().map(|(i, n)| serde_json::json!({ "place": k + i + 1, "ref": full(n) })).collect();
        let testing = (k > 0).then(|| serde_json::json!({ "place": k, "ref": full(batch[k - 1]), "candidate": format!("{k:040}"), "half": null, "state": "testing" }));
        serde_json::json!({ "places": places, "batch": { "batch": in_batch, "batch_size": 4, "testing": testing, "bisect": null, "suspect": null, "next": next } })
    }

    /// The drain's answer as the queue page reads it, with the warm-base figures it no longer shows.
    fn drain_answer(extra: serde_json::Value) -> serde_json::Value {
        let mut d = serde_json::json!({ "draining": false, "running": [], "turn": null, "before_turn": 0, "waiting": [], "nodes_text": "CI avoids n2 (3 boxes died there)", "warm_sizes": "wicket tests/tests: 7.9 GB", "warm_text": "a warm base over 4 GiB" });
        d.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        d
    }

    fn queue_case(name: &str, q: serde_json::Value, d: serde_json::Value) -> serde_json::Value {
        let page = super::queue_page();
        let got = run_page(&page, "/ui/queue/microforge", serde_json::json!({ "/api/repos/microforge/merge-queue": q, "/api/ci/drain": d }));
        assert_eq!(got["out"], "", "no error: {got}");
        for gone in ["Warm", "warm", "7.9 GB", "CI avoids"] {
            assert!(!got.to_string().contains(gone), "{gone} left the queue page (mf-vkss): {got}");
        }
        snapshot(name, &page, &got);
        got
    }

    #[test]
    fn the_queue_page_says_what_is_tested_since_when_what_waits_and_nothing_held_up_when_nothing_is() {
        // mf-vkss (Alex, 2026-12-24): top to bottom, what is tested now and since when, what waits,
        // and only if something is held up one short line why. No warm-base lines.
        let since = (chrono::Utc::now() - chrono::Duration::minutes(8)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let at = chrono::DateTime::parse_from_rfc3339(&since).unwrap().format("%H:%M").to_string();
        let got = queue_case("batch-under-test", queue_answer(&["mf-1-a", "mf-2-b"], &["mf-3-c"], &since), drain_answer(serde_json::json!({})));
        let body = got["body"].as_str().unwrap();
        // Oval, 2026-12-24: one section, its run once with since when, each job its own row, and
        // the branches in that run with no state of their own; the repo only in the title.
        let want = format!("Testing now 2 Run 10234 , since {at} (8 min) ci/test running, 8 min ci/clippy passed, 4 min #1 agent/mf-1-a #2 agent/mf-2-b Waiting 1 #3 agent/mf-3-c");
        assert_eq!(body, want, "{got}");
        let html = got["html"]["body"]["inner"].as_str().unwrap();
        assert!(html.contains("<a href=\"/ui/ci/microforge/agent/mf-2-b?sha=0000000000000000000000000000000000000002\">Run 10234</a>"), "the run is the link: {html}");
        assert!(html.contains("class=\"mf-section\"") && !html.contains("ma-list-sub"), "no issue its branch's name says: {html}");
        assert_eq!(got["sub"], "", "the sections have the counts");
    }

    fn waited(kind: &str, text: &str, min_ago: i64, listed: bool) -> serde_json::Value {
        let since = (chrono::Utc::now() - chrono::Duration::minutes(min_ago)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        serde_json::json!({ "kind": kind, "text": text, "since": since, "listed": listed })
    }

    fn stuck_on(q: serde_json::Value, waits: serde_json::Value, branches: serde_json::Value, name: &str) -> serde_json::Value {
        let mut q = q;
        q.as_object_mut().unwrap().extend([("waits".to_string(), waits), ("branches".to_string(), branches)]);
        queue_case(name, q, drain_answer(serde_json::json!({})))
    }

    #[test]
    fn an_old_board_is_said_above_its_rows_with_its_day_and_a_drop_wears_its_triangle() {
        let since = (chrono::Utc::now() - chrono::Duration::minutes(8)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let mut q = queue_answer(&["mf-1-a"], &[], &since);
        q["stale_since"] = "2020-03-04T10:00:00Z".into();
        let branches = serde_json::json!([{ "ref": "refs/heads/agent/mf-6-f", "waits": [waited("dropped", "Dropped: it broke.", 30, true)] }]);
        let got = stuck_on(q, serde_json::json!([]), branches, "old-board");
        let body = got["body"].as_str().unwrap();
        let old = body.find("it shows how things stood at").unwrap_or_else(|| panic!("{got}"));
        assert!(old < body.find("agent/mf-6-f").unwrap() && body.contains(" on 4 Mar."), "{got}");
        assert!(got["html"]["body"]["inner"].as_str().unwrap().contains("s fail"), "{got}");
    }

    #[test]
    fn why_it_isnt_moving_names_nothing_of_a_repo_its_reader_cant_read() {
        // mf-pg06.8: the line for boxes and the drain are every repo's; the sentences of one repo
        // name no other. The API's answers, what `mf queue` prints of them and the page.
        let f = crate::testfx::fx();
        f.forge.repo_create(&f.owner, "hush").unwrap();
        let hush = f.forge.repo("hush").unwrap();
        let note = |bare: &std::path::Path, sha: &str, branch: &str| {
            let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({ "status": "pass", "run": 1, "sha": sha, "ref": format!("refs/heads/{branch}"), "started": "2026-12-26T10:00:00Z", "log": "", "jobs": [] })).unwrap();
            f.forge.write_ci_note(bare, &n).unwrap();
        };
        note(&f.bare, &f.commit("agent/seen", Some("main"), "seen"), "agent/seen");
        // The other repo's branch is committed in the work tree and put in that repo only.
        f.git(&["checkout", "-q", "-B", "agent/hush-branch", "main"]);
        f.git(&["commit", "-q", "--allow-empty", "-m", "hush"]);
        let fetched = crate::testfx::git_bounded(std::process::Command::new("git").arg("--git-dir").arg(&hush).args(["fetch", "-q"]).arg(f.d.path().join("w")).args(["main:refs/heads/main", "agent/hush-branch:refs/heads/agent/hush-branch"]));
        assert!(fetched.status.success(), "{}", String::from_utf8_lossy(&fetched.stderr));
        note(&hush, &f.git(&["rev-parse", "agent/hush-branch"]), "agent/hush-branch");
        let secret = f.forge.root.add_token("alex", crate::config::Role::Agent, &crate::config::NewToken { agent: Some("reader".into()), ..Default::default() }).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("DELETE FROM grants WHERE principal = 'reader'", []).unwrap();
        crate::grants::put(&c, &crate::grants::Grant { principal: "reader".into(), repo: "r".into(), role: crate::grants::GrantRole::Read, push: None, expires: None, created_by: "t".into(), created: String::new() }).unwrap();
        let forge = crate::forge::Forge::new(f.forge.root.clone());
        assert!(forge.queue_fresh(None).unwrap().to_string().contains("hush"), "the other repo has a row to leak");
        let url = crate::server::serve_here(forge);
        let get = |path: &str| -> serde_json::Value { serde_json::from_str(&ureq::get(&format!("{url}{path}")).set("Authorization", &format!("Bearer {secret}")).call().unwrap().into_string().unwrap()).unwrap() };
        let (board, queues, view) = (get("/api/queue?all=1"), get("/api/merge-queue"), get("/api/repos/r/merge-queue"));
        for answer in [&board, &queues, &view] {
            assert!(answer.to_string().contains("Ready to merge; nobody has queued it."), "a sentence is there: {answer}");
            assert!(!answer.to_string().contains("hush"), "{answer}");
        }
        let said = crate::client::queue::queue_by_issue(&board);
        assert!(said.contains("Ready to merge; nobody has queued it.") && !said.contains("hush"), "{said}");
        let page = run_page(&super::queue_page(), "/ui/queue/r", serde_json::json!({ "/api/repos/r/merge-queue": view }));
        assert!(page["body"].as_str().unwrap().contains("Ready to merge; nobody has queued it."), "{page}");
        assert!(!page.to_string().contains("hush"), "{page}");
    }

    #[test]
    fn the_queue_page_starts_with_why_it_isnt_moving_the_longest_wait_first() {
        // mf-pg06.8: the server's sentences at the top, the queue's first, then each held-up branch.
        let since = (chrono::Utc::now() - chrono::Duration::minutes(3)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let q = queue_answer(&["mf-1-a"], &["mf-2-b"], &since);
        let held = waited("paused", "The queue is paused by oval: the stall fix first. An owner resumes it.", 9, true);
        let branch = |n: &str, waits: serde_json::Value| serde_json::json!({ "ref": format!("refs/heads/agent/{n}"), "waits": waits });
        let got = stuck_on(
            q.clone(),
            serde_json::json!([held]),
            serde_json::json!([
                branch("mf-2-b", serde_json::json!([held])),
                branch("mf-6-f", serde_json::json!([waited("review", "Waits for a review; a reviewer's verdict moves it.", 30, true)])),
                branch("mf-7-g", serde_json::json!([waited("passkey", "Waits for a passkey: approve it on What needs you.", 120, true)])),
                branch("mf-8-h", serde_json::json!([waited("agent", "Waits for its agent: changes were requested.", 500, false)])),
            ]),
            "stuck",
        );
        let body = got["body"].as_str().unwrap();
        assert!(body.starts_with("Why isn't this moving? 3 The queue 9 min The queue is paused by oval: the stall fix first. An owner resumes it. agent/mf-7-g 2.0 h Waits for a passkey"), "{got}");
        assert!(body.find("agent/mf-7-g").unwrap() < body.find("agent/mf-6-f").unwrap(), "the longest wait first: {got}");
        assert_eq!(body.matches("The queue is paused").count(), 1, "said once, not per queued branch: {got}");
        assert!(!body.contains("changes were requested"), "its row's only: {got}");
        // Nothing held up: one short line. A board not built yet claims nothing.
        // One that waits behind the batch says nothing of being stuck; neither does one with a job
        // still without its box.
        let got = stuck_on(q.clone(), serde_json::json!([]), serde_json::json!([]), "behind-the-batch");
        assert!(!got["body"].as_str().unwrap().contains("stuck"), "{got}");
        let mut waiting = queue_answer(&["mf-1-a"], &[], &since);
        waiting["batch"]["batch"][0]["jobs"][0]["state"] = "queued for room".into();
        let got = stuck_on(waiting, serde_json::json!([]), serde_json::json!([]), "job-without-a-box");
        assert!(!got["body"].as_str().unwrap().contains("stuck"), "{got}");
        let got = stuck_on(queue_answer(&["mf-1-a"], &[], &since), serde_json::json!([]), serde_json::json!([]), "nothing-stuck");
        assert!(got["body"].as_str().unwrap().starts_with("Nothing is stuck. Testing now"), "{got}");
        // Each of these alone keeps it from saying so.
        for (name, change) in [("bisect", serde_json::json!({ "bisect": { "from": {}, "to": {} } })), ("suspect", serde_json::json!({ "suspect": { "place": 1, "ref": "refs/heads/agent/mf-1-a" } }))] {
            let mut q = queue_answer(&["mf-1-a"], &[], &since);
            for (k, v) in change.as_object().unwrap() {
                q["batch"][k] = v.clone();
            }
            let got = stuck_on(q, serde_json::json!([]), serde_json::json!([]), name);
            assert!(!got["body"].as_str().unwrap().contains("Nothing is stuck"), "{name}: {got}");
        }
        let got = stuck_on(queue_answer(&["mf-1-a"], &[], &since), serde_json::json!([]), serde_json::json!([branch("mf-1-a", serde_json::json!([waited("spool", "Waits for a CI worker.", 1, false)]))]), "a-wait-not-listed");
        assert!(!got["body"].as_str().unwrap().contains("Nothing is stuck"), "{got}");
        // Held over main, the batch says no drop and no next run.
        let mut broke = queue_answer(&["mf-1-a"], &[], &since);
        broke["batch"]["suspect"] = serde_json::json!({ "place": 1, "ref": "refs/heads/agent/mf-1-a" });
        broke["batch"]["batch"][0]["state"] = "failed".into();
        let got = stuck_on(broke.clone(), serde_json::json!([]), serde_json::json!([]), "broke");
        let body = got["body"].as_str().unwrap();
        assert!(body.contains("broke the batch") && body.contains("waits for a CI slot"), "{got}");
        let got = stuck_on(broke, serde_json::json!([waited("main", "Held: main fails the same way (run 9).", 3, true)]), serde_json::json!([]), "broke-held");
        let body = got["body"].as_str().unwrap();
        assert!(body.contains("Held: main fails") && !body.contains("broke the batch") && !body.contains("waits for a CI slot"), "{got}");
        // Nothing is under test then, so the list doesn't say it is.
        let mut none = queue_answer(&["mf-1-a"], &[], &since);
        none["batch"]["batch"][0]["state"] = "failed".into();
        let got = stuck_on(none, serde_json::json!([waited("main", "Held: main fails the same way (run 9).", 3, true)]), serde_json::json!([]), "held-none-under-test");
        let body = got["body"].as_str().unwrap();
        assert!(body.contains("In the queue 1") && !body.contains("Testing now"), "{got}");
        // Held with a run going all the same (--first): it is under test.
        let got = stuck_on(queue_answer(&["mf-1-a"], &[], &since), serde_json::json!([waited("main", "Held: main fails the same way (run 9).", 3, true)]), serde_json::json!([]), "held-one-under-test");
        assert!(got["body"].as_str().unwrap().contains("Testing now"), "{got}");
        // A long job's name may break after its "/" or "-".
        let mut long = queue_answer(&["mf-1-a"], &[], &since);
        long["batch"]["batch"][0]["jobs"][0]["job"] = "ci/integration-tests".into();
        let got = stuck_on(long, serde_json::json!([]), serde_json::json!([]), "long-job");
        assert!(got["html"]["body"]["inner"].as_str().unwrap().contains("ci/<wbr></wbr>integration-tests"), "{got}");
        let got = queue_case("board-not-built", q.clone(), drain_answer(serde_json::json!({})));
        assert!(!got["body"].as_str().unwrap().contains("stuck"), "{got}");
        // One branch is one row, its drop first, placed by the time its row says (the drop's).
        let two = serde_json::json!([branch("mf-1-a", serde_json::json!([waited("dropped", "The queue dropped it.", 1, true), waited("review", "Waits for a review.", 90, true)])), branch("mf-2-b", serde_json::json!([waited("draft", "A draft.", 30, true)]))]);
        let got = stuck_on(q.clone(), serde_json::json!([]), two, "one-branch-together");
        let body = got["body"].as_str().unwrap();
        let at = |s: &str| body.find(s).unwrap_or_else(|| panic!("{s}: {got}"));
        assert!(at("A draft.") < at("The queue dropped it.") && at("The queue dropped it.") < at("Waits for a review. For 1.5 h."), "{got}");
        // Past five, the rest behind one line.
        let many: Vec<serde_json::Value> = (1..=8).map(|i| branch(&format!("mf-{i}0-x"), serde_json::json!([waited("review", "Waits for a review; a reviewer's verdict moves it.", 100 - i, true)]))).collect();
        let got = stuck_on(q.clone(), serde_json::json!([]), serde_json::json!(many), "many-waits");
        let html = got["html"]["body"]["inner"].as_str().unwrap();
        assert!(got["body"].as_str().unwrap().starts_with("Why isn't this moving? 8"), "{got}");
        assert!(html.contains("3 more") && !html.contains("waiting less long"), "{got}");
    }

    #[test]
    fn a_failed_load_says_so_plainly_and_that_the_page_tries_again() {
        // mf-pg06.8: a load that fails, whatever the server said.
        for (page, path, said) in [(super::queue_page(), "/ui/queue/r", "Couldn't load the queue: "), (super::branches_page(), "/ui/branches/r", "Couldn't load the branches: ")] {
            let got = run_page(&page, path, serde_json::json!({}));
            let out = got["out"].as_str().unwrap();
            assert!(out.starts_with(said) && out.ends_with(". This page tries again every 10 seconds."), "{got}");
        }
    }

    #[test]
    fn the_branches_page_heads_a_row_dropped_or_held_by_threads_as_such() {
        let row = |name: &str, kind: &str| serde_json::json!({ "repo": "r", "ref": format!("refs/heads/agent/{name}"), "sha": "a1", "waiting_on": "merge", "why": "ready to merge", "waits": [{ "kind": kind, "text": format!("Said of {name}.") }] });
        let rows = serde_json::json!([row("gone", "dropped"), row("talk", "threads"), row("fine", "ready")]);
        let got = run_page(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": rows }));
        let body = got["body"].as_str().unwrap();
        for said in ["agent/gone dropped", "agent/talk threads open", "agent/fine ready to merge"] {
            assert!(body.contains(said), "{said}: {got}");
        }
    }

    #[test]
    fn an_approved_branch_asked_for_review_is_headed_by_what_holds_it_never_by_the_servers_green() {
        let row = |name: &str, waits: serde_json::Value| serde_json::json!({ "repo": "r", "ref": format!("refs/heads/agent/{name}"), "sha": "a1", "waiting_on": "merge", "requested": true, "requested_at": "2026-01-01T00:00:00Z", "why": "green: ready to merge", "waits": waits });
        let rows = serde_json::json!([
            row("talk", serde_json::json!([{ "kind": "ready", "text": "Said." }, { "kind": "threads", "text": "Held." }])),
            row("gone", serde_json::json!([{ "kind": "dropped", "text": "Dropped.", "commit": "abc123", "run": 4 }])),
            row("fine", serde_json::json!([])),
        ]);
        let got = run_page(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": rows }));
        let (body, html) = (got["body"].as_str().unwrap(), got["html"]["body"]["inner"].as_str().unwrap());
        for said in ["agent/talk threads open", "agent/gone dropped", "agent/fine ready to merge"] {
            assert_eq!(body.matches(said).count(), 1, "one row: {said}: {got}");
        }
        assert!(!body.contains("green:"), "{got}");
        assert!(got["sub"].as_str().unwrap().contains("0 waiting for CI, 3 with review requested, 0 with CI passed; 0 other"), "{got}");
        assert!(html.contains("?sha=abc123") && body.contains("Run 4"), "a dropped candidate's run is linked: {got}");
    }

    #[test]
    fn an_answered_request_no_longer_lists_a_branch_under_review_requested() {
        let row = |name: &str, on: &str| serde_json::json!({ "repo": "r", "ref": format!("refs/heads/agent/{name}"), "sha": "a1", "waiting_on": on, "requested": true, "requested_at": null });
        let rows = serde_json::json!([row("changes", "agent"), row("approved", "merge")]);
        let got = run_page(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": rows }));
        assert!(got["sub"].as_str().unwrap().contains("0 with review requested, 1 with CI passed; 1 other"), "{got}");
    }

    #[test]
    fn a_green_branch_a_passkey_holds_from_queueing_itself_is_not_waiting_for_ci() {
        let row = |name: &str, ci: &str, kind: &str| serde_json::json!({ "repo": "r", "ref": format!("refs/heads/agent/{name}"), "sha": "a1", "waiting_on": "ci", "ci": ci, "why": "queues when green (asked by x at t)", "waits": [{ "kind": kind, "text": "Said." }] });
        let rows = serde_json::json!([row("key", "pass", "passkey"), row("running", "running", "passkey")]);
        let got = run_page(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": rows }));
        assert!(got["sub"].as_str().unwrap().contains("1 waiting for CI, 0 with review requested, 1 with CI passed"), "{got}");
    }

    #[test]
    fn one_branch_is_one_row_with_its_sentences_below_each_other_and_their_runs_linked() {
        let branch = serde_json::json!([{ "ref": "refs/heads/agent/mf-1-a", "waits": [
            { "kind": "passed", "text": "Its test run passed (run 4).", "run": 4, "listed": true },
            { "kind": "dropped", "text": "Dropped.", "run": 5, "commit": "own456", "listed": true }] }]);
        let mut q = queue_answer(&[], &[], "2026-12-26T10:00:00Z");
        q["places"] = serde_json::json!([{ "repo": "r", "ref": "refs/heads/agent/mf-1-a", "candidate": "cand123" }]);
        let got = stuck_on(q, serde_json::json!([]), branch, "one-row");
        let (body, html) = (got["body"].as_str().unwrap(), got["html"]["body"]["inner"].as_str().unwrap());
        assert!(body.starts_with("Why isn't this moving? 1 "), "{got}");
        assert!(html.contains("?sha=cand123") && html.contains("?sha=own456"), "{got}");
    }

    #[test]
    fn a_job_row_says_its_machine_usual_time_and_limit_once() {
        let since = (chrono::Utc::now() - chrono::Duration::minutes(8)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let q = queue_answer(&["mf-1-a"], &[], &since);
        let mut w = waited("running", "ci/test runs on n2; usually 12 min. Its time limit ends it.", 8, false);
        w["job"] = "ci/test".into();
        w["until"] = "2026-12-26T12:16:00Z".into();
        let got = stuck_on(q.clone(), serde_json::json!([]), serde_json::json!([{ "ref": "refs/heads/agent/mf-1-a", "waits": [w.clone()] }]), "running-job");
        let body = got["body"].as_str().unwrap();
        assert!(body.contains("ci/test running, 8 min Runs on n2; usually 12 min. Its time limit ends it. Until 12:16."), "{got}");
        // A slow one is said at the top, so not again in its row.
        (w["kind"], w["listed"]) = ("slow".into(), true.into());
        let got = stuck_on(q, serde_json::json!([]), serde_json::json!([{ "ref": "refs/heads/agent/mf-1-a", "waits": [w] }]), "slow-job");
        assert_eq!(got["body"].as_str().unwrap().matches("runs on n2").count(), 1, "{got}");
    }

    #[test]
    fn the_queue_page_draws_long_branch_names_whole() {
        // mf-vkss: long names overflowed the box. The page draws them whole; ma's list wraps a row's
        // name, and mf.css lets a branch beside its threads, a section's title and a row's state wrap.
        let long = "mf-vkss-the-queue-page-shows-only-what-someone-looking-at-the-queue-can-use-and-nothing-else";
        let since = (chrono::Utc::now() - chrono::Duration::minutes(42)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let got = queue_case("long-names", queue_answer(&["mf-1-a", long], &[&format!("{long}-and-a-second-one")], &since), drain_answer(serde_json::json!({})));
        assert!(got["body"].as_str().unwrap().contains(&format!("agent/{long} 2 open threads")), "{got}");
        let css = include_str!("../assets/mf.css");
        assert!(css.contains(".branch > *, .ma-section-head > :is(h2, h3) { min-width: 0; overflow-wrap: anywhere; }"), "flex items may shrink below their longest word");
        assert!(css.contains(".ma-list-end .s { white-space: normal;"), "a row's state wraps at phone width");
    }

    #[test]
    fn the_queue_page_shows_a_failed_batchs_search_and_says_the_rest_once() {
        // Oval, 2026-12-24: the batch's runs are listed only while a failed batch is searched, each
        // run in the name column with what it tested; with no batch the rows keep their states.
        let since = (chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let mut q = queue_answer(&["mf-1-a", "mf-2-b", "mf-3-c", "mf-4-d"], &["mf-5-e"], &since);
        let b = &mut q["batch"];
        let mut jobs = b["batch"][3]["jobs"].take();
        jobs[0]["state"] = "running on GitHub".into(); // as mf-91te will say it
        b["batch"][3] = serde_json::json!({ "place": 4, "ref": "refs/heads/agent/mf-4-d", "candidate": format!("{:040}", 4), "run": 10230, "state": "failed", "jobs": [], "why": "" });
        b["batch"][1] = serde_json::json!({ "place": 2, "ref": "refs/heads/agent/mf-2-b", "candidate": format!("{:040}", 2), "run": 10235, "state": "testing", "jobs": jobs, "why": "" });
        b["testing"] = serde_json::json!({ "place": 2, "ref": "refs/heads/agent/mf-2-b", "candidate": format!("{:040}", 2), "state": "testing" });
        b["bisect"] = serde_json::json!({ "lo": 0, "hi": 2 });
        let got = queue_case("failed-batch-searched", q.clone(), drain_answer(serde_json::json!({})));
        let body = got["body"].as_str().unwrap();
        assert!(body.starts_with("Testing now 4 The batch of 4 failed; mf is finding which branch broke it. Run 10235 , testing #1-#2 , since"), "{got}");
        assert!(body.contains("ci/test running on GitHub, 5 min ci/clippy passed, 4 min"), "{got}");
        assert!(got["html"]["body"]["inner"].as_str().unwrap().contains("<span class=\"s running\">running on GitHub, 5\u{a0}min</span>"), "{got}");
        // The run still going is its own line above, not in what was tested.
        assert!(body.contains("#1 agent/mf-1-a #2 agent/mf-2-b #3 agent/mf-3-c not in this run #4 agent/mf-4-d not in this run The search 1 Run 10230 tested #1-#4 failed Waiting 1"), "{got}");
        // An ordinary batch has no search.
        q["batch"]["bisect"] = serde_json::Value::Null;
        let plain = run_page(&super::queue_page(), "/ui/queue/microforge", serde_json::json!({ "/api/repos/microforge/merge-queue": q.clone(), "/api/ci/drain": {} }));
        assert!(!plain["body"].as_str().unwrap().contains("The search"), "{plain}");
        // No batch: what is in the queue, each with its state; an empty queue says so.
        q["batch"] = serde_json::Value::Null;
        let none = run_page(&super::queue_page(), "/ui/queue/microforge", serde_json::json!({ "/api/repos/microforge/merge-queue": q, "/api/ci/drain": {} }));
        assert!(none["body"].as_str().unwrap().starts_with("In the queue 5 #1 agent/mf-1-a testing"), "{none}");
        let empty = run_page(&super::queue_page(), "/ui/queue/microforge", serde_json::json!({ "/api/repos/microforge/merge-queue": { "places": [] }, "/api/ci/drain": {} }));
        assert_eq!(empty["body"], "Nothing in the queue.", "{empty}");
        let built = run_page(&super::queue_page(), "/ui/queue/microforge", serde_json::json!({ "/api/repos/microforge/merge-queue": { "places": [], "waits": [], "branches": [] } }));
        assert_eq!(built["body"], "Nothing in the queue.", "one line: {built}");
        // Desktop and phone (Oval, 2026-12-24): rows start where their heading does, a plain row's
        // name beside its place and a job's beside its state.
        let css = include_str!("../assets/mf.css");
        assert!(super::queue_page().contains("<div id=\"body\" class=\"mf-flush\">") && css.contains(".mf-flush { --ma-list-id: 1 / 6;"), "counted from #body's first column");
        assert!(css.contains(".mf-flush li.mf-plain {") && css.contains(".mf-flush li.mf-jobrow {"), "no line with one short word on it");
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
        // mf-pftq: every font ma's css names is served, and none is left over in either direction.
        let fonts = include_str!("../assets/ma/styles/fonts.css");
        let named: std::collections::BTreeSet<&str> = fonts.split("url(\"../fonts/").skip(1).filter_map(|s| s.split('"').next()).collect();
        let in_dir: std::collections::BTreeSet<&str> = all.iter().filter_map(|f| f.strip_prefix("fonts/")).filter(|f| f.ends_with(".woff2")).collect();
        let served: std::collections::BTreeSet<&str> = super::FONTS.iter().copied().collect();
        assert_eq!(named, in_dir, "fonts.css names exactly the woff2 files in assets/ma/fonts");
        assert_eq!(served, in_dir, "we serve exactly those fonts");
        for f in &named {
            let (bytes, kind) = super::asset(&format!("ma/fonts/{f}")).unwrap_or_else(|| panic!("served: {f}"));
            assert_eq!(kind, "font/woff2");
            assert_eq!(bytes, std::fs::read(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/ma/fonts")).join(f)).unwrap());
        }
        assert!(super::asset("ma/fonts/Fraunces.woff2").is_none(), "the old fonts are gone");
    }
}
