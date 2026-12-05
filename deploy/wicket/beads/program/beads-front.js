// The Beads HTTPS front (mf-z75.1, z75.2): every database's bd serve behind one TLS port.
//   node beads-front.js <port> <cert> <key> <tokens file> <db>=<bd serve port>...
// https://<host>:<port>/<db>/... goes to that database's bd serve on 127.0.0.1, with the /<db>
// prefix taken off (bd connect https://<host>:<port>/<db> keeps it on every request). Every
// request needs Authorization: Bearer <token>, a token from the tokens file ("<client> <token>"
// per line, or "<client> <token> <db>,<db>..." for a token only those databases take (wicket
// cloud developers: wicket only, Alex 2026-12-05); # comments), compared in constant time and
// re-read when the file changes. The Host header isn't checked: the token decides. bd serve
// itself trusts loopback, so the front is what decides; wicket links to bd-<db>.beads go around
// it, behind wicket's own link check (accept_from and link grants).
'use strict';
const https = require('https'), http = require('http'), fs = require('fs'), crypto = require('crypto');
const [port, cert, key, tokensFile, ...routes] = process.argv.slice(2);
const dbs = new Map(routes.map(r => r.split('=')).map(([d, p]) => [d, Number(p)]));
let tokens = [], seen = -1;
function load() {
  let st;
  try { st = fs.statSync(tokensFile); } catch { tokens = []; seen = -1; return; }
  if (st.mtimeMs === seen) return;
  seen = st.mtimeMs;
  tokens = fs.readFileSync(tokensFile, 'utf8').split('\n').map(l => l.trim()).filter(l => l && !l.startsWith('#'))
    .map(l => l.split(/\s+/)).filter(p => p.length >= 2)
    .map(([client, tok, only]) => ({ client, tok: Buffer.from(tok), only: only ? only.split(',').filter(Boolean) : null }));
}
function client(req) {
  load();
  const h = req.headers.authorization || '';
  if (!h.startsWith('Bearer ')) return null;
  const t = Buffer.from(h.slice(7).trim());
  for (const k of tokens) if (k.tok.length === t.length && crypto.timingSafeEqual(k.tok, t)) return k;
  return null;
}
const answer = (res, code, error) => { res.writeHead(code, { 'content-type': 'application/json' }); res.end(JSON.stringify({ error })); };
https.createServer({ cert: fs.readFileSync(cert), key: fs.readFileSync(key) }, (req, res) => {
  const m = /^\/([a-z0-9._-]+)(\/[^]*)?$/.exec(req.url);
  if (!m || !dbs.has(m[1])) return answer(res, 404, 'no such database here: use /<db>/..., one of ' + [...dbs.keys()].join(', '));
  const who = client(req);
  if (!who) return answer(res, 401, 'a valid Authorization: Bearer token is needed');
  if (who.only && !who.only.includes(m[1])) return answer(res, 403, 'this token is for ' + who.only.join(', ') + ' only');
  const headers = { ...req.headers, host: '127.0.0.1:' + dbs.get(m[1]), 'x-beads-front-client': who.client };
  delete headers.authorization;
  const up = http.request({ host: '127.0.0.1', port: dbs.get(m[1]), path: m[2] || '/', method: req.method, headers }, r => {
    res.writeHead(r.statusCode, r.headers);
    r.pipe(res);
  });
  up.on('error', e => answer(res, 502, 'bd serve for ' + m[1] + ': ' + e.message));
  req.pipe(up);
}).listen(Number(port), '0.0.0.0', () => console.error('beads-front: https on ' + port + ' for ' + [...dbs.keys()].join(', ')));
