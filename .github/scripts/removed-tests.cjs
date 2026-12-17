// Prints one PR comment that lists the existing tests a PR deleted or turned
// off; nothing when there are none. Run by removed-tests.yml.
//   node removed-tests.cjs <merge base> <head> <pull request url>
// A test is kept if its file still has one of that name. Otherwise it is paired
// with the most similar new test of the PR, in any file: from half of the words
// in common it counts as moved or renamed, below that as deleted.
const { execFileSync } = require('node:child_process');
const { createHash } = require('node:crypto');

const MARKER = '<!-- removed-tests -->';
const SAME_TEST = 0.5; // Share of the words in common.
const MAX_LISTED = 15;
const MAX_NAMED = 150; // A comment holds 65,536 characters.
const JS_TEST_FILE = /\.(?:test|spec)\.[cm]?[jt]sx?$/;
const STRING = '\x01'; // Stands for string content in `code`.
const OPENER = { ')': '(', ']': '[', '}': '{' };
const RUST_TOKEN = /\/\/.*|\/\*(?:\/\*[^]*?\*\/|[^])*?\*\/|[bc]?r(#*)"[^]*?"\1|"(?:\\[^]|[^"\\])*"|'(?:\\(?:u\{[^}]*\}|x..|.)|[^\\'])'/uy;
const JS_TOKEN = /\/\/.*|\/\*[^]*?\*\/|"(?:\\[^]|[^"\\\n])*"|'(?:\\[^]|[^'\\\n])*'/y;
const JS_REGEX = /\/(?:\\.|\[(?:\\.|[^\]\\\n])*\]|[^/\\[\n])+\//y;
const TYPES = '(?:<[^`]{0,400}?(?<!=)>)?\\s*'; // Type arguments, which may hold `=>`.

const matchAt = (re, text, i) => { re.lastIndex = i; return re.exec(text); };
const groupBy = (list, key) => list.reduce((m, x) => m.set(key(x), [...(m.get(key(x)) ?? []), x]), new Map());

// `code` is `src` with comments blanked and string contents masked, offsets
// kept; `pairs` maps each opening bracket to its closing one.
function read(src, rust) {
  const code = src.split('');
  const pairs = new Map();
  const open = [];
  const templates = []; // Bracket depths at which `}` returns to a template.
  let last = '('; // The last character that is not blank.
  for (let i = 0; i < src.length; i++) {
    const c = src[i];
    let inTemplate = !rust && c === '`';
    if ('/"\'rbc'.includes(c)) {
      const token = matchAt(rust ? RUST_TOKEN : JS_TOKEN, src, i)
        ?? (!rust && c === '/' && /[(,=:[!&|?{;]/.test(last) ? matchAt(JS_REGEX, src, i) : null);
      if (token) {
        const end = i + token[0].length;
        const comment = /^\/[/*]/.test(token[0]);
        code.fill(comment ? ' ' : STRING, comment ? i : i + 1, comment ? end : end - 1);
        if (!comment) last = '"';
        i = end - 1;
        continue;
      }
    }
    if ('([{'.includes(c)) open.push(i);
    if (OPENER[c]) {
      const from = open.findLastIndex((o) => src[o] === OPENER[c]);
      if (from >= 0) { pairs.set(open[from], i); open.length = from; }
      if (c === '}' && templates.at(-1) === open.length) { templates.pop(); inTemplate = true; }
    }
    if (c.trim()) last = c;
    if (!inTemplate) continue;
    for (i++; i < src.length && src[i] !== '`'; i++) {
      if (src.startsWith('${', i)) { templates.push(open.length); open.push(++i); last = '('; break; }
      code[i] = STRING;
      if (src[i] === '\\') code[++i] = STRING;
    }
  }
  return { src, code: code.join(''), pairs };
}

function rustTests({ code, pairs }) {
  const found = [];
  for (let m, i = 0; (m = matchAt(/#\[/g, code, i)); i = Math.max(i, m.index + 2)) {
    const attributes = [];
    for (i = m.index; code.startsWith('#[', i) && pairs.has(i + 1);) {
      const end = pairs.get(i + 1) + 1;
      attributes.push(code.slice(i, end));
      i = end + code.slice(end).search(/\S|$/);
    }
    const fn = matchAt(/(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)/y, code, i);
    if (!fn || !attributes.some((a) => /^#\[\s*(?:\w+::)*test\b/.test(a))) continue;
    const body = code.indexOf('{', i);
    found.push({ name: fn[1], from: m.index, to: pairs.get(body) ?? body,
      off: attributes.some((a) => /\bignore\b/.test(a)) });
  }
  return found;
}

function jsTests({ src, code, pairs }) {
  const blocks = [];
  const skips = []; // `test.skip(condition)` turns off the block around it.
  const call = new RegExp('(?<![\\w.$])(x?)(it|test|base|describe|suite)((?:\\s*\\.\\s*(?:skip|only|todo|fixme|fails|concurrent'
    + `|sequential|serial|parallel|each|skipIf|runIf|describe)\\b)*)\\s*${TYPES}(?=[(\`])`, 'g');
  for (const m of code.matchAll(call)) {
    let start = m.index + m[0].length;
    if (/each|skipIf|runIf/.test(m[3])) {
      start = (code[start] === '(' ? pairs.get(start) : code.indexOf('`', start + 1)) + 1;
      start += code.slice(start).search(/\S|$/);
    }
    const to = pairs.get(start) ?? start;
    let comma = start + 1;
    while (comma < to && code[comma] !== ',') comma = (pairs.get(comma) ?? comma) + 1;
    const title = src.slice(start + 1, comma).trim();
    const rest = code.slice(comma + 1, to).trim();
    const off = m[1] === 'x' || /skip|todo|fixme/.test(m[3]) || /^\{[^}]*\b(?:skip|todo)\s*:(?!\s*false)/.test(rest);
    if (off && !/^["'`]/.test(title) && /^(?:["'`]|$)/.test(rest)) skips.push(m.index);
    else if (title && (off || rest)) {
      blocks.push({ name: title.replace(/^(["'`])([^]*)\1$/, '$2'), from: m.index, to, off, group: /describe|suite/.test(m[2] + m[3]) });
    }
  }
  const around = (i) => blocks.filter((b) => b.from < i && i < b.to);
  const skipped = skips.map((i) => around(i).at(-1));
  return blocks.filter((b) => !b.group).map((b) => {
    const scope = [b, ...around(b.from)];
    return { ...b, off: scope.some((s) => s.off) || skipped.some((s) => !s || scope.includes(s)) };
  });
}

function testsIn(path, src) {
  const rust = path.endsWith('.rs');
  if (!src || !(rust || JS_TEST_FILE.test(path))) return [];
  return (rust ? rustTests : jsTests)(read(src, rust)).map((t) => {
    const all = src.slice(t.from, t.to).match(/\w+/g);
    return { ...t, words: groupBy(all, (w) => w), size: all.length, line: src.slice(0, t.from).split('\n').length };
  });
}

// files: [{ path, oldPath, before, after }]; a missing side is null.
function removedTests(files) {
  const old = files.flatMap((f) => testsIn(f.oldPath, f.before).map((t) => ({ ...t, path: f.path })));
  const now = files.flatMap((f) => testsIn(f.path, f.after).map((t) => ({ ...t, path: f.path })));
  const twins = new Map();
  const pair = (candidates, least) => {
    const scored = [];
    for (const t of old.filter((o) => !twins.has(o))) for (const h of candidates(t)) {
      let shared = 0;
      for (const [w, all] of t.words) shared += Math.min(all.length, h.words.get(w)?.length ?? 0);
      const score = 2 * shared / (t.size + h.size);
      if (score >= least) scored.push({ t, h, score });
    }
    const taken = new Set();
    scored.sort((a, b) => b.score - a.score);
    for (const { t, h } of scored) if (!twins.has(t) && !taken.has(h)) { twins.set(t, h); taken.add(h); }
  };
  pair((t) => now.filter((h) => h.path === t.path && h.name === t.name), 0);
  const kept = new Set(twins.values());
  const added = now.filter((h) => !kept.has(h));
  const few = (old.length - kept.size) * added.length < 4e6; // Else by name only.
  pair((t) => (few ? added : added.filter((h) => h.name === t.name)), SAME_TEST);
  return old.map((t) => {
    const h = twins.get(t);
    if (!h) return { ...t, kind: 'deleted', anchor: `L${t.line}` };
    return h.off && !t.off && { ...h, kind: 'turned off', anchor: `R${h.line}` };
  }).filter(Boolean).sort((a, b) => a.kind.localeCompare(b.kind)); // Deleted first.
}

// Names come from the PR. In a code span they can't be a mention, link or HTML.
const span = (text) => {
  const clean = text.replace(/[\p{C}\p{Z}]+/gu, ' ').replaceAll('`', "'").trim() || '?';
  return `\`${clean.length > 120 ? `${clean.slice(0, 119)}…` : clean}\``;
};

function render(tests, url) {
  if (!tests.length) return '';
  const [gone, off] = ['deleted', 'turned off'].map((kind) => tests.filter((t) => t.kind === kind).length);
  const some = (n) => `${n} existing test${n > 1 ? 's' : ''}`;
  const did = gone ? `deletes ${some(gone)}${off ? ` and turns off ${off}` : ''}` : `turns off ${some(off)}`;
  const lines = [MARKER, `This PR ${did}. If that behavior should stay, keep a test for it.`];
  const byFile = (listed, show) => {
    for (const [path, group] of groupBy(listed, (t) => t.path)) lines.push('', span(path), ...group.map((t) => `- ${t.kind}: ${show(t)}`));
  };
  byFile(tests.slice(0, MAX_LISTED), (t) =>
    `[${span(t.name)}](${url}/files#diff-${createHash('sha256').update(t.path).digest('hex')}${t.anchor})`);
  const rest = tests.slice(MAX_LISTED);
  if (rest.length) {
    const folders = [...groupBy(rest, (t) => t.path.split('/').slice(0, -1).slice(0, 3).join('/'))]
      .sort((a, b) => b[1].length - a[1].length).map(([folder, group]) => `${span(folder)} ${group.length}`);
    lines.push('', `And ${rest.length} more: ${folders.slice(0, 10).join(', ')}${folders.length > 10 ? ' and elsewhere' : ''}.`,
      '', `<details><summary>${rest.length > MAX_NAMED ? `The next ${MAX_NAMED}` : 'Their names'}</summary>`);
    byFile(rest.slice(0, MAX_NAMED), (t) => span(t.name));
    lines.push('', '</details>');
  }
  return `${lines.join('\n')}\n`;
}

// Blobs are read by id, so no name from the PR reaches a command.
function changedFiles(base, head) {
  const git = (...args) => execFileSync('git', args, { maxBuffer: 2 ** 30 }).toString();
  const blob = (mode, id) => (/^:?100/.test(mode) ? git('cat-file', 'blob', id) : null);
  const raw = git('diff', '--raw', '-z', '--no-abbrev', '-M', base, head, '--').split('\0');
  const files = [];
  for (let i = 0; raw[i];) {
    const [oldMode, mode, before, after, status] = raw[i++].split(' ');
    const oldPath = raw[i++];
    const path = status[0] === 'R' ? raw[i++] : oldPath;
    if (![path, oldPath].some((p) => p.endsWith('.rs') || JS_TEST_FILE.test(p))) continue;
    files.push({ path, oldPath, before: blob(oldMode, before), after: blob(mode, after) });
  }
  return files;
}

if (require.main === module) {
  const [base, head, url] = process.argv.slice(2);
  process.stdout.write(render(removedTests(changedFiles(base, head)), url));
}
module.exports = { changedFiles, removedTests, render };
