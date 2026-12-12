#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// Finds the section of the docs that answers a question, so that a session
// reads forty lines of a doc and not the doc.
//
//   node docs/tools/docs-find.cjs <words...> [--in <path prefix>]... [--top N]
//   node docs/tools/docs-find.cjs --outline <doc> [--depth N] [--under <words>]
//   node docs/tools/docs-find.cjs --fr <N> [--full]
//   node docs/tools/docs-find.cjs --fr <words...>
//   node docs/tools/docs-find.cjs --rules <path>...
//   node docs/tools/docs-find.cjs --bench [<cases file>] [--verbose]
//   node docs/tools/docs-find.cjs --selftest
//
//   --root <checkout>  reads that checkout's docs and not those of the one the
//                      shell stands in: a worktree whose branch has no copy of
//                      this script is searched with another checkout's copy.
//
// Why it exists. The engineering docs are a field record and are long on
// purpose: docs/remote-control.md is ~900 KB, docs/rate-control.md ~870 KB, the
// FR registry holds rows of 12 KB on one line, and docs/README.md, the index of
// them all, is 74 KB by itself. A session that reads one of them whole has
// spent its context before it has changed a line, and one that greps for a
// word gets a few hundred lines with no way to tell which section is the
// answer. This prints the few sections that match best, each as
// `path:first-last`, with its size and the headings above it, and the session
// then reads that range (Read with offset and limit).
//
// What it reads. Every tracked or new `.md` under docs/, .claude/ and the
// repository root, from the working tree, so a doc edited a minute ago is
// found as it stands. `--in ui/docs` (any path prefix, repeatable) names
// another corpus or narrows this one. It keeps no index and no cache: a query
// reads the corpus again, which takes about a third of a second, so nothing can be
// stale, nothing is left in a worktree, and nothing needs rebuilding after a
// pull. It needs Node 18 or later, and lists the files through git where there is one.
//
// How a search ranks. A doc is cut at its headings (a `#` line inside a code
// fence is not one), and a section longer than WINDOW_SPLIT characters is cut
// again at blank lines into windows of about WINDOW characters, so a hit names
// forty lines and not a chapter. A query word is reduced to its stem
// ("encoders" finds "encoding"), a word pair is also tried joined ("key
// strokes" finds "keystrokes"), and a few everyday words are widened to the
// words the docs use (ALIASES: "paste" finds "clipboard"). A window scores by
// BM25 over its own text, with more weight for a word in its headings, in the
// headings above it, in the file's name and in the file's row of
// docs/README.md, and it scores far higher when it holds every word of the
// query than when it repeats one. At most PER_FILE results come from one file.
//
// `--outline` prints a doc's headings with the line each starts on and the
// size under it. `--fr N` prints an FR's registry row in short (the row is one
// very long line, which a line-based read cannot cut) and the outline of its
// spec; `--fr` with words searches the specs. Looking an FR up claims nothing:
// a number is claimed by a registry row and an issue, as docs/fr/README.md
// says. `--rules` names the rules under .claude/rules/ whose `paths:` match a
// file: such a rule loads by itself only when a session reads or edits that
// file inside the folder it started in, so a session that works in another
// worktree, or plans from search output, opens them by hand.
//
// `--bench` holds the search against the questions in
// docs/tools/docs-find-cases.tsv, each with the doc and the heading that answers
// it, and prints how often the answer is the first result, in the first three
// and in the first five. A case whose heading no longer exists is reported as
// gone and not counted, so a renamed heading shows up as a line to fix, not as
// a worse score. A change to the ranking is tuned on that file and judged on
// docs-find-heldout.tsv beside it: eighty questions held out from the tuning.
// The bench ends with a fault when a case is gone or a line is malformed.
'use strict'

const fs = require('node:fs')
const path = require('node:path')
const { execFileSync } = require('node:child_process')

const WINDOW = 2600 // characters a window aims for
const WINDOW_SPLIT = 4200 // a section longer than this is cut into windows
const PER_FILE = 3 // results one file may hold in an answer
const MERGE_MAX = 8000 // neighbouring windows are shown as one result up to this size
const TOP = 6
const OUTLINE_MAX = 90
const DEFAULT_CORPUS = ['docs/', '.claude/', '']

const STOP = new Set(
  ('a an and are as at be been by can could do does did for from had has have how i if in into is it its of on or our so ' +
    'than that the their then there these this those to was we were what when where which who why will with would you your ' +
    'about after before any some one get gets use used uses using need needs happen happens work works say says said ' +
    'out up come comes wrong while during all also just no not itself own still must done should each every other another ' +
    'both same only my me he she they them his her whose whom gets got goes go make makes made let lets way thing things')
    .split(' '),
)

// Everyday words widened to the words the docs use. Each alias counts for the
// query word it stands under, at ALIAS_WEIGHT of a direct hit. The list was
// written from the docs' own vocabulary and from questions that missed. Keep
// it short: add a line when a real question missed its section, and never
// from a question of the held-out file.
const ALIAS_WEIGHT = 0.7
const ALIASES = {
  paste: ['clipboard'],
  copy: ['clipboard'],
  keystroke: ['keyboard', 'key', 'scancode'],
  keypress: ['keyboard', 'key', 'scancode'],
  typing: ['keyboard', 'key'],
  typed: ['keyboard', 'key'],
  keyboard: ['key', 'scancode'],
  mouse: ['pointer', 'cursor'],
  cursor: ['pointer'],
  screen: ['display', 'capture'],
  monitor: ['display'],
  encoder: ['codec', 'backend', 'cell'],
  encoding: ['encoder', 'codec'],
  quality: ['bitrate', 'rate'],
  bitrate: ['rate'],
  lag: ['latency'],
  slow: ['latency', 'stall'],
  network: ['overlay', 'tunnel'],
  vpn: ['overlay', 'wireguard', 'tunnel'],
  mesh: ['overlay', 'wireguard'],
  firewall: ['nat', 'wfp'],
  conference: ['conferencing', 'call', 'sfu', 'mediasoup'],
  meeting: ['conference', 'call', 'room'],
  video: ['media', 'camera'],
  install: ['installer', 'setup', 'wizard'],
  installer: ['setup', 'wizard', 'msi', 'pkg', 'deb'],
  uninstall: ['remove', 'purge'],
  update: ['updater', 'upgrade'],
  upgrade: ['update', 'updater'],
  deploy: ['promote', 'roll', 'rollout'],
  release: ['promote', 'cut', 'tag'],
  rollback: ['revert', 'roll'],
  login: ['auth', 'session'],
  permission: ['role', 'bit'],
  tenant: ['org', 'organisation'],
  remove: ['uninstall'],
  delete: ['remove', 'purge'],
  database: ['mongo', 'mongodb'],
  db: ['mongo', 'mongodb'],
  rollout: ['roll', 'promote'],
  restart: ['roll', 'reboot'],
  freed: ['release', 'reclaim'],
  allocate: ['lease', 'allocation'],
  approve: ['consent'],
  allowed: ['policy', 'permission', 'gate'],
  trust: ['valid', 'validity'],
  colour: ['chroma'],
  color: ['chroma'],
  gpu: ['hardware', 'vaapi', 'nvenc', 'qsv'],
  hardware: ['gpu'],
  router: ['nat'],
  blocked: ['firewall', 'refused'],
  log: ['logs', 'logging'],
  secret: ['key', 'token'],
  windows: ['msi'],
  mac: ['macos'],
  macos: ['mac'],
  linux: ['deb', 'systemd'],
  ssh: ['sshd'],
  relay: ['derp', 'turn'],
  direct: ['p2p'],
  disconnect: ['drop', 'close', 'reconnect'],
  freeze: ['stall', 'frozen'],
  audit: ['record', 'log'],
  record: ['audit'],
  token: ['jwt'],
  keyframe: ['idr'],
  idr: ['keyframe'],
  os: ['platform'],
  platform: ['os'],
}

// ---------------------------------------------------------------- text

function isLower(c) {
  return c >= 97 && c <= 122
}
function isUpper(c) {
  return c >= 65 && c <= 90
}
function isDigit(c) {
  return c >= 48 && c <= 57
}

// The stem a word is matched by, and how many more lowercase letters may
// follow it in a doc ({ s, min, max }). A word of three letters matches itself
// and its plural only ("key" must not find "keyframe"); a longer one matches
// its family ("install" finds "installation", "closed" finds "closing",
// "dragging" finds "drag"). A number matches itself.
function stemOf(word) {
  let w = word.toLowerCase()
  if (/^[0-9]+$/.test(w)) return { s: w, min: 0, max: 0 }
  const whole = w
  let stripped = false
  const cuts = [
    ['ations', 4],
    ['ation', 4],
    ['ments', 4],
    ['ment', 4],
    ['ings', 4],
    ['ing', 3],
    ['ers', 5],
    ['er', 5],
    ['ed', 3],
    ['es', 4],
  ]
  for (const [suffix, least] of cuts) {
    if (w.length - suffix.length >= least && w.endsWith(suffix)) {
      w = w.slice(0, -suffix.length)
      stripped = true
      break
    }
  }
  // "dragging" is "drag" and "stopped" is "stop".
  if (stripped && w.length >= 4 && w[w.length - 1] === w[w.length - 2] && 'bdgmnprt'.includes(w[w.length - 1])) w = w.slice(0, -1)
  if (!stripped && w.length >= 4 && w.endsWith('s') && !w.endsWith('ss') && !w.endsWith('us') && !w.endsWith('is')) w = w.slice(0, -1)
  let min = 0
  if (w.length >= 5 && w.endsWith('e')) {
    // "paste" is matched as "past" plus a letter, so that "pasting" is found and "past" is not.
    w = w.slice(0, -1)
    min = stripped ? 0 : 1
    stripped = true
  }
  if (w.length >= 5) return { s: w, min, max: 6 }
  if (w.length === 4) return { s: w, min, max: 4 }
  // A stem of three letters is too short to stand for a family: "spe" from
  // "speed" would find "spec". It matches its own endings and nothing else.
  if (stripped) return { s: w, min, max: 4, endings: true }
  return { s: w, min: 0, max: -1 } // itself, or its plural
}

// The endings a short stem may carry: "typ" finds "type", "typed", "typing".
const ENDINGS = new Set(['', 'e', 's', 'es', 'ed', 'er', 'ers', 'ing', 'ings'])
function isEnding(tail, stemText) {
  if (ENDINGS.has(tail)) return true
  // "run" finds "running": the last letter doubled, then an ending.
  return tail[0] === stemText[stemText.length - 1] && tail.length > 1 && ENDINGS.has(tail.slice(1))
}

function stem(word) {
  return stemOf(word).s
}

function words(text) {
  return (text.toLowerCase().match(/[a-z0-9]+/g) || []).filter((w) => !STOP.has(w))
}

// A query becomes terms. Each term holds the stems that count for it: its own,
// the stem of the word joined to the next one, and its aliases. "FR" says that
// the question is about the FRs and is no word to match: every spec holds it.
function parseQuery(text) {
  const ws = []
  let fr = false
  for (const w of words(text)) {
    if (w === 'fr' || w === 'frs') fr = true
    else if (!ws.includes(w)) ws.push(w)
  }
  const add = (t, word, weight) => {
    const st = stemOf(word)
    const had = t.pats.get(st.s)
    if (!had || had.w < weight) t.pats.set(st.s, { w: weight, min: st.min, max: st.max, endings: st.endings })
  }
  const terms = ws.map((w) => {
    const t = { word: w, pats: new Map() }
    add(t, w, 1)
    return t
  })
  for (let i = 0; i + 1 < ws.length; i++) {
    if (/^[a-z]+$/.test(ws[i]) && /^[a-z]+$/.test(ws[i + 1])) {
      for (const t of [terms[i], terms[i + 1]]) add(t, ws[i] + ws[i + 1], 1)
    }
  }
  for (const t of terms) {
    const s = stem(t.word)
    for (const k of new Set([t.word, s, s + 'e'])) {
      // An own key only: "constructor" is a word of the docs, and every object inherits one.
      if (Object.prototype.hasOwnProperty.call(ALIASES, k)) for (const a of ALIASES[k]) add(t, a, ALIAS_WEIGHT)
    }
  }
  terms.fr = fr
  return terms
}

// One pass over a text for every stem of the query: onHit(at, term, weight).
function compile(terms) {
  const owners = new Map() // stem -> [{ term index, weight, min, max }]
  terms.forEach((t, i) => {
    for (const [s, p] of t.pats) {
      if (!owners.has(s)) owners.set(s, [])
      owners.get(s).push({ term: i, weight: p.w, min: p.min, max: p.max, endings: p.endings })
    }
  })
  const stems = [...owners.keys()].sort((a, b) => b.length - a.length)
  if (!stems.length) return null
  const re = new RegExp(stems.map((s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('|'), 'gi')
  return { re, owners }
}

function scan(text, compiled, onHit) {
  const { re, owners } = compiled
  re.lastIndex = 0
  let m
  while ((m = re.exec(text))) {
    const at = m.index
    const s = m[0].toLowerCase()
    const first = text.charCodeAt(at)
    const prev = at > 0 ? text.charCodeAt(at - 1) : 32
    const prevWord = isLower(prev) || isUpper(prev) || isDigit(prev)
    const camel = isLower(prev) && isUpper(first)
    const digitEdge = isDigit(first) && !isDigit(prev)
    if (prevWord && !camel && !digitEdge) {
      re.lastIndex = at + 1
      continue
    }
    const end = at + s.length
    // The letters that follow in the same word. A word in capitals goes on in
    // capitals ("KEYFRAME" is not "key"), up to where a camelCase word starts.
    let tail = 0
    const capitals = isUpper(text.charCodeAt(end - 1))
    for (;;) {
      const c = text.charCodeAt(end + tail)
      if (isLower(c) || (capitals && isUpper(c) && !isLower(text.charCodeAt(end + tail + 1)))) tail++
      else break
    }
    const rest = tail ? text.slice(end, end + tail).toLowerCase() : ''
    let any = false
    for (const o of owners.get(s)) {
      let ok
      if (o.max === 0) ok = tail === 0 && !isDigit(text.charCodeAt(end))
      else if (o.max < 0) ok = rest === '' || rest === 's' || rest === 'es'
      else if (o.endings) ok = tail >= o.min && isEnding(rest, s)
      else ok = tail >= o.min && tail <= o.max
      if (ok) {
        onHit(at, o.term, o.weight)
        any = true
      }
    }
    re.lastIndex = any ? Math.max(end, at + 1) : at + 1
  }
}

// ---------------------------------------------------------------- docs

// Cuts a doc into windows. Each: { first, last (1-based lines), from, to
// (character offsets), heads: the headings above it and its own, level }.
function segment(text) {
  const lines = text.split('\n')
  const out = []
  const stack = [] // { level, title }
  let fence = null
  let start = 0 // line index where the open section starts
  let startOff = 0
  let off = 0
  let heads = []
  const close = (endLine, endOff) => {
    if (endLine <= start) return
    let any = false
    for (let i = start; i < endLine; i++) {
      if (lines[i].trim()) {
        any = true
        break
      }
    }
    if (!any) return
    const size = endOff - startOff
    if (size <= WINDOW_SPLIT) {
      out.push({ first: start + 1, last: endLine, from: startOff, to: endOff, heads })
      return
    }
    // Cut at blank lines, into windows of about WINDOW characters.
    let wStart = start
    let wOff = startOff
    let o = startOff
    for (let i = start; i < endLine; i++) {
      const len = lines[i].length + 1
      const blank = !lines[i].trim()
      const sofar = o - wOff
      if (i > wStart && ((blank && sofar >= WINDOW) || sofar + len > WINDOW * 2)) {
        out.push({ first: wStart + 1, last: i, from: wOff, to: o, heads, part: true, hline: heads.length ? start + 1 : 0 })
        wStart = i
        wOff = o
      }
      o += len
    }
    if (endLine > wStart) out.push({ first: wStart + 1, last: endLine, from: wOff, to: endOff, heads, part: true, hline: heads.length ? start + 1 : 0 })
  }
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i]
    const c = line.charCodeAt(0)
    if (c === 96 || c === 126 || c === 35 || c === 32) {
      const f = /^ {0,3}(`{3,}|~{3,})/.exec(line)
      if (f) {
        if (fence === null) fence = f[1]
        else if (f[1][0] === fence[0] && f[1].length >= fence.length && !line.trim().slice(f[1].length).trim()) fence = null
      } else if (fence === null) {
        const h = /^ {0,3}(#{1,6})[ \t]+(.*?)[ \t]*#*[ \t]*$/.exec(line)
        if (h && h[2]) {
          close(i, off)
          const level = h[1].length
          while (stack.length && stack[stack.length - 1].level >= level) stack.pop()
          stack.push({ level, title: h[2] })
          heads = stack.map((s) => s.title)
          start = i
          startOff = off
        }
      }
    }
    off += line.length + 1
  }
  close(lineCount(text), Math.min(off, text.length + 1))
  return out
}

// The lines of a text as an editor counts them: a last newline ends a line and starts none.
function lineCount(text) {
  if (!text) return 0
  const n = text.split('\n').length
  return text.endsWith('\n') ? n - 1 : n
}

function headings(text) {
  const lines = text.split('\n')
  const out = []
  let fence = null
  let off = 0
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i]
    const f = /^ {0,3}(`{3,}|~{3,})/.exec(line)
    if (f) {
      if (fence === null) fence = f[1]
      else if (f[1][0] === fence[0] && f[1].length >= fence.length && !line.trim().slice(f[1].length).trim()) fence = null
    } else if (fence === null) {
      const h = /^ {0,3}(#{1,6})[ \t]+(.*?)[ \t]*#*[ \t]*$/.exec(line)
      if (h && h[2]) out.push({ level: h[1].length, title: h[2], line: i + 1, off })
    }
    off += line.length + 1
  }
  for (let i = 0; i < out.length; i++) {
    let j = i + 1
    while (j < out.length && out[j].level > out[i].level) j++
    out[i].bytes = (j < out.length ? out[j].off : text.length) - out[i].off
    out[i].last = j < out.length ? out[j].line - 1 : lineCount(text)
  }
  return out
}

// A checkout with CRLF line endings reads like one with LF.
function readDoc(file) {
  return fs.readFileSync(file, 'utf8').replace(/\r\n/g, '\n')
}

function git(root, args) {
  return execFileSync('git', ['-C', root, ...args], { encoding: 'utf8', maxBuffer: 256 * 1024 * 1024, stdio: ['ignore', 'pipe', 'ignore'] })
}

function findRoot(start) {
  try {
    return git(start, ['rev-parse', '--show-toplevel']).trim()
  } catch {
    let d = path.resolve(start)
    for (;;) {
      if (fs.existsSync(path.join(d, 'docs')) && fs.existsSync(path.join(d, 'CLAUDE.md'))) return d
      const up = path.dirname(d)
      if (up === d) return path.resolve(start)
      d = up
    }
  }
}

function walk(root, dir, out) {
  let entries
  try {
    entries = fs.readdirSync(path.join(root, dir), { withFileTypes: true })
  } catch {
    return
  }
  for (const e of entries) {
    if (e.name === 'node_modules' || e.name === 'target' || e.name === '.git') continue
    const rel = dir ? dir + '/' + e.name : e.name
    if (e.isDirectory()) walk(root, rel, out)
    else if (e.name.endsWith('.md')) out.push(rel)
  }
}

// The docs a search reads: tracked files and new ones git does not ignore.
function corpus(root, prefixes) {
  let files
  try {
    files = git(root, ['ls-files', '-z', '--cached', '--others', '--exclude-standard', '--', '*.md']).split('\0').filter(Boolean)
  } catch {
    // No git here: read the named folders only, never everything under the root.
    files = []
    for (const pre of prefixes) {
      if (pre === '') {
        try {
          for (const e of fs.readdirSync(root, { withFileTypes: true })) if (e.isFile() && e.name.endsWith('.md')) files.push(e.name)
        } catch {
          // an unreadable root holds no docs
        }
      } else walk(root, pre.replace(/\/+$/, ''), files)
    }
  }
  const skip = /(^|\/)(node_modules|vendored|target|worktrees)\//
  const keep = (p) => {
    if (skip.test(p)) return false
    return prefixes.some((pre) => (pre === '' ? !p.includes('/') : p.startsWith(pre)))
  }
  return [...new Set(files)].filter(keep).sort()
}

// docs/README.md names every doc in a table row, with what the doc holds. A
// query word in that row is a reason to prefer the doc.
function indexRows(root) {
  const rows = new Map()
  let text
  try {
    text = readDoc(path.join(root, 'docs/README.md'))
  } catch {
    return rows
  }
  for (const line of text.split('\n')) {
    const m = /^\|\s*\[[^\]]+\]\(([^)#\s]+)[^)]*\)\s*\|(.*)\|\s*$/.exec(line)
    if (!m || /^[a-z]+:/i.test(m[1])) continue
    const p = path.posix.normalize('docs/' + m[1])
    rows.set(p, (rows.get(p) || '') + ' ' + m[2])
  }
  return rows
}

// ---------------------------------------------------------------- search

const K1 = 1.4
const B = 0.6
const W_HEAD = 2.2 // a query word in the window's own heading
const W_ABOVE = 1.1 // in a heading above it
const W_FILE = 1.3 // in the file's name
const W_ROW = 0.5 // in the file's row of docs/README.md
const W_PAIR = 0.9 // two query words side by side, as asked
const W_DOC = 1.2 // how much a doc whose name and index row hold the query lifts its windows
const W_HEAD_MANY = 0.8 // more, for each query word of a heading that holds two or more
const W_NEAR = 0.6 // for each query word among those that stand within NEAR characters
const NEAR = 260

// A doc under docs/ says how the thing is today, and its row in docs/README.md
// says what it holds. An FR spec is the record of how it came to be, and holds
// every word of its area many times, so it ranks behind the doc unless the
// query names an FR or the search is scoped to the specs.
function classWeight(p, scoped, fr) {
  if (fr) return p === 'docs/fr/README.md' ? 1.5 : p.startsWith('docs/fr/') ? 1 : 0.7
  if (scoped) return 1
  if (p.startsWith('docs/fr/FR-')) return 0.62
  if (p.startsWith('docs/plans/') || p.startsWith('docs/compare/')) return 0.7
  if (p.startsWith('docs/')) return 1
  if (p.startsWith('.claude/rules/')) return 0.9
  if (p.startsWith('.claude/')) return 0.75
  return 0.7
}

function search(docs, query, opts = {}) {
  const terms = parseQuery(query)
  const compiled = compile(terms)
  if (!compiled) return { terms, results: [], windows: 0, matched: 0, absent: [] }
  const T = terms.length
  const wins = []
  const df = new Array(T).fill(0)
  let totalLen = 0
  for (const d of docs) {
    const segs = segment(d.text)
    // Where each query word stands in the headings, the file name and the index row.
    const nameHits = new Array(T).fill(0)
    scan(d.path.replace(/\.md$/, ''), compiled, (at, t, w) => (nameHits[t] = Math.max(nameHits[t], w)))
    const rowHits = new Array(T).fill(0)
    if (d.row) scan(d.row, compiled, (at, t, w) => (rowHits[t] = Math.max(rowHits[t], w)))
    const headCache = new Map()
    const headHits = (title) => {
      let h = headCache.get(title)
      if (!h) {
        h = new Array(T).fill(0)
        scan(title, compiled, (at, t, w) => (h[t] = Math.max(h[t], w)))
        headCache.set(title, h)
      }
      return h
    }
    const hits = []
    scan(d.text, compiled, (at, t, w) => hits.push({ at, t, w }))
    let hi = 0
    for (const s of segs) {
      const len = s.to - s.from
      totalLen += len
      const tf = new Array(T).fill(0)
      let pairs = 0
      let lastAt = -1
      let lastT = -1
      let firstHit = -1
      while (hi < hits.length && hits[hi].at < s.from) hi++
      let k = hi
      for (; k < hits.length && hits[k].at < s.to; k++) {
        const h = hits[k]
        tf[h.t] += h.w
        if (firstHit < 0) firstHit = h.at
        if (lastT >= 0 && h.t === lastT + 1 && h.at - lastAt < 40) pairs++
        lastAt = h.at
        lastT = h.t
      }
      // The query words that stand closest together: the most of them within NEAR characters.
      let nearMask = 0
      let nearCount = 0
      for (let a = hi, b = hi; b < k; b++) {
        while (hits[b].at - hits[a].at > NEAR) a++
        let mask = 0
        for (let i = a; i <= b; i++) mask |= 1 << (hits[i].t & 31)
        let count = 0
        for (let m = mask; m; m &= m - 1) count++
        if (count > nearCount) {
          nearCount = count
          nearMask = mask
        }
      }
      const own = s.heads.length ? headHits(s.heads[s.heads.length - 1]) : null
      const above = new Array(T).fill(0)
      for (let i = 0; i + 1 < s.heads.length; i++) {
        const h = headHits(s.heads[i])
        for (let t = 0; t < T; t++) above[t] = Math.max(above[t], h[t])
      }
      let any = false
      for (let t = 0; t < T; t++) {
        if (tf[t] > 0 || (own && own[t] > 0)) {
          df[t]++
          any = true
        }
      }
      if (any) wins.push({ doc: d, s, len, tf, own, above, nameHits, rowHits, pairs, nearMask, nearCount, hitsFrom: hi, hitsTo: k })
      hi = k
    }
    d.hits = hits
    d.windows = segs.length
  }
  const N = docs.reduce((n, d) => n + d.windows, 0)
  const avg = totalLen / N || 1
  const idf = df.map((n) => Math.log(1 + (N - n + 0.5) / (n + 0.5)))
  const idfSum = idf.reduce((a, b) => a + b, 0) || 1
  for (const w of wins) {
    let score = 0
    let covered = 0
    for (let t = 0; t < T; t++) {
      const body = w.tf[t]
      const sat = body > 0 ? (body * (K1 + 1)) / (body + K1 * (1 - B + (B * w.len) / avg)) : 0
      const head = (w.own ? w.own[t] : 0) * W_HEAD + w.above[t] * W_ABOVE + w.nameHits[t] * W_FILE + w.rowHits[t] * W_ROW
      // A word that only the file's name or row holds does not make the window a match.
      const local = body > 0 || (w.own && w.own[t] > 0) || w.above[t] > 0
      if (local) covered += idf[t]
      score += idf[t] * (sat + (local || w.nameHits[t] > 0 ? head : head * 0.5))
    }
    // Several query words in one heading, or close together in the text, say more than the same words apart.
    let headIdf = 0
    let headTerms = 0
    let nearIdf = 0
    for (let t = 0; t < T; t++) {
      if (w.own && w.own[t] > 0) {
        headIdf += idf[t]
        headTerms++
      }
      if (w.nearCount >= 2 && w.nearMask & (1 << (t & 31))) nearIdf += idf[t]
    }
    if (headTerms >= 2) score += W_HEAD_MANY * headIdf
    score += W_NEAR * nearIdf
    const cov = covered / idfSum
    w.cov = cov
    w.score = (score + W_PAIR * Math.min(w.pairs, 3)) * (0.25 + 0.75 * cov * cov)
  }
  const top = opts.top || TOP
  const results = []
  const scoped = !!opts.scoped || !!terms.fr
  for (const w of wins) {
    let docCov = 0
    for (let t = 0; t < T; t++) docCov += idf[t] * Math.max(w.nameHits[t], w.rowHits[t] * 0.8)
    w.score *= (1 + (W_DOC * docCov) / idfSum) * classWeight(w.doc.path, scoped, !!terms.fr && !opts.scoped)
  }
  wins.sort((a, b) => b.score - a.score || a.doc.path.localeCompare(b.doc.path) || a.s.first - b.s.first)
  const perFile = new Map()
  for (const w of wins) {
    const n = perFile.get(w.doc.path) || 0
    if (n >= PER_FILE) continue
    // A window that touches one already chosen in the same section widens it.
    const near = results.find((r) => r.path === w.doc.path && r.heads === w.s.heads && w.s.first <= r.last + 1 && w.s.last >= r.first - 1)
    if (near) {
      if (near.bytes + w.len > MERGE_MAX) continue
      near.first = Math.min(near.first, w.s.first)
      near.last = Math.max(near.last, w.s.last)
      near.bytes += w.len
      continue
    }
    if (results.length >= top) continue
    perFile.set(w.doc.path, n + 1)
    results.push({ path: w.doc.path, first: w.s.first, last: w.s.last, bytes: w.len, heads: w.s.heads, hline: w.s.hline || 0, score: w.score, cov: w.cov, snippet: snippet(w) })
  }
  return { terms, results, windows: N, matched: wins.length, absent: terms.filter((t, i) => df[i] === 0).map((t) => t.word) }
}

// The line of the window that holds the most query words, cut to fit.
function snippet(w) {
  const text = w.doc.text
  const hits = w.doc.hits
  let best = null
  for (let i = w.hitsFrom; i < w.hitsTo; i++) {
    const at = hits[i].at
    let a = text.lastIndexOf('\n', at - 1) + 1
    let b = text.indexOf('\n', at)
    if (b < 0) b = text.length
    const seen = new Set()
    let j = i
    for (; j < w.hitsTo && hits[j].at < b; j++) seen.add(hits[j].t)
    if (!best || seen.size > best.n) best = { n: seen.size, a, b, at }
    i = j - 1
  }
  if (!best) return ''
  let a = best.a
  let b = best.b
  if (b - a > 170) {
    a = Math.max(best.a, best.at - 50)
    b = Math.min(best.b, a + 170)
  }
  let s = text.slice(a, b).replace(/\s+/g, ' ').trim()
  if (/^#{1,6} /.test(s)) return ''
  if (a > best.a) s = '…' + s
  if (b < best.b) s += '…'
  return s
}

function kb(n) {
  return n < 1000 ? n + ' B' : n < 99500 ? (n / 1000).toFixed(1) + ' KB' : Math.round(n / 1000) + ' KB'
}

function loadDocs(root, prefixes) {
  const rows = indexRows(root)
  const docs = []
  for (const p of corpus(root, prefixes)) {
    let text
    try {
      text = readDoc(path.join(root, p))
    } catch {
      continue
    }
    docs.push({ path: p, text, row: rows.get(p) || '' })
  }
  return docs
}

function cmdSearch(root, query, prefixes, top) {
  const t0 = Date.now()
  const docs = loadDocs(root, prefixes)
  const scoped = !(prefixes.length === DEFAULT_CORPUS.length && prefixes.every((p, i) => p === DEFAULT_CORPUS[i]))
  if (!docs.length) return fail(`docs-find: no Markdown file under ${prefixes.map((p) => p || '(the root)').join(', ')} of ${root}: is that the checkout, and the prefix, you meant?`)
  const { terms, results, windows, matched, absent } = search(docs, query, { top, scoped })
  if (!terms.length) return fail('docs-find: the query holds no word to search for')
  const out = []
  if (!results.length) {
    out.push(`No section holds: ${terms.map((t) => t.word).join(' ')}. Try other words, or grep for an exact name.`)
  } else if (absent.length) {
    out.push(`No doc holds: ${absent.join(', ')}. The results match the other words only.`)
  }
  results.forEach((r, i) => {
    const heads = showHeads(r.heads)
    out.push(`${i + 1}. ${r.path}:${r.first}-${r.last}  ${kb(r.bytes)}  ${cut(heads, 150)}${r.hline && r.hline < r.first ? ` (heading at line ${r.hline})` : ''}`)
    if (r.snippet) out.push(`     ${r.snippet}`)
  })
  out.push(`(${matched} of ${windows} sections in ${docs.length} docs hold a query word; ${Date.now() - t0} ms. Read a result with its line range.)`)
  print(out.join('\n'))
}

// The first heading of a doc is its title, which the path already gives.
function showHeads(heads) {
  if (!heads.length) return '(before the first heading)'
  return (heads.length > 1 ? heads.slice(1) : heads).join(' › ')
}

function cut(s, n) {
  return s.length <= n ? s : '…' + s.slice(s.length - n + 1)
}

// ---------------------------------------------------------------- outline

function cmdOutline(root, file, depth, under) {
  const rel = resolveDoc(root, file)
  if (!rel) return fail(`docs-find: no doc named ${file}`)
  const text = readDoc(path.join(root, rel))
  let hs = headings(text)
  const total = hs.length
  if (under) {
    const want = words(under).map(stem)
    const at = hs.findIndex((h) => {
      const have = words(h.title).map(stem)
      return want.every((w) => have.some((x) => x.startsWith(w)))
    })
    if (at < 0) return fail(`docs-find: no heading of ${rel} holds: ${under}`)
    let j = at + 1
    while (j < hs.length && hs[j].level > hs[at].level) j++
    hs = hs.slice(at, j)
  }
  let d = depth
  if (!d) {
    d = 6
    while (d > 1 && hs.filter((h) => h.level <= d).length > OUTLINE_MAX) d--
  }
  const shown = hs.filter((h) => h.level <= d)
  const out = [`${rel}: ${kb(text.length)}, ${lineCount(text)} lines, ${total} headings${shown.length < hs.length ? `; levels 1-${d} shown, ${hs.length - shown.length} deeper ones left out (--depth N, or --under <words of a heading>)` : ''}`]
  for (const h of shown.slice(0, OUTLINE_MAX * 2)) out.push(`${String(h.line).padStart(6)}-${String(h.last).padEnd(6)} ${kb(h.bytes).padStart(8)}  ${'  '.repeat(h.level - 1)}${cut(h.title, 130)}`)
  if (shown.length > OUTLINE_MAX * 2) out.push(`… ${shown.length - OUTLINE_MAX * 2} more: narrow with --under <words of a heading> or a smaller --depth`)
  print(out.join('\n'))
}

function resolveDoc(root, file) {
  const f = file.replace(/\\/g, '/')
  const tries = [f, 'docs/' + f, 'docs/' + f + '.md', f + '.md', '.claude/rules/' + f + '.md', 'docs/fr/' + f]
  for (const t of tries) {
    if (fs.existsSync(path.join(root, t)) && fs.statSync(path.join(root, t)).isFile()) return path.posix.normalize(t)
  }
  if (path.isAbsolute(file) && fs.existsSync(file)) return path.relative(root, file).replace(/\\/g, '/')
  return null
}

// ---------------------------------------------------------------- FRs

function frRow(text, n) {
  const lines = text.split('\n')
  const re = new RegExp('^\\|\\s*\\[FR-' + n + '\\]\\(([^)]+)\\)\\s*\\|')
  // A number that was given up keeps its row, struck through, so that nobody takes it again.
  const struck = new RegExp('^\\|\\s*~~FR-' + n + '~~\\s*\\|')
  for (let i = 0; i < lines.length; i++) {
    const m = re.exec(lines[i])
    if (!m && !struck.test(lines[i])) continue
    const cells = lines[i].split(/(?<!\\)\|/).slice(1, -1).map((c) => c.trim())
    return { line: i + 1, spec: m ? m[1] : null, cells, raw: lines[i] }
  }
  return null
}

function cmdFr(root, n, full) {
  const reg = 'docs/fr/README.md'
  let text = ''
  try {
    text = readDoc(path.join(root, reg))
  } catch {
    return fail(`docs-find: ${reg} is not in this checkout`)
  }
  const row = frRow(text, n)
  const out = []
  let spec = null
  if (row && !row.spec) {
    out.push(`FR-${n} is a number that was given up and is never taken again. Registry row: ${reg}:${row.line}`)
    out.push(row.cells.slice(1).join(' | '))
  } else if (row) {
    spec = path.posix.normalize('docs/fr/' + row.spec.replace(/#.*$/, ''))
    const issue = (/\[(#\d+)\]/.exec(row.cells[1] || '') || [])[1] || (row.cells[1] || '').trim()
    out.push(`FR-${n}  ${issue}  ${row.cells[2] || ''}`)
    const status = row.cells.slice(3).join(' | ')
    out.push(`Registry row: ${reg}:${row.line}, ${kb(row.raw.length)} on one line.`)
    out.push(`Status${full || status.length <= 700 ? '' : ' (its first 700 characters; --full prints the row)'}: ${full ? status : status.slice(0, 700)}${!full && status.length > 700 ? '…' : ''}`)
  } else {
    const hit = corpus(root, ['docs/fr/']).find((p) => new RegExp('^docs/fr/FR-' + n + '-').test(p))
    if (hit) spec = hit
    out.push(`FR-${n} has no row in ${reg}${hit ? ', but a spec file is here' : ''}. A number is claimed by its row and its issue, never by a file.`)
  }
  if (spec && fs.existsSync(path.join(root, spec))) {
    const st = readDoc(path.join(root, spec))
    const hs = headings(st).filter((h) => h.level <= 2)
    out.push(`Spec: ${spec}, ${kb(st.length)}, ${lineCount(st)} lines:`)
    for (const h of hs.slice(0, 40)) out.push(`${String(h.line).padStart(6)}-${String(h.last).padEnd(6)} ${kb(h.bytes).padStart(8)}  ${'  '.repeat(h.level - 1)}${cut(h.title, 120)}`)
    if (hs.length > 40) out.push(`… ${hs.length - 40} more headings: --outline ${spec}`)
  }
  print(out.join('\n'))
  if (!row && !spec) process.exitCode = 1
}

// ---------------------------------------------------------------- rules

function globToRe(glob) {
  let re = ''
  for (let i = 0; i < glob.length; i++) {
    const c = glob[i]
    if (c === '*') {
      if (glob[i + 1] === '*') {
        if (glob[i + 2] === '/') {
          re += '(?:.*/)?'
          i += 2
        } else {
          re += '.*'
          i += 1
        }
      } else re += '[^/]*'
    } else if (c === '?') re += '[^/]'
    else if (c === '{') {
      const end = glob.indexOf('}', i)
      if (end < 0) re += '\\{'
      else {
        re += '(?:' + glob.slice(i + 1, end).split(',').map((s) => globToRe(s).source.slice(1, -1)).join('|') + ')'
        i = end
      }
    } else re += c.replace(/[.+^${}()|[\]\\]/g, '\\$&')
  }
  return new RegExp('^' + re + '$')
}

function rulePaths(text) {
  const fm = /^---\r?\n([\s\S]*?)\r?\n---/.exec(text)
  if (!fm) return null
  const lines = fm[1].split(/\r?\n/)
  const out = []
  let inPaths = false
  for (const line of lines) {
    const inline = /^paths:\s*\[(.*)\]\s*$/.exec(line)
    if (inline) {
      for (const p of inline[1].split(',')) out.push(p.trim().replace(/^["']|["']$/g, ''))
      continue
    }
    if (/^paths:\s*$/.test(line)) {
      inPaths = true
      continue
    }
    if (/^paths:\s*\S/.test(line)) {
      out.push(line.replace(/^paths:\s*/, '').trim().replace(/^["']|["']$/g, ''))
      continue
    }
    if (inPaths) {
      const m = /^\s*-\s*(.+?)\s*$/.exec(line)
      if (m) out.push(m[1].replace(/^["']|["']$/g, ''))
      else if (/^\S/.test(line)) inPaths = false
    }
  }
  return out.filter(Boolean)
}

function loadRules(root) {
  const dir = path.join(root, '.claude/rules')
  const out = []
  const files = []
  walk(root, '.claude/rules', files)
  for (const rel of files.sort()) {
    const text = readDoc(path.join(root, rel))
    const paths = rulePaths(text)
    out.push({ rel, bytes: text.length, paths, res: (paths || []).map(globToRe) })
  }
  return fs.existsSync(dir) ? out : []
}

// The files under a folder: git's list, or a walk where there is no git.
function tracked(root, dir) {
  try {
    return git(root, ['ls-files', '-z', '--cached', '--others', '--exclude-standard', '--', dir + '/']).split('\0').filter(Boolean)
  } catch {
    const out = []
    const all = (d) => {
      let entries = []
      try {
        entries = fs.readdirSync(path.join(root, d), { withFileTypes: true })
      } catch {
        return
      }
      for (const e of entries) {
        if (e.name === 'node_modules' || e.name === 'target' || e.name === '.git') continue
        if (e.isDirectory()) all(d + '/' + e.name)
        else out.push(d + '/' + e.name)
      }
    }
    all(dir)
    return out
  }
}

function cmdRules(root, targets) {
  const rules = loadRules(root)
  if (!rules.length) return fail('docs-find: no .claude/rules in this checkout')
  const out = []
  for (const raw of targets) {
    let rel = raw.replace(/\\/g, '/')
    if (path.isAbsolute(raw)) rel = path.relative(root, raw).replace(/\\/g, '/')
    rel = rel.replace(/^\.\//, '')
    rel = rel.replace(/\/+$/, '')
    // A folder is asked about through the files under it; a path that is not
    // here is said to be so, since a mistyped one would read as "no rule".
    let under = null
    let there = false
    try {
      const st = fs.statSync(path.join(root, rel))
      there = true
      if (st.isDirectory()) under = tracked(root, rel)
    } catch {
      there = false
    }
    const names = (r) => (under ? under.some((p) => r.res.some((re) => re.test(p))) : r.res.some((re) => re.test(rel)))
    const hit = rules.filter((r) => !r.paths || !r.paths.length || names(r))
    const what = under ? ` (a folder: the rules of the ${under.length} files under it)` : there ? '' : ' (not in this checkout: a new file, or a mistyped path or letter case)'
    out.push(`${rel}${what}: ${hit.length ? '' : 'no rule names this path'}`)
    for (const r of hit) out.push(`  ${r.rel}  ${kb(r.bytes)}${!r.paths || !r.paths.length ? '  (no paths: loads in every session)' : ''}`)
  }
  out.push('A rule loads by itself only when a session reads or edits a matching file inside the folder it started in. Otherwise open it by hand, from this checkout.')
  print(out.join('\n'))
}

// ---------------------------------------------------------------- bench

function readCases(file) {
  const out = []
  out.bad = []
  readDoc(file)
    .split('\n')
    .forEach((line, i) => {
      if (!line.trim() || line.startsWith('#')) return
      const [topic, query, doc, heading] = line.split('\t').map((x) => x.trim())
      // A line whose TABs an editor turned into spaces is said, not skipped.
      if (!topic || !query || !doc || !heading) out.bad.push(i + 1)
      else out.push({ topic, query, doc, heading })
    })
  return out
}

function rankOf(results, c) {
  const want = c.heading.toLowerCase()
  for (let i = 0; i < results.length; i++) {
    const r = results[i]
    if (r.path === c.doc && r.heads.some((h) => h.toLowerCase().includes(want))) return i + 1
  }
  return 0
}

function cmdBench(root, file, verbose) {
  let cases
  try {
    cases = readCases(file)
  } catch {
    return fail(`docs-find: cannot read the cases file ${file}`)
  }
  const docs = loadDocs(root, DEFAULT_CORPUS)
  if (!docs.length) return fail(`docs-find: no docs under ${root}`)
  const byTopic = new Map()
  const gone = []
  let bytes = 0
  let ms = 0
  for (const c of cases) {
    const d = docs.find((x) => x.path === c.doc)
    if (!d || !headings(d.text).some((h) => h.title.toLowerCase().includes(c.heading.toLowerCase()))) {
      gone.push(c)
      continue
    }
    const t0 = Date.now()
    const { results } = search(docs, c.query, { top: 5 })
    ms += Date.now() - t0
    const rank = rankOf(results, c)
    bytes += results.reduce((n, r, i) => n + `${i + 1}. ${r.path}:${r.first}-${r.last}  ${kb(r.bytes)}  ${cut(showHeads(r.heads), 150)}\n     ${r.snippet}\n`.length, 0)
    if (!byTopic.has(c.topic)) byTopic.set(c.topic, [])
    byTopic.get(c.topic).push(rank)
    if (verbose || rank !== 1) console.log(`${rank === 0 ? 'MISS' : 'rank ' + rank}  [${c.topic}] ${c.query}\n        wanted ${c.doc} › ${c.heading}${rank === 1 ? '' : '\n        first  ' + (results[0] ? results[0].path + ' › ' + results[0].heads.join(' › ') : 'nothing')}`)
  }
  const line = (name, ranks) => {
    const n = ranks.length
    const at = (k) => ranks.filter((r) => r && r <= k).length
    const mrr = ranks.reduce((a, r) => a + (r ? 1 / r : 0), 0) / (n || 1)
    return `${name.padEnd(14)} ${String(n).padStart(3)} questions   first ${String(at(1)).padStart(3)}   in 3 ${String(at(3)).padStart(3)}   in 5 ${String(at(5)).padStart(3)}   MRR ${mrr.toFixed(2)}`
  }
  const all = []
  for (const [topic, ranks] of byTopic) {
    console.log(line(topic, ranks))
    all.push(...ranks)
  }
  console.log(line('all', all))
  const n = all.length || 1
  console.log(`An answer is ${Math.round(bytes / n)} characters on average, in ${Math.round(ms / n)} ms a question, over ${docs.length} docs of ${kb(docs.reduce((a, d) => a + d.text.length, 0))}.`)
  for (const c of gone) console.log(`GONE  [${c.topic}] ${c.doc} has no heading that holds "${c.heading}": correct the case.`)
  for (const n of cases.bad) console.log(`BAD   line ${n} of ${file} does not hold four fields with a TAB between them.`)
  // A case that can no longer be asked is a fault of the file, so a lane that runs the bench sees it.
  if (gone.length || cases.bad.length) process.exitCode = 1
  return { all, gone }
}

// ---------------------------------------------------------------- selftest

function selftest() {
  let failed = 0
  const eq = (name, got, want) => {
    const g = JSON.stringify(got)
    const w = JSON.stringify(want)
    if (g !== w) {
      failed++
      console.log(`FAIL ${name}\n  got  ${g}\n  want ${w}`)
    }
  }
  eq('stems', ['encoders', 'encoding', 'encode', 'keys', 'access', 'installation', 'deployment', 'clipboard', 'paste', 'closed', 'dragging', 'leaks', '148'].map(stem), ['encod', 'encod', 'encod', 'key', 'access', 'install', 'deploy', 'clipboard', 'past', 'clos', 'drag', 'leak', '148'])

  const doc = ['intro line', '', '# Top', 'about the top', '```', '# not a heading', '```', '## Clipboard sync', 'Text copied on the viewer is written to the host clipboard.', '### Images', 'An image is sent as PNG.', '## Keyboard', 'A scancode is sent for every key.'].join('\n')
  const segs = segment(doc)
  eq('segment ranges', segs.map((s) => [s.first, s.last, s.heads.join('>')]), [
    [1, 2, ''],
    [3, 7, 'Top'],
    [8, 9, 'Top>Clipboard sync'],
    [10, 11, 'Top>Clipboard sync>Images'],
    [12, 13, 'Top>Keyboard'],
  ])
  eq('headings skip a fence', headings(doc).map((h) => [h.level, h.title, h.line, h.last]), [
    [1, 'Top', 3, 13],
    [2, 'Clipboard sync', 8, 11],
    [3, 'Images', 10, 11],
    [2, 'Keyboard', 12, 13],
  ])

  const long = '# Long\n' + Array.from({ length: 60 }, (_, i) => `Paragraph ${i} ` + 'x'.repeat(180) + '\n').join('\n')
  const lw = segment(long)
  eq('a long section is cut into windows', lw.length > 3 && lw.every((w) => w.to - w.from <= WINDOW * 2 + 400), true)
  eq('windows cover every line once', lw.reduce((n, w) => n + (w.last - w.first + 1), 0), lineCount(long))
  eq('a last newline starts no line', [lineCount('a\nb\n'), lineCount('a\nb'), lineCount('')], [2, 2, 0])
  eq('the last section ends on the last line', headings('# A\ntext\n')[0].last, 2)
  eq('a word that every object inherits is a word', parseQuery('the encoder constructor').length, 2)
  const hits = (query, text) => {
    const found = []
    scan(text, compile(parseQuery(query)), (at) => found.push(text.slice(at, at + 4)))
    return found
  }
  eq('a short stem finds its own endings only', hits('speed typing', 'the spec, the speed, typed and types, a typo'), ['spee', 'type', 'type'])
  eq('a word in capitals goes on in capitals', hits('key', 'ROOMLER_KEYFRAME_MS, the KEYS, a keyFrame and a key'), ['KEYS', 'keyF', 'key'])
  eq('a number given up keeps its row', frRow('| ~~FR-3~~ | - | *vacated* | never reuse |', '3').spec, null)
  eq('windows cover every character once', lw.reduce((n, w) => n + (w.to - w.from), 0), long.length + 1)

  const hitsOf = (text, q) => {
    const c = compile(parseQuery(q))
    const out = []
    scan(text, c, (at) => out.push(at))
    return [...new Set(out)].map((at) => text.slice(at).split(/[^A-Za-z0-9]/)[0])
  }
  eq('a short stem does not match inside a longer word', hitsOf('keyframe key keys monkey KeyEvent hotkey_key', 'key'), ['key', 'keys', 'KeyEvent', 'key'])
  eq('a long stem matches its family', hitsOf('installer installation installing reinstall uninstalled', 'install'), ['installer', 'installation', 'installing'])
  eq('camel case and snake case are word edges', hitsOf('rc:clipboard ClipboardSync clipboard_sync myclipboard', 'clipboard'), ['clipboard', 'ClipboardSync', 'clipboard'])
  eq('a number matches itself only', hitsOf('FR-148 FR-1480 #148 0.4.148', 'fr 148'), ['148', '148', '148'])
  eq('a word family', hitsOf('close closed closing closure clos paste pasting past dragged drag leaking', 'closed pasted dragging leaks'), ['close', 'closed', 'closing', 'closure', 'clos', 'paste', 'pasting', 'past', 'dragged', 'drag', 'leaking'])
  eq('"paste" does not find "past"', hitsOf('in the past we paste', 'paste'), ['paste'])
  eq('FR marks the question and is no word', [parseQuery('how do I claim an FR number').map((t) => t.word), parseQuery('claim an FR number').fr], [['claim', 'number'], true])
  eq('a joined pair is found', hitsOf('keystrokes and key strokes', 'key strokes'), ['keystrokes', 'key', 'strokes'])
  eq('CRLF reads as LF', segment('# A\r\ntext\r\n## B\r\nmore\r\n'.replace(/\r\n/g, '\n')).map((s) => s.heads.join('>')), ['A', 'A>B'])

  const docs = [
    { path: 'docs/remote-control.md', row: 'Full design: topology, clipboard, input', text: doc },
    { path: 'docs/tunnels.md', row: 'Tunnels and SOCKS5', text: '# Tunnels\n## Forward\nA forward opens a port.\n## A note\nclipboard is not a tunnel thing, clipboard clipboard.\n' },
    { path: 'docs/fr/FR-9-clip.md', row: '', text: '# FR-9: paste an image\n## Goal\nPaste works for images.\n' },
  ]
  const r1 = search(docs, 'copy paste text to the host')
  eq('an alias leads to the section', [r1.results[0].path, r1.results[0].heads[r1.results[0].heads.length - 1]], ['docs/remote-control.md', 'Clipboard sync'])
  const r2 = search(docs, 'scancode for a key')
  eq('the heading path is kept', r2.results[0].heads, ['Top', 'Keyboard'])
  eq('line range', [r2.results[0].first, r2.results[0].last], [12, 13])
  const r3 = search(docs, 'zzzz')
  eq('no hit, no result', r3.results.length, 0)

  eq('glob **', globToRe('agents/roomlerd/src/**').test('agents/roomlerd/src/encode/mod.rs'), true)
  eq('glob ** needs the prefix', globToRe('agents/roomlerd/src/**').test('agents/roomler-cli/src/a.rs'), false)
  eq('glob * stays in a folder', [globToRe('ui/src/composables/useRemote*').test('ui/src/composables/useRemoteControl.ts'), globToRe('ui/src/composables/useRemote*').test('ui/src/composables/useRemote/x.ts')], [true, false])
  eq('glob **/ in the middle', [globToRe('crates/**/Cargo.toml').test('crates/Cargo.toml'), globToRe('crates/**/Cargo.toml').test('crates/a/b/Cargo.toml')], [true, true])
  eq('glob braces', [globToRe('ui/src/**/*.{ts,vue}').test('ui/src/a/b.vue'), globToRe('ui/src/**/*.{ts,vue}').test('ui/src/a/b.css')], [true, false])
  eq('rule paths, a list', rulePaths('---\npaths:\n  - "a/**"\n  - b/*.rs\n---\n# x'), ['a/**', 'b/*.rs'])
  eq('rule paths, inline', rulePaths('---\npaths: ["a/**", \'b\']\n---\n'), ['a/**', 'b'])
  eq('rule without frontmatter', rulePaths('# x'), null)

  const reg = '| FR | Issue | Title | Status |\n|---|---|---|---|\n| [FR-14](FR-14-x.md) | [#9](https://example.invalid/9) | A title | Open. `a \\| b` done |\n| [FR-148](FR-148-y.md) | [#10](u) | Other | Closed |'
  const row = frRow(reg, 14)
  eq('an FR row is found by its exact number', [row.line, row.spec, row.cells[2], row.cells[3]], [3, 'FR-14-x.md', 'A title', 'Open. `a \\| b` done'])
  eq('FR-1 is not FR-14', frRow(reg, 1), null)

  console.log(failed ? `docs-find selftest: ${failed} FAILED` : 'docs-find selftest: ok')
  return failed ? 1 : 0
}

// ---------------------------------------------------------------- main

function print(s) {
  process.stdout.write(s + '\n')
}

function fail(msg) {
  process.stderr.write(msg + '\n')
  process.exitCode = 2
}

function usage() {
  const src = fs.readFileSync(__filename, 'utf8').split('\n')
  const out = []
  for (const line of src.slice(4)) {
    if (!line.startsWith('//')) break
    out.push(line.replace(/^\/\/ ?/, ''))
  }
  print(out.slice(0, 15).join('\n'))
}

function main(argv) {
  const flags = { in: [], words: [] }
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    // A flag that takes a value is refused without one, and so is a flag this
    // script does not know: either would otherwise search for something else
    // than was asked and say nothing.
    const value = () => {
      const v = argv[++i]
      if (v === undefined || v.startsWith('--')) throw new Error(`${a} needs a value`)
      return v
    }
    const count = (least, most) => {
      const v = value()
      const n = parseInt(v, 10)
      if (!/^\d+$/.test(v) || n < least || n > most) throw new Error(`${a} takes a number from ${least} to ${most}`)
      return n
    }
    if (a === '--in') flags.in.push(value().replace(/\\/g, '/').replace(/^\.\//, ''))
    else if (a === '--top') flags.top = count(1, 20)
    else if (a === '--depth') flags.depth = count(1, 6)
    else if (a === '--under') flags.under = value()
    else if (a === '--root') flags.root = value()
    else if (a === '--outline') flags.outline = value()
    else if (a === '--fr') flags.fr = true
    else if (a === '--rules') flags.rules = true
    else if (a === '--bench') flags.bench = true
    else if (a === '--full') flags.full = true
    else if (a === '--verbose') flags.verbose = true
    else if (a === '--selftest') flags.selftest = true
    else if (a === '-h' || a === '--help') flags.help = true
    else if (a.startsWith('--')) throw new Error(`unknown flag ${a}`)
    else flags.words.push(a)
  }
  if (flags.selftest) return process.exit(selftest())
  if (flags.help || (!flags.words.length && !flags.outline && !flags.bench)) return usage()
  if (flags.root && !fs.existsSync(flags.root)) return fail(`docs-find: --root ${flags.root} is not a folder here`)
  const root = findRoot(flags.root || process.cwd())
  if (flags.bench) {
    // The cases stand beside this script, so a checkout without them is benched with another's.
    const file = flags.words[0] || path.join(__dirname, 'docs-find-cases.tsv')
    cmdBench(root, file, flags.verbose)
    return
  }
  if (flags.outline) return cmdOutline(root, flags.outline, flags.depth, flags.under || (flags.words.length ? flags.words.join(' ') : null))
  if (flags.rules) return cmdRules(root, flags.words)
  if (flags.fr) {
    const first = (flags.words[0] || '').replace(/^fr-?/i, '')
    if (flags.words.length === 1 && /^\d+$/.test(first)) return cmdFr(root, String(parseInt(first, 10)), flags.full)
    return cmdSearch(root, flags.words.join(' '), ['docs/fr/'], flags.top)
  }
  cmdSearch(root, flags.words.join(' '), flags.in.length ? flags.in : DEFAULT_CORPUS, flags.top)
}

if (require.main === module) {
  try {
    main(process.argv.slice(2))
  } catch (e) {
    console.error(`docs-find: ${e.message}`)
    process.exitCode = 2
  }
}

module.exports = { stem, parseQuery, segment, headings, search, globToRe, rulePaths, frRow }
