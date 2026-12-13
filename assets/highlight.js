/* microforge's small syntax highlighter for the review page (mf-mn8). It is vendored here, runs in
   the page, and never fetches anything: text in, spans out, so CSP stays strict and a file's text
   is never parsed as markup. It knows the shapes a review reads most: comments, strings, numbers
   and the words each language reserves. */
(function () {
  const words = (s) => new Set(s.split(/\s+/).filter(Boolean));
  const RUST = words(`as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while`);
  const JS = words(`async await break case catch class const continue default delete do else export extends false finally for from function get if import in instanceof let new null of return set static super switch this throw true try typeof undefined var void while yield`);
  const PY = words(`and as assert async await break class continue def del elif else except False finally for from global if import in is lambda None nonlocal not or pass raise return True try while with yield`);
  const SH = words(`case do done elif else esac fi for function if in then until while export local readonly return set unset`);
  const C = words(`auto break case char const continue default do double else enum extern float for goto if int long register return short signed sizeof static struct switch typedef union unsigned void volatile while`);
  const JSONW = words(`true false null`);
  const YAMLW = words(`true false null yes no on off`);
  const TOMLW = words(`true false`);
  const CSSW = words(`@media @supports @import @keyframes from to and not only`);
  const GO = words(`break case chan const continue default defer else fallthrough for func go goto if import interface map package range return select struct switch type var true false nil`);
  const JAVA = words(`abstract assert boolean break byte case catch char class const continue default do double else enum extends final finally float for goto if implements import instanceof int interface long native new package private protected public return short static strictfp super switch synchronized this throw throws transient try void volatile while true false null`);
  const KW = { rust: RUST, js: JS, py: PY, sh: SH, c: C, json: JSONW, yaml: YAMLW, toml: TOMLW, css: CSSW, go: GO, java: JAVA };
  const HASH = new Set(['py', 'sh', 'yaml', 'toml']);
  const SLASH = new Set(['rust', 'js', 'c', 'go', 'java']);

  function language(path) {
    const m = /\.([A-Za-z0-9]+)$/.exec(path || '');
    const ext = (m ? m[1] : '').toLowerCase();
    if (ext === 'rs') return 'rust';
    if (['js', 'mjs', 'cjs', 'ts', 'tsx', 'jsx'].includes(ext)) return 'js';
    if (ext === 'py') return 'py';
    if (['sh', 'bash', 'zsh'].includes(ext)) return 'sh';
    if (['c', 'h', 'cc', 'cpp', 'hpp'].includes(ext)) return 'c';
    if (ext === 'go') return 'go';
    if (['java', 'kt'].includes(ext)) return 'java';
    if (ext === 'json') return 'json';
    if (['yml', 'yaml'].includes(ext)) return 'yaml';
    if (ext === 'toml') return 'toml';
    if (ext === 'css') return 'css';
    if (['html', 'htm', 'xml', 'svg'].includes(ext)) return 'html';
    return '';
  }

  // The next token: [text, class], class '' for ordinary text. Adjacent ordinary text is merged.
  function token(text, i, lang) {
    const c = text[i];
    if ((HASH.has(lang) && c === '#') || (SLASH.has(lang) && text.startsWith('//', i))) {
      return [text.slice(i), 'hl-c'];
    }
    if ((SLASH.has(lang) || lang === 'css') && text.startsWith('/*', i)) {
      const end = text.indexOf('*/', i + 2);
      return [text.slice(i, end < 0 ? text.length : end + 2), 'hl-c'];
    }
    if (lang === 'html' && c === '<') {
      const end = text.indexOf('>', i + 1);
      return [text.slice(i, end < 0 ? text.length : end + 1), 'hl-t'];
    }
    if (c === '"' || c === "'" || c === '`') {
      let j = i + 1;
      while (j < text.length && text[j] !== c) j += text[j] === '\\' ? 2 : 1;
      return [text.slice(i, Math.min(text.length, j + 1)), 'hl-s'];
    }
    if (/[0-9]/.test(c)) {
      let j = i + 1;
      while (j < text.length && /[0-9a-fA-FxX_.]/.test(text[j])) j += 1;
      return [text.slice(i, j), 'hl-n'];
    }
    if (/[A-Za-z_$@]/.test(c)) {
      let j = i + 1;
      while (j < text.length && /[A-Za-z0-9_$@-]/.test(text[j])) j += 1;
      const w = text.slice(i, j), k = KW[lang];
      return [w, k && k.has(w) ? 'hl-k' : ''];
    }
    return [c, ''];
  }

  window.mfHighlightLine = function (text, lang) {
    const out = [];
    for (let i = 0; i < text.length;) {
      const [part, cls] = token(text, i, lang);
      if (out.length && out[out.length - 1][1] === cls) out[out.length - 1][0] += part;
      else out.push([part, cls]);
      i += part.length || 1;
    }
    return out;
  };
  window.mfLanguage = language;
})();
