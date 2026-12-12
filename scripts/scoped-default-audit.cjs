#!/usr/bin/env node
// scoped-default-audit.cjs — #4696: a scoped tracing default is set in the capture helper and in the
// production callers named below, and nowhere else, whatever attribute covers the call.
//
// WHY THIS EXISTS
//
//   #3403's rule (docs/testing.md, "Reading a test's own log lines"): a test reads its own log lines
//   through `roomler-log-capture` (crates/log-capture), the one place a test sets a scoped default,
//   because the helper holds the second registered dispatcher a capture needs. The root clippy.toml
//   lists the six paths that set one as `disallowed-methods`.
//
//   clippy reports every `disallowed-methods` entry under ONE lint, `clippy::disallowed_methods`. So
//   an `#[expect(clippy::disallowed_methods)]` (or `#[allow]`) written for any other entry also hides
//   these six for its whole scope. A hand-written capture builds a `fmt` subscriber, which #3938's
//   entries refuse, so its function usually carries such an expect, and that expect hides its
//   `tracing::subscriber::set_default` too (#4696's "Shown"). This audit reads the sources and
//   refuses the six paths by name, so no attribute can hide one.
//
// WHAT IT READS
//
//   Every .rs file under agents/ and crates/ except crates/vendored/ (the workspace excludes those
//   forks, so clippy never reads them either), and the root clippy.toml. Comments and the text of
//   string and char literals are blanked first, so a path named in a comment or a string is no call.
//
// WHAT IT REFUSES. A fault names the file, the line, the form, the path and the fix.
//
//   - path:          a path that names one of the six, e.g. `tracing::subscriber::set_default(..)`,
//                    `::tracing::dispatcher::with_default(..)`, a turbofish, a function used as a value,
//                    `tracing_core::dispatcher::set_default` (tracing's two dispatcher functions are
//                    tracing-core's, re-exported).
//   - import:        a `use` of one, then its bare name: `use tracing::subscriber::set_default;` then
//                    `set_default(..)`; a renamed one (`as`); a glob (`use tracing::subscriber::*;`).
//   - module import: a `use` of a module or crate on the way, then the rest of the path:
//                    `use tracing::subscriber;` then `subscriber::with_default(..)`, `use tracing as t;`.
//   - crate path:    `crate::`, `super::` or `self::` reaching a name another file of the tree imports.
//   - qualified:     `<S as SubscriberInitExt>::set_default(..)`.
//   - method:        `.with_subscriber(..)` (tracing's `WithSubscriber`, implemented for every type),
//                    and a `.set_default()` with no argument (`SubscriberInitExt`). The config crate's
//                    builder `.set_default(key, value)` takes two and is no tracing default.
//   - re-export:     a `pub use` of one, which would let another crate call it by a name of its own.
//   - list drift:    the six paths here and #3403's entries in the root clippy.toml differ, or a caller
//                    on the list below is no longer in the tree.
//
//   What it cannot see: a call made inside a macro another crate expands. Write a capture through
//   `roomler_log_capture`, which needs none of this.
//
// THE LIST. The callers allowed to set a scoped default, each by file, function and path. A new one
// is a reviewed edit of ALLOWED, with its reason, and the function carries the same reason in its
// `#[expect(clippy::disallowed_methods, reason = "...")]`.
//
// USAGE
//   node scripts/scoped-default-audit.cjs              # audit this repository; exit 1 on a fault
//   node scripts/scoped-default-audit.cjs --selftest   # plant each fault and each sound form in a
//                                                      # throwaway tree; fail unless every fault is
//                                                      # caught and every sound form passes
//   node scripts/scoped-default-audit.cjs --root <dir> # audit another tree laid out the same way

'use strict';

const fs = require('fs');
const os = require('os');
const path = require('path');

const REPO = path.resolve(__dirname, '..');

// The six paths #3403's entries in the root clippy.toml name.
const TARGETS = [
  'tracing::subscriber::set_default',
  'tracing::subscriber::with_default',
  'tracing::dispatcher::set_default',
  'tracing::dispatcher::with_default',
  'tracing::instrument::WithSubscriber::with_subscriber',
  'tracing_subscriber::util::SubscriberInitExt::set_default',
];

// Every other path that names the same function, mapped to the one clippy.toml names.
const SAME = {
  'tracing_core::dispatcher::set_default': 'tracing::dispatcher::set_default',
  'tracing_core::dispatcher::with_default': 'tracing::dispatcher::with_default',
};

const canonical = (p) => (TARGETS.includes(p) ? p : SAME[p] || null);
const NAMED = [...TARGETS, ...Object.keys(SAME)];

// The callers allowed to set a scoped default. `fn` is the innermost function around the call.
const ALLOWED = [
  {
    file: 'crates/log-capture/src/lib.rs',
    fn: 'scoped',
    path: 'tracing::dispatcher::set_default',
    why: "the capture helper's scope, beside its second dispatcher (#3403)",
  },
  {
    file: 'crates/log-capture/src/lib.rs',
    fn: 'polled',
    path: 'tracing::instrument::WithSubscriber::with_subscriber',
    why: "the capture helper's future, polled under its capture (#3403)",
  },
  {
    file: 'agents/roomlerd/src/clipboard.rs',
    fn: 'quietly_drop',
    path: 'tracing::dispatcher::with_default',
    why: "production, not a capture: arboard's dead-connection ERRORs held back on the drop's thread (#3918)",
  },
  {
    file: 'agents/roomlerd/src/input/enigo_backend.rs',
    fn: 'run_worker',
    path: 'tracing::dispatcher::with_default',
    why: "production, not a capture: the Job::Gone arm drops enigo with nobody listening (#3918, Linux)",
  },
  {
    file: 'crates/agent-core/src/logging/held_logs.rs',
    fn: 'keeping_its_lines',
    path: 'tracing::subscriber::with_default',
    why: "production, not a capture: the start's WARN lines kept until the subscriber exists",
  },
];

const FIX_TEST =
  'move this capture onto roomler_log_capture (with_default, set_default, with_default_async), ' +
  'or, if it is production code and no capture, add its caller to ALLOWED in ' +
  'scripts/scoped-default-audit.cjs in review';

// The sources under `root`: paths relative to it, with `/`, sorted.
function sources(root) {
  const out = [];
  const walk = (rel) => {
    let entries;
    try {
      entries = fs.readdirSync(path.join(root, rel), { withFileTypes: true });
    } catch {
      return;
    }
    for (const e of entries) {
      const r = `${rel}/${e.name}`;
      if (e.isDirectory()) {
        if (r === 'crates/vendored' || e.name === 'target' || e.name === 'node_modules' || e.name.startsWith('.')) {
          continue;
        }
        walk(r);
      } else if (e.isFile() && e.name.endsWith('.rs')) out.push(r);
    }
  };
  walk('agents');
  walk('crates');
  return out.sort();
}

// `src` with every comment, and the text of every string and char literal, turned to spaces.
// Line ends stay, so an offset and a line number mean the same in both.
function blank(src) {
  const out = src.split('');
  const n = src.length;
  const wipe = (a, b) => {
    for (let k = a; k < b && k < n; k++) if (out[k] !== '\n' && out[k] !== '\r') out[k] = ' ';
  };
  const ident = (ch) => ch !== undefined && /[A-Za-z0-9_]/.test(ch);
  let i = 0;
  while (i < n) {
    const c = src[i];
    const d = src[i + 1];
    if (c === '/' && d === '/') {
      let j = i;
      while (j < n && src[j] !== '\n') j++;
      wipe(i, j);
      i = j;
      continue;
    }
    if (c === '/' && d === '*') {
      let depth = 1;
      let j = i + 2;
      while (j < n && depth > 0) {
        if (src[j] === '/' && src[j + 1] === '*') {
          depth++;
          j += 2;
        } else if (src[j] === '*' && src[j + 1] === '/') {
          depth--;
          j += 2;
        } else j++;
      }
      wipe(i, j);
      i = j;
      continue;
    }
    // A raw string, r"…" or r#"…"# (after a b or c too): no escapes; it ends at a quote followed by
    // as many hashes as it opened with.
    if ((c === 'r' || ((c === 'b' || c === 'c') && d === 'r')) && !ident(src[i - 1])) {
      const from = c === 'r' ? i + 1 : i + 2;
      let j = from;
      while (src[j] === '#') j++;
      if (src[j] === '"') {
        const close = `"${'#'.repeat(j - from)}`;
        const end = src.indexOf(close, j + 1);
        const stop = end < 0 ? n : end;
        wipe(j + 1, stop);
        i = end < 0 ? n : end + close.length;
        continue;
      }
    }
    if (c === '"') {
      let j = i + 1;
      while (j < n && src[j] !== '"') j += src[j] === '\\' ? 2 : 1;
      wipe(i + 1, j);
      i = j + 1;
      continue;
    }
    if (c === "'") {
      // A char literal: '\…' or one character (a surrogate pair is one). Anything else is a
      // lifetime or a label, which is code.
      if (d === '\\') {
        let j = i + 3;
        while (j < n && src[j] !== "'" && src[j] !== '\n') j++;
        wipe(i + 1, j);
        i = j + 1;
        continue;
      }
      if (d !== undefined && d !== '\n' && src[i + 2] === "'") {
        wipe(i + 1, i + 2);
        i += 3;
        continue;
      }
      const code = src.charCodeAt(i + 1);
      if (code >= 0xd800 && code <= 0xdbff && src[i + 3] === "'") {
        wipe(i + 1, i + 3);
        i += 4;
        continue;
      }
    }
    i++;
  }
  return out.join('');
}

// The blanked text as tokens: identifiers (a raw `r#name` as `name`), `::`, and single characters.
function tokens(t) {
  const out = [];
  const re = /(r#)?([A-Za-z_][A-Za-z0-9_]*)|(::)|(\S)/g;
  let m;
  while ((m = re.exec(t))) {
    if (m[2] !== undefined) out.push({ k: 'id', v: m[2], o: m.index });
    else out.push({ k: 'p', v: m[3] || m[4], o: m.index });
  }
  return out;
}

const isId = (tk, v) => tk && tk.k === 'id' && (v === undefined || tk.v === v);
const isP = (tk, v) => tk && tk.k === 'p' && tk.v === v;

// The `use` and `extern crate` declarations: what each brings into scope, and the token ranges
// they cover (which the call scan skips).
function declarations(tk) {
  const imports = []; // { name, full, glob, pub, at }
  const spans = [];
  for (let i = 0; i < tk.length; i++) {
    if (isId(tk[i], 'extern') && isId(tk[i + 1], 'crate') && isId(tk[i + 2])) {
      const full = tk[i + 2].v;
      let j = i + 3;
      let name = full;
      if (isId(tk[j], 'as') && isId(tk[j + 1])) {
        name = tk[j + 1].v;
        j += 2;
      }
      imports.push({ name, full, glob: false, pub: false, at: tk[i].o });
      spans.push([i, j]);
      i = j;
      continue;
    }
    if (!isId(tk[i], 'use')) continue;
    // `pub`, `pub(crate)`, `pub(in path)` before it.
    let pub = false;
    let b = i - 1;
    if (isP(tk[b], ')')) {
      let k = b;
      while (k >= 0 && !isP(tk[k], '(')) k--;
      if (isId(tk[k - 1], 'pub')) pub = true;
    } else if (isId(tk[b], 'pub')) pub = true;
    let end = i + 1;
    while (end < tk.length && !isP(tk[end], ';')) end++;
    const at = tk[i].o;
    const tree = (j, prefix) => {
      if (isP(tk[j], '::')) j++;
      const segs = [...prefix];
      while (j < end) {
        const x = tk[j];
        if (isP(x, '{')) {
          j++;
          while (j < end && !isP(tk[j], '}')) {
            j = tree(j, segs);
            if (isP(tk[j], ',')) j++;
          }
          return j + 1;
        }
        if (isP(x, '*')) {
          imports.push({ name: null, full: segs.join('::'), glob: true, pub, at });
          return j + 1;
        }
        if (x.k !== 'id') return j + 1;
        if (isP(tk[j + 1], '::')) {
          segs.push(x.v);
          j += 2;
          continue;
        }
        let full;
        let name;
        if (x.v === 'self') {
          full = segs.join('::');
          name = segs[segs.length - 1];
        } else {
          full = [...segs, x.v].join('::');
          name = x.v;
        }
        j++;
        if (isId(tk[j], 'as') && tk[j + 1]) {
          name = tk[j + 1].v;
          j += 2;
        }
        if (name && name !== '_') imports.push({ name, full, glob: false, pub, at });
        else imports.push({ name: null, full, glob: false, pub, at });
        return j;
      }
      return j;
    };
    tree(i + 1, []);
    spans.push([i, end]);
    i = end;
  }
  return { imports, spans };
}

// name -> the set of full paths a file's imports give it, globs of a prefix of a named path included.
function aliasMap(imports) {
  const map = new Map();
  const add = (name, full) => {
    if (!map.has(name)) map.set(name, new Set());
    map.get(name).add(full);
  };
  for (const im of imports) {
    if (!im.glob) {
      if (im.name) add(im.name, im.full);
      continue;
    }
    for (const named of NAMED) {
      if (!named.startsWith(`${im.full}::`)) continue;
      const seg = named.slice(im.full.length + 2).split('::')[0];
      add(seg, `${im.full}::${seg}`);
    }
  }
  return map;
}

// The innermost function around each token, by the braces that open function bodies.
function functions(tk) {
  const fnAt = new Array(tk.length).fill(null);
  const stack = [];
  let pending = null;
  let paren = 0;
  for (let i = 0; i < tk.length; i++) {
    const x = tk[i];
    if (isId(x, 'fn') && isId(tk[i + 1])) pending = { name: tk[i + 1].v, paren };
    else if (isP(x, '(') || isP(x, '[')) paren++;
    else if (isP(x, ')') || isP(x, ']')) paren--;
    else if (isP(x, ';') && pending && paren === pending.paren) pending = null;
    else if (isP(x, '{')) {
      if (pending && paren === pending.paren) {
        stack.push(pending.name);
        pending = null;
      } else stack.push(stack.length ? stack[stack.length - 1] : null);
    } else if (isP(x, '}')) stack.pop();
    fnAt[i] = stack.length ? stack[stack.length - 1] : null;
  }
  return fnAt;
}

const lineOf = (src) => {
  const starts = [0];
  for (let i = 0; i < src.length; i++) if (src[i] === '\n') starts.push(i + 1);
  return (off) => {
    let lo = 0;
    let hi = starts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (starts[mid] <= off) lo = mid;
      else hi = mid - 1;
    }
    return lo + 1;
  };
};

// Each call of the six in one file: { line, fn, form, path }.
function calls(t, union, line) {
  const tk = tokens(t);
  const { imports, spans } = declarations(tk);
  const local = aliasMap(imports);
  const fnAt = functions(tk);
  const skip = new Array(tk.length).fill(false);
  for (const [a, b] of spans) for (let k = a; k <= b && k < tk.length; k++) skip[k] = true;
  const out = [];
  const hit = (i, form, p) => out.push({ line: line(tk[i].o), fn: fnAt[i], form, path: p });

  // A `pub use` of one of the six.
  for (const im of imports) {
    if (!im.pub) continue;
    const p = canonical(im.full);
    if (p) out.push({ line: line(im.at), fn: null, form: 're-export', path: p });
  }

  const resolve = (map, segs) => {
    const found = [];
    const heads = map.get(segs[0]);
    if (!heads) return found;
    for (const h of heads) {
      const p = canonical([h, ...segs.slice(1)].join('::'));
      if (p) found.push(p);
    }
    return found;
  };

  for (let i = 0; i < tk.length; i++) {
    if (skip[i]) continue;
    const x = tk[i];
    const prev = tk[i - 1];

    // Method forms.
    if (isP(x, '.') && isId(tk[i + 1], 'with_subscriber') && isP(tk[i + 2], '(')) {
      hit(i + 1, 'method .with_subscriber()', 'tracing::instrument::WithSubscriber::with_subscriber');
      continue;
    }
    if (isP(x, '.') && isId(tk[i + 1], 'set_default') && isP(tk[i + 2], '(') && isP(tk[i + 3], ')')) {
      hit(i + 1, 'method .set_default()', 'tracing_subscriber::util::SubscriberInitExt::set_default');
      continue;
    }

    // `<S as Trait>::name`.
    if (isId(x, 'as') && !skip[i]) {
      const segs = [];
      let j = i + 1;
      if (isP(tk[j], '::')) j++;
      while (isId(tk[j])) {
        segs.push(tk[j].v);
        if (isP(tk[j + 1], '::') && isId(tk[j + 2])) j += 2;
        else break;
      }
      if (segs.length && isP(tk[j + 1], '>') && isP(tk[j + 2], '::') && isId(tk[j + 3])) {
        const full = [...segs, tk[j + 3].v];
        const ps = new Set([canonical(full.join('::')), ...resolve(local, full)].filter(Boolean));
        for (const p of ps) hit(j + 3, 'qualified path', p);
      }
      continue;
    }

    // A path: it starts at an identifier (or a leading `::`) that no `::` or `.` comes before.
    if (x.k !== 'id' && !(isP(x, '::') && isId(tk[i + 1]))) continue;
    if (isP(prev, '::') || isP(prev, '.')) continue;
    if (x.k === 'id' && isP(prev, '::')) continue;
    const segs = [];
    let j = isP(x, '::') ? i + 1 : i;
    const lead = isP(x, '::');
    while (isId(tk[j])) {
      segs.push(tk[j].v);
      if (isP(tk[j + 1], '::') && isId(tk[j + 2])) j += 2;
      else break;
    }
    const last = j;
    if (!segs.length) continue;
    i = last;
    const found = new Set();
    const forms = [];
    if (segs.length === 1) {
      // A bare name: one a `use` gave this file, never a definition, a binding or a field.
      if (lead) continue;
      if (isId(prev, 'fn') || isId(prev, 'let') || isId(prev, 'mut') || isId(prev, 'struct') || isId(prev, 'mod')) {
        continue;
      }
      if (isP(tk[last + 1], ':') || isP(tk[last + 1], '!')) continue;
      for (const p of resolve(local, segs)) {
        const via = [...local.get(segs[0])].find((h) => canonical(h) === p);
        const tail = via ? via.split('::').pop() : null;
        found.add(p);
        forms.push(tail && tail !== segs[0] ? 'renamed import' : 'import');
      }
    } else {
      const direct = canonical(segs.join('::'));
      if (direct) {
        found.add(direct);
        forms.push('path');
      } else if (!lead) {
        for (const p of resolve(local, segs)) {
          found.add(p);
          forms.push('module import');
        }
        if (!found.size && ['crate', 'super', 'self'].includes(segs[0])) {
          let k = 0;
          while (['crate', 'super', 'self'].includes(segs[k])) k++;
          for (; k < segs.length && !found.size; k++) {
            const rest = segs.slice(k);
            const p = canonical(rest.join('::'));
            if (p) found.add(p);
            for (const q of resolve(union, rest)) found.add(q);
          }
          if (found.size) forms.push('crate path');
        }
      }
    }
    let f = 0;
    for (const p of found) hit(last, forms[f++] || forms[0], p);
  }
  return out;
}

// The six paths #3403's entries in a clippy.toml name (each such entry's reason says `#3403`).
function clippyPaths(text) {
  const out = [];
  const re = /\{\s*path\s*=\s*"([^"]+)"\s*,\s*reason\s*=\s*"([^"]*)"\s*\}/g;
  let m;
  while ((m = re.exec(text))) if (/#3403\b/.test(m[2])) out.push(m[1]);
  return out;
}

function audit(root) {
  const faults = [];
  const seen = { files: 0, calls: 0, allowed: 0 };

  // The list against the root clippy.toml.
  let toml = null;
  try {
    toml = fs.readFileSync(path.join(root, 'clippy.toml'), 'utf8');
  } catch {
    faults.push('clippy.toml: list drift: no root clippy.toml to read #3403\'s entries from');
  }
  if (toml !== null) {
    const listed = clippyPaths(toml);
    for (const p of TARGETS) {
      if (!listed.includes(p)) {
        faults.push(
          `clippy.toml: list drift: ${p} is in this audit's TARGETS but not in #3403's entries; ` +
            'fix: make the two lists name the same paths'
        );
      }
    }
    for (const p of listed) {
      if (!TARGETS.includes(p)) {
        faults.push(
          `clippy.toml: list drift: ${p} is in #3403's entries but not in this audit's TARGETS; ` +
            'fix: add it to TARGETS in scripts/scoped-default-audit.cjs, and a self-test cell for it'
        );
      }
    }
  }

  const files = sources(root);
  seen.files = files.length;
  const texts = new Map();
  const union = new Map();
  for (const rel of files) {
    const src = fs.readFileSync(path.join(root, rel), 'utf8');
    const t = blank(src);
    texts.set(rel, { src, t });
    for (const [name, set] of aliasMap(declarations(tokens(t)).imports)) {
      if (!union.has(name)) union.set(name, new Set());
      for (const full of set) union.get(name).add(full);
    }
  }

  const used = ALLOWED.map(() => 0);
  for (const rel of files) {
    const { src, t } = texts.get(rel);
    for (const c of calls(t, union, lineOf(src))) {
      seen.calls++;
      const a = ALLOWED.findIndex((e) => e.file === rel && e.fn === c.fn && e.path === c.path);
      if (a >= 0 && used[a] === 0 && c.form !== 're-export') {
        used[a]++;
        seen.allowed++;
        continue;
      }
      const where = c.fn ? ` in fn ${c.fn}` : '';
      const again = a >= 0 ? ' (a second call in a listed function: review it as a new caller)' : '';
      const fix =
        c.form === 're-export'
          ? 'remove the re-export: a caller names the path itself, where this audit can read it'
          : FIX_TEST;
      faults.push(`${rel}:${c.line}: ${c.form}: ${c.path}${where}${again}; fix: ${fix}`);
    }
  }
  ALLOWED.forEach((e, k) => {
    if (used[k] === 0) {
      faults.push(
        `${e.file}: list drift: ALLOWED names fn ${e.fn} calling ${e.path}, and the tree has no such call; ` +
          'fix: remove the entry from ALLOWED in scripts/scoped-default-audit.cjs, or point it at the caller\'s new name'
      );
    }
  });
  return { faults, seen };
}

// --selftest: each cell is a throwaway tree holding the root clippy.toml's six entries, the listed
// callers in their files, and one planted file. A fault cell must read exactly one fault, of its
// form; a sound cell must read none. The first cell is #4696's shape.
const TOML =
  'disallowed-methods = [\n' +
  '    { path = "tracing_subscriber::fmt::fmt", reason = "a console colours only on a terminal (root clippy.toml, #3938)" },\n' +
  TARGETS.map((p) => `    { path = "${p}", reason = "a test reads its own log lines through roomler-log-capture (root clippy.toml, #3403)" },\n`).join('') +
  ']\n';

const LISTED = {
  'crates/log-capture/src/lib.rs':
    'pub fn set_default<S>(subscriber: S) -> Scope {\n    scoped(&Dispatch::new(subscriber), second())\n}\n' +
    'pub fn with_default<S, T>(subscriber: S, f: impl FnOnce() -> T) -> T {\n    let _scope = set_default(subscriber);\n    f()\n}\n' +
    '#[expect(clippy::disallowed_methods, reason = "the capture helper")]\n' +
    'fn scoped(dispatch: &Dispatch, second: Dispatch) -> Scope {\n' +
    '    Scope { scope: Some(tracing::dispatcher::set_default(dispatch)), _second: second }\n}\n' +
    '#[expect(clippy::disallowed_methods, reason = "the capture helper")]\n' +
    'fn polled<F: Future>(f: F, dispatch: Dispatch) -> tracing::instrument::WithDispatch<F> {\n' +
    '    tracing::instrument::WithSubscriber::with_subscriber(f, dispatch)\n}\n',
  'agents/roomlerd/src/clipboard.rs':
    '#[cfg(target_os = "linux")]\n#[expect(clippy::disallowed_methods, reason = "production, not a capture")]\n' +
    'fn quietly_drop<T>(handle: T) {\n' +
    '    let all_but = tracing::Dispatch::new(AllBut(tracing::dispatcher::get_default(Clone::clone)));\n' +
    '    tracing::dispatcher::with_default(&all_but, move || drop(handle));\n}\n',
  'agents/roomlerd/src/input/enigo_backend.rs':
    'fn run_worker(mut enigo: Enigo, rx: std_mpsc::Receiver<Job>) {\n    while let Ok(job) = rx.recv() {\n' +
    '        match job {\n            Job::Input(msg) => {}\n            #[cfg(target_os = "linux")]\n' +
    '            Job::Gone => {\n                let quiet = tracing::Dispatch::none();\n' +
    '                #[expect(clippy::disallowed_methods, reason = "production, not a capture")]\n' +
    '                tracing::dispatcher::with_default(&quiet, move || drop(enigo));\n                return;\n' +
    '            }\n        }\n    }\n}\n',
  'crates/agent-core/src/logging/held_logs.rs':
    'fn keeping_its_lines<T>(start: impl FnOnce() -> T) -> T {\n' +
    '    #[expect(clippy::disallowed_methods, reason = "a buffer (#3938)")]\n' +
    '    let keeper = tracing_subscriber::fmt().with_ansi(false).finish();\n' +
    '    #[expect(clippy::disallowed_methods, reason = "production, not a capture")]\n' +
    '    let done = tracing::subscriber::with_default(keeper, start);\n    done\n}\n',
};

const T = 'crates/tests/tests/planted.rs';
const CELLS = [
  {
    name: "#4696's shape: a fn-level #3938 expect over a fmt subscriber and tracing::subscriber::set_default",
    form: 'path',
    src:
      '#[expect(\n    clippy::disallowed_methods,\n' +
      '    reason = "a test\'s capture: a buffer, never coloured (root clippy.toml, #3938)"\n)]\n' +
      'fn start() -> Logged {\n    let lines = Captured::default();\n' +
      '    let subscriber = tracing_subscriber::fmt().with_writer(lines.clone()).finish();\n' +
      '    let guard = tracing::subscriber::set_default(subscriber);\n    Logged { lines, guard }\n}\n',
  },
  ...TARGETS.map((p) => ({
    name: `the full path ${p}`,
    form: 'path',
    src: `#[allow(clippy::disallowed_methods)]\nfn capture() {\n    let _g = ${p}(make());\n}\n`,
  })),
  {
    name: 'a leading :: and a turbofish',
    form: 'path',
    src: 'fn capture() {\n    ::tracing::subscriber::with_default::<_, _, ()>(sub, || ());\n}\n',
  },
  {
    name: 'a function used as a value',
    form: 'path',
    src: 'fn capture() {\n    let set = tracing::dispatcher::set_default;\n    let _g = set(&d);\n}\n',
  },
  {
    name: "tracing-core's dispatcher function, which tracing re-exports",
    form: 'path',
    src: 'fn capture() {\n    let _g = tracing_core::dispatcher::set_default(&d);\n}\n',
  },
  {
    name: 'a use of the function, then its bare name',
    form: 'import',
    src: 'use tracing::subscriber::set_default;\n\nfn capture() {\n    let _g = set_default(sub);\n}\n',
  },
  {
    name: 'a use inside the function, in a group',
    form: 'import',
    src: 'fn capture() {\n    use tracing::{dispatcher::{with_default, Dispatch}, Level};\n    with_default(&d, || ());\n}\n',
  },
  {
    name: 'a renamed import',
    form: 'renamed import',
    src: 'use tracing::subscriber::with_default as quietly;\n\nfn capture() {\n    quietly(sub, || ());\n}\n',
  },
  {
    name: 'a glob of the module, then the bare name',
    form: 'import',
    src: 'use tracing::dispatcher::*;\n\nfn capture() {\n    with_default(&d, || ());\n}\n',
  },
  {
    name: 'a use of the module, then subscriber::with_default',
    form: 'module import',
    src: 'use tracing::subscriber;\n\nfn capture() {\n    subscriber::with_default(sub, || ());\n}\n',
  },
  {
    name: 'a use of the module with self, then dispatcher::set_default',
    form: 'module import',
    src: 'use tracing::{self, dispatcher::{self, Dispatch}};\n\nfn capture() {\n    let _g = dispatcher::set_default(&d);\n}\n',
  },
  {
    name: 'a renamed crate',
    form: 'module import',
    src: 'use ::tracing as tr;\n\nfn capture() {\n    let _g = tr::subscriber::set_default(sub);\n}\n',
  },
  {
    name: 'the trait by its import, called by path',
    form: 'module import',
    src: 'use tracing_subscriber::util::SubscriberInitExt;\n\nfn capture() {\n    let _g = SubscriberInitExt::set_default(sub);\n}\n',
  },
  {
    name: 'the trait in a qualified path',
    form: 'qualified path',
    src: 'fn capture<S>(sub: S) {\n    let _g = <S as tracing_subscriber::util::SubscriberInitExt>::set_default(sub);\n}\n',
  },
  {
    name: 'a child module through super::',
    form: 'crate path',
    src:
      'use tracing::subscriber::set_default;\n\n#[cfg(test)]\nmod tests {\n' +
      '    fn capture() {\n        let _g = super::set_default(sub);\n    }\n}\n',
  },
  {
    name: "another file's import, through crate::",
    form: 'crate path',
    extra: { rel: 'crates/tests/src/lib.rs', src: 'use tracing::dispatcher;\n\npub mod planted;\n' },
    rel: 'crates/tests/src/planted.rs',
    src: 'fn capture() {\n    let _g = crate::dispatcher::set_default(&d);\n}\n',
  },
  {
    name: 'a re-export',
    form: 're-export',
    src: 'pub(crate) use tracing::subscriber::set_default as scoped;\n',
  },
  {
    name: 'the method .with_subscriber()',
    form: 'method .with_subscriber()',
    src: 'use tracing::instrument::WithSubscriber;\n\nasync fn capture() {\n    run().with_subscriber(sub).await;\n}\n',
  },
  {
    name: 'the method .set_default() with no argument, across lines',
    form: 'method .set_default()',
    src:
      'use tracing_subscriber::prelude::*;\n\nfn capture() {\n    let _g = tracing_subscriber::registry()\n' +
      '        .with(layer)\n        .set_default(\n        );\n}\n',
  },
  {
    name: 'a second call in a listed function',
    form: 'path',
    rel: 'agents/roomlerd/src/clipboard.rs',
    src:
      LISTED['agents/roomlerd/src/clipboard.rs'] +
      'fn quietly_drop_two<T>(handle: T) {}\n' +
      '#[cfg(test)]\nmod tests {\n    fn quietly_drop() {\n        tracing::dispatcher::with_default(&d, || ());\n    }\n}\n',
  },
  {
    name: 'a listed path in a function the list does not name',
    form: 'path',
    rel: 'crates/log-capture/src/lib.rs',
    src: LISTED['crates/log-capture/src/lib.rs'] + 'fn unlisted() {\n    let _g = tracing::dispatcher::set_default(&d);\n}\n',
  },
  {
    name: "a test file of the helper's crate",
    form: 'path',
    rel: 'crates/log-capture/tests/planted.rs',
    src: 'fn capture() {\n    let _g = tracing::subscriber::set_default(sub);\n}\n',
  },
  {
    name: 'a listed caller the tree no longer has',
    form: 'list drift',
    rel: 'crates/agent-core/src/logging/held_logs.rs',
    src: 'fn keeping_its_lines<T>(start: impl FnOnce() -> T) -> T {\n    start()\n}\n',
  },
  {
    name: "a seventh #3403 entry in clippy.toml that the audit's list does not name",
    form: 'list drift',
    toml: TOML.replace(
      ']\n',
      '    { path = "tracing::subscriber::set_global_default", reason = "a scoped default (root clippy.toml, #3403)" },\n]\n'
    ),
    src: 'fn f() {}\n',
  },
  // Sound forms.
  {
    name: 'the listed callers, as they are',
    src: 'fn f() {}\n',
  },
  {
    name: "the config crate's builder .set_default(key, value), on one line and across lines",
    rel: 'crates/config/src/lib.rs',
    src:
      'pub fn load() -> Result<Settings, ConfigError> {\n    let s = Config::builder()\n' +
      '        .set_default("app.port", 3000)?\n        .set_default(\n            "app.host",\n            "0.0.0.0",\n        )?\n' +
      '        .build()?;\n    s.try_deserialize()\n}\n',
  },
  {
    name: 'the helper, by its own paths',
    src:
      'fn capture() {\n    let _s = roomler_log_capture::set_default(sub);\n' +
      '    roomler_log_capture::with_default(sub, || ());\n' +
      '    let _ = roomler_log_capture::with_default_async(sub, f);\n' +
      '    let _ = roomler_log_capture::fmt(log.clone()).finish();\n}\n',
  },
  {
    name: "the helper's names imported, then bare",
    src: 'use roomler_log_capture::{set_default, with_default};\n\nfn capture() {\n    let _s = set_default(sub);\n    with_default(sub, || ());\n}\n',
  },
  {
    name: 'the paths in comments, doc comments and strings',
    src:
      '//! Never `tracing::subscriber::set_default` by hand.\n' +
      '/// As `tracing::dispatcher::with_default(&d, f)` would; see `.with_subscriber(d)`.\n' +
      '/* tracing::subscriber::with_default( in a block comment /* nested */ */\n' +
      'fn f() {\n    let s = "tracing::dispatcher::set_default(&d)";\n' +
      "    let r = r#\"x.set_default() and tracing::subscriber::set_default\"#;\n    let c = '\"';\n" +
      "    let l: &'static str = \"tracing_subscriber::util::SubscriberInitExt::set_default\";\n}\n",
  },
  {
    name: "tracing's other dispatcher functions and the other class",
    src:
      'use tracing::subscriber::NoSubscriber;\n\nfn f() {\n' +
      '    let d = tracing::Dispatch::new(NoSubscriber::default());\n' +
      '    tracing::dispatcher::get_default(|d| d.clone());\n' +
      '    let _ = tracing::subscriber::set_global_default(sub);\n' +
      '    let _ = tracing::dispatcher::set_global_default(d);\n' +
      '    tokio::spawn(run().with_current_subscriber());\n}\n',
  },
  {
    name: 'look-alike names that are not the six',
    src:
      'fn set_default_dacl(token: Handle) {}\nfn with_default_cells<T>(names: &[&str], f: impl FnOnce() -> T) -> T { f() }\n' +
      'fn f() {\n    set_default_dacl(t);\n    crate::capture::with_default_cells(&["av1_qsv"], || ());\n' +
      '    let cfg = Cfg { set_default: true };\n    opts.set_default(true);\n}\n',
  },
  {
    name: 'a vendored crate, which the workspace excludes',
    rel: 'crates/vendored/webrtc/tests/upstream.rs',
    src: 'fn f() {\n    let _g = tracing::subscriber::set_default(sub);\n}\n',
  },
];

function selftest() {
  let wrong = 0;
  for (const cell of CELLS) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'scoped-default-audit-'));
    try {
      const files = { ...LISTED, [cell.rel || T]: cell.src };
      if (cell.extra) files[cell.extra.rel] = cell.extra.src;
      fs.writeFileSync(path.join(root, 'clippy.toml'), cell.toml || TOML);
      for (const [rel, src] of Object.entries(files)) {
        fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
        fs.writeFileSync(path.join(root, rel), src);
      }
      const { faults } = audit(root);
      if (cell.form) {
        const hit = faults.filter((f) => f.includes(`: ${cell.form}: `));
        if (hit.length === 1 && faults.length === 1) {
          console.log(`caught   ${cell.name}\n         ${hit[0]}`);
        } else {
          wrong++;
          console.log(`MISSED   ${cell.name}: expected one "${cell.form}" fault, read ${faults.length}`);
          for (const f of faults) console.log(`         ${f}`);
        }
      } else if (faults.length === 0) {
        console.log(`passes   ${cell.name}`);
      } else {
        wrong++;
        console.log(`REFUSED  ${cell.name}`);
        for (const f of faults) console.log(`         ${f}`);
      }
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  }
  console.log(
    wrong === 0
      ? `scoped-default-audit selftest: all ${CELLS.length} cells as expected`
      : `scoped-default-audit selftest: ${wrong} of ${CELLS.length} cells wrong`
  );
  return wrong === 0 ? 0 : 1;
}

function main(argv) {
  const usage = 'usage: node scripts/scoped-default-audit.cjs [--selftest | --root <dir>]';
  if (argv[0] === '--selftest' && argv.length === 1) return selftest();
  let root = REPO;
  if (argv[0] === '--root' && argv[1] && argv.length === 2) root = path.resolve(argv[1]);
  else if (argv.length) {
    console.error(usage);
    return 2;
  }
  const { faults, seen } = audit(root);
  for (const f of faults) console.log(f);
  console.log(
    `scoped-default-audit: ${seen.files} sources, ${seen.calls} scoped-default calls, ` +
      `${seen.allowed} of them the ${ALLOWED.length} listed callers; ${faults.length} fault${faults.length === 1 ? '' : 's'}`
  );
  return faults.length ? 1 : 0;
}

process.exitCode = main(process.argv.slice(2));
