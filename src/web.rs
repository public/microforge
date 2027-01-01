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
        "run-output.css" => (include_bytes!("../assets/run-output.css"), CSS),
        "highlight.js" => (include_bytes!("../assets/highlight.js"), JS),
        "log-parser.js" => (include_bytes!("../packages/term-log/log-parser.js"), JS),
        "run-output.js" => (include_bytes!("../assets/run-output.js"), JS),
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
<link rel="stylesheet" href="/ui/static/run-output.css">
<nav id="nav">{NAV_LOGO}</nav><h1 id="h">CI</h1><p id="sub"></p><div id="body"></div><p id="logbar" hidden></p><div id="logtools" hidden></div><div id="log" class="ma-dark log" hidden></div><div id="out"></div>
<script src="/ui/static/log-parser.js"></script><script src="/ui/static/run-output.js"></script>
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
// Runs GitHub Actions did on its own (mf-wtcx) are listed among mf's, in the same rows, each
// saying so. Every word of one is a stranger's, so it is only ever set as text.
const logHref = run => '/api/repos/' + encodeURIComponent(repo) + '/ci/log/' + run;
const ghMark = g => el('span', 'ran on GitHub (' + [g.workflow, g.event].filter(x => x).join(', ') + '), doesn\'t count toward a merge', 'dim');
// A link of its own inside a row that may itself be clicked.
const apart = a => {{ a.onclick = e => e.stopPropagation(); return a; }};
// A job of mf's on GitHub (mf-91te): the word and the link, or why it ran at mf's after all.
const ghJob = j => {{
  const g = j.github;
  if (!g) return '';
  if (g.home) return el('span', 'not on GitHub: ' + g.home, 'dim');
  const text = g.state === 'waiting' && live(j.status) ? 'waiting for GitHub' : 'GitHub';
  return g.link ? apart(link(g.link, text + ' \u2197')) : el('span', text, 'dim');
}};
const ghFacts = g => [g.head_repo ? el('span', 'from fork ' + g.head_repo) : '', g.link ? apart(link(g.link, 'open on GitHub \u2197')) : ''];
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
  const there = j.github && !j.github.home;
  if (j.status === 'running' && (j.box_started || (!there && j.started))) {{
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
  // Both are read before the page is drawn, so GitHub's runs never push mf's down later (mf-uaa4.1).
  const [bs, gh] = await Promise.all([
    get('/api/repos/' + encodeURIComponent(repo) + '/ci/branches'),
    get('/api/repos/' + encodeURIComponent(repo) + '/ci/github').catch(() => ({{ failed: true }})),
  ]);
  const branchHref = ref => '/ui/ci/' + encodeURIComponent(repo) + '/' + enc(short(ref));
  const mine = bs.map(b => ({{
    main: b.ref === 'refs/heads/main', live: live(b.status), at: Date.parse(b.started) || 0,
    row: {{
      key: [b.ref, (b.status || '') + ' ' + (b.sha || '')],
      name: link(branchHref(b.ref), short(b.ref)),
      end: status(b.status, b.warning_count),
      sub: [b.summary, b.started ? when(b.started) : ''],
    }},
  }}));
  // A branch's page shows the runs on its head: a fork's run, or an older commit's, has no page.
  const theirs = ((gh && gh.runs) || []).map(g => ({{
    main: false, live: false, at: Date.parse(g.started) || 0,
    row: {{
      key: ['gh ' + g.run, g.status],
      name: !g.head_repo && bs.some(b => b.ref === g.ref && b.sha === g.sha) ? link(branchHref(g.ref), short(g.ref)) : short(g.ref || ''),
      end: status(g.status),
      sub: [g.summary || '', g.started ? when(g.started) : '', ghMark(g), link(logHref(g.run), 'log of run ' + g.run), ...ghFacts(g)],
    }},
  }}));
  // As the server orders mf's own: main, then what is live, then the newest.
  const rows = [...mine, ...theirs].sort((a, b) => b.main - a.main || b.live - a.live || b.at - a.at).map(x => x.row);
  const sections = [mfSection(theirs.length ? 'Runs' : 'Branches', rows)];
  const trouble = gh && (gh.failed ? 'GitHub runs could not be read just now.' : gh.error && 'GitHub runs: ' + gh.error);
  if (trouble) sections.push(el('p', trouble, 'mf-line'));
  body.replaceChildren(...sections);
  settle(body);
  if (bs.some(b => live(b.status))) setTimeout(() => branches().catch(e => say(e.message)), 5000);
}}
let job = null, logTimer = null, runTimer = null, ci = null, imported = [], sha = '', es = null, esErrorTimer = null, logPollError = false;
const stopStream = () => {{ clearTimeout(esErrorTimer); esErrorTimer = null; if (es) {{ es.close(); es = null; }} }};
// The log (mf-ypd7) is run-output.js over log-parser.js: it appends what is new and leaves the rest.
// A line's link names its run and job, so it says the same line after a newer run.
const query = new URLSearchParams(location.search);
let pinned = Number(query.get('run')) || null;
if (query.get('job')) job = query.get('job');
let linked = /^#L(\d+)$/.exec(location.hash), shown = '', first = true;
const toolsEl = document.getElementById('logtools');
const view = new MfLogView(logEl, toolsEl, (j, n) => {{
  const q = new URLSearchParams({{ run: shownRun(), job: j }});
  if (only) q.set('sha', only);
  return location.pathname + '?' + q + '#L' + n;
}});
const shownRun = () => pinned || (ci && ci.run);
// The imported run whose log is shown, when it is one of GitHub's.
const theirs = () => imported.find(g => g.run === shownRun());
view.onPin = () => {{ pinned = shownRun(); }};
const logPath = () => '/api/repos/' + encodeURIComponent(repo) + '/ci/log/' + shownRun();
const jobsShown = () => (theirs() || ci || {{}}).jobs || [];
const jobOf = name => jobsShown().find(x => x.job === name);
// Whether what is shown can still grow.
const growing = () => {{
  if (!ci || shownRun() !== ci.run) return false;
  const j = job && jobOf(job);
  return live(j ? j.status : ci.status);
}};
// The whole log is every job's under a `===== <job>` header: each is a part of its own, so an
// earlier job's new output moves nothing below it.
function partsOf(text) {{
  if (job) return [[job, text]];
  const names = jobsShown().map(j => j.job).sort(), found = [];
  let from = 0;
  for (const name of names) {{
    const head = '===== ' + name + '\n', at = text.indexOf(head, from);
    if (at >= 0) {{ found.push([name, at, at + head.length]); from = at + head.length; }}
  }}
  const parts = [['', text.slice(0, found.length ? found[0][1] : text.length)]];
  found.forEach(([name, , start], i) => parts.push([name, text.slice(start, i + 1 < found.length ? found[i + 1][1] : text.length)]));
  return parts.filter(([name, t]) => name || t);
}}
// After new lines: the end followed, and once, the linked line or the failure brought into view.
function settleLog() {{
  view.changed();
  view.note(view.sections.some(s => s.raw) ? '' : growing() ? 'No output yet.' : 'No output.');
  if (linked) {{
    if (view.mark({{ job: job || '', n: Number(linked[1]) }})) linked = null;
    else if (!growing()) {{ say('The log has no line ' + linked[1] + '.'); linked = null; }}
    first = false;
  }} else if (first && view.sections.some(s => s.raw)) {{
    first = false;
    if (!growing()) view.jumpToFailure();
  }}
}}
function showText(text) {{
  const going = growing();
  for (const [name, part] of partsOf(text)) {{
    const s = view.section(name, job ? '' : name);
    // A character cut in two at the end waits for its other half.
    s.set(going ? part.replace(/\ufffd+$/, '') : part);
    const j = name && jobOf(name);
    if (!going || (j && !live(j.status))) s.finish();
  }}
  settleLog();
}}
// A running job's log streams in (mf-huo): one EventSource while it runs, each chunk appended;
// by polling otherwise (the whole log, a finished job, or no stream to be had).
async function showLog() {{
  clearTimeout(logTimer);
  // With no run of mf's and none of GitHub's chosen, there is no log to show.
  if (shownRun() == null) {{ logEl.hidden = toolsEl.hidden = true; shown = ''; return; }}
  const key = shownRun() + ' ' + (job || '');
  if (key !== shown) {{
    if (logPollError) {{ say(''); logPollError = false; }}
    stopStream(); view.clear(); shown = key; first = true;
    view.live = view.following = growing();
    if (linked) view.following = false;
    view.note('Loading the log…');
  }}
  view.live = growing();
  logEl.hidden = toolsEl.hidden = false;
  const sj = job && ci && shownRun() === ci.run ? jobOf(job) : null;
  if (es) return;
  if (sj && live(sj.status) && window.EventSource && !view.section(job).raw) {{
    const s = view.section(job);
    let frame = 0;
    es = new EventSource(logPath() + '/stream?job=' + encodeURIComponent(job) + '&sha=' + encodeURIComponent(sha));
    es.onmessage = ev => {{
      clearTimeout(esErrorTimer); esErrorTimer = null;
      s.feed(JSON.parse(ev.data), true);
      if (!frame) frame = requestAnimationFrame(() => {{ frame = 0; settleLog(); }});
    }};
    es.addEventListener('end', () => {{ stopStream(); run().catch(e => say(e.message)); }});
    es.addEventListener('timeout', () => {{ stopStream(); pollLog(); }});
    // Give EventSource time to resume from its last id, then fall back to snapshots if it stays
    // disconnected. A dead connection must not silently freeze a log that already had output.
    es.onerror = () => {{
      if (!s.raw) {{ stopStream(); pollLog(); }}
      else if (!esErrorTimer) esErrorTimer = setTimeout(() => {{ stopStream(); pollLog(); }}, 5000);
    }};
    return;
  }}
  await pollLog();
}}
async function pollLog() {{
  clearTimeout(logTimer); if (shownRun() == null) return;
  const key = shown;
  let text = null, failed = '';
  try {{ text = await get(logPath() + (job ? '?job=' + encodeURIComponent(job) : ''), true); }} catch (e) {{ failed = e.message; }}
  if (key !== shown) return;
  if (text !== null) {{
    if (logPollError) {{ say(''); logPollError = false; }}
    showText(text);
  }} else if (/^no log for /.test(failed) && !growing()) {{
    say(pinned ? 'Run ' + pinned + '\'s log is no longer kept.' : failed); logPollError = true;
  }} else if (!/^no log for /.test(failed)) {{
    say('The log could not be read: ' + failed); logPollError = true;
  }}
  if (text === null && !view.sections.some(s => s.raw)) view.note(growing() ? 'No output yet.' : '');
  if (growing()) logTimer = setTimeout(pollLog, 2000);
}}
// Another job, or the whole log: the newest run's again.
function choose(name, run_no) {{
  job = name; pinned = run_no || null; linked = null; stopStream(); say('');
  history.replaceState(history.state, '', location.pathname + (only ? '?sha=' + encodeURIComponent(only) : ''));
  run().catch(e => say(e.message));
}}
async function run() {{
  clearTimeout(runTimer);
  document.getElementById('h').textContent = branch + (only ? ': merge queue candidate' : '');
  const [st, ann] = await Promise.all([
    get('/api/repos/' + encodeURIComponent(repo) + '/ci?ref=' + encodeURIComponent(branch) + (only ? '&sha=' + encodeURIComponent(only) : '')),
    get('/api/repos/' + encodeURIComponent(repo) + '/ci/annotations?ref=' + encodeURIComponent(only || branch))
  ]);
  ci = st.ci; sha = st.sha || ''; imported = st.github_runs || [];
  const parts = [st.sha ? mfId((st.sha || '').slice(0, 12), st.sha) : '', ' ', status(ci && ci.status, ci ? warnCount(ci) : 0), ' ', st.waiting ? 'queued, not started yet: ' + st.waiting.said : ci ? (ci.summary || '') + (ci.run != null ? ' (run ' + ci.run + ')' : '') : 'no CI on this commit'];
  if (ci && ci.status === 'running' && ci.started) {{
    const left = leftOf(ci.started, st.typical);
    parts.push(' · ', el('span', 'running ' + took(secsSince(ci.started)) + (left ? ' · ' + left : ''), 'when'));
  }}
  // On their own line: a dot before them would be left at a wrapped line's end (mf-4rbn).
  parts.push(mfSpan('mf-jumps', [link('/ui/review/' + encodeURIComponent(repo) + '/' + enc(branch), 'Review'), ' · ', link('/ui/packages/' + encodeURIComponent(repo), 'Packages')]));
  sub.replaceChildren(...parts);
  const own = !theirs();
  const mine = ((ci && ci.jobs) || []).map(j => ({{
    name: j.job,
    row: {{
      cls: 'mf-job', on: own && job === j.job, click: () => choose(j.job),
      key: [j.job, (j.status || '') + ' ' + (j.started || j.box_started || '')],
      name: j.job, end: status(j.status, (j.warnings || []).length),
      sub: [j.summary || '', el('span', jobTiming(j, st.typical), 'when'), ghJob(j), ...attemptsOf(j)],
    }},
  }}));
  // A row's click is the mouse's way to a job's log; this link is the keyboard's (mf's own jobs
  // have "whole log" for that, which holds none of GitHub's).
  const jobLog = (g, j) => {{
    const a = link(logHref(g.run) + (j ? '?job=' + encodeURIComponent(j.job) : ''), 'log of run ' + g.run);
    a.onclick = e => {{ e.preventDefault(); e.stopPropagation(); choose(j ? j.job : null, g.run); }};
    return a;
  }};
  // GitHub's jobs on this commit, among mf's in name order. A run with none is a row of its own.
  const others = imported.flatMap(g => ((g.jobs || []).length ? g.jobs : [null]).map(j => {{
    const name = j ? j.job : g.workflow || 'run ' + g.run, x = j || g;
    return {{
      name,
      row: {{
        cls: 'mf-job', on: shownRun() === g.run && job === (j ? j.job : null), click: () => choose(j ? j.job : null, g.run),
        key: ['gh ' + g.run + ' ' + name, x.status],
        name, end: status(x.status),
        sub: [x.summary || '', el('span', jobTiming(x), 'when'), ghMark(g), jobLog(g, j), ...ghFacts(g)],
      }},
    }};
  }}));
  const jobs = [...mine, ...others].sort((a, b) => a.name < b.name ? -1 : a.name > b.name ? 1 : 0).map(x => x.row);
  const t = mfSection('Jobs', jobs, {{ count: jobs.length, empty: 'No jobs.' }});
  // The whole log is a link by the log, not a list row pretending to be a job (mf-lhk).
  if (shownRun() != null) {{
    const g = theirs(), parts = [];
    if (ci && ci.run != null) {{
      const whole = link('#', 'whole log'); whole.onclick = e => {{ e.preventDefault(); choose(null); }};
      if (!job && !g) whole.setAttribute('aria-current', 'page');
      parts.push(whole, el('span', ' · ', 'dim'));
    }}
    if (g) parts.push(el('span', 'showing ' + (job || 'every job') + ' of run ' + g.run + ', which ran on GitHub', 'dim'));
    else {{
      parts.push(el('span', job ? 'showing ' + job : imported.length ? 'every mf job\'s log' : 'every job\'s log', 'dim'));
      if (ci && pinned && pinned !== ci.run) parts.push(el('span', ' of run ' + pinned + ', not the newest (' + ci.run + ')', 'dim'));
    }}
    logBar.hidden = false; logBar.replaceChildren(...parts);
  }} else {{ logBar.hidden = true; logBar.replaceChildren(); }}
  const again = el('button', 'Run CI again'); again.disabled = !!(ci && live(ci.status));
  again.onclick = async () => {{ try {{ const r = await fetch('/api/repos/' + encodeURIComponent(repo) + '/ci/run', {{method: 'POST', headers: {{'content-type': 'application/json', 'X-MF-Page': '1'}}, body: JSON.stringify({{ref: branch}})}}); const j = await r.json(); if (!r.ok) throw new Error(j.error || r.status); say(j.queued ? 'Queued.' : 'It is already queued or running.'); runTimer = setTimeout(run, 1500); }} catch (e) {{ say('Not queued: ' + e.message); }} }};
  // The queue starts its candidate's runs itself.
  const notes = annotationBox(ann);
  body.replaceChildren(...(only ? [notes, t] : [notes, t, el('p'), again]).filter(x => x));
  // An open stream carries on across the run's refreshes; anything else adds what is new.
  await showLog();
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

/// `GET /ui/queue` and `/ui/queue/<repo>` (mf-gs3, mf-28z3): the repos and the size of each one's
/// merge queue, then one repo's queue. The queue page answers only what is being merged and what
/// is next: the branches under test now with an honest duration left, the branches next in line,
/// and — only when the queue itself is stuck — one sentence saying why, since when and who can fix
/// it. Jobs and boxes live on their run's page. A branch outside the queue is not here; when the
/// queue is empty, one line says so.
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
// An issue links to the repo's tracker when its .mf/config.toml names issue_url (mf-gs3).
// Only an http(s) address is linked: the template is the repo's config, never a script.
// A branch whose own name carries its issue does not repeat it beneath the name.
const named = b => { const i = (b.issue || '').replace(/[.*+?^${}()|[\]\\]/g, '\\$&'); return !!i && new RegExp('(^|[/_-])' + i + '($|[^A-Za-z0-9.])').test(short(b.ref)); };
const issueCell = b => b.issue && !named(b) ? (b.issue_url && /^https?:\/\//i.test(b.issue_url) ? link(b.issue_url, b.issue) : el('span', b.issue)) : '';
// A branch, and its review threads still to act on, when it has any (mf-t50.6).
const branchLink = b => {
  const a = link('/ui/ci/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)), short(b.ref));
  if (!b.threads_open) return a;
  const c = el('span', null, 'branch'); c.append(a, link('/ui/review/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)), b.threads_open + (b.threads_open === 1 ? ' open thread' : ' open threads'))); return c;
};
const keyOf = b => [b.repo + ' ' + b.ref, (b.ci || '') + ' ' + (b.merge_queue ? b.merge_queue.why || '' : '') + ' ' + (b.threads_open || 0)];
const final = s => /^(passed|pass|failed|fail|error|skipped)$/.test(s || '');
const secs = iso => Math.max(0, (Date.now() - Date.parse(iso)) / 1000);
// About how long the current run still needs, from the jobs' usual times (usual_s): never
// invented. The jobs run beside each other, so the longest remaining one is the best that can
// be said; left out when an unfinished job has no usual time or has not started in its box (its
// place in the order is unknown); once any is past its usual time, "longer than usual".
function estimate(jobs) {
  const open = (jobs || []).filter(j => !final(j.status) && !final(j.state));
  if (!open.length) return '';
  let left = 0;
  for (const j of open) {
    if (j.usual_s == null || j.usual_s <= 0 || !j.box_started) return '';
    const t = Date.parse(j.box_started);
    if (!Number.isFinite(t)) return '';
    const rem = j.usual_s - (Date.now() - t) / 1000;
    if (rem <= 0) return 'longer than usual';
    left = Math.max(left, rem);
  }
  return 'about ' + took(left) + ' left';
}
// The one sentence when the queue itself is stuck: why, since when, who can fix it. Nothing for a
// queue going as usual (a deploy's turn or a batch lingering for a branch about to finish).
function stopped(q, block, live, runEntry) {
  // main's own run waiting for a box is not the queue stuck (its waits carry "main: ").
  const own = (q.waits || []).filter(w => !(w.text || '').startsWith('main: '));
  const waits = own.filter(w => ['paused', 'drain', 'main'].includes(w.kind));
  if (waits.length) return { ...waits[0] };
  // Infrastructure errors held the queue: not testing, with the owner's command and since when
  // the queue first saw the candidate error (sent by the server; omitted when unknown).
  const held = (block && block.batch ? block.batch : []).find(e => /^held: errored on infrastructure/.test(e.why || ''));
  if (held) {
    const since = held.held_since && Date.parse(held.held_since) ? held.held_since : '';
    const text = 'The queue is held: ' + held.why.replace(/^held: /, '').replace(/\.?$/, '.');
    return since ? { kind: 'held', text, since } : { kind: 'held', text };
  }
  if (block && block.bisect) {
    const since = block.bisect.since ? { since: block.bisect.since } : {};
    return { kind: 'bisect', text: 'The batch failed; mf is finding which branch broke it, and that branch\'s agent can fix it.', ...since };
  }
  // No machine for long: a job of the run now, or (with no run going) a live branch's wait for
  // a box. Whoever reads it is told who can fix it.
  const long = w => w.since && (Date.now() - Date.parse(w.since)) / 1000 >= 300;
  const boxed = w => ['room', 'line', 'put_back', 'spool'].includes(w.kind) && long(w);
  const fix = t => t.replace(/\.$/, '') + '; an operator can free or add a machine.';
  if (runEntry) {
    const waiting = (runEntry.jobs || []).filter(j => /^queued for room\b/.test(j.state || '') && j.started && (Date.now() - Date.parse(j.started)) / 1000 >= 300);
    if (waiting.length) {
      const since = waiting.map(j => j.started).sort((a, b) => Date.parse(a) - Date.parse(b))[0];
      return { kind: 'room', text: 'A job waits for a box: no machine has room yet; mf keeps asking, and an operator can free or add one.', since };
    }
    return null;
  }
  const inQueue = new Set(live.map(b => b.ref));
  for (const b of q.branches || []) {
    if (!inQueue.has(b.ref)) continue;
    const w = (b.waits || []).find(boxed);
    if (w) return { ...w, text: fix(w.text) };
  }
  return null;
}
// Compare rendered content, not responses: elapsed times can change without a different
// response, and a reader opening a fold must not make the next poll look different.
let queueMarkup = null;
function renderQueue(nodes) {
  const body = document.getElementById('body'), draft = el('div');
  draft.append(...nodes);
  const markup = draft.innerHTML;
  if (markup === queueMarkup) return;
  const active = body.contains(document.activeElement) ? document.activeElement : null;
  const oldRows = [...body.querySelectorAll('[data-key]')];
  const row = active && active.closest('[data-key]');
  const key = row && row.dataset.key, index = oldRows.indexOf(row);
  const href = active && active.tagName === 'A' ? active.getAttribute('href') : null;
  const detail = active && active.closest('details');
  const detailIndex = detail && row ? [...row.querySelectorAll('details')].indexOf(detail) : -1;
  const rect = active && active.getBoundingClientRect();
  // A focused link can be offscreen while the reader looks elsewhere: only anchor a visible one.
  const top = rect && rect.bottom > 0 && rect.top < window.innerHeight && rect.right > 0 && rect.left < window.innerWidth ? rect.top : null;
  const scrollX = window.scrollX, scrollY = window.scrollY;
  // Fold state belongs to the row, not its former position in a section.
  const folds = oldRows.flatMap(r => [...r.querySelectorAll('details')].map((d, i) => [r.dataset.key, i, d.open]));
  body.replaceChildren(...draft.childNodes);
  queueMarkup = markup;
  const rows = [...body.querySelectorAll('[data-key]')];
  for (const [k, i, open] of folds) {
    const r = rows.find(x => x.dataset.key === k), d = r && r.querySelectorAll('details')[i];
    if (d) d.open = open;
  }
  if (active) {
    const same = rows.find(r => r.dataset.key === key);
    let target = null;
    if (href !== null && (same || !row)) target = [...(same || body).querySelectorAll('a')].find(a => a.getAttribute('href') === href);
    if (same && detailIndex >= 0 && active.tagName === 'SUMMARY') target = same.querySelectorAll('details')[detailIndex]?.querySelector('summary');
    const kept = !!target;
    // If a link or its row disappeared, put focus on a nearby row or the page heading.
    if (!target) target = (same || rows[Math.min(Math.max(index, 0), rows.length - 1)])?.querySelector('a, summary, button') || document.getElementById('h');
    if (target === document.getElementById('h')) target.tabIndex = -1;
    target.focus({ preventScroll: true });
    // Replacing the list may already clamp scrollY when rows above the target disappear.
    window.scrollTo(scrollX, kept && top !== null ? window.scrollY + target.getBoundingClientRect().top - top : scrollY);
  }
  settle(body);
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
    return { key: [r, String(n)], name: link('/ui/queue/' + encodeURIComponent(r), r), end: n + (n === 1 ? ' branch' : ' branches') };
  });
  const sub = document.getElementById('sub'), text = repos.length + (repos.length === 1 ? ' repo.' : ' repos.');
  if (sub.textContent !== text) sub.textContent = text;
  if (sub.hidden) sub.hidden = false;
  renderQueue([mfSection('Repos', rows)]);
}
async function drawQueue() {
  const heading = document.getElementById('h'), title = 'Queue: ' + repo;
  if (heading.textContent !== title) heading.textContent = title;
  const q = await get('/api/repos/' + encodeURIComponent(repo) + '/merge-queue');
  const live = ((q.places) || []).filter(p => !/^refs\/heads\/__dolt_/.test(p.ref)).sort((a, b) => a.merge_queue.place - b.merge_queue.place);
  const out = [];
  if (!live.length) {
    out.push(el('p', 'Nothing in the queue.', 'none'));
    renderQueue(out);
    return;
  }
  const block = q.batch && q.batch.batch ? q.batch : null;
  const byRef = new Map(live.map(b => [b.ref, b]));
  const runHref = e => '/ui/ci/' + encodeURIComponent(repo) + '/' + enc(short(e.ref)) + (e.candidate ? '?sha=' + e.candidate : '');
  const going = block ? block.batch.filter(e => e.run != null && !final(e.state) && !/^errored on infrastructure/.test(e.state || '')).sort((a, b) => b.place - a.place) : [];
  const runEntry = going[0] || null;
  const wait = stopped(q, block, live, runEntry);
  const inRun = runEntry ? block.batch.filter(e => e.place <= runEntry.place && byRef.has(e.ref)) : [];
  const inRunRefs = new Set(inRun.map(e => e.ref));
  // Testing now: the current run's line (the run's own page has its jobs and boxes), and the
  // branches under test, with an honest "about" left from their jobs' usual times.
  if (runEntry) {
    const rows = inRun.map(e => {
      const b = byRef.get(e.ref);
      return { key: keyOf(b), id: '#' + e.place, name: branchLink(b), sub: [issueCell(b)], cls: 'mf-plain' };
    });
    const line = el('p', null, 'mf-line');
    line.append(link(runHref(runEntry), 'Run ' + runEntry.run));
    const started = (runEntry.jobs || []).map(j => Date.parse(j.box_started || j.started || '')).filter(t => t > 0).sort((a, b) => a - b)[0];
    if (started) {
      const w = el('span', ' for ' + took((Date.now() - started) / 1000), 'when');
      w.title = 'started ' + fullWhen(started);
      line.append(w);
    }
    const left = estimate(runEntry.jobs);
    if (left) line.append(el('span', ' · ' + left, 'when'));
    for (const j of runEntry.jobs || []) {
      const g = j.github;
      if (!g || g.home) continue;
      // Only "GitHub" is the link: a line's link never wraps, and a job's name must.
      line.append(' · ', j.job + (g.state === 'waiting' && !final(j.state) ? ' waiting for ' : ' on '), g.link ? link(g.link, 'GitHub \u2197') : 'GitHub');
    }
    const box = el('section', null, 'mf-section');
    box.append(mfHead('Testing now', rows.length), line, mfList(rows));
    out.push(box);
  }
  // Next in line: approved and queued changes in their order, never one outside the queue.
  const next = live.filter(b => !inRunRefs.has(b.ref)).map(b => ({
    key: keyOf(b), id: '#' + b.merge_queue.place, name: branchLink(b), sub: [issueCell(b)], cls: 'mf-plain',
  }));
  if (next.length) out.push(mfSection('Next in line', next));
  // Stopped: only when the queue itself is stuck, one sentence with how long.
  if (wait) {
    const line = el('p', wait.text, 'mf-line');
    if (wait.since && Date.parse(wait.since)) {
      const w = el('span', ' For ' + took((Date.now() - Date.parse(wait.since)) / 1000) + '.', 'when');
      w.title = 'since ' + fullWhen(wait.since);
      line.append(w);
    }
    const box = el('section', null, 'mf-section');
    box.append(mfHead('Stopped'), line);
    out.unshift(box);
  }
  renderQueue(out);
}
// Live while it's looked at; a hidden tab doesn't poll, and catches up when shown again.
let timer = null;
const draw = () => repo ? drawQueue() : drawRepos();
const queueSay = text => { if (document.getElementById('out').textContent !== text) say(text); };
const tick = () => { clearTimeout(timer); timer = null; if (document.visibilityState !== 'visible') return; draw().then(() => queueSay('')).catch(e => queueSay('Couldn\'t load the queue: ' + e.message + '. This page tries again every 10 seconds.')).finally(() => { clearTimeout(timer); timer = setTimeout(tick, 10000); }); };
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
const named = b => { const i = (b.issue || '').replace(/[.*+?^${}()|[\]\\]/g, '\\$&'); return !!i && new RegExp('(^|[/_-])' + i + '($|[^A-Za-z0-9.])').test(short(b.ref)); };
const issueCell = b => b.issue && !named(b) ? (b.issue_url ? link(b.issue_url, b.issue) : b.issue) : '';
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
  const w = el('span', said, 'when'); w.title = [b.queued_at && 'queued ' + fullWhen(b.queued_at), b.ci_started && 'run started ' + fullWhen(b.ci_started), b.ci_running_since && 'box running since ' + fullWhen(b.ci_running_since)].filter(x => x).join('\n'); return w;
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
let foldOpen = false;
async function drawBranches() {
  document.getElementById('h').textContent = 'Branches: ' + repo;
  const queue = await get('/api/queue?repo=' + encodeURIComponent(repo) + '&all=1');
  const live = queue.filter(b => !/^refs\/heads\/__dolt_/.test(b.ref) && !b.merge_queue);
  // Queued when green and green already, a passkey holds it: its CI is over (mf-pg06.8).
  const passed = b => b.waiting_on === 'ci' && b.ci === 'pass' && (b.waits || []).some(w => w.kind === 'passkey');
  // A request stands for the branch until a verdict answers it (mf-a2w), oldest request first:
  // requested_at is set only while unanswered, requested for any request on the head.
  const review = live.filter(b => b.waiting_on === 'review' || b.requested_at).sort((a, b) => (a.requested_at || '').localeCompare(b.requested_at || ''));
  // What the queue did with it, or what holds it, over what else its state says (mf-pg06.8).
  const has = (b, kind) => (b.waits || []).some(w => w.kind === kind);
  // One row a branch (mf-pg06.8): one asked for review is listed there and nowhere else.
  const others = live.filter(b => !review.includes(b));
  // A branch the queue dropped is its agent's to move (or requeue), under that heading.
  const dropped = others.filter(b => has(b, 'dropped'));
  const rest = others.filter(b => !dropped.includes(b));
  const ci = rest.filter(b => (b.waiting_on === 'ci' && !passed(b)) || b.waiting_on === 'run').sort((a, b) => a.repo.localeCompare(b.repo));
  const green = rest.filter(b => b.waiting_on === 'merge' || passed(b));
  const agent = [...dropped, ...rest.filter(b => b.waiting_on === 'agent')];
  const pending = rest.filter(b => b.waiting_on === 'pending');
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
      if (w.link) s.append(' ', link(w.link, 'GitHub \u2197'));
      // A run that isn't the branch's own (a dropped candidate's): its link.
      if (w.commit) s.append(' ', link('/ui/ci/' + encodeURIComponent(b.repo) + '/' + enc(short(b.ref)) + '?sha=' + w.commit, 'Run ' + w.run));
      return s;
    });
  };
  const held = b => has(b, 'dropped') ? el('span', 'dropped', 's fail') : has(b, 'threads') ? el('span', 'threads open', 's open') : null;
  const ready = b => b.why === 'needs a passkey' || has(b, 'passkey') ? el('span', 'needs a passkey', 's open') : el('span', 'ready to merge', 's pass');
  // The sentence says who and since when; the state beside it is only its word.
  const stateCell = b => {
    const over = held(b) || (b.waiting_on === 'merge' ? ready(b) : null);
    if (over) return over;
    if (b.waiting_on === 'pending') { const p = el('span', 'working out', 's open'); p.title = word(b); return p; }
    const why = word(b) || 'review requested';
    const said = has(b, 'passkey') ? 'needs a passkey' : why.replace(/ \(asked by .*$/, '').replace(/^(review requested) .*$/, '$1');
    const span = el('span', said, 's open');
    if (said !== why) span.title = why;
    return span;
  };
  const greenEnd = b => held(b) || ready(b);
  // Untouched for over 3 days (mf-28z3): folded at the end; an unknown time, a queued branch or
  // one with a live passkey ask is current (the server sends no old last_touched for them).
  const untouched = b => {
    if (has(b, 'passkey') || !b.last_touched) return false;
    const t = Date.parse(b.last_touched);
    return t > 0 && Date.now() - t > 3 * 86400 * 1000;
  };
  const ciRow = b => ({
    key: [b.repo + ' ' + b.ref, (b.ci || '') + ' ' + (b.threads_open || 0)],
    name: branchLink(b), end: status(b.ci, b.warning_count), sub: [issueCell(b), ...waitCell(b), timing(b)],
  });
  const reviewRow = b => ({
    key: [b.repo + ' ' + b.ref, (b.why || '') + ' ' + (b.threads_open || 0)],
    name: branchLink(b), end: stateCell(b), sub: [issueCell(b), ...((b.waits || []).length ? waitCell(b) : []), b.waiting_on === 'ci' && !passed(b) ? timing(b) : ''],
  });
  const greenRow = b => ({
    key: [b.repo + ' ' + b.ref, 'ready to merge ' + (b.threads_open || 0)],
    name: branchLink(b), end: greenEnd(b), sub: [issueCell(b), ...waitCell(b)],
  });
  // A branch waiting on its agent (or the one being worked out against main) keeps its reason
  // here too (mf-28z3 review).
  const waitRow = b => ({
    key: [b.repo + ' ' + b.ref, (b.why || '') + ' ' + (b.threads_open || 0)],
    name: branchLink(b), end: stateCell(b), sub: [issueCell(b), ...waitCell(b)],
  });
  const old = b => ci.includes(b) ? ciRow(b) : review.includes(b) ? reviewRow(b) : green.includes(b) ? greenRow(b) : waitRow(b);
  const ciNow = ci.filter(b => !untouched(b)), reviewNow = review.filter(b => !untouched(b)), greenNow = green.filter(b => !untouched(b));
  const agentNow = agent.filter(b => !untouched(b)), pendingNow = pending.filter(b => !untouched(b));
  const folded = [...ci, ...review, ...green, ...agent, ...pending].filter(untouched).map(old);
  out.push(mfSection('Waiting for CI', ciNow.map(ciRow)));
  out.push(mfSection('Review requested', reviewNow.map(reviewRow)));
  out.push(mfSection('CI passed, not queued', greenNow.map(greenRow)));
  out.push(mfSection('Waiting on the agent', agentNow.map(waitRow)));
  if (pending.length) out.push(mfSection('Working out against main', pendingNow.map(waitRow)));
  if (folded.length) {
    const more = el('details', null, 'mf-more'); more.open = foldOpen;
    more.addEventListener('toggle', () => { foldOpen = more.open; });
    more.append(el('summary', 'Not touched for days, ' + folded.length), mfList(folded));
    out.push(more);
  }
  document.getElementById('sub').textContent = live.length + (live.length === 1 ? ' branch' : ' branches') + ' not in a merge queue: ' + ciNow.length + ' waiting for CI, ' + reviewNow.length + ' with review requested, ' + greenNow.length + ' with CI passed, ' + agentNow.length + ' waiting on the agent' + (pendingNow.length ? ', ' + pendingNow.length + ' being worked out against main' : '') + (folded.length ? '; ' + folded.length + ' not touched for days.' : '.');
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
    return { name: el('span', a.shown || a.action, 'mf-bytes'), sub: ['asked by ' + a.asked_by], actions: [go] };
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
    fn the_run_page_draws_a_jobs_name_whole_its_facts_apart_and_its_links_on_their_own_line() {
        // mf-4rbn: the drawn DOM, since the page's script names these.
        let st = serde_json::json!({ "sha": "0123456789abcdef", "ci": { "status": "fail", "jobs": [
            { "job": "ci/test_and_integration_checks", "status": "fail", "summary": "test_total failed", "duration_s": 5 },
        ] } });
        let got = run_page(&super::ci_page(), "/ui/ci/demo/agent/x", serde_json::json!({ "/api/repos/demo/ci": st, "/api/repos/demo/ci/annotations": {} }));
        assert_eq!(got["out"], "", "no error: {got}");
        let body = got["html"]["body"]["inner"].as_str().unwrap();
        assert!(body.contains("<span class=\"ma-list-name\">ci/test_and_integration_checks</span>") && !body.contains("ma-list-id"), "the name is the row's name, not its id: {body}");
        assert!(body.contains("<span class=\"ma-list-sub\"><span>test_total failed</span><span class=\"when\">"), "each fact is its own element: {body}");
        let sub = got["html"]["sub"]["inner"].as_str().unwrap();
        assert!(sub.contains("<span class=\"mf-jumps\"><a href=\"/ui/review/demo/agent/x\">Review</a> · <a href=\"/ui/packages/demo\">Packages</a></span>"), "{sub}");
        let css = include_str!("../assets/mf.css");
        assert!(css.contains(".mf-jumps { display: block; }"), "the links are on their own line");
        assert!(css.contains("#logbar { overflow-wrap: anywhere; }"), "the line naming the job whose log shows wraps a long name");
        assert!(css.contains(".mf-job { --ma-list-name: 2 / 9; --ma-list-end: 9 / 13; }"), "the state is beside the name on a phone");
    }

    /// The drawn page's body, one string per row.
    fn rows(got: &serde_json::Value) -> Vec<String> {
        assert_eq!(got["out"], "", "no error: {got}");
        got["html"]["body"]["inner"].as_str().unwrap().split("<li").skip(1).map(str::to_string).collect()
    }

    fn gh_run(run: u64, git_ref: &str, started: &str) -> serde_json::Value {
        serde_json::json!({ "source": "github", "run": run, "ref": git_ref, "sha": "aaaa", "workflow": "ci", "event": "push", "status": "fail",
            "summary": "1 job(s) failed", "started": started, "link": format!("https://github.com/o/r/actions/runs/{run}/attempts/1"),
            "jobs": [{ "job": "ci/lint", "status": "fail", "duration_s": 5 }] })
    }

    #[test]
    fn a_repos_page_lists_githubs_runs_among_mfs_marked_and_in_one_order() {
        let branches = serde_json::json!([
            { "ref": "refs/heads/main", "status": "pass", "started": "2026-12-01T00:00:00Z" },
            { "ref": "refs/heads/agent/new", "sha": "bbbb", "status": "pass", "started": "2026-12-29T03:00:00Z" },
            { "ref": "refs/heads/agent/old", "sha": "aaaa", "status": "pass", "started": "2026-12-29T01:00:00Z" },
            { "ref": "refs/heads/agent/never" },
        ]);
        let mut fork = gh_run(8, "refs/heads/agent/old", "2026-12-29T04:00:00Z");
        fork["head_repo"] = serde_json::json!("stranger/r");
        let github = serde_json::json!({ "github": "o/r", "runs": [fork, gh_run(7, "refs/heads/agent/old", "2026-12-29T02:00:00Z")] });
        let got = run_page(&super::ci_page(), "/ui/ci/demo", serde_json::json!({ "/api/repos/demo/ci/branches": branches, "/api/repos/demo/ci/github": github }));
        let got = rows(&got);
        // A run on an older commit than the branch's head is not on the branch's page.
        let mut moved = branches.clone();
        moved[2]["sha"] = serde_json::json!("cccc");
        let older = rows(&run_page(&super::ci_page(), "/ui/ci/demo", serde_json::json!({ "/api/repos/demo/ci/branches": moved, "/api/repos/demo/ci/github": github })));
        assert!(!older[3].contains("href=\"/ui/ci/demo/agent/old\""), "{}", older[3]);
        let names: Vec<&str> = got.iter().map(|r| ["main", "agent/new", "agent/old", "agent/never"].into_iter().find(|n| r.contains(&format!(">{n}<"))).unwrap()).collect();
        assert_eq!(names, ["main", "agent/old", "agent/new", "agent/old", "agent/old", "agent/never"], "{got:?}");
        let theirs: Vec<bool> = got.iter().map(|r| r.contains("ran on GitHub (ci, push), doesn't count toward a merge")).collect();
        assert_eq!(theirs, [false, true, false, true, false, false], "{got:?}");
        // The fork's branch is no branch of ours to link to.
        assert!(got[1].contains("from fork stranger/r") && !got[1].contains("href=\"/ui/ci/demo/agent/old\""), "{}", got[1]);
        assert!(got[3].contains("href=\"/ui/ci/demo/agent/old\""), "{}", got[3]);
        for needle in ["href=\"/api/repos/demo/ci/log/7\">log of run 7<", "href=\"https://github.com/o/r/actions/runs/7/attempts/1\">open on GitHub \u{2197}<"] {
            assert!(got[3].contains(needle), "{needle}: {}", got[3]);
        }
    }

    #[test]
    fn a_repos_page_is_mfs_own_list_when_github_gives_nothing() {
        let branches = serde_json::json!([{ "ref": "refs/heads/agent/x", "sha": "0123456789abcdef", "status": "pass" }]);
        for (github, said) in [
            (None, Some("GitHub runs could not be read just now.")),
            (Some(serde_json::json!({ "github": null, "runs": [] })), None),
            (Some(serde_json::json!({ "github": "o/r", "runs": [], "error": "Import failed; mf tries again." })), Some("GitHub runs: Import failed; mf tries again.")),
        ] {
            let mut answers = serde_json::json!({ "/api/repos/demo/ci/branches": branches });
            if let Some(g) = github {
                answers["/api/repos/demo/ci/github"] = g;
            }
            let got = run_page(&super::ci_page(), "/ui/ci/demo", answers);
            let body = got["body"].as_str().unwrap();
            assert!(body.contains("Branches") && body.contains("agent/x") && got["out"] == "", "{got}");
            assert_eq!(body.contains("GitHub"), said.is_some(), "{got}");
            assert!(said.is_none_or(|s| body.contains(s)), "{got}");
        }
    }

    /// The log viewer's part of the page, as far as a test needs it: what was shown, in `shownText`.
    const LOG_STUB: &str = r#"
const __fetch = globalThis.fetch;
globalThis.fetch = async path => path.includes('/ci/log/') ? { ok: true, status: 200, text: async () => 'log at ' + path } : __fetch(path);
globalThis.history = { state: null, replaceState() {} };
let shownText = '';
Object.assign(MfLogView.prototype, { sections: [], clear() {}, note() {}, changed() {}, jumpToFailure() {}, mark() {}, section() { return { set(t) { shownText = t; }, finish() {} }; } });
const rowNamed = n => document.getElementById('body').all().filter(e => e.tag === 'li').filter(li => li.all().some(e => e.className === 'ma-list-name' && e.textContent === n));
"#;

    #[test]
    fn a_branchs_jobs_list_holds_githubs_jobs_too_and_a_click_shows_theirs() {
        let native = serde_json::json!({ "status": "pass", "run": 9, "jobs": [{ "job": "ci/clippy", "status": "pass" }, { "job": "ci/test", "status": "pass" }] });
        let bare = serde_json::json!({ "source": "github", "run": 12, "workflow": "nightly", "event": "schedule", "status": "error", "jobs": [] });
        for ci in [native, serde_json::Value::Null] {
            let has = !ci.is_null();
            let st = serde_json::json!({ "sha": "0123456789abcdef", "ci": ci, "github_runs": [gh_run(11, "refs/heads/agent/x", "2026-12-29T02:00:00Z"), bare] });
            let click = format!("{LOG_STUB}later(() => {{ rowNamed('ci/lint')[0].all().find(e => e.tag === 'a' && e.textContent === 'log of run 11').onclick({{ preventDefault() {{}}, stopPropagation() {{}} }}); later(() => {{ console.error = 0; document.getElementById('out').textContent = ''; document.getElementById('sub').textContent = shownText; }}, 50); }}, 50);");
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            let got = run_page_at(&super::ci_page(), "/ui/ci/demo/agent/x", serde_json::json!({ "/api/repos/demo/ci": st, "/api/repos/demo/ci/annotations": {} }), &now, "UTC", &click);
            let drawn = rows(&got);
            let names: Vec<&str> = drawn.iter().map(|r| r.split("ma-list-name\">").nth(1).unwrap().split('<').next().unwrap()).collect();
            let want: &[&str] = if has { &["ci/clippy", "ci/lint", "ci/test", "nightly"] } else { &["ci/lint", "nightly"] };
            assert_eq!(names, want, "{got}");
            let lint = &drawn[names.iter().position(|n| *n == "ci/lint").unwrap()];
            assert!(lint.contains("ran on GitHub (ci, push), doesn't count toward a merge") && lint.contains("class=\"mf-job on\""), "{lint}");
            assert_eq!(got["sub"], "log at /api/repos/demo/ci/log/11?job=ci%2Flint", "{got}");
            assert!(lint.contains("href=\"/api/repos/demo/ci/log/11?job=ci%2Flint\">log of run 11<"), "{lint}");
            let bar = got["html"]["logbar"]["inner"].as_str().unwrap();
            assert!(bar.contains("showing ci/lint of run 11, which ran on GitHub") && bar.contains("whole log") == has, "{bar}");
        }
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

    /// mf-84n3: queue polls in a real browser, with only synthetic local data.
    #[test]
    fn the_queue_in_a_browser_keeps_focus_and_scroll_through_refresh() {
        use std::process::Command;
        let chrome = std::env::var("CHROME_PATH").ok().filter(|p| std::path::Path::new(p).exists())
            .or_else(|| ["chromium", "chromium-browser", "google-chrome"].iter().find(|b| Command::new(b).arg("--version").output().is_ok_and(|o| o.status.success())).map(|b| b.to_string()));
        let Some(chrome) = chrome else { eprintln!("SKIP: no Chromium here"); return };
        if Command::new("node").arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) { eprintln!("SKIP: no node here"); return; }
        let tmp = tempfile::tempdir().unwrap();
        let page = tmp.path().join("queue.html");
        std::fs::write(&page, super::queue_page()).unwrap();
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let out = Command::new("node").arg(repo.join("tests/queue_focus_probe.js")).arg(&page).arg(repo.join("assets")).arg(chrome).arg(tmp.path().join("profile")).output().unwrap();
        assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        print!("{}", String::from_utf8_lossy(&out.stdout));
    }

    /// mf-ypd7: a running job's log in Chromium (tests/log_viewer_probe.js): opened steps,
    /// selection and scroll stay through new output and a dropped stream; search, line links, a
    /// 50,000-line log and a phone's width. Runs where Chromium and Node are.
    #[test]
    fn the_ci_log_in_a_browser_keeps_what_the_reader_did() {
        use std::process::Command;
        let chrome = std::env::var("CHROME_PATH")
            .ok()
            .filter(|p| std::path::Path::new(p).exists())
            .or_else(|| ["chromium", "chromium-browser", "google-chrome"].iter().find(|b| Command::new(b).arg("--version").output().is_ok_and(|o| o.status.success())).map(|b| b.to_string()));
        let Some(chrome) = chrome else {
            eprintln!("SKIP: no Chromium here (CHROME_PATH): the CI log browser test is skipped");
            return;
        };
        if Command::new("node").arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("SKIP: no node here: the CI log browser test is skipped");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let page = tmp.path().join("ci.html");
        std::fs::write(&page, super::ci_page()).unwrap();
        // Real workflow::script output, including a missing newline and a long CR progress
        // line, exercises the exact runner-marker format the browser must recognize.
        let workflow = "jobs:\n  test:\n    steps:\n      - run: \"printf 'downloaded 100%%'\"\n      - run: \"printf 'a-very-long-progress-message-that-remains-after-carriage-return\\\\r'\"\n      - run: \"echo done\"\n";
        let jobs = crate::workflow::plan(&[("ci".into(), workflow.into())], "agent/x").unwrap();
        let script = crate::workflow::script(&jobs[0]);
        let log = Command::new("bash").args(["-c", &script]).env("MF_WORK", tmp.path()).output().unwrap();
        assert!(log.status.success(), "workflow fixture failed");
        let workflow_log = tmp.path().join("workflow.log");
        std::fs::write(&workflow_log, &log.stdout).unwrap();
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let out = Command::new("node").arg(repo.join("tests/log_viewer_probe.js")).arg(&page).arg(repo.join("assets")).arg(chrome).arg(tmp.path().join("profile")).arg(&workflow_log).output().unwrap();
        assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        print!("{}", String::from_utf8_lossy(&out.stdout));
    }

    #[test]
    fn the_ci_page_shows_the_log_with_its_parser_and_viewer() {
        // mf-ypd7: the two scripts are served and loaded, parser first; the log folds a passed
        // step and opens a failed one (mf-7n5), which the browser test above tries.
        let page = super::ci_page();
        let at = |s: &str| page.find(s).unwrap_or_else(|| panic!("the page has no {s}"));
        assert!(at("<script src=\"/ui/static/log-parser.js\">") < at("<script src=\"/ui/static/run-output.js\">"));
        assert!(at("<script src=\"/ui/static/run-output.js\">") < at("new MfLogView("));
        for name in ["log-parser.js", "run-output.js", "run-output.css"] {
            assert!(super::asset(name).is_some(), "{name} is served");
        }
        assert!(page.contains("/ui/static/run-output.css"));
        // EasyPrivacy blocks both script names, breaking the run log in common ad blockers.
        for name in ["log-view.js", "logview.js"] {
            assert!(super::asset(name).is_none(), "blocked name {name} must not be served");
            assert!(!page.contains(name), "blocked name {name} must not be loaded");
        }
        assert!(!page.contains("/ui/static/log-view.css"));
        assert!(!page.contains("400000"), "nothing of a log is cut");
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
        // mf-4rbn: a long test name, job name or file path wraps, never scrolls the page sideways.
        let css = include_str!("../assets/mf.css");
        assert!(css.contains("box-shadow: inset 0 -1px var(--ma-rule); overflow-wrap: anywhere; }"), "an annotation's words wrap anywhere");
        assert!(css.contains(".annotations .th-head > * { min-width: 0; }"), "its job and place may shrink below their longest word");
    }

    #[test]
    fn the_pages_show_a_passing_run_with_warnings_as_pass_with_warnings() {
        // mf-wqy.1: branches, queue and main need the count to label it, never treat it as a fail.
        for page in [super::ci_page(), super::branches_page()] {
            assert!(page.contains("pass with warnings"), "a page names the warning state");
            assert!(page.contains("warning_count"), "a page reads warning_count");
            assert!(page.contains("'s ' + (warn ? 'warn'"), "the warning word keeps a state shape");
        }
        let needs = super::needs_page();
        assert!(needs.contains("status(m.status, m.warning_count)"), "{needs}");
        let css = super::asset("mf.css").unwrap().0;
        assert!(String::from_utf8_lossy(css).contains(".s.warn"));
    }

    /// A small DOM for running a page's own scripts in node (mf-7sx1): elements with children,
    /// text, classes, dataset and the few queries the pages use; `fetch` answers from `ANSWERS`.
    /// After the page's first draw it prints `#body`'s and `#sub`'s text and `#out`'s (its error).
    const FAKE_DOM: &str = r#"
const __RealDate = Date;
class FakeDate extends __RealDate {
  constructor(...a) { if (a.length === 0) super(NOW); else super(...a); }
  static now() { return NOW; }
}
globalThis.Date = FakeDate;
class Node {}
class El extends Node {
  constructor(tag) { super(); this.tag = tag; this.kids = []; this.className = ''; this.dataset = {}; this.style = {}; this.text = null; this.parent = null; this._open = false; this._ev = {};
    Object.defineProperty(this, 'open', { get: () => this._open, set: v => { this._open = !!v; for (const f of this._ev.toggle || []) f(); }, configurable: true }); }
  get classList() { const e = this; return { add: c => { e.className = (e.className + ' ' + c).trim(); }, contains: c => e.className.split(' ').includes(c) }; }
  set textContent(t) { this.kids = []; this.text = String(t); }
  get textContent() { return (this.text || '') + this.kids.map((k, i) => (i && k.tag !== 'wbr' && this.kids[i - 1].tag !== 'wbr' ? ' ' : '') + k.textContent).join(''); }
  get innerHTML() { return this.inner(); }
  get childNodes() { return this.kids; }
  contains(n) { return this === n || this.all().includes(n); }
  append(...xs) { for (const x of xs) { const n = typeof x === 'string' ? new Text(x) : x; n.parent = this; this.kids.push(n); } }
  replaceChildren(...xs) { this.kids = []; this.text = null; this.append(...xs); }
  after(x) { const k = this.parent.kids; x.parent = this.parent; k.splice(k.indexOf(this) + 1, 0, x); }
  setAttribute(k, v) { this[k] = v; }
  addEventListener(type, fn) { (this._ev[type] = this._ev[type] || []).push(fn); }
  all() { return this.kids.flatMap(k => k instanceof El ? [k, ...k.all()] : []); }
  querySelector(q) { return this.querySelectorAll(q)[0] || null; }
  querySelectorAll(q) {
    if (q === '[data-key]') return this.all().filter(e => e.dataset.key !== undefined);
    if (q === 'details') return this.all().filter(e => e.tag === 'details');
    if (q.startsWith('.')) return this.all().filter(e => e.className.split(' ').includes(q.slice(1)));
    throw new Error('the fake DOM has no query ' + q);
  }
}
class Text extends Node { constructor(t) { super(); this.t = t; } get textContent() { return this.t; } }
// The drawn page as HTML (mf-vkss), for a snapshot someone can open in a browser.
const esc = t => String(t).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
El.prototype.inner = function () { return (this.text != null ? esc(this.text) : '') + this.kids.map(k => k instanceof El ? k.html() : esc(k.t)).join(''); };
El.prototype.html = function () {
  const a = [this.className && 'class="' + esc(this.className) + '"', this._open && 'open', ...Object.entries(this.dataset).map(([k, v]) => 'data-' + k + '="' + esc(v) + '"'),
    ...['href', 'title', 'aria-current'].filter(k => this[k] != null).map(k => k + '="' + esc(this[k]) + '"'), this.hidden && 'hidden'].filter(Boolean);
  return '<' + this.tag + (a.length ? ' ' + a.join(' ') : '') + '>' + this.inner() + '</' + this.tag + '>';
};
const byId = new Map();
globalThis.Node = Node;
globalThis.window = globalThis;
// The run page's log viewer is a script of its own, run in a real browser (log_viewer_probe.js).
// Here it is only made: a test of a run with a log would need more of it, and fails saying what.
globalThis.MfLogView = class {};
globalThis.addEventListener = () => {};
globalThis.sessionStorage = { getItem: () => null, setItem: () => {} };
globalThis.navigator = {};
globalThis.location = { pathname: PATH, href: PATH };
globalThis.document = {
  visibilityState: 'visible',
  body: new El('body'),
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
  const html = Object.fromEntries([...byId].map(([k, e]) => [k, { inner: e.inner(), hidden: !!e.hidden, disabled: !!e.disabled }]));
  console.log(JSON.stringify({ body: text('body'), sub: text('sub'), out: text('out'), html }));
}, 200);
"#;

    /// Runs `page`'s scripts in node on FAKE_DOM at `path` with a fixed clock `now` and browser
    /// zone `tz`; `extra` runs after the page's scripts (for a redraw or a toggle).
    fn run_page_at(page: &str, path: &str, answers: serde_json::Value, now: &str, tz: &str, extra: &str) -> serde_json::Value {
        let ms = chrono::DateTime::parse_from_rfc3339(now).expect("a fixed time").timestamp_millis();
        let mut js = format!("const PATH = {};\nconst ANSWERS = {answers};\nconst NOW = {ms};\n{FAKE_DOM}\n", serde_json::json!(path));
        for part in page.split("<script>").skip(1) {
            js.push_str(part.split("</script>").next().unwrap());
            js.push('\n');
        }
        js.push_str(extra);
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("page.js");
        std::fs::write(&f, js).unwrap();
        let o = std::process::Command::new("node").env("TZ", tz).arg(&f).output().expect("node runs the page's scripts (it is in mf's CI image)");
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success(), "node: {}\n{out}", String::from_utf8_lossy(&o.stderr));
        let last = out.lines().last().unwrap_or_default();
        assert!(!out.contains("UNHANDLED"), "{out}");
        serde_json::from_str(last).unwrap_or_else(|e| panic!("{e}: {out}"))
    }

    fn run_page(page: &str, path: &str, answers: serde_json::Value) -> serde_json::Value {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        run_page_at(page, path, answers, &now, "UTC", "")
    }

    const NOW: &str = "2026-12-26T12:00:00Z";

    fn ago(secs: i64) -> String {
        let now = chrono::DateTime::parse_from_rfc3339(NOW).unwrap().with_timezone(&chrono::Utc);
        (now - chrono::Duration::seconds(secs)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    fn waited(kind: &str, text: &str, secs_ago: i64) -> serde_json::Value {
        serde_json::json!({ "kind": kind, "text": text, "since": ago(secs_ago), "listed": true })
    }

    /// A queue answer for the page's tests: `batch` under test (the last of them testing, in run
    /// 10234 since `since`), `next` waiting, each "agent/<name>". The running job has no usual time
    /// until a test gives it one, so the page can't invent one.
    fn queue_answer(batch: &[&str], next: &[&str], since: &str) -> serde_json::Value {
        let full = |n: &str| format!("refs/heads/agent/{n}");
        let places: Vec<serde_json::Value> = batch.iter().chain(next).enumerate().map(|(i, n)| serde_json::json!({ "repo": "microforge", "ref": full(n), "issue": format!("mf-{}", i + 1), "ci": "pass", "threads_open": if n.len() > 40 { 2 } else { 0 }, "merge_queue": { "place": i + 1, "state": if i < batch.len() { "testing" } else { "waiting" } } })).collect();
        let k = batch.len();
        let in_batch: Vec<serde_json::Value> = batch.iter().enumerate().map(|(i, n)| {
            let testing = i + 1 == k;
            serde_json::json!({ "place": i + 1, "ref": full(n), "candidate": format!("{:040}", i + 1), "ci": if testing { serde_json::json!("running") } else { serde_json::json!(null) }, "run": if testing { serde_json::json!(10234) } else { serde_json::json!(null) }, "state": if testing { "running" } else { "in the batch" },
                "jobs": if testing { serde_json::json!([{ "job": "ci/test", "state": "running", "started": since, "box_started": since }, { "job": "ci/clippy", "state": "passed", "duration_s": 212 }]) } else { serde_json::json!([]) }, "why": "" })
        }).collect();
        let next: Vec<serde_json::Value> = next.iter().enumerate().map(|(i, n)| serde_json::json!({ "place": k + i + 1, "ref": full(n) })).collect();
        let testing = (k > 0).then(|| serde_json::json!({ "place": k, "ref": full(batch[k - 1]), "candidate": format!("{k:040}"), "half": null, "state": "running" }));
        serde_json::json!({ "places": places, "batch": { "batch": in_batch, "batch_size": 4, "testing": testing, "bisect": null, "suspect": null, "next": next } })
    }

    #[test]
    fn the_approval_page_disables_signing_and_explains_a_cut_or_unavailable_protected_diff() {
        let page = crate::passkeys::approve_page();
        let review = |diff: serde_json::Value, diff_cut: bool, hidden: serde_json::Value, diff_ok: bool, problem: serde_json::Value| {
            serde_json::json!({
                "repo": "r", "ref": "refs/heads/agent/x", "branch": "agent/x", "sha": "abc",
                "paths": [".mf/workflows/build.yml"], "diff": diff, "diff_cut": diff_cut,
                "diff_hidden_bytes": hidden, "diff_ok": diff_ok, "problem": problem,
                "title": "t", "author": "a", "commit_author": "a", "pushed_by": "a",
                "co_authors": [], "reviewer": null,
                "links": { "review": "http://localhost/ui/review/r/agent/x", "diff": "http://localhost/ui/review/r/agent/x" },
            })
        };
        let options = |r: serde_json::Value| serde_json::json!({
            "user": "alex", "action": "merge refs/heads/agent/x at abc into main of r", "state": "open",
            "message": null, "note": null, "current": null, "review": r,
        });

        let cut_problem = "Only the first 42 bytes of this protected diff are shown; 12345 bytes are not shown. This change has to be split to be approved.";
        let cut = options(review(serde_json::json!("diff --git a/x b/x\n+first part\n"), true, serde_json::json!(12345), false, serde_json::json!(cut_problem)));
        let got = run_page(&page, "/ui/approve/abc", serde_json::json!({ "/api/approvals/abc/options": cut }));
        let inner = got["html"]["review"]["inner"].as_str().unwrap();
        let callout = inner.find(cut_problem).unwrap_or_else(|| panic!("the cut callout is shown: {inner}"));
        let diff = inner.find("diff --git a/x b/x").unwrap_or_else(|| panic!("the first diff part is shown: {inner}"));
        assert!(callout < diff, "the cut callout is above the diff: {inner}");
        assert!(inner.contains("+first part"), "the first part stays readable: {inner}");
        assert!(!inner.contains("The diff is cut here"), "no muted line follows the diff: {inner}");
        assert_eq!(got["html"]["go"]["disabled"].as_bool(), Some(true), "the button is off: {got}");

        let err_problem = "mf can't show the protected change, so it can't be signed: git failed: simulated.";
        let err = options(review(serde_json::Value::Null, false, serde_json::Value::Null, false, serde_json::json!(err_problem)));
        let got = run_page(&page, "/ui/approve/abc", serde_json::json!({ "/api/approvals/abc/options": err }));
        let inner = got["html"]["review"]["inner"].as_str().unwrap();
        assert!(inner.contains(err_problem), "the problem callout is shown: {inner}");
        assert!(!inner.contains("<pre"), "no diff box holds the error text: {inner}");
        assert_eq!(got["html"]["go"]["disabled"].as_bool(), Some(true), "the button is off: {got}");

        let mut whole = options(review(serde_json::json!("diff --git a/x b/x\n+whole line"), false, serde_json::Value::Null, true, serde_json::Value::Null));
        let old = format!(".mf/workflows/{}/<b>build.yml", "a-long-directory/".repeat(15));
        let new = ".mf/workflows/retired/build.yml";
        let oid = "f".repeat(40);
        whole["review"]["moves"] = serde_json::json!(format!("From: {old:?}\nTo:   {new:?}\nBlob: {oid}  Mode: 100644\n\n"));
        let got = run_page(&page, "/ui/approve/abc", serde_json::json!({ "/api/approvals/abc/options": whole }));
        let inner = got["html"]["review"]["inner"].as_str().unwrap();
        let moved_from = inner.find(&old.replace("<b>", "&lt;b&gt;")).expect("the whole old path is literal text");
        let moved_to = inner.find(new).expect("the whole new path is shown");
        let blob = inner.find(&oid).expect("the whole blob id is shown");
        let patch = inner.find("+whole line</span>").expect("the patch is shown without an extra newline");
        assert!(moved_from < moved_to && moved_to < blob && blob < patch, "moves precede the patch: {inner}");
        assert_eq!(got["html"]["go"]["disabled"].as_bool(), Some(false), "a whole change can be signed: {got}");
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

    fn queue_got(q: serde_json::Value) -> serde_json::Value {
        let got = run_page_at(&super::queue_page(), "/ui/queue/microforge", serde_json::json!({ "/api/repos/microforge/merge-queue": q }), NOW, "UTC", "");
        assert_eq!(got["out"], "", "no error: {got}");
        got
    }

    #[test]
    fn the_queue_page_draws_only_what_is_merged_now_and_what_is_next() {
        // mf-28z3: one page, one answer: Testing now, Next in line, Stopped only when stuck.
        let page = super::queue_page();
        assert!(page.contains("const q = await get('/api/repos/' + encodeURIComponent(repo) + '/merge-queue');"), "one repo asks its merge queue");
        assert!(!page.contains("/api/queue") && !page.contains("/api/ci/drain"), "nothing from the branch board or the drain");
        assert!(page.contains("mfHead('Testing now'") && page.contains("mfSection('Next in line'"));
        assert!(!page.contains("Why isn't this moving?") && !page.contains("Nothing is stuck.") && !page.contains("'In the queue'") && !page.contains("'The search'") && !page.contains("jobRow(") && !page.contains("batchLine(") && !page.contains("mf queue release") && !page.contains("clock("), "the old sections and their code are gone: {page}");
        let since = ago(8 * 60);
        let mut q = queue_answer(&["mf-1-a", "mf-2-b"], &["mf-3-c"], &since);
        q["batch"]["batch"][1]["jobs"][0]["usual_s"] = 900.into();
        let got = queue_got(q);
        snapshot("batch-under-test", &page, &got);
        let body = got["body"].as_str().unwrap();
        assert_eq!(body, "Testing now 2 Run 10234 for 8 min · about 7 min left #1 agent/mf-1-a #2 agent/mf-2-b Next in line 1 #3 agent/mf-3-c", "{got}");
        let html = got["html"]["body"]["inner"].as_str().unwrap();
        assert!(html.contains("<a href=\"/ui/ci/microforge/agent/mf-2-b?sha=0000000000000000000000000000000000000002\">Run 10234</a>"), "the run is the link: {html}");
        assert!(html.contains("title=\"started Dec 26, 2026, 11:52 UTC\""), "the full time with its zone in the title: {html}");
        assert!(!body.contains("ci/test") && !body.contains("ci/clippy") && !body.contains("running") && !body.contains("passed"), "jobs and boxes live on the run's page: {got}");
        assert!(!body.contains("Why isn't this moving?") && !body.contains("Nothing is stuck") && !body.contains("Stopped"), "{got}");
        // A branch outside the queue never appears, even if the branch board sent it.
        let mut q = queue_answer(&["mf-1-a"], &["mf-2-b"], &since);
        q["branches"] = serde_json::json!([{ "ref": "refs/heads/agent/outside", "waits": [waited("review", "Waits for a review.", 120)] }]);
        let got = queue_got(q);
        assert!(!got.to_string().contains("outside"), "a branch outside the queue is not on this page: {got}");
        // Empty: one line, no sections and nothing else.
        for q in [serde_json::json!({ "places": [] }), serde_json::json!({ "places": [], "waits": [waited("paused", "The queue is paused.", 600)], "branches": [] })] {
            let got = queue_got(q);
            snapshot("empty", &page, &got);
            assert_eq!(got["body"], "Nothing in the queue.", "{got}");
            assert_eq!(got["html"]["body"]["inner"], "<p class=\"none\">Nothing in the queue.</p>", "one line only: {got}");
        }
        // A batch entry whose ref is not among the live places is ignored, not drawn or an error.
        let since = ago(8 * 60);
        let mut q = queue_answer(&["mf-1-a"], &["mf-2-b"], &since);
        q["batch"]["batch"].as_array_mut().unwrap().push(serde_json::json!({
            "place": 1, "ref": "refs/heads/agent/outside", "candidate": "out", "ci": null, "run": null,
            "state": "in the batch", "jobs": [], "why": ""
        }));
        let got = queue_got(q);
        assert_eq!(got["body"], "Testing now 1 Run 10234 for 8 min #1 agent/mf-1-a Next in line 1 #2 agent/mf-2-b", "{got}");
        assert!(!got.to_string().contains("outside"), "an entry outside places never appears: {got}");
    }

    #[test]
    fn the_queue_page_says_about_how_long_is_left_only_from_usual_times() {
        // mf-28z3: honest "about" from usual_s, omitted if unknown, "longer than usual" past it.
        let since = ago(8 * 60);
        let mut q = queue_answer(&["mf-1-a"], &[], &since);
        q["batch"]["batch"][0]["jobs"][0]["usual_s"] = 900.into(); // 15 min usual, 8 min elapsed
        assert!(queue_got(q)["body"].as_str().unwrap().contains("for 8 min · about 7 min left"));
        // Past its usual time: longer than usual, never a negative or invented time.
        let mut q = queue_answer(&["mf-1-a"], &[], &ago(20 * 60));
        q["batch"]["batch"][0]["jobs"][0]["usual_s"] = 900.into();
        let body = queue_got(q)["body"].as_str().unwrap().to_string();
        assert!(body.contains("for 20 min · longer than usual") && !body.contains("about"), "{body}");
        // No usual_s: no estimate at all.
        let mut q = queue_answer(&["mf-1-a"], &[], &since);
        q["batch"]["batch"][0]["jobs"][1]["state"] = "queued".into();
        let body = queue_got(q)["body"].as_str().unwrap().to_string();
        assert!(body.contains("Run 10234 for 8 min") && !body.contains("about") && !body.contains("longer than usual"), "{body}");
        // Jobs run side by side: the longest remaining one, never their sum.
        let mut q = queue_answer(&["mf-1-a"], &[], &since);
        q["batch"]["batch"][0]["jobs"][0]["usual_s"] = 900.into(); // 15 min usual, 8 min elapsed: 7 left
        q["batch"]["batch"][0]["jobs"][1] = serde_json::json!({ "job": "ci/clippy", "state": "running", "started": since, "box_started": since, "usual_s": 1200 }); // 12 left
        let body = queue_got(q)["body"].as_str().unwrap().to_string();
        assert!(body.contains("about 12 min left") && !body.contains("about 19 min left"), "the longest remaining, not the sum: {body}");
        let mut q = queue_answer(&["mf-1-a"], &[], &since);
        q["batch"]["batch"][0]["jobs"][0]["usual_s"] = 900.into();
        q["batch"]["batch"][0]["jobs"][1] = serde_json::json!({ "job": "ci/clippy", "state": "running", "started": since, "box_started": since, "usual_s": 900 });
        let body = queue_got(q)["body"].as_str().unwrap().to_string();
        assert!(body.contains("about 7 min left") && !body.contains("about 14 min left"), "same usual times are not doubled: {body}");
        // One past its usual time makes the whole run longer than usual.
        let mut q = queue_answer(&["mf-1-a"], &[], &since);
        q["batch"]["batch"][0]["jobs"][0]["usual_s"] = 300.into(); // 5 min usual, 8 elapsed
        q["batch"]["batch"][0]["jobs"][1] = serde_json::json!({ "job": "ci/clippy", "state": "running", "started": since, "box_started": since, "usual_s": 1800 });
        let body = queue_got(q)["body"].as_str().unwrap().to_string();
        assert!(body.contains("longer than usual") && !body.contains("about"), "one overdue job is not averaged away: {body}");
        // A queued job has not started in its box: its place in the order is unknown, so no estimate.
        let mut q = queue_answer(&["mf-1-a"], &[], &since);
        q["batch"]["batch"][0]["jobs"][0]["usual_s"] = 900.into();
        q["batch"]["batch"][0]["jobs"][1] = serde_json::json!({ "job": "ci/queued", "state": "queued", "usual_s": 600 });
        let body = queue_got(q)["body"].as_str().unwrap().to_string();
        assert!(!body.contains("about") && !body.contains("longer than usual"), "a not-started job omits the whole estimate: {body}");
        // An open job with no usual time omits the whole estimate.
        let mut q = queue_answer(&["mf-1-a"], &[], &since);
        q["batch"]["batch"][0]["jobs"][0]["usual_s"] = 900.into();
        q["batch"]["batch"][0]["jobs"][1] = serde_json::json!({ "job": "ci/unknown", "state": "running", "started": since, "box_started": since });
        let body = queue_got(q)["body"].as_str().unwrap().to_string();
        assert!(!body.contains("about") && !body.contains("longer than usual"), "one unknown job omits the whole estimate: {body}");
    }

    #[test]
    fn the_queue_page_draws_the_run_batch_block_sends() {
        // mf-28z3 review M10: batch_block sends the running candidate's state as its note's
        // status ("running") with a run, not "testing".
        let full = "refs/heads/agent/mf-1-a".to_string();
        let cand = "a".repeat(40);
        let since = ago(8 * 60);
        let entry = crate::merge_queue::Entry {
            repo: "microforge".into(), git_ref: full.clone(), by: "alex".into(), on_behalf_of: None, added: since.clone(),
            state: "rebased".into(), why: String::new(), sha: Some(cand.clone()), base: None, head: Some("b".repeat(40)), approved: None,
            retests: 0, died: 0, id: 1, first: false,
        };
        let note: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "running", "run": 4, "sha": cand, "ref": full, "started": since, "log": "",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "running", "started": since, "box_started": since }]
        }))
        .unwrap();
        let notes = std::collections::HashMap::from([(cand, note)]);
        let block = crate::merge_queue::batch_block("microforge", &[("microforge".into(), full.clone(), 1, entry)], &notes, 4);
        assert_eq!(block["batch"][0]["state"], "running", "the server's shape: {block}");
        let q = serde_json::json!({
            "places": [{ "repo": "microforge", "ref": full, "issue": "mf-1", "ci": "running", "merge_queue": { "place": 1, "state": "rebased", "why": "" } }],
            "batch": block
        });
        let got = queue_got(q);
        let body = got["body"].as_str().unwrap();
        assert!(body.contains("Testing now 1 Run 4 for 8 min #1 agent/mf-1-a"), "the running run is Testing now: {got}");
        assert!(!body.contains("Next in line"), "the testing branch is not listed as next: {got}");
    }

    #[test]
    fn the_queue_page_puts_next_in_line_in_place_order() {
        let since = ago(8 * 60);
        let mut q = queue_answer(&["mf-1-a"], &["mf-3-c", "mf-2-b"], &since);
        // Places out of array order still read by place; the testing one is not repeated in Next.
        q["places"] = serde_json::json!([
            { "repo": "microforge", "ref": "refs/heads/agent/mf-2-b", "issue": "mf-2", "ci": "pass", "merge_queue": { "place": 2, "state": "waiting" } },
            { "repo": "microforge", "ref": "refs/heads/agent/mf-1-a", "issue": "mf-1", "ci": "pass", "merge_queue": { "place": 1, "state": "testing" } },
            { "repo": "microforge", "ref": "refs/heads/agent/mf-3-c", "issue": "mf-3", "ci": "pass", "merge_queue": { "place": 3, "state": "waiting" } },
        ]);
        let body = queue_got(q);
        let body = body["body"].as_str().unwrap();
        assert!(body.contains("Testing now 1 Run 10234 for 8 min #1 agent/mf-1-a Next in line 2 #2 agent/mf-2-b #3 agent/mf-3-c"), "{body}");
        assert_eq!(body.matches("agent/mf-1-a").count(), 1, "the testing branch is not repeated in Next: {body}");
    }

    #[test]
    fn the_queue_page_is_stopped_only_when_the_queue_itself_is_stuck() {
        let since = ago(8 * 60);
        let base = || queue_answer(&["mf-1-a"], &[], &since);
        // Ordinary going: no Stopped and no "nothing is stuck" line.
        let got = queue_got(base());
        assert!(!got["body"].as_str().unwrap().contains("Stopped"), "{got}");
        // Paused, drain and main held: the queue's own sentences first, with how long and the zone
        // in the title; main's prefix is dropped here.
        for (kind, text, want) in [
            ("paused", "The queue is paused by alex: a deploy. An owner resumes it.", "The queue is paused by alex: a deploy. An owner resumes it."),
            ("drain", "CI is draining for a deploy; it resumes afterwards.", "CI is draining for a deploy; it resumes afterwards."),
            ("main", "Held: main fails the same way (run 9).", "Held: main fails the same way (run 9)."),
        ] {
            let mut q = base();
            let mut w = waited(kind, text, 9 * 60);
            w["since"] = ago(9 * 60).into();
            q["waits"] = serde_json::json!([w]);
            let got = queue_got(q);
            let body = got["body"].as_str().unwrap();
            assert!(body.starts_with(&format!("Stopped {want} For 9 min. Testing now 1 Run 10234 for 8 min #1 agent/mf-1-a")), "{kind}: {got}");
            assert!(!body.contains("main: "), "the prefix belongs to the server: {got}");
            let html = got["html"]["body"]["inner"].as_str().unwrap();
            assert!(html.contains("title=\"since Dec 26, 2026, 11:51 UTC\""), "{kind}: {html}");
        }
        // A batch being searched: one sentence, with since from the bisect itself.
        let mut q = base();
        q["batch"]["batch_size"] = 8.into();
        q["batch"]["bisect"] = serde_json::json!({ "lo": 0, "hi": 2, "since": ago(10 * 60) });
        let got = queue_got(q);
        let body = got["body"].as_str().unwrap();
        assert!(body.starts_with("Stopped The batch failed; mf is finding which branch broke it, and that branch's agent can fix it. For 10 min. Testing now 1 Run 10234 for 8 min #1 agent/mf-1-a"), "{got}");
        assert!(!body.contains("batch of") && !body.contains("mf queue release") && !body.contains("The search"), "the sentence counts no batch and offers no command that does not work during a search: {got}");
        // Held by infrastructure errors: no Testing now, one Stopped sentence with the why, the
        // owner's command and since the queue first saw the candidate error.
        let mut q = queue_answer(&["mf-1-a"], &[], &since);
        q["batch"]["batch"][0]["state"] = "errored on infrastructure: run again".into();
        q["batch"]["batch"][0]["run"] = 5.into();
        q["batch"]["batch"][0]["why"] = "held: errored on infrastructure 4 times (last run 5: ci/test error: boom); next try at 11:30 UTC, or on main moving, or an owner's `mf queue release --rerun -m <why>`".into();
        let mut job = q["batch"]["batch"][0]["jobs"][0].clone();
        job["started"] = ago(15 * 60).into();
        job["box_started"] = ago(15 * 60).into();
        job["duration_s"] = 60.into();
        q["batch"]["batch"][0]["jobs"] = serde_json::json!([job]);
        q["batch"]["testing"] = serde_json::Value::Null;
        q["batch"]["batch"][0]["held_since"] = ago(2 * 60 * 60).into();
        let got = queue_got(q.clone());
        let body = got["body"].as_str().unwrap();
        assert!(!body.contains("Testing now"), "nothing is running while held: {got}");
        assert!(body.starts_with("Stopped The queue is held: errored on infrastructure 4 times (last run 5: ci/test error: boom); next try at 11:30 UTC, or on main moving, or an owner's `mf queue release --rerun -m <why>`. For 2.0 h."), "{got}");
        // Without a known first-held time, no "For" is invented.
        q["batch"]["batch"][0].as_object_mut().unwrap().remove("held_since");
        let got = queue_got(q);
        let body = got["body"].as_str().unwrap();
        assert!(body.starts_with("Stopped The queue is held:") && !body.contains(" For "), "unknown since is left out: {got}");
        // No machine for long: main's own box wait is ignored while our run goes; a job of the
        // run waiting for room is the queue's stuck sentence and names who can fix it.
        let mut q = base();
        q["waits"] = serde_json::json!([waited("room", "main: Waits for a box: no node has room yet.", 6 * 60)]);
        assert!(!queue_got(q)["body"].as_str().unwrap().contains("Stopped"), "main's own box wait is not the queue stuck while a run goes");
        let mut q = base();
        q["waits"] = serde_json::json!([waited("room", "Waits for a box: no node has room yet.", 6 * 60)]);
        assert!(!queue_got(q)["body"].as_str().unwrap().contains("Stopped"), "with a run going only its own job waiting for room is Stopped");
        let mut q = base();
        q["batch"]["batch"][0]["jobs"][0]["state"] = "queued for room: waiting".into();
        q["batch"]["batch"][0]["jobs"][0]["started"] = ago(6 * 60).into();
        let got = queue_got(q);
        snapshot("stopped", &super::queue_page(), &got);
        assert!(got["body"].as_str().unwrap().starts_with("Stopped A job waits for a box: no machine has room yet; mf keeps asking, and an operator can free or add one. For 6 min. Testing now 1 Run 10234 for 8 min #1 agent/mf-1-a"), "{got}");
        // A short job wait for room is ordinary.
        let mut q = base();
        q["batch"]["batch"][0]["jobs"][0]["state"] = "queued for room: waiting".into();
        q["batch"]["batch"][0]["jobs"][0]["started"] = ago(60).into();
        assert!(!queue_got(q.clone())["body"].as_str().unwrap().contains("Stopped"), "{q}");
        // With no run going, a live branch's box wait says who can fix it; main's own waits and
        // another repo's branch are ignored.
        let waiting = || queue_answer(&[], &["mf-1-a"], &since);
        let mut q = waiting();
        q["waits"] = serde_json::json!([waited("room", "main: Waits for a box: no node has room yet.", 6 * 60)]);
        assert!(!queue_got(q)["body"].as_str().unwrap().contains("Stopped"), "main's own box wait with no run going is ignored");
        let mut q = waiting();
        q["branches"] = serde_json::json!([
            { "ref": "refs/heads/agent/outside", "waits": [waited("room", "Another repo's branch.", 6 * 60)] },
            { "ref": "refs/heads/agent/mf-1-a", "waits": [waited("line", "Waits for a box, 3rd in the line every repository shares.", 6 * 60)] },
        ]);
        let got = queue_got(q);
        let body = got["body"].as_str().unwrap();
        assert!(body.starts_with("Stopped Waits for a box, 3rd in the line every repository shares; an operator can free or add a machine. For 6 min. Next in line 1 #1 agent/mf-1-a") && !body.contains("Another repo"), "{got}");
    }

    #[test]
    fn the_queue_page_shows_no_bare_clock_and_names_the_zone_of_every_full_time() {
        let page = super::queue_page();
        assert!(!page.contains("clock(") && !page.contains("Until "), "visible times are durations, not a bare clock: {page}");
        assert!(page.contains("fullWhen(started)") && page.contains("fullWhen(wait.since)") && !page.contains("waitSince"), "{page}");
        let mut q = queue_answer(&["mf-1-a"], &[], &ago(8 * 60));
        q["waits"] = serde_json::json!([waited("paused", "The queue is paused by alex: a deploy. An owner resumes it.", 9 * 60)]);
        let got = run_page_at(&super::queue_page(), "/ui/queue/microforge", serde_json::json!({ "/api/repos/microforge/merge-queue": q }), NOW, "America/New_York", "");
        let body = got["body"].as_str().unwrap();
        let html = got["html"]["body"]["inner"].as_str().unwrap();
        assert!(body.starts_with("Stopped The queue is paused by alex: a deploy. An owner resumes it. For 9 min. Testing now 1 Run 10234 for 8 min #1 agent/mf-1-a"), "{got}");
        assert!(!body.contains("11:") && !body.contains("12:") && !body.contains("06:") && !body.contains("07:"), "no bare clock in the body: {got}");
        assert!(html.contains("title=\"since Dec 26, 2026, 06:51 EST\""), "browser's zone named in the title: {html}");
        assert!(html.contains("title=\"started Dec 26, 2026, 06:52 EST\""), "browser's zone named in the title: {html}");
    }

    #[test]
    fn the_branches_page_folds_branches_untouched_for_over_three_days() {
        // mf-28z3: the 3-day edge with a fixed now: exactly 3 days is current, one second more folds.
        let row = |name: &str, waiting: &str, why: &str, waited_kind: Option<&str>, touched: Option<&str>, extra: serde_json::Value| {
            let mut r = serde_json::json!({ "repo": "r", "ref": format!("refs/heads/agent/{name}"), "sha": "a1", "waiting_on": waiting, "why": why, "last_touched": touched,
                "waits": waited_kind.map(|k| serde_json::json!([{ "kind": k, "text": format!("Said of {name}.") }])).unwrap_or(serde_json::json!([])) });
            r.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone()); r
        };
        let rows = serde_json::json!([
            row("edge", "merge", "green: ready to merge", None, Some(&ago(3 * 86400)), serde_json::json!({})),
            row("unknown", "merge", "green: ready to merge", None, None, serde_json::json!({})),
            row("queued", "merge", "green: ready to merge", None, Some(&ago(30 * 86400)), serde_json::json!({ "merge_queue": { "place": 1, "state": "waiting" } })),
            row("passkey", "merge", "needs a passkey", Some("passkey"), Some(&ago(30 * 86400)), serde_json::json!({})),
            row("old-ci", "ci", "queues when green", Some("ci"), Some(&ago(3 * 86400 + 1)), serde_json::json!({ "ci": "pass" })),
            row("old-review", "review", "review requested 2026-01-01T00:00:00Z", Some("review"), Some(&ago(10 * 86400)), serde_json::json!({ "requested_at": "2026-01-01T00:00:00Z" })),
            row("old-green", "merge", "green: ready to merge", None, Some(&ago(40 * 86400)), serde_json::json!({})),
        ]);
        let got = run_page_at(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": rows }), NOW, "UTC", "");
        assert_eq!(got["out"], "", "{got}");
        let body = got["body"].as_str().unwrap();
        let html = got["html"]["body"]["inner"].as_str().unwrap();
        for current in ["agent/edge", "agent/unknown", "agent/passkey"] {
            let section = html.split("<details").next().unwrap();
            assert!(section.contains(current), "current branch stays out of the fold: {current}: {html}");
        }
        assert!(!html.split("<details").next().unwrap().contains("agent/queued"), "a queued branch is filtered from the branches page, not folded");
        for old in ["agent/old-ci", "agent/old-review", "agent/old-green"] {
            assert!(!html.split("<details").next().unwrap().contains(old), "{old} is folded");
            assert!(html.split("<details").nth(1).unwrap().contains(old), "{old} is in the fold: {html}");
        }
        assert!(html.contains("<details class=\"mf-more\"><summary>Not touched for days, 3</summary>"), "exact summary and count: {html}");
        let folded = html.split("<details").nth(1).unwrap();
        assert!(folded.contains("Said of old-ci.") && folded.contains("Said of old-review.") && folded.contains("ready to merge"), "folded rows keep their reasons: {folded}");
        assert!(body.contains("Not touched for days, 3"), "{body}");
        assert!(got["sub"].as_str().unwrap().contains("6 branches not in a merge queue: 0 waiting for CI, 0 with review requested, 3 with CI passed, 0 waiting on the agent; 3 not touched for days."), "counts say what each section shows and the folded number: {got}");
        assert!(body.find("Testing").is_none() && !body.contains("CI passed, and not in a queue.") && body.find("Not touched for days, 3").is_some(), "fold at the end, no repeated CI note: {body}");
        // A stable now test with TZ another zone: the old boards line names its zone too.
        let stale = serde_json::json!([row("x", "merge", "green: ready to merge", None, Some("2020-03-04T10:00:00Z"), serde_json::json!({ "stale_since": "2020-03-04T10:00:00Z" }))]);
        let got = run_page_at(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": stale }), NOW, "America/New_York", "");
        let body = got["body"].as_str().unwrap();
        assert!(body.contains("it shows how things stood at 05:00 EST on 4 Mar."), "zone named: {body}");
        assert!(!body.contains("how things stood at 05:00 on"), "no bare clock: {body}");
    }

    #[test]
    fn the_branches_page_keeps_the_fold_open_when_it_redraws_itself() {
        let row = serde_json::json!([{ "repo": "r", "ref": "refs/heads/agent/old", "sha": "a1", "waiting_on": "merge", "why": "ready to merge", "last_touched": ago(10 * 86400), "waits": [] }]);
        let extra = r#"
const openFold = () => {
  const d = document.getElementById('body').querySelector('.mf-more');
  if (d) d.open = true; else later(openFold, 10);
};
later(openFold, 10);
"#;
        let got = run_page_at(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": row }), NOW, "UTC", extra);
        assert_eq!(got["out"], "", "{got}");
        let html = got["html"]["body"]["inner"].as_str().unwrap();
        assert!(html.contains("<details class=\"mf-more\" open>"), "the open fold stays open across the page's redraw: {html}");
    }

    #[test]
    fn why_it_isnt_moving_names_nothing_of_a_repo_its_reader_cant_read() {
        // mf-pg06.8 / mf-28z3: the line for boxes and the drain are every repo's; the sentences of
        // one repo name no other. The API's answers, `mf queue` and the branches page keep them;
        // the queue page no longer prints them, and names no other repo either.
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
        let page = run_page_at(&super::queue_page(), "/ui/queue/r", serde_json::json!({ "/api/repos/r/merge-queue": view }), NOW, "UTC", "");
        assert_eq!(page["body"], "Nothing in the queue.", "the queue page shows only the queue: {page}");
        assert!(!page.to_string().contains("hush"), "{page}");
        let branches = run_page_at(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": board }), NOW, "UTC", "");
        let body = branches["body"].as_str().unwrap();
        assert!(body.contains("Ready to merge; nobody has queued it.") && !body.contains("hush"), "the branches page keeps the sentence and leaks nothing: {branches}");
    }

    #[test]
    fn the_branches_page_lists_branches_waiting_on_their_agent_with_their_reasons() {
        // mf-28z3 review M3: conflict, changes requested, failed CI and a dropped branch all have
        // rows with their own sentences, and untouched ones fold with their reasons.
        let row = |name: &str, waiting_on: &str, why: &str, waits: serde_json::Value, touched: String| serde_json::json!({
            "repo": "r", "ref": format!("refs/heads/agent/{name}"), "sha": "a1", "waiting_on": waiting_on, "why": why, "waits": waits, "last_touched": touched
        });
        let rows = serde_json::json!([
            row("mf-1-conflict", "agent", "rebase onto main", serde_json::json!([{ "kind": "agent", "text": "Waits for its agent: it conflicts with main.", "since": ago(600), "listed": false }]), ago(60)),
            row("mf-2-changes", "agent", "changes requested", serde_json::json!([{ "kind": "agent", "text": "Waits for its agent: changes were requested.", "since": ago(700), "listed": false }]), ago(60)),
            row("mf-3-ci", "agent", "fix CI", serde_json::json!([{ "kind": "agent", "text": "Waits for its agent: CI failed (run 4). A new push releases it.", "run": 4, "since": ago(800), "listed": false }]), ago(60)),
            // A dropped branch waiting on merge still goes with the agent's rows, never under CI passed.
            row("mf-4-dropped", "merge", "rebase onto main", serde_json::json!([
                { "kind": "dropped", "text": "Dropped: it conflicts with main. Push a fix or queue it again.", "since": ago(120), "listed": true },
                { "kind": "agent", "text": "Waits for its agent: it conflicts with main.", "since": ago(900), "listed": false }
            ]), ago(60)),
            row("mf-5-old", "agent", "rebase onto main", serde_json::json!([{ "kind": "agent", "text": "Waits for its agent: it conflicts with main.", "since": ago(10 * 86400), "listed": false }]), ago(10 * 86400)),
        ]);
        let got = run_page_at(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": rows }), NOW, "UTC", "");
        assert_eq!(got["out"], "", "{got}");
        let body = got["body"].as_str().unwrap();
        let html = got["html"]["body"]["inner"].as_str().unwrap();
        assert!(body.contains("Waiting on the agent 4"), "the section counts all four branches waiting on their agent, folded included: {body}");
        for (name, said) in [
            ("mf-1-conflict", "Waits for its agent: it conflicts with main. For 10 min."),
            ("mf-2-changes", "Waits for its agent: changes were requested. For 12 min."),
            ("mf-3-ci", "Waits for its agent: CI failed (run 4). A new push releases it. For 13 min."),
            ("mf-4-dropped", "Dropped: it conflicts with main. Push a fix or queue it again. For 2 min."),
        ] {
            let before = html.split("<details").next().unwrap();
            assert!(before.contains(name), "{name} has a row on the page: {html}");
            assert!(before.contains(said), "{name} keeps its sentence: {before}");
        }
        let green = html.split("CI passed, not queued").nth(1).unwrap().split("Waiting on the agent").next().unwrap();
        assert!(!green.contains("mf-4-dropped"), "a dropped branch is never under CI passed, not queued: {green}");
        assert!(html.split("Waiting on the agent").nth(1).unwrap().contains("mf-4-dropped"), "it is with the branches waiting on the agent: {html}");
        let folded = html.split("<details").nth(1).unwrap();
        assert!(folded.contains("agent/mf-5-old") && folded.contains("Waits for its agent: it conflicts with main."), "an old agent branch folds with its reason: {folded}");
        assert!(html.contains("<details class=\"mf-more\"><summary>Not touched for days, 1</summary>"), "{html}");
        assert!(got["sub"].as_str().unwrap().contains("5 branches not in a merge queue: 0 waiting for CI, 0 with review requested, 0 with CI passed, 4 waiting on the agent; 1 not touched for days."), "the sub counts current rows and the folded number: {got}");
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
        let got = run_page_at(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": rows }), NOW, "UTC", "");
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
        let got = run_page_at(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": rows }), NOW, "UTC", "");
        let (body, html) = (got["body"].as_str().unwrap(), got["html"]["body"]["inner"].as_str().unwrap());
        for said in ["agent/talk threads open", "agent/gone dropped", "agent/fine ready to merge"] {
            assert_eq!(body.matches(said).count(), 1, "one row: {said}: {got}");
        }
        assert!(!body.contains("green:"), "{got}");
        assert!(got["sub"].as_str().unwrap().contains("0 waiting for CI, 3 with review requested, 0 with CI passed, 0 waiting on the agent."), "{got}");
        assert!(html.contains("?sha=abc123") && body.contains("Run 4"), "a dropped candidate's run is linked: {got}");
    }

    #[test]
    fn an_answered_request_no_longer_lists_a_branch_under_review_requested() {
        let row = |name: &str, on: &str| serde_json::json!({ "repo": "r", "ref": format!("refs/heads/agent/{name}"), "sha": "a1", "waiting_on": on, "requested": true, "requested_at": null });
        let rows = serde_json::json!([row("changes", "agent"), row("approved", "merge")]);
        let got = run_page_at(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": rows }), NOW, "UTC", "");
        assert!(got["sub"].as_str().unwrap().contains("0 with review requested, 1 with CI passed, 1 waiting on the agent."), "{got}");
    }

    #[test]
    fn a_green_branch_a_passkey_holds_from_queueing_itself_is_not_waiting_for_ci() {
        let row = |name: &str, ci: &str, kind: &str| serde_json::json!({ "repo": "r", "ref": format!("refs/heads/agent/{name}"), "sha": "a1", "waiting_on": "ci", "ci": ci, "why": "queues when green (asked by x at t)", "waits": [{ "kind": kind, "text": "Said." }] });
        let rows = serde_json::json!([row("key", "pass", "passkey"), row("running", "running", "passkey")]);
        let got = run_page_at(&super::branches_page(), "/ui/branches/r", serde_json::json!({ "/api/queue": rows }), NOW, "UTC", "");
        assert!(got["sub"].as_str().unwrap().contains("1 waiting for CI, 0 with review requested, 1 with CI passed, 0 waiting on the agent."), "{got}");
    }

    #[test]
    fn the_queue_and_branches_pages_link_an_issue_when_the_repo_says_where_it_lives() {
        // mf-gs3 (h): the API's issue_url (from .mf/config.toml) is what the issue column links to.
        for page in [super::queue_page(), super::branches_page()] {
            assert!(page.contains("b.issue_url"), "the answer's link is read");
            assert!(page.contains("link(b.issue_url, b.issue)"), "the issue, when the repo names a template");
            assert!(page.contains("const named = b =>") && page.contains("const issueCell = b => b.issue && !named(b)"), "an issue the branch name already carries is not repeated");
        }
        // The issue shows and links when the branch name does not already carry it; hidden when it does.
        let since = ago(8 * 60);
        let mut q = queue_answer(&["mf-1-a", "plain"], &[], &since);
        q["places"][1]["issue"] = "mf-9".into();
        q["places"][1]["issue_url"] = "https://example.test/mf-9".into();
        let got = queue_got(q);
        let body = got["body"].as_str().unwrap();
        assert!(body.contains("#1 agent/mf-1-a") && !body.contains("#1 agent/mf-1-a mf-1"), "not repeated under its own branch: {body}");
        assert!(body.contains("#2 agent/plain mf-9"), "shown when the branch does not name it: {body}");
        assert!(got["html"]["body"]["inner"].as_str().unwrap().contains("<a href=\"https://example.test/mf-9\">mf-9</a>"), "{got}");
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
        // mf-jvr/mf-28z3: one repo's queue waits for nothing else.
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
        assert!(!css.contains(".mf-jobrow") && !css.contains(".mf-stuck") && !css.contains(".s.batch"), "mf-28z3 removed the old queue-page styles and unused batch state too");
        assert!(css.contains("#sub { color: var(--ma-fg-2); font-family: var(--ma-sans); }"), "subtitle and empty words use the interface voice");
        assert!(css.contains(".none { font-family: var(--ma-sans); }"));
        assert!(css.contains(".mf-line { margin: var(--ma-h) 0; color: var(--ma-fg-2); font-family: var(--ma-sans); } .mf-line a { font-family: var(--ma-mono); white-space: nowrap; line-height: 0; } .mf-line .when { line-height: 0; white-space: normal; }"), "run link is machine voice and stays whole; time spans and the link keep the line box on the half-baseline grid");
        assert!(css.contains(".mf-more > summary { cursor: pointer; color: var(--ma-fg-2); margin-block: var(--ma-h); font-family: var(--ma-sans); font-weight: var(--ma-weight-medium); }"), "the fold's summary is interface voice");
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
        // Desktop and phone: counted from #body's first column; a plain row has no line with one
        // short word on it.
        assert!(super::queue_page().contains("<div id=\"body\" class=\"mf-flush\">") && css.contains(".mf-flush { --ma-list-id: 1 / 6;"), "counted from #body's first column");
        assert!(css.contains(".mf-flush li.mf-plain {"), "plain queue rows");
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

    #[test]
    fn the_queue_page_draws_long_branch_names_whole() {
        // mf-vkss: long names overflowed the box. The page draws them whole; ma's list wraps a row's
        // name, and mf.css lets a branch beside its threads, a section's title and a row's state wrap.
        let long = "mf-vkss-the-queue-page-shows-only-what-someone-looking-at-the-queue-can-use-and-nothing-else";
        let since = ago(42 * 60);
        let q = queue_answer(&["mf-1-a", long], &[&format!("{long}-and-a-second-one")], &since);
        let got = queue_got(q);
        assert!(got["body"].as_str().unwrap().contains(&format!("agent/{long} 2 open threads")), "{got}");
        let css = include_str!("../assets/mf.css");
        assert!(css.contains(".branch > *, .ma-section-head > :is(h2, h3) { min-width: 0; overflow-wrap: anywhere; }"), "flex items may shrink below their longest word");
        assert!(css.contains(".ma-list-end .s { white-space: normal;"), "a row's state wraps at phone width");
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
