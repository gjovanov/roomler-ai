#!/usr/bin/env node
//
// peer-close-census.cjs: what the fleet's daemons say a WebRTC peer's close did,
// read from their own log lines in `agent_logs`. One instrument, three questions.
//
// WHY THIS EXISTS
//
//   A close that stalls, or that is given up, is seen on no test host: it needs a
//   path that died under a live peer, or a computer that slept with one. The fleet
//   meets both every day, and every daemon uploads its lines with the batch's
//   `agent_version` beside them. So one instrument reads the build before a fix
//   and the build after it, on every device that reported, whether or not anyone
//   can reach it (the argument of scripts/fr65-stall-census.cjs).
//
// QUESTION 1: WAS A CLOSE GIVEN UP BY A CLOCK JUMP? (#4593)
//
//   A close gets a 5 s budget from its caller and a 60 s ceiling on its own task.
//   Past the budget the daemon writes `peer close overran its budget`, and at the
//   ceiling `peer close did not finish within its ceiling`. Awake, the two lines
//   of one session lie 55 s apart. Where the clock counts a sleep (Windows), both
//   timers were spent while the computer slept, so the lines come together at the
//   wake, or further apart than 55 s: the close was given up without its minute.
//   Where the ceiling is read first at the wake, the budget line is never
//   written: the ceiling line comes alone, with its sweep's line right behind
//   it (read on a daemon stopped for 90 s under a sweep, 2026-11-29).
//   A build with #4619 counts the ceiling in 1 s steps and writes `took_ms` on
//   the ceiling line and `steps` on the line of a close that finished late. There
//   a close that met a jump reads as `took_ms` well past its steps, and it was
//   not cut.
//
// QUESTION 2: DID A TUNNEL SWEEP HOLD THE CONTROL LOOP? (FR-22 P5-0, #4586)
//
//   When a control connection ends, the daemon closes that connection's tunnel
//   peers and writes `torn down agent tunnel peers on ws disconnect`. Before P5-0
//   the loop waited for each close in turn, so the line that ends the connection
//   (`signaling connection closed cleanly`, `signaling connect failed`, or the
//   line of a session that ended while the agent did not run) came after the
//   sweep. Since P5-0 the closes run on tasks of their own: that line comes
//   first, and the sweep's line follows with its `took_ms`. Only a sweep that met
//   a slow close tells the two apart, so the census counts those: `held` where
//   the loop waited, `free` where it did not. A shutdown and a goodbye still wait
//   by design, and before a sleep the closes run one at a time in the loop's own
//   turn (`tunnel_sweep_at` in agents/roomlerd/src/signaling.rs: every exit that
//   is not `Together`). A build with the `exit` label says which they were. A
//   build before P5-0 has no label, so its `held` count holds those too.
//
// QUESTION 3: DID A CONNECTION END WITHOUT ITS EXIT ARM? (#4592)
//
//   A control connection ends through one of its exits, and each exit closes
//   that connection's tunnel peers. A connection can also end on an error on
//   its way out (a failed send of an answer), past every exit. Since #4647 the
//   org's loop owns the two maps of tunnel peers. After such an end it closes
//   what they still hold and writes `a connection ended without its exit arm`,
//   with how many WebRTC and QUIC peers it found. The census counts those
//   lines. A build before #4647 dropped the maps without a line, so it has no
//   count here: a zero speaks only for the builds with that net, and how many
//   devices ran those is the server's to say.
//
// TWO READS, ONE CORE
//
//   1. The FLEET read, under mongosh OUTSIDE the Mongo container, through
//      scripts/prod-mongo-read.sh (docs/production-mongo-reads.md). One bounded
//      query a day of the window for the close lines, on a pinned index, never a
//      text-phrase search. Then, for each slow sweep, the connection lines of its
//      device from the batches stored near the sweep's own: a daemon uploads a
//      batch every 5 s, so the line that ended the connection is seldom in the
//      sweep's batch, and since P5-0 it is written before the sweep's line. Those
//      reads go through the index that leads with the org and the device, and
//      they are bounded in number and in size. CLOSE_EXPLAIN=1 prints both plans
//      and reads nothing: a first read of production starts with it.
//      A read is paced and gated. Before the first day its plan is printed, and
//      nothing is read if that plan sorts, scans no index, or reads another index
//      than the pinned one. Each day says how many batches its index holds in the
//      day's range (what the query walks), counted on the index alone. A day that
//      takes over 60 s, or holds over 200,000 lines, ends the read with no count.
//      On production there are 30 s between two day queries and 1 s before every
//      small read, so one query is in flight at a time and the server rests
//      between them. Never run it beside another read of production.
//   2. The HOST read, under Node: `--from-logs FILE...`, the rolling log text of
//      a host whose files you hold, through the same classifier.
//
// WHAT IT PRINTS, AND WHAT IT NEVER PRINTS
//
//   Counts by build and by the device's class, and times in ms. Never a line's
//   text, a session's id or a device's name: a device is counted, and named only
//   by its row id in the `worst` lines.
//
// WHAT IT CANNOT SEE
//
//   A sweep's connection lines are looked for in the batches of its device stored
//   from 3 min before the sweep's batch to 15 min after it. A sweep with no end
//   line there, or with one on both sides, counts as `unpaired`. One whose
//   batches were not read (over the bound of reads, or of lines in one read, or
//   its batch names no device row) counts as `not read`. Neither is ever
//   guessed. A daemon that could not upload (its path was dead, and the lines
//   aged out of its queue) is missing altogether, so every count is a floor.
//
// SETTINGS (environment)
//
//   CLOSE_SINCE, CLOSE_UNTIL  the window, ISO 8601 (default: the last 7 days)
//   CLOSE_TENANT              one org's id (24 hex): reads on that org's index
//   CLOSE_AGENTS              device row ids, comma-separated (with CLOSE_TENANT)
//   CLOSE_EXPLAIN             `1` the plan only; `stats` runs one day (rehearsal)
//   CLOSE_URI, CLOSE_DB       another server (a rehearsal), another database
//   CLOSE_PACE                `1` keeps production's pauses on a rehearsal too
//
// ⚠️ The runner hands mongosh this file whole. Fed on stdin instead, mongosh reads it
// as a REPL, so a line that parses alone runs alone.
const DAY = 86400000;
const MAX_WINDOW_DAYS = 8;
const BUDGET_MS = 5000;
const CEILING_MS = 60000;
const STEP_MS = 1000;
// Awake, a session's budget line and its ceiling line lie this far apart.
const APART_MS = CEILING_MS - BUDGET_MS;
const APART_SLACK_MS = 2000;
// A late close whose clock ran this far ahead of its steps met a jump.
const JUMP_MS = 5000;
// A connection's end line this long before the sweep's line did not wait for it.
const FREE_LEAD_MS = 4000;
const NEAR_MS = 2000;
const MAX_LINES_A_DAY = 200000;
const AGENT_ROWS_A_READ = 500;
// Where a slow sweep's connection lines are stored: in the batches of its device
// from three minutes before the sweep's batch to fifteen after it (the daemon cuts
// a batch every 5 s, and holds its lines while it cannot upload).
const NEAR_BEFORE_MS = 180000;
const NEAR_AFTER_MS = 900000;
const NEAR_READS = 400;
// Production's pace and one day's limit (the release cutter's bounds, 2026-11-28): at
// least 30 s between two day queries, 1 s before every small read, and a day that
// takes over 60 s ends the read.
const DAY_PAUSE_MS = 30000;
const SMALL_PAUSE_MS = 1000;
const DAY_MAX_MS = 60000;
const NEAR_LINES_A_READ = 4000;
const SWEEP_WHY = 'tunnel_ws_disconnect';
const WAITS_BY_DESIGN = ['shutdown', 'goodbye', 'sleep'];
// The lines, by how each starts. `rare` lines are read wherever they are;
// `near` lines only from the batches stored near a slow sweep's own.
const KINDS = {
  overran: 'peer close overran its budget',
  finished: 'peer close finished in the background, past its budget',
  ceiling: 'peer close did not finish within its ceiling',
  torn: 'torn down agent tunnel peers on ws disconnect',
  stranded: 'a connection ended without its exit arm',
  sleep: 'the computer is going to sleep: saying goodbye to the server',
  end_clean: 'signaling connection closed cleanly, reconnecting',
  end_failed: 'signaling connect failed; backing off',
  end_frozen: 'signaling: the session ended while this agent did not run',
  dial: 'connecting to signaling server',
};
const RARE = ['overran', 'finished', 'ceiling', 'torn', 'stranded', 'sleep'];
const NEAR = ['end_clean', 'end_failed', 'end_frozen', 'dial'];
const FIELDS = ['session', 'why', 'budget_ms', 'ceiling_ms', 'took_ms', 'steps', 'count', 'exit', 'webrtc', 'quic'];

// A stored int64 reaches mongosh as a Long, which no arithmetic reads.
function num(x) {
  if (x === null || x === undefined || x === '') return null;
  if (typeof x === 'object' && typeof x.toNumber === 'function') return x.toNumber();
  const n = Number(x);
  return isNaN(n) ? null : n;
}

function kindOf(msg) {
  const names = Object.keys(KINDS);
  for (let i = 0; i < names.length; i++) if (String(msg).startsWith(KINDS[names[i]])) return names[i];
  return null;
}

function isEnd(kind) {
  return kind === 'end_clean' || kind === 'end_failed' || kind === 'end_frozen';
}

// What a device is counted under: its row, and the host name's hash only for a
// batch that names no row.
function keyOf(agent, host) {
  return agent !== '-' ? agent : host || '-';
}

function pick(sorted, q) {
  return sorted.length ? sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * q))] : '-';
}

function tally(into, key) {
  into[key] = (into[key] || 0) + 1;
}

function said(counts) {
  const keys = Object.keys(counts).sort();
  return keys.length ? keys.map((k) => k + '=' + counts[k]).join(' ') : '-';
}

// A ceiling line, against its session's budget line. The two timers may fire in
// either order at a wake, so the budget line is taken from either side.
function ceilingOf(row, own) {
  const took = num(row.f.took_ms);
  if (took !== null) return { cls: took - CEILING_MS > JUMP_MS ? 'steps_after_jump' : 'steps_awake' };
  const budget = row.f.session ? own.find((o) => o.kind === 'overran' && o.f.session === row.f.session) : null;
  if (!budget) {
    // The ceiling line alone, with a sweep's line right behind it: that sweep
    // still waited for this close when its ceiling came. Awake, a sweep leaves
    // a close at the 5 s budget, 55 s before that. So both timers were due at
    // once, and the ceiling was read first.
    const swept = own.find((o) => o.kind === 'torn' && o.t >= row.t && o.t - row.t <= NEAR_MS);
    return { cls: swept ? 'jump_alone' : 'unpaired' };
  }
  const apart = row.t - budget.t;
  return { cls: Math.abs(apart - APART_MS) <= APART_SLACK_MS ? 'ran' : 'jump', apart };
}

// A close that finished past its budget. `steps` is what the close was given, and
// `took_ms` is by the clock: far apart, a jump fell inside the close.
function finishedOf(row) {
  const took = num(row.f.took_ms);
  const steps = num(row.f.steps);
  if (took === null) return { cls: 'unread' };
  if (steps === null) return { cls: took > CEILING_MS + JUMP_MS ? 'old_past_ceiling' : 'old' };
  return { cls: took - steps * STEP_MS > JUMP_MS ? 'after_jump' : 'awake' };
}

// How long a sweep's closes took: its own `took_ms`, or on a build without it one
// budget for each budget line the sweep wrote. `fresh` says which it was.
function slowOf(row, own) {
  const took = num(row.f.took_ms);
  if (took !== null) return { slow: took, fresh: true };
  const count = Math.max(1, num(row.f.count) || 1);
  const from = row.t - BUDGET_MS * count - NEAR_MS;
  return { slow: BUDGET_MS * own.filter((o) => o.kind === 'overran' && o.f.why === SWEEP_WHY && o.t <= row.t && o.t > from).length, fresh: false };
}

// A sweep that needs its connection's lines: it met a slow close, and it is not
// one that waits by design.
function wantsNear(row, own) {
  const { slow, fresh } = slowOf(row, own);
  return slow >= BUDGET_MS && !(fresh && WAITS_BY_DESIGN.includes(row.f.exit));
}

// A sweep's line, against the line that ended its connection.
function sweepOf(row, own) {
  const { slow, fresh } = slowOf(row, own);
  if (slow < BUDGET_MS) return { cls: 'quick', fresh };
  if (fresh && WAITS_BY_DESIGN.includes(row.f.exit)) return { cls: 'waits', fresh };
  if (row.unread) return { cls: 'unread', fresh };
  const start = row.t - slow;
  const before = own.find((o) => isEnd(o.kind) && o.t >= start - NEAR_MS / 4 && o.t <= row.t - FREE_LEAD_MS);
  const after = own.find((o) => isEnd(o.kind) && o.t > row.t - FREE_LEAD_MS && o.t <= row.t + NEAR_MS);
  const dial = own.find((o) => o.kind === 'dial' && o.t >= start);
  const toDial = dial ? dial.t - start : null;
  if (before && after) return { cls: 'unpaired', fresh };
  if (before) return { cls: 'free', fresh, toDial };
  if (after) return { cls: 'held', fresh, toDial };
  return { cls: 'unpaired', fresh };
}

// A connection that ended without its exit arm (#4592): which of its two maps
// still held a peer when the loop closed them, and how many.
function strandedOf(row) {
  const webrtc = num(row.f.webrtc);
  const quic = num(row.f.quic);
  if (webrtc === null && quic === null) return { cls: 'unread', webrtc: 0, quic: 0 };
  const w = webrtc || 0;
  const q = quic || 0;
  return { cls: w && q ? 'both' : w ? 'webrtc' : q ? 'quic' : 'none', webrtc: w, quic: q };
}

// Every close line and sweep line of the rows, classified. A row is one line: `t`
// its time in ms, `k` what its device is counted by, `a` the device's row id, `v`
// the daemon's version, `c` the device's class, `kind` which line, `f` its fields.
function classify(rows) {
  const byDevice = {};
  rows.forEach((r) => {
    (byDevice[r.k] = byDevice[r.k] || []).push(r);
  });
  const found = [];
  Object.keys(byDevice).sort().forEach((k) => {
    const own = byDevice[k].slice().sort((x, y) => x.t - y.t);
    own.forEach((row) => {
      let got = null;
      if (row.kind === 'ceiling') got = ceilingOf(row, own);
      else if (row.kind === 'finished') got = finishedOf(row);
      else if (row.kind === 'torn') got = sweepOf(row, own);
      else if (row.kind === 'overran') got = { cls: String(row.f.why || '-') };
      else if (row.kind === 'stranded') got = strandedOf(row);
      if (got) found.push({ kind: row.kind, k, a: row.a, v: row.v, c: row.c, ...got });
    });
  });
  return found;
}

// Where the connection lines of the slow sweeps are stored: for each device, the
// spans of stored time to read, merged where they touch. `rows` are the close
// lines: `b` is when a line's batch was stored, `o` its org.
function nearPlan(rows) {
  const byDevice = {};
  rows.forEach((r) => {
    (byDevice[r.k] = byDevice[r.k] || []).push(r);
  });
  const plan = [];
  Object.keys(byDevice).sort().forEach((k) => {
    const own = byDevice[k].slice().sort((x, y) => x.t - y.t);
    const sweeps = own.filter((row) => row.kind === 'torn' && wantsNear(row, own)).sort((x, y) => x.b - y.b);
    sweeps.forEach((row) => {
      const last = plan[plan.length - 1];
      if (last && last.k === k && last.a === row.a && last.o === row.o && row.b - NEAR_BEFORE_MS <= last.to) {
        last.to = Math.max(last.to, row.b + NEAR_AFTER_MS);
        last.sweeps.push(row);
      } else plan.push({ k, a: row.a, o: row.o, from: row.b - NEAR_BEFORE_MS, to: row.b + NEAR_AFTER_MS, sweeps: [row] });
    });
  });
  return plan;
}

// Reads those spans through `fetch(span)`, which hands back the connection lines
// one span holds, or null where they are over its bound. A span that is not read
// (no device row, no stored time, over the bound of reads) is marked on its
// sweeps, and nothing is guessed for them.
function readNear(plan, fetch, bound) {
  const got = { reads: 0, lines: 0, unread: 0, rows: [] };
  plan.forEach((span) => {
    let lines = null;
    if (span.a !== '-' && span.o && isFinite(span.from) && got.reads < bound) {
      got.reads++;
      lines = fetch(span);
    }
    if (lines === null) {
      span.sweeps.forEach((row) => {
        row.unread = true;
      });
      got.unread += span.sweeps.length;
      return;
    }
    const one = span.sweeps[0];
    got.lines += lines.length;
    lines.forEach((l) => got.rows.push({ t: l.t, a: one.a, o: one.o, b: null, k: span.k, v: one.v, c: one.c, kind: l.kind, f: {} }));
  });
  return got;
}

function devicesOf(list) {
  return new Set(list.map((f) => f.k)).size;
}

function classesOf(list) {
  const by = {};
  list.forEach((f) => tally(by, f.c));
  return said(by);
}

function spread(list) {
  const ms = list.map((f) => f.toDial).filter((x) => x !== null && x !== undefined).sort((x, y) => x - y);
  return ms.length ? 'p50 ' + pick(ms, 0.5) + ' ms max ' + ms[ms.length - 1] + ' ms over ' + ms.length : 'none read';
}

// What the lines say, as the lines this read prints. `window` is the read's own.
function fold(rows, window) {
  const found = classify(rows);
  const out = ['lines ' + rows.length + ' devices ' + devicesOf(rows) + ' stored ' + new Date(window.since).toISOString() + ' to ' + new Date(window.until).toISOString()];
  [['overran', 'budget'], ['ceiling', 'ceiling'], ['finished', 'late'], ['torn', 'sweep'], ['stranded', 'net']].forEach(([kind, name]) => {
    const by = {};
    found.filter((f) => f.kind === kind).forEach((f) => {
      const key = f.v + ' class=' + f.c;
      tally((by[key] = by[key] || {}), f.cls);
    });
    Object.keys(by).sort().forEach((key) => out.push(name + ' ' + key + ' ' + said(by[key])));
  });
  const of = (kind, classes) => found.filter((f) => f.kind === kind && classes.includes(f.cls));
  const old = of('ceiling', ['jump', 'jump_alone', 'ran', 'unpaired']);
  const jump = of('ceiling', ['jump', 'jump_alone']);
  out.push('q1 before the step count: ceiling lines ' + old.length + ' on ' + devicesOf(old) + ' devices, cut by a clock jump ' + jump.length + ' on ' + devicesOf(jump) + ' devices (' + classesOf(jump) + '), ran their minute ' + of('ceiling', ['ran']).length + ', unpaired ' + of('ceiling', ['unpaired']).length);
  const stepped = of('ceiling', ['steps_awake', 'steps_after_jump']);
  const lived = of('finished', ['after_jump']);
  out.push('q1 with the step count: ceiling lines ' + stepped.length + ' (after a jump ' + of('ceiling', ['steps_after_jump']).length + '), late closes that met a jump and finished ' + lived.length + ' on ' + devicesOf(lived) + ' devices (' + classesOf(lived) + ')');
  [false, true].forEach((fresh) => {
    const slow = found.filter((f) => f.kind === 'torn' && f.fresh === fresh && f.cls !== 'quick');
    const n = (cls) => slow.filter((f) => f.cls === cls);
    out.push('q2 ' + (fresh ? 'with took_ms' : 'before took_ms') + ': slow sweeps ' + slow.length + ' on ' + devicesOf(slow) + ' devices, held ' + n('held').length + ', free ' + n('free').length + (fresh ? ', waits by design ' + n('waits').length : '') + ', unpaired ' + n('unpaired').length + ', not read ' + n('unread').length + '; held to the next dial ' + spread(n('held')) + '; free to the next dial ' + spread(n('free')));
  });
  const left = found.filter((f) => f.kind === 'stranded');
  const peers = (map) => left.reduce((sum, f) => sum + f[map], 0);
  out.push('q3 with the net: connections that ended without their exit arm ' + left.length + ' on ' + devicesOf(left) + ' devices (' + classesOf(left) + '), tunnel peers they left: webrtc ' + peers('webrtc') + ', quic ' + peers('quic'));
  const worst = {};
  found.filter((f) => f.cls === 'jump' || f.cls === 'jump_alone' || (f.kind === 'torn' && f.cls === 'held')).forEach((f) => {
    const w = (worst[f.k] = worst[f.k] || { k: f.k, c: f.c, v: f.v, jump: 0, held: 0 });
    w[f.kind === 'torn' ? 'held' : 'jump']++;
  });
  Object.values(worst).sort((x, y) => y.jump + y.held - (x.jump + x.held) || (x.k < y.k ? -1 : 1)).slice(0, 5).forEach((w) => out.push('worst ' + w.k + ' class=' + w.c + ' ' + w.v + ' jump=' + w.jump + ' held=' + w.held));
  return out;
}

function agentsOf(env) {
  return (env.CLOSE_AGENTS || '').split(',').filter(Boolean);
}

function reOf(names) {
  return '^(?:' + names.map((n) => KINDS[n]).join('|') + ')';
}

// The lines of a batch that start as one of `names` does.
function linesOf(names) {
  return { $filter: { input: '$lines', as: 'l', cond: { $regexMatch: { input: { $ifNull: ['$$l.msg', ''] }, regex: reOf(names) } } } };
}

// One day of the window: the close lines. `oid` makes an id of its hex. A daemon
// uploads its own log as `agent` batches (`LogSource::Agent`). A batch with no
// close line is dropped before its lines are unwound, and a line leaves the server
// as its first 64 characters and its named fields: enough to know which line it
// is, and no more. `o` and `b` (the batch's org, and when it was stored) are what
// the second read is aimed with; they are never printed.
function pipelineFor(t0, t1, env, oid) {
  const match = { source: 'agent', created_at: { $gte: new Date(t0), $lt: new Date(t1) } };
  if (env.CLOSE_TENANT) match.tenant_id = oid(env.CLOSE_TENANT);
  const agents = agentsOf(env);
  if (agents.length === 1) match.agent_id = oid(agents[0]);
  else if (agents.length > 1) match.agent_id = { $in: agents.map(oid) };
  const fields = {};
  FIELDS.forEach((n) => {
    fields[n] = '$lines.fields.' + n;
  });
  return [
    { $match: match },
    { $sort: { created_at: 1 } },
    { $project: { _id: 0, a: '$agent_id', o: '$tenant_id', b: '$created_at', v: '$agent_version', h: '$host_id_hash', lines: linesOf(RARE) } },
    { $match: { 'lines.0': { $exists: true } } },
    { $unwind: '$lines' },
    { $project: { a: 1, o: 1, b: 1, v: 1, h: 1, t: '$lines.ts', m: { $substrCP: ['$lines.msg', 0, 64] }, f: fields } },
    { $limit: MAX_LINES_A_DAY + 1 },
  ];
}

// The connection lines one span holds: one device's batches by when they were
// stored. Both keys before `created_at` are equalities, so the index below reads
// that device's span and nothing else. A line leaves as its time and its first 64
// characters.
const NEAR_HINT = { tenant_id: 1, agent_id: 1, created_at: -1 };
function nearPipelineFor(span, oid) {
  return [
    { $match: { tenant_id: oid(span.o), agent_id: oid(span.a), created_at: { $gte: new Date(span.from), $lt: new Date(span.to) }, source: 'agent' } },
    { $project: { _id: 0, lines: linesOf(NEAR) } },
    { $match: { 'lines.0': { $exists: true } } },
    { $unwind: '$lines' },
    { $project: { t: '$lines.ts', m: { $substrCP: ['$lines.msg', 0, 64] } } },
    { $limit: NEAR_LINES_A_READ + 1 },
  ];
}

// The index is pinned, never left to the planner, as scripts/handover-shadow-read.cjs
// pins its own, and for its reason: every key before `created_at` is an equality of
// the match, so the `$sort` is the index's own order and never a blocking SORT stage.
function hintFor(env) {
  if (!env.CLOSE_TENANT) return { created_at: 1 };
  return agentsOf(env).length === 1 ? { tenant_id: 1, agent_id: 1, created_at: -1 } : { tenant_id: 1, source: 1, created_at: -1 };
}

// What one day's query walks under its pinned index: every batch the index holds in
// the day's range. The filter names only the index's own keys, so the count never
// fetches a document.
function countFilterFor(t0, t1, env, oid) {
  const filter = { created_at: { $gte: new Date(t0), $lt: new Date(t1) } };
  if (!env.CLOSE_TENANT) return filter;
  filter.tenant_id = oid(env.CLOSE_TENANT);
  const agents = agentsOf(env);
  if (agents.length === 1) filter.agent_id = oid(agents[0]);
  else filter.source = 'agent';
  return filter;
}

// The key patterns of the index scans in an explain's winning plan.
function scansOf(plan) {
  const out = [];
  const walk = (o) => {
    if (!o || typeof o !== 'object') return;
    if (typeof o.stage === 'string' && /^(IXSCAN|COUNT_SCAN|DISTINCT_SCAN)$/.test(o.stage) && o.keyPattern) out.push(JSON.stringify(o.keyPattern));
    Object.keys(o).forEach((k) => {
      if (k !== 'rejectedPlans') walk(o[k]);
    });
  };
  walk(plan);
  return out;
}

// Why a plan must not run, or null: it sorts, it scans no index, or it reads another
// index than the pinned one.
function planFault(plan, hint) {
  if (planLines(plan, false)[1] !== 'blocking-sort none') return 'the plan sorts';
  const scans = scansOf(plan);
  if (!scans.length) return 'the plan scans no index';
  return scans.every((keys) => keys === JSON.stringify(hint)) ? null : 'the plan reads another index than the pinned one';
}

// A server's answer that the query ran past its time limit.
function timedOut(e) {
  return !!e && (e.code === 50 || /MaxTimeMSExpired|exceeded time limit/i.test(String(e.codeName || '') + ' ' + String(e.message || '')));
}

// The stages of an explain, the outermost first, without the plans the planner rejected.
function planStages(plan) {
  const out = [];
  const walk = (o) => {
    if (!o || typeof o !== 'object') return;
    if (typeof o.stage === 'string') out.push(o.stage + (o.indexName ? '(' + o.indexName + (o.direction ? ', ' + o.direction : '') + ')' : ''));
    Object.keys(o).forEach((k) => {
      if (k !== 'rejectedPlans') walk(o[k]);
    });
  };
  walk(plan);
  return out;
}

// What ran, of an `executionStats` explain: the first counts it holds.
function examinedOf(plan) {
  let found = null;
  const walk = (o) => {
    if (found || !o || typeof o !== 'object') return;
    if (o.totalKeysExamined !== undefined && o.totalDocsExamined !== undefined) found = o;
    else Object.keys(o).forEach((k) => walk(o[k]));
  };
  walk(plan);
  return found;
}

// What an explain says of one day's query. A sort blocks as a SORT stage of the
// plan, and as a `$sort` the server left in the pipeline instead of the plan.
function planLines(plan, stats) {
  const stages = planStages(plan);
  const left = Array.isArray(plan.stages) && plan.stages.some((s) => s && Object.prototype.hasOwnProperty.call(s, '$sort'));
  const out = ['plan ' + (stages.length ? stages.join(' <- ') : 'none read'), 'blocking-sort ' + (left || stages.some((x) => /^SORT\b/.test(x)) ? 'YES' : 'none')];
  if (stats) {
    const ran = examinedOf(plan);
    out.push(ran ? 'examined keys ' + ran.totalKeysExamined + ' docs ' + ran.totalDocsExamined + ' returned ' + ran.nReturned : 'examined none read');
  }
  return out;
}

function windowOf(env, now) {
  const until = env.CLOSE_UNTIL ? new Date(env.CLOSE_UNTIL).getTime() : now;
  const since = env.CLOSE_SINCE ? new Date(env.CLOSE_SINCE).getTime() : until - 7 * DAY;
  if (isNaN(since) || isNaN(until) || since >= until) throw new Error('CLOSE_SINCE must be before CLOSE_UNTIL (ISO 8601)');
  if (until - since > MAX_WINDOW_DAYS * DAY) throw new Error('the window is over 8 days; agent_logs keeps 7');
  return { since, until };
}

function connectDb(dbName, env) {
  if (env.CLOSE_URI) return new Mongo(env.CLOSE_URI).getDB(dbName);
  const u = env.MONGO_INITDB_ROOT_USERNAME;
  const p = env.MONGO_INITDB_ROOT_PASSWORD;
  if (u && p) return new Mongo('mongodb://' + encodeURIComponent(u) + ':' + encodeURIComponent(p) + '@127.0.0.1:27017/?authSource=admin').getDB(dbName);
  throw new Error('no connection: pass CLOSE_URI, or run through scripts/prod-mongo-read.sh (it sets the credentials)');
}

function mongoMain() {
  const env = typeof process !== 'undefined' && process.env ? process.env : {};
  const window = windowOf(env, Date.now());
  const database = connectDb(env.CLOSE_DB || 'roomler2', env);
  const coll = database.getCollection('agent_logs');
  print('OUT est-batches ' + coll.estimatedDocumentCount());
  const options = { maxTimeMS: DAY_MAX_MS, allowDiskUse: false, hint: hintFor(env) };
  // Production's pace. A rehearsal (CLOSE_URI) runs without it unless CLOSE_PACE=1 asks to see it.
  const paced = !env.CLOSE_URI || env.CLOSE_PACE === '1';
  const pause = (ms) => {
    if (paced) sleep(ms);
  };
  const nearOptions = { maxTimeMS: 60000, allowDiskUse: false, hint: NEAR_HINT };
  const oid = (hex) => ObjectId(hex);

  if (env.CLOSE_EXPLAIN) {
    // `1`: the plan is chosen and nothing is read. `stats` runs that one day as well,
    // so it is a rehearsal's: refused where no CLOSE_URI names another server.
    const stats = env.CLOSE_EXPLAIN === 'stats';
    if (stats && !env.CLOSE_URI) throw new Error('CLOSE_EXPLAIN=stats runs the query: on a rehearsal only (CLOSE_URI)');
    const day = pipelineFor(window.since, Math.min(window.since + DAY, window.until), env, oid);
    const dayPlan = coll.explain(stats ? 'executionStats' : 'queryPlanner').aggregate(day, options);
    planLines(dayPlan, stats).forEach((line) => print('OUT ' + line));
    print('OUT plan-verdict ' + (planFault(dayPlan, hintFor(env)) || 'the pinned index and no sort'));
    // The second read's plan, for the org and the device named, or for ids that
    // match nothing: the index is pinned, so the plan is the same.
    const none = '0'.repeat(24);
    const span = { o: env.CLOSE_TENANT || none, a: agentsOf(env)[0] || none, from: window.since, to: Math.min(window.since + DAY, window.until) };
    planLines(coll.explain(stats ? 'executionStats' : 'queryPlanner').aggregate(nearPipelineFor(span, oid), nearOptions), stats).forEach((line) => print('OUT near-' + line));
    return;
  }

  // Nothing is read on a plan that sorts, scans no index, or reads another index than
  // the pinned one: the plan of the window's first day decides.
  const gate = coll.explain('queryPlanner').aggregate(pipelineFor(window.since, Math.min(window.since + DAY, window.until), env, oid), options);
  planLines(gate, false).forEach((line) => print('OUT ' + line));
  const fault = planFault(gate, hintFor(env));
  if (fault) {
    print('OUT STOPPED ' + fault + ': nothing read');
    throw new Error(fault);
  }

  const rows = [];
  for (let t0 = window.since; t0 < window.until; t0 += DAY) {
    if (t0 > window.since) pause(DAY_PAUSE_MS);
    const t1 = Math.min(t0 + DAY, window.until);
    pause(SMALL_PAUSE_MS);
    const batches = coll.countDocuments(countFilterFor(t0, t1, env, oid), { hint: hintFor(env), maxTimeMS: DAY_MAX_MS });
    pause(SMALL_PAUSE_MS);
    const started = Date.now();
    let n = 0;
    const take = (row) => {
      n++;
      if (n > MAX_LINES_A_DAY) {
        print('OUT STOPPED day ' + new Date(t0).toISOString().slice(0, 16) + ' holds over ' + MAX_LINES_A_DAY + ' lines: not read, and no count. Narrow it with CLOSE_TENANT or CLOSE_AGENTS.');
        throw new Error('over ' + MAX_LINES_A_DAY + ' lines in one day');
      }
      const kind = kindOf(row.m || '');
      if (!kind) return;
      const a = row.a ? row.a.toHexString() : '-';
      rows.push({ t: new Date(row.t).getTime(), a, o: row.o ? row.o.toHexString() : '', b: new Date(row.b).getTime(), k: keyOf(a, row.h), v: row.v || '-', c: 'unknown', kind, f: row.f || {} });
    };
    try {
      coll.aggregate(pipelineFor(t0, t1, env, oid), options).forEach(take);
    } catch (e) {
      if (timedOut(e)) print('OUT STOPPED day ' + new Date(t0).toISOString().slice(0, 16) + ' took over ' + DAY_MAX_MS / 1000 + ' s: not read, and no count. Narrow it with CLOSE_TENANT or CLOSE_AGENTS.');
      throw e;
    }
    print('OUT day ' + new Date(t0).toISOString().slice(0, 16) + ' ' + n + ' lines in ' + (Date.now() - started) + ' ms, of ' + batches + ' batches in its range');
  }

  // The connection lines of the slow sweeps, from the batches stored near them.
  const near = readNear(nearPlan(rows), (span) => {
    const lines = [];
    let over = false;
    pause(SMALL_PAUSE_MS);
    coll.aggregate(nearPipelineFor(span, oid), nearOptions).forEach((row) => {
      if (lines.length >= NEAR_LINES_A_READ) over = true;
      const kind = over ? null : kindOf(row.m || '');
      if (kind) lines.push({ t: new Date(row.t).getTime(), kind });
    });
    return over ? null : lines;
  }, NEAR_READS);
  near.rows.forEach((r) => rows.push(r));
  print('OUT near reads ' + near.reads + ' lines ' + near.lines + ' sweeps not read ' + near.unread);

  // What the devices behind those lines are, as their rows say it.
  const ids = [...new Set(rows.map((r) => r.a).filter((a) => a !== '-'))];
  const classes = {};
  for (let i = 0; i < ids.length; i += AGENT_ROWS_A_READ) {
    const some = ids.slice(i, i + AGENT_ROWS_A_READ).map((id) => ObjectId(id));
    pause(SMALL_PAUSE_MS);
    database.getCollection('agents').find({ _id: { $in: some } }, { os: 1, ephemeral: 1 }).limit(AGENT_ROWS_A_READ).maxTimeMS(60000).forEach((row) => {
      classes[row._id.toHexString()] = String(row.os || 'unknown').toLowerCase() + (row.ephemeral ? '+ephemeral' : '');
    });
  }
  rows.forEach((r) => {
    r.c = classes[r.a] || 'unknown';
  });
  fold(rows, window).forEach((line) => print('OUT ' + line));
}

// ---------------------------------------------------------------- host read
// One line of a host's rolling log: its time, then the level, then the message
// with its fields after it as `name=value`. A line this does not know is skipped.
function rowOfLogLine(line, who) {
  const at = /^(\d{4}-\d{2}-\d{2}T[0-9:.]+Z)\s+[A-Z]+\s+(.*)$/.exec(line);
  if (!at) return null;
  const t = new Date(at[1]).getTime();
  if (isNaN(t)) return null;
  let kind = null;
  let rest = '';
  Object.keys(KINDS).forEach((name) => {
    const i = at[2].indexOf(KINDS[name]);
    if (kind === null && i >= 0) {
      kind = name;
      rest = at[2].slice(i + KINDS[name].length);
    }
  });
  if (!kind) return null;
  const f = {};
  FIELDS.forEach((name) => {
    const got = new RegExp('(?:^|[ \t])' + name + '=("[^"]*"|[^ \t]+)').exec(rest);
    if (got) f[name] = got[1].replace(/^"|"$/g, '');
  });
  return { t, a: '-', k: who.k, v: who.v, c: who.c, kind, f };
}

// ----------------------------------------------------------------- fixtures
// Invented lines: [device, batch, ms after T0, kind, fields]. `L` hands a number
// over the way mongosh hands over an int64.
const L = (n) => ({ toNumber: () => n });
const T0 = Date.UTC(2026, 10, 20, 10, 0, 0);
// `--fixtures` stamps these lines from this long before its own now. A line laid
// later than that is stored in a server's future, where no read's window holds
// it: the self-test would pass, and a rehearsal would never see the line.
const FIXTURE_LEAD_MS = 5 * 3600e3;
const DEVICES = {
  a: { id: 'a'.repeat(24), host: 'host-a', v: '0.4.240', c: 'windows' },
  b: { id: 'b'.repeat(24), host: 'host-b', v: '0.4.240', c: 'linux' },
  c: { id: 'c'.repeat(24), host: '', v: '0.4.242', c: 'windows' },
  d: { id: 'd'.repeat(24), host: 'host-d', v: '0.4.241', c: 'macos' },
};
const S = (n) => String(n).repeat(24);
const SWEEP = { why: SWEEP_WHY, budget_ms: 5000 };
const LINES = [
  // Asleep an hour: both timers were spent at the wake, and the lines come together.
  ['a', 'a1', 0, 'sleep', {}],
  ['a', 'a1', 3600010, 'overran', { session: S(1), why: 'tunnel_terminate', budget_ms: L(5000) }],
  ['a', 'a1', 3600012, 'ceiling', { session: S(1), ceiling_ms: L(60000) }],
  // Awake: 55 s apart, a close that had its minute.
  ['a', 'a2', 4000000, 'overran', { session: S(2), why: 'replaced_by_offer', budget_ms: 5000 }],
  ['a', 'a2', 4055000, 'ceiling', { session: S(2), ceiling_ms: 60000 }],
  // No budget line: nobody waited for this close.
  ['a', 'a3', 5000000, 'ceiling', { session: S(3), ceiling_ms: 60000 }],
  // At a wake the two timers may fire in either order.
  ['a', 'a4', 6000000, 'ceiling', { session: S(4), ceiling_ms: 60000 }],
  ['a', 'a4', 6000003, 'overran', { session: S(4), why: 'tunnel_remote_gone', budget_ms: 5000 }],
  // Before P5-0: two slow tunnel peers, one after the other, and the loop waits 10 s.
  ['a', 'a5', 7005000, 'overran', { session: S(5), ...SWEEP }],
  ['a', 'a5', 7010000, 'overran', { session: S(6), ...SWEEP }],
  ['a', 'a5', 7010004, 'torn', { count: L(2) }],
  ['a', 'a5', 7010006, 'end_failed', {}],
  ['a', 'a5', 7011010, 'dial', {}],
  ['a', 'a6', 8000000, 'torn', { count: 1 }],
  ['a', 'a6', 8500000, 'overran', { session: S(7), why: 'replaced_by_offer', budget_ms: 5000 }],
  // Connection lines stored far from any slow sweep are never read.
  ['a', 'a7', 8600000, 'end_clean', {}],
  ['a', 'a7', 8601000, 'dial', {}],
  // Before P5-0, as a daemon uploads it: the budget line in one batch, the sweep's
  // line and the end line in the next, the dial in a later one with no close line.
  ['a', 'a8', 15005000, 'overran', { session: 'b1'.repeat(12), ...SWEEP }],
  ['a', 'a9', 15005003, 'torn', { count: 1 }],
  ['a', 'a9', 15005004, 'end_failed', {}],
  ['a', 'aa', 15012000, 'dial', {}],
  // At a wake the ceiling may be read first: the budget line is never written,
  // and the sweep that waited for the close writes its own line right behind it.
  ['a', 'ab', 12000000, 'ceiling', { session: 'b3'.repeat(12), ceiling_ms: 60000 }],
  ['a', 'ab', 12000001, 'torn', { count: 1 }],
  ['b', 'b1', 1000, 'overran', { session: S(8), why: 'recording', budget_ms: 5000 }],
  ['b', 'b1', 56000, 'ceiling', { session: S(8), ceiling_ms: 60000 }],
  // A slow sweep with no end line stored near it.
  ['b', 'b2', 2005000, 'overran', { session: S(9), ...SWEEP }],
  ['b', 'b2', 2005001, 'torn', { count: 1 }],
  // With the step count: an hour by the clock, eleven steps given, and it finished.
  ['c', 'c1', 100000, 'finished', { session: 'a1'.repeat(12), took_ms: L(3612000), steps: L(11) }],
  ['c', 'c1', 200000, 'finished', { session: 'a2'.repeat(12), took_ms: 7300, steps: 7 }],
  ['c', 'c1', 300000, 'ceiling', { session: 'a3'.repeat(12), ceiling_ms: 60000, took_ms: 60004 }],
  ['c', 'c1', 400000, 'ceiling', { session: 'a4'.repeat(12), ceiling_ms: 60000, took_ms: 4000000 }],
  // Since P5-0: the connection's end line first, the dial, and the sweep's line 6.2 s on.
  ['c', 'c2', 9000002, 'end_frozen', {}],
  ['c', 'c2', 9001100, 'dial', {}],
  ['c', 'c2', 9005000, 'overran', { session: 'a5'.repeat(12), ...SWEEP }],
  ['c', 'c2', 9006200, 'torn', { count: 1, exit: 'read_error', took_ms: L(6200) }],
  ['c', 'c3', 10000000, 'torn', { count: 1, exit: 'goodbye', took_ms: 5100 }],
  // What a build that waited again would write: this must read `held`.
  ['c', 'c4', 11005200, 'torn', { count: 1, exit: 'server_closed', took_ms: 5200 }],
  ['c', 'c4', 11005201, 'end_clean', {}],
  ['c', 'c4', 11006300, 'dial', {}],
  ['c', 'c5', 12000000, 'torn', { count: 1, exit: 'read_error', took_ms: 40 }],
  // An end line on both sides: not guessed.
  ['c', 'c6', 13000010, 'end_failed', {}],
  ['c', 'c6', 13006000, 'torn', { count: 2, exit: 'read_error', took_ms: 6000 }],
  ['c', 'c6', 13006500, 'end_failed', {}],
  // Since P5-0, as a daemon uploads it: the end line and the dial in a batch with
  // no close line, the budget line 5 s on in the next, the sweep's line 30 s on.
  ['c', 'c7', 14000001, 'end_failed', {}],
  ['c', 'c7', 14002000, 'dial', {}],
  ['c', 'c8', 14005000, 'overran', { session: 'b2'.repeat(12), ...SWEEP }],
  ['c', 'c9', 14030000, 'torn', { count: 1, exit: 'read_error', took_ms: L(30000) }],
  // Before a sleep the closes run in the loop's turn: by design, and no read is asked.
  ['c', 'ca', 16005300, 'torn', { count: 1, exit: 'sleep', took_ms: 5300 }],
  ['c', 'ca', 16005301, 'end_clean', {}],
  // #4592: a connection that ended past every exit, and what the loop found in
  // its two maps. The WebRTC peers are swept together, under a word of its own.
  ['c', 'cb', 17000001, 'stranded', { webrtc: L(2), quic: 1 }],
  ['c', 'cb', 17000900, 'torn', { count: 2, exit: 'connection_ended', took_ms: 900 }],
  // A QUIC peer alone: there is nothing to sweep, so no sweep line follows.
  ['c', 'cc', 17300001, 'stranded', { webrtc: 0, quic: L(1) }],
  ['c', 'cd', 17600001, 'stranded', { webrtc: 1, quic: 0 }],
  ['c', 'cd', 17600040, 'torn', { count: 1, exit: 'connection_ended', took_ms: 40 }],
  ['d', 'd1', 500000, 'finished', { session: 'a6'.repeat(12), took_ms: 6100 }],
  ['d', 'd1', 600000, 'finished', { session: 'a7'.repeat(12), took_ms: 70000 }],
];

// The lines the two reads hand over: every close line, then the connection lines
// of the batches stored in the spans of the slow sweeps. A batch is stored when
// its last line is written. `bound` is the bound of reads.
function fixtureRows(lines, bound) {
  const stored = {};
  lines.forEach((l) => {
    stored[l[1]] = Math.max(stored[l[1]] || 0, T0 + l[2]);
  });
  const rows = lines.filter((l) => RARE.includes(l[3])).map(([d, b, ms, kind, f]) => ({ t: T0 + ms, a: DEVICES[d].id, o: 'f'.repeat(24), b: stored[b], k: keyOf(DEVICES[d].id, DEVICES[d].host), v: DEVICES[d].v, c: DEVICES[d].c, kind, f }));
  const inSpan = (span) => lines.filter((l) => NEAR.includes(l[3]) && DEVICES[l[0]].id === span.a && stored[l[1]] >= span.from && stored[l[1]] < span.to).map((l) => ({ t: T0 + l[2], kind: l[3] }));
  const near = readNear(nearPlan(rows), inSpan, bound === undefined ? NEAR_READS : bound);
  return { rows: rows.concat(near.rows), near };
}

// The invented lines as `agent_logs` batches, stamped from `base`.
function fixtureBatches(base) {
  const batches = {};
  LINES.forEach(([d, b, ms, kind, f]) => {
    const fields = {};
    Object.keys(f).forEach((n) => {
      fields[n] = typeof f[n] === 'object' || typeof f[n] === 'number' ? { $numberLong: String(num(f[n])) } : f[n];
    });
    const at = { $date: new Date(base + ms).toISOString() };
    const batch = (batches[b] = batches[b] || { tenant_id: { $oid: 'f'.repeat(24) }, source: 'agent', agent_id: { $oid: DEVICES[d].id }, agent_version: DEVICES[d].v, created_at: at, lines: [] });
    if (DEVICES[d].host) batch.host_id_hash = DEVICES[d].host;
    batch.created_at = at;
    batch.lines.push({ ts: at, level: 'INFO', target: 'roomlerd', msg: KINDS[kind] + ' (an invented line)', fields });
  });
  return Object.keys(batches).sort().map((b) => JSON.stringify({ ...batches[b], line_count: batches[b].lines.length }));
}

// ---------------------------------------------------------------- self-test
const WANT = [
  'lines 53 devices 4 stored 2026-11-19T10:00:00.000Z to 2026-11-21T10:00:00.000Z',
  'budget 0.4.240 class=linux recording=1 tunnel_ws_disconnect=1',
  'budget 0.4.240 class=windows replaced_by_offer=2 tunnel_remote_gone=1 tunnel_terminate=1 tunnel_ws_disconnect=3',
  'budget 0.4.242 class=windows tunnel_ws_disconnect=2',
  'ceiling 0.4.240 class=linux ran=1',
  'ceiling 0.4.240 class=windows jump=2 jump_alone=1 ran=1 unpaired=1',
  'ceiling 0.4.242 class=windows steps_after_jump=1 steps_awake=1',
  'late 0.4.241 class=macos old=1 old_past_ceiling=1',
  'late 0.4.242 class=windows after_jump=1 awake=1',
  'sweep 0.4.240 class=linux unpaired=1',
  'sweep 0.4.240 class=windows held=2 quick=2',
  'sweep 0.4.242 class=windows free=2 held=1 quick=3 unpaired=1 waits=2',
  'net 0.4.242 class=windows both=1 quic=1 webrtc=1',
  'q1 before the step count: ceiling lines 6 on 2 devices, cut by a clock jump 3 on 1 devices (windows=3), ran their minute 2, unpaired 1',
  'q1 with the step count: ceiling lines 2 (after a jump 1), late closes that met a jump and finished 1 on 1 devices (windows=1)',
  'q2 before took_ms: slow sweeps 3 on 2 devices, held 2, free 0, unpaired 1, not read 0; held to the next dial p50 11997 ms max 11997 ms over 2; free to the next dial none read',
  'q2 with took_ms: slow sweeps 6 on 1 devices, held 1, free 2, waits by design 2, unpaired 1, not read 0; held to the next dial p50 6300 ms max 6300 ms over 1; free to the next dial p50 2000 ms max 2000 ms over 2',
  'q3 with the net: connections that ended without their exit arm 3 on 1 devices (windows=3), tunnel peers they left: webrtc 3, quic 2',
  'worst ' + 'a'.repeat(24) + ' class=windows 0.4.240 jump=3 held=2',
  'worst ' + 'c'.repeat(24) + ' class=windows 0.4.242 jump=0 held=1',
];
const WANT_EMPTY = [
  'q1 before the step count: ceiling lines 0 on 0 devices, cut by a clock jump 0 on 0 devices (-), ran their minute 0, unpaired 0',
  'q1 with the step count: ceiling lines 0 (after a jump 0), late closes that met a jump and finished 0 on 0 devices (-)',
  'q2 before took_ms: slow sweeps 0 on 0 devices, held 0, free 0, unpaired 0, not read 0; held to the next dial none read; free to the next dial none read',
  'q2 with took_ms: slow sweeps 0 on 0 devices, held 0, free 0, waits by design 0, unpaired 0, not read 0; held to the next dial none read; free to the next dial none read',
  'q3 with the net: connections that ended without their exit arm 0 on 0 devices (-), tunnel peers they left: webrtc 0, quic 0',
];

function selfTest() {
  let bad = 0;
  let n = 0;
  const check = (name, got, want) => {
    n++;
    if (got === want) return;
    bad++;
    console.log('FAIL ' + name + '\n  got:  ' + got + '\n  want: ' + want);
  };
  const WINDOW = { since: T0 - DAY, until: T0 + DAY };
  const a = 'a'.repeat(24);
  const out = fold(fixtureRows(LINES).rows, WINDOW);
  check('as many lines as wanted', String(out.length), String(WANT.length));
  WANT.forEach((line, i) => check('line ' + i, out[i], line));
  check('nothing read says so', fold([], WINDOW).slice(1).join(' | '), WANT_EMPTY.join(' | '));
  check('what a rehearsal must print', wantLines().join(' | '), WANT.slice(1).join(' | ').replace('late 0.4.241 class=macos', 'late 0.4.241 class=unknown'));

  // The edges of the two rules.
  const one = (rows) => classify(rows.map(([ms, kind, f]) => ({ t: T0 + ms, a, k: a, v: '-', c: '-', kind, f }))).filter((f) => f.kind !== 'overran').map((f) => f.cls).join(',');
  const pair = (apart) => one([[0, 'overran', { session: S(1), why: 'x' }], [apart, 'ceiling', { session: S(1) }]]);
  check('under 53 s apart is a jump', pair(52999), 'jump');
  check('53 to 57 s apart is a close that ran', pair(53000) + pair(57000), 'ranran');
  check('over 57 s apart is a jump', pair(57001), 'jump');
  check('another session is no partner', one([[0, 'overran', { session: S(2), why: 'x' }], [10, 'ceiling', { session: S(1) }]]), 'unpaired');
  const alone = (sweepAt) => one([[10000, 'ceiling', { session: S(1) }], [sweepAt, 'torn', { count: 1 }]]);
  check('a ceiling line alone with its sweep line right behind it is a cut by a jump', alone(10000) + ' ' + alone(12000), 'jump_alone,quick jump_alone,quick');
  check('a sweep line over 2 s behind it, or ahead of it, is no partner', alone(12001) + ' ' + alone(9999), 'unpaired,quick quick,unpaired');
  check('a budget line of its session still decides first', one([[9990, 'overran', { session: S(1), why: 'x' }], [10000, 'ceiling', { session: S(1) }], [10001, 'torn', { count: 1 }]]), 'jump,quick');
  check('a late close 5 s ahead of its steps is awake, more is a jump', one([[0, 'finished', { took_ms: 12000, steps: 7 }], [1, 'finished', { took_ms: 12001, steps: 7 }]]), 'awake,after_jump');
  check('a late close with no time is not guessed', one([[0, 'finished', {}]]), 'unread');
  const sweep = (endAt, f) => one([[endAt, 'end_clean', {}], [20000, 'torn', f]]);
  check('an end line 4 s before the sweep line is free', sweep(16000, { took_ms: 6000 }), 'free');
  check('an end line under 4 s before it is held', sweep(16001, { took_ms: 6000 }), 'held');
  check('an end line 2 s after it is held, later is no partner', sweep(22000, { took_ms: 6000 }) + ',' + sweep(22001, { took_ms: 6000 }), 'held,unpaired');
  check('an end line from before the sweep began is no partner', sweep(13499, { took_ms: 6000 }), 'unpaired');
  check('a sweep under its budget is quick, whatever its exit', sweep(0, { took_ms: 4999, exit: 'goodbye' }), 'quick');
  check('a shutdown waits by design', sweep(20001, { took_ms: 5000, exit: 'shutdown' }), 'waits');
  check('so do a goodbye and a sleep, and no other exit', ['goodbye', 'sleep', 'resume_from_suspend', 'server_closed', 'key_rotated'].map((exit) => sweep(20001, { took_ms: 5000, exit })).join(), 'waits,waits,held,held,held');
  check('before took_ms, a budget line of another reason is no slow sweep', one([[15000, 'overran', { session: S(1), why: 'recording' }], [20000, 'torn', { count: 1 }]]), 'quick');
  check('before took_ms, a budget line from before the sweep is not counted', one([[12999, 'overran', { session: S(1), why: SWEEP_WHY }], [20000, 'torn', { count: 1 }]]), 'quick');

  check('a connection that ended without its exit arm is counted by the maps that held a peer', one([[0, 'stranded', { webrtc: 2, quic: 1 }], [1, 'stranded', { webrtc: 1 }], [2, 'stranded', { quic: L(3) }], [3, 'stranded', { webrtc: 0, quic: 0 }], [4, 'stranded', {}]]), 'both,webrtc,quic,none,unread');
  check('its sweep is no wait by design, under the word of the net', sweep(20001, { took_ms: 5000, exit: 'connection_ended' }), 'held');

  // The lines themselves.
  const phrases = Object.values(KINDS);
  check('every line is known by its first 64 characters', String(phrases.every((p) => p.length <= 64)), 'true');
  check('no line holds a character a pattern reads', String(phrases.some((p) => /[.*+?^${}()|[\]]/.test(p))), 'false');
  check('no line starts another', String(phrases.some((p) => phrases.some((q) => p !== q && q.startsWith(p)))), 'false');
  check('every kind is rare or near, once', [...RARE, ...NEAR].sort().join(), Object.keys(KINDS).sort().join());
  check('a line is known by how it starts', kindOf(KINDS.ceiling + ' and more') + ',' + kindOf('x ' + KINDS.ceiling), 'ceiling,null');
  check('an int64 is read', String(num(L(7)) + num('8') + (num('') === null ? 0 : 1)), '15');

  // One day's query.
  const hex = (h) => 'oid:' + h;
  const day = pipelineFor(T0, T0 + DAY, {}, hex);
  check('the stages', day.map((s) => Object.keys(s)[0]).join(), '$match,$sort,$project,$match,$unwind,$project,$limit');
  check('the fleet read matches', JSON.stringify(day[0].$match), JSON.stringify({ source: 'agent', created_at: { $gte: new Date(T0), $lt: new Date(T0 + DAY) } }));
  check('a batch with no close line is dropped before the unwind', JSON.stringify(day[3]), '{"$match":{"lines.0":{"$exists":true}}}');
  check('a line leaves as 64 characters', JSON.stringify(day[5].$project.m), '{"$substrCP":["$lines.msg",0,64]}');
  check('the rare lines', day[2].$project.lines.$filter.cond.$regexMatch.regex, '^(?:' + RARE.map((k) => KINDS[k]).join('|') + ')');
  check('a close line carries its batch org and stored time', day[2].$project.o + ' ' + day[2].$project.b + ' ' + day[5].$project.o + day[5].$project.b, '$tenant_id $created_at 11');
  check('the limit', String(day[6].$limit), String(MAX_LINES_A_DAY + 1));
  check('a line leaves with the two counts of the net', day[5].$project.f.webrtc + ' ' + day[5].$project.f.quic + ' of ' + Object.keys(day[5].$project.f).length, '$lines.fields.webrtc $lines.fields.quic of 10');
  const nearQ = nearPipelineFor({ o: 'e'.repeat(24), a, from: T0, to: T0 + 1000 }, hex);
  check('the second read is one device of one org by stored time', JSON.stringify(nearQ[0].$match), JSON.stringify({ tenant_id: 'oid:' + 'e'.repeat(24), agent_id: 'oid:' + a, created_at: { $gte: new Date(T0), $lt: new Date(T0 + 1000) }, source: 'agent' }));
  check('its stages', nearQ.map((s) => Object.keys(s)[0]).join(), '$match,$project,$match,$unwind,$project,$limit');
  check('it reads the connection lines only', nearQ[1].$project.lines.$filter.cond.$regexMatch.regex, '^(?:' + NEAR.map((k) => KINDS[k]).join('|') + ')');
  check('its index leads with the org and the device', Object.keys(NEAR_HINT).join('+'), 'tenant_id+agent_id+created_at');
  check('a connection line leaves as its time and 64 characters', JSON.stringify(nearQ[4].$project), '{"t":"$lines.ts","m":{"$substrCP":["$lines.msg",0,64]}}');
  check('a batch with no connection line is dropped before the unwind', JSON.stringify(nearQ[2]), '{"$match":{"lines.0":{"$exists":true}}}');
  check('its limit', String(nearQ[5].$limit), String(NEAR_LINES_A_READ + 1));
  const org = { CLOSE_TENANT: 'e'.repeat(24) };
  const oneDevice = { ...org, CLOSE_AGENTS: a };
  check('one device is an equality', JSON.stringify(pipelineFor(T0, T0 + DAY, oneDevice, hex)[0].$match.agent_id), '"oid:' + a + '"');
  check('each read has its index', [{}, org, oneDevice, { ...org, CLOSE_AGENTS: a + ',' + 'b'.repeat(24) }].map((e) => Object.keys(hintFor(e)).join('+')).join(' '), 'created_at tenant_id+source+created_at tenant_id+agent_id+created_at tenant_id+source+created_at');
  const sortsNot = (e) => {
    const m = pipelineFor(T0, T0 + DAY, e, hex)[0].$match;
    return Object.keys(hintFor(e)).every((key) => key === 'created_at' || typeof m[key] === 'string');
  };
  check('and no read sorts', String([{}, org, oneDevice].every(sortsNot)), 'true');

  // The plan lines, on hand-written explains.
  const scan = { stage: 'FETCH', inputStage: { stage: 'IXSCAN', indexName: 'created_at_1', direction: 'forward', keyPattern: { created_at: 1 } } };
  // The gate before any read, and what a day's count asks.
  const inCursor = (winningPlan) => ({ stages: [{ $cursor: { queryPlanner: { winningPlan, rejectedPlans: [{ stage: 'IXSCAN', keyPattern: { tenant_id: 1 } }] } } }] });
  check('the pinned index and no sort may run', String(planFault(inCursor(scan), hintFor({}))), 'null');
  check('a sort may not', String(planFault(inCursor({ stage: 'SORT', inputStage: scan }), hintFor({}))), 'the plan sorts');
  check('a collection scan may not', String(planFault(inCursor({ stage: 'COLLSCAN' }), hintFor({}))), 'the plan scans no index');
  check('another index may not', String(planFault(inCursor(scan), hintFor(org))), 'the plan reads another index than the pinned one');
  check('a day counts on its index keys only', [{}, org, oneDevice].map((e) => Object.keys(countFilterFor(T0, T0 + DAY, e, hex)).sort().join('+')).join(' '), 'created_at created_at+source+tenant_id agent_id+created_at+tenant_id');
  check('and on the day itself', JSON.stringify(countFilterFor(T0, T0 + DAY, {}, hex).created_at), JSON.stringify({ $gte: new Date(T0), $lt: new Date(T0 + DAY) }));
  check('a time limit is known by its code or its words', [{ code: 50 }, { codeName: 'MaxTimeMSExpired' }, { message: 'operation exceeded time limit' }, { message: 'no such index' }, null].map((e) => (timedOut(e) ? 'y' : 'n')).join(''), 'yyynn');
  check('production waits 30 s between days, 1 s before a small read, 60 s a day at most', [DAY_PAUSE_MS, SMALL_PAUSE_MS, DAY_MAX_MS].join(' '), '30000 1000 60000');
  check('a plan in the cursor', planLines({ stages: [{ $cursor: { queryPlanner: { winningPlan: scan, rejectedPlans: [{ stage: 'COLLSCAN' }] } } }, { $project: {} }] }, false).join(' | '), 'plan FETCH <- IXSCAN(created_at_1, forward) | blocking-sort none');
  check('a sort stage blocks', planLines({ queryPlanner: { winningPlan: { stage: 'SORT', inputStage: scan } } }, false)[1], 'blocking-sort YES');
  check('a sort left in the pipeline blocks', planLines({ stages: [{ $cursor: { queryPlanner: { winningPlan: scan } } }, { $sort: { created_at: 1 } }] }, false)[1], 'blocking-sort YES');
  check('what ran', planLines({ queryPlanner: { winningPlan: scan }, executionStats: { nReturned: 3, totalKeysExamined: 40, totalDocsExamined: 40 } }, true)[2], 'examined keys 40 docs 40 returned 3');
  check('an answer with no plan says so', planLines({}, true).join(' | '), 'plan none read | blocking-sort none | examined none read');

  // The window.
  const taken = (env) => {
    try {
      const w = windowOf(env, T0);
      return String((w.until - w.since) / DAY);
    } catch (e) {
      return 'refused';
    }
  };
  check('7 days by default', taken({}), '7');
  check('8 days is taken', taken({ CLOSE_SINCE: '2026-11-02T00:00:00Z', CLOSE_UNTIL: '2026-11-10T00:00:00Z' }), '8');
  check('over 8 days is refused', taken({ CLOSE_SINCE: '2026-11-01T00:00:00Z', CLOSE_UNTIL: '2026-11-10T00:00:00Z' }), 'refused');
  check('a window turned round is refused', taken({ CLOSE_SINCE: '2026-11-10T00:00:00Z', CLOSE_UNTIL: '2026-11-09T00:00:00Z' }), 'refused');

  // The second read: where a slow sweep's connection lines are looked for.
  const two = fixtureRows(LINES);
  const close = (rows) => rows.filter((r) => RARE.includes(r.kind));
  check('what the second read reads', two.near.reads + ' reads ' + two.near.lines + ' lines ' + two.near.unread + ' not read', '6 reads 12 lines 0 not read');
  check('spans that touch are one read', nearPlan(close(two.rows)).map((s) => s.k[0] + s.sweeps.length).join(), 'a1,a1,b1,c1,c1,c2');
  const first = nearPlan(close(two.rows))[0];
  check('a span is 3 min before the batch of its sweep to 15 min after', first.from - T0 + ' ' + (first.to - T0), 7011010 - 180000 + ' ' + (7011010 + 900000));
  check('connection lines stored far from a slow sweep are not read', String(two.rows.some((r) => r.t === T0 + 8600000)), 'false');
  check('a dial stored in a later batch is read', String(two.rows.some((r) => r.kind === 'dial' && r.t === T0 + 15012000)), 'true');
  const q2 = (rows) => fold(rows, WINDOW).filter((l) => l.startsWith('q2 ')).map((l) => l.split('; ')[0]).join(' | ');
  check('past the bound of reads a sweep is not read, and not guessed', q2(fixtureRows(LINES, 2).rows), 'q2 before took_ms: slow sweeps 3 on 2 devices, held 2, free 0, unpaired 0, not read 1 | q2 with took_ms: slow sweeps 6 on 1 devices, held 0, free 0, waits by design 2, unpaired 0, not read 4');
  const lost = readNear(nearPlan([{ t: T0, a: '-', o: 'f'.repeat(24), b: T0, k: 'host-x', v: '-', c: '-', kind: 'torn', f: { took_ms: 7000, exit: 'read_error' } }]), () => [], 9);
  check('a sweep whose batch names no device row is not read', lost.reads + ' reads ' + lost.unread + ' not read', '0 reads 1 not read');
  const over = readNear(nearPlan(close(fixtureRows(LINES).rows).filter((r) => r.k === a)), () => null, 9);
  check('a span over its bound of lines is not read', over.reads + ' reads ' + over.unread + ' not read', '2 reads 2 not read');
  check('a sweep that waits by design asks for no read', String(nearPlan([{ t: T0, a, o: 'f'.repeat(24), b: T0, k: a, v: '-', c: '-', kind: 'torn', f: { took_ms: 7000, exit: 'shutdown' } }]).length), '0');
  check('a quick sweep asks for no read', String(nearPlan([{ t: T0, a, o: 'f'.repeat(24), b: T0, k: a, v: '-', c: '-', kind: 'torn', f: { took_ms: 4999, exit: 'read_error' } }]).length), '0');

  // The host read: the same lines as text.
  const text = [
    '2026-11-20T10:00:05.000000Z  WARN peer close overran its budget (#3716) session=' + S(5) + ' why="tunnel_ws_disconnect" budget_ms=5000',
    '2026-11-20T10:00:05.004000Z  INFO control{org=primary}: torn down agent tunnel peers on ws disconnect count=1',
    '2026-11-20T10:00:05.006000Z  WARN signaling connect failed; backing off error=ws read cause=reset',
    '2026-11-20T10:00:06.010000Z  INFO connecting to signaling server (role=agent) server=wss://example.test/ws',
    'not a log line',
    '2026-11-20T10:01:00.000000Z  INFO something else entirely',
  ];
  const who = { k: 'host', v: '0.4.240', c: 'linux' };
  const read = text.map((l) => rowOfLogLine(l, who)).filter(Boolean);
  check('a log line it does not know is skipped', read.map((r) => r.kind).join(), 'overran,torn,end_failed,dial');
  check('a field is read without its quotes', read[0].f.why + ' ' + read[0].f.session + ' ' + read[0].f.budget_ms + ' ' + read[1].f.count, 'tunnel_ws_disconnect ' + S(5) + ' 5000 1');
  check('the host read counts as the fleet read does', fold(read, WINDOW)[3], 'q1 before the step count: ceiling lines 0 on 0 devices, cut by a clock jump 0 on 0 devices (-), ran their minute 0, unpaired 0');
  check('and holds the sweep', fold(read, WINDOW)[5], 'q2 before took_ms: slow sweeps 1 on 1 devices, held 1, free 0, unpaired 0, not read 0; held to the next dial p50 6006 ms max 6006 ms over 1; free to the next dial none read');

  const net = rowOfLogLine('2026-11-20T10:02:00.000000Z  WARN control{org=primary}: a connection ended without its exit arm; closing the tunnel peers it left webrtc=2 quic=1', who);
  check('the host read knows the line of the net and its two counts', net.kind + ' ' + net.f.webrtc + ' ' + net.f.quic, 'stranded 2 1');
  check('and gives the third answer', fold([net], WINDOW).filter((l) => l.startsWith('q3 ')).join(), 'q3 with the net: connections that ended without their exit arm 1 on 1 devices (linux=1), tunnel peers they left: webrtc 2, quic 1');

  // The seed of a rehearsal.
  const seed = fixtureBatches(T0).map((l) => JSON.parse(l));
  const rare = (b) => b.lines.some((l) => RARE.includes(kindOf(l.msg)));
  check('the seed batches', String(seed.length) + ' of them ' + seed.filter((b) => !rare(b)).length + ' with no close line', '27 of them 3 with no close line');
  check('the seed lines', String(seed.reduce((sum, b) => sum + b.lines.length, 0)), String(LINES.length));
  check('no invented line is laid past the lead the fixtures are stamped with', String(Math.max(...LINES.map((l) => l[2])) < FIXTURE_LEAD_MS), 'true');
  check('a seed number is an int64', JSON.stringify(seed[0].lines[1].fields.budget_ms), '{"$numberLong":"5000"}');

  console.log(bad ? bad + ' of ' + n + ' checks FAILED' : n + ' checks passed');
  return bad ? 1 : 0;
}

// The host read: FILE... are a host's rolling logs. `--version` and `--class` name
// what the lines are counted under, since a log file says neither.
function fromLogs(args) {
  const who = { k: 'host', v: '-', c: 'unknown' };
  const files = [];
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--version') who.v = args[++i];
    else if (args[i] === '--class') who.c = args[++i];
    else files.push(args[i]);
  }
  if (!files.length) throw new Error('--from-logs needs a log file');
  const fs = require('fs');
  const rows = [];
  files.forEach((file) => {
    fs.readFileSync(file, 'utf8').split('\n').forEach((line) => {
      const row = rowOfLogLine(line, who);
      if (row) rows.push(row);
    });
  });
  const times = rows.map((r) => r.t);
  const window = rows.length ? { since: Math.min(...times), until: Math.max(...times) } : { since: 0, until: 0 };
  fold(rows, window).forEach((line) => console.log(line));
}

// What a rehearsal on the fixtures must print after its first line: device `d` has
// no row there, so its class reads `unknown`.
function wantLines() {
  const rows = fixtureRows(LINES).rows.map((r) => (r.a === DEVICES.d.id ? { ...r, c: 'unknown' } : r));
  return fold(rows, { since: 0, until: 0 }).slice(1);
}

function nodeMain(args) {
  if (args[0] === '--self-test') return process.exit(selfTest());
  if (args[0] === '--from-logs') return fromLogs(args.slice(1));
  if (args[0] === '--fixtures') return fixtureBatches(Math.floor(Date.now() / 1000) * 1000 - FIXTURE_LEAD_MS).forEach((l) => console.log(l));
  if (args[0] === '--fixtures-agents') {
    return ['a', 'b', 'c'].forEach((d) => console.log(JSON.stringify({ _id: { $oid: DEVICES[d].id }, os: DEVICES[d].c, ephemeral: false })));
  }
  if (args[0] === '--want') return wantLines().forEach((l) => console.log(l));
  console.error('usage: peer-close-census.cjs --self-test | --fixtures | --fixtures-agents | --want\n       peer-close-census.cjs --from-logs [--version V] [--class windows|linux|macos] FILE...   (a host)\n       scripts/prod-mongo-read.sh --mars --yes scripts/peer-close-census.cjs                  (the fleet)');
  return process.exit(2);
}

if (typeof Mongo === 'function' && typeof print === 'function') {
  mongoMain();
} else {
  nodeMain(process.argv.slice(2));
}
