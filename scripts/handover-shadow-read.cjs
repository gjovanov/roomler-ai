// FR-22 Parts 5a and 5b: the fleet's hand-over records, from `agent_logs`, read against the bar.
//
// At a MAJOR network change a daemon also dials a replacement control socket, times
// it against the old one's answer, and closes it unused. Each such race leaves one
// line (`RECORD_MSG` in agents/roomlerd/src/handover.rs). docs/real-time.md, "The
// control socket at a network change", has the fields and what a record cannot see.
//
// The bar (docs/fr/FR-22-time-to-first-frame.md, P5a), over 7 days of fleet records:
//   1. of the races where the rule would have handed over, at most 1 in 20 had an old
//      socket that answered later (`wrong`);
//   2. no control loop would have handed over more than 3 times in any 10 minutes.
//
// Part 5b: at `act` a race keeps its replacement and hands over to it where the old
// socket is still silent at the rule's moment. The record is the same line, with three
// fields more: `acted` (the replacement took over), `why` (only where the rule decided
// for a hand-over at `act` and none was done: `held`, `no_window`, `answered`, `token`,
// `ended` or `untaken`) and `bye_ms` (after a hand-over that was done, when the
// server's goodbye to the replaced connection reached the old socket: the hand-over's
// own echo, recorded and never counted as wrong). `wrong` keeps its one meaning at both
// levels, so bar 1 counts a hand-over that was done beside one that would have been.
// Three wrong hand-overs of one loop inside 600 s hold its hand-overs for an hour, and
// the hold writes a WARN line of its own (`HOLD_MSG`). A hold is no race: the read
// counts every one and names the oldest `MAX_HOLDS_SAID`. For a host at `act`, the
// acceptance read is `holds 0` over a working week, together with bar 1.
//
//   scripts/prod-mongo-read.sh --mars --yes scripts/handover-shadow-read.cjs | grep -o 'OUT .*'
//   node scripts/handover-shadow-read.cjs --self-test
//   node scripts/handover-shadow-read.cjs --fixtures          # the self-test's races and its hold as `agent_logs` batches: a rehearsal's seed
//   node scripts/handover-shadow-read.cjs --fixtures-agents   # and their devices' rows
//
// Settings, each through the runner's `--env NAME=VALUE`:
//   HANDOVER_SINCE, HANDOVER_UNTIL   the window, by the batches' store time (ISO 8601). Default: the last 7 days.
//   HANDOVER_TENANT, HANDOVER_AGENTS one org (hex), and devices of it (hex, comma-separated)
//   HANDOVER_URI, HANDOVER_DB        another server and database: a rehearsal's
//   HANDOVER_EXPLAIN                 `1` prints the plan of one day's query and reads nothing; `stats` also runs
//                                    that one day and prints what it examined, on a rehearsal's server only
//
// Its client runs OUTSIDE the Mongo container, through scripts/prod-mongo-read.sh, so
// its memory never counts against the database's own limit
// (docs/production-mongo-reads.md). The server still runs the query inside that limit,
// so it is bounded by construction, the way scripts/fr65-stall-census.cjs is:
//   - a window of at most 8 days, read one day a query, each with `maxTimeMS` and
//     `allowDiskUse: false`;
//   - a `$match` and a `$sort` on `created_at` over a pinned index (`hintFor`), then
//     streaming stages only, so the server holds no result set and sorts nothing;
//   - only the matching lines leave the server, a race's or a hold's, and only the
//     record's fields of them, with one mark that says which of the two a line is;
//   - a day's read ends one race past `MAX_RACES_A_DAY`, and the read then STOPS and
//     says so: a daemon writing records without end is a finding of its own, and a
//     day read short would be a verdict over part of it.
// ⚠️ Never a `$text` phrase: its index scan is an OR over the phrase's words, and
// "control" alone pulls most of the collection through the cache (§5 of that doc).
//
// A verdict is one of four. HOLDS and FAILS are the bar's own arithmetic. THIN says
// the window holds fewer than 20 hand-overs with none wrong: too few to judge a
// 1-in-20 bar either way. No hand-over at all reads NO VERDICT.
//
// What the read cannot see, and counts: a hand-over's old socket is watched until
// today's rule ends its connection, at about 20 s. A look later than 5 s leaves less
// than the bar's 15 s to see an answer in. `cut-short` counts those hand-overs, and a
// wrong one among them may read as right. A hand-over that was done is never one of
// them: its old socket is read the whole 15 s past the rule's moment, and its
// connection's end is the hand-over's own, so `saved_ms` leaves it out as well.
//
// A control loop is a device's row and the org's label on the record. A daemon
// uploads its whole log on one row, its first enrollment's, so the row names the
// device and the label names the loop. Never the host name's hash: two devices that
// share a host name (clones, or an image's default) would read as one loop.
//
// The agent's test `the_reader_reads_the_record_the_daemon_writes` pins this file's
// two phrases, its field names and its three rule constants to the daemon's own.
//
// ⚠️ The runner hands mongosh this file whole. Fed on stdin instead, mongosh reads it
// as a REPL, so a line that parses alone runs alone.
const DAY = 86400000;
const MAX_WINDOW_DAYS = 8;
const PHRASE = 'control socket hand-over, shadow';
const HOLD_PHRASE = 'control socket hand-over, held';
const FIELDS = ['org', 'does', 'keeps', 'dial', 'dial_ms', 'err', 'http', 'io', 'old', 'answer_ms', 'pong_ms', 'exit', 'end_ms', 'handover', 'at_ms', 'wrong', 'acted', 'why', 'bye_ms'];
const WRONG_WITHIN_MS = 15000;
const WATCH_MS = 30000;
const SETTLES_WITHIN_MS = 35000;
const BAR_WRONG_ONE_IN = 20;
const BAR_PER_LOOP = 3;
const BAR_WINDOW_MS = 600000;
// The most races one day's read takes. A loop starts one a minute at the most, so
// this is some seventy loops racing through a whole day without a pause.
const MAX_RACES_A_DAY = 100000;
const AGENT_ROWS_A_READ = 500;
// The most holds the read names. It counts every one.
const MAX_HOLDS_SAID = 10;
// What a race's device is counted under: its row, and the host name's hash only for
// a batch that names no row.
function keyOf(agent, host) {
  return agent !== '-' ? agent : host || '-';
}
// A stored int64 reaches mongosh as a Long, which no arithmetic reads.
function num(x) {
  if (x === null || x === undefined) return null;
  if (typeof x === 'object' && typeof x.toNumber === 'function') return x.toNumber();
  return Number(x);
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

// The most hand-overs under one key inside one window, and where. A record's time
// is its line's, written when the race settled: within SETTLES_WITHIN_MS of its
// probe (the watch, and one pong's grace). So the window is read that much wider
// than the bar's, and the count can only overstate.
function busiest(byDevice) {
  let worst = { n: 0, device: '-', from: null };
  Object.keys(byDevice).sort().forEach((device) => {
    const at = byDevice[device].slice().sort((a, b) => a - b);
    let lo = 0;
    for (let hi = 0; hi < at.length; hi++) {
      while (at[hi] - at[lo] >= BAR_WINDOW_MS + SETTLES_WITHIN_MS) lo++;
      if (hi - lo + 1 > worst.n) worst = { n: hi - lo + 1, device, from: at[lo] };
    }
  });
  return worst;
}

function verdictWrong(handovers, wrong) {
  if (!handovers) return 'NO VERDICT (no hand-over)';
  if (wrong * BAR_WRONG_ONE_IN > handovers) return 'FAILS';
  return handovers < BAR_WRONG_ONE_IN ? 'THIN (fewer than ' + BAR_WRONG_ONE_IN + ' hand-overs)' : 'HOLDS';
}

// What the races say, as the lines this read prints. A row is one record: `t` its
// line's time, `a` its device's id, `k` what a device is counted by, `v` the daemon's
// version, `c` the device's class, `f` the record's fields, and `held` for a hold's
// line, which is no race. `window` is the read's own, for its first line.
function fold(rows, window) {
  const out = [];
  const dial = {};
  const failed = {};
  const http = {};
  const old = {};
  const does = {};
  const keeps = {};
  const why = {};
  const devices = {};
  const byVersion = {};
  const byClass = {};
  const byLoop = {};
  const byDevice = {};
  const dialMs = [];
  const saved = [];
  let handovers = 0;
  let wrong = 0;
  let cutShort = 0;
  let acted = 0;
  let actedWrong = 0;
  let bye = 0;
  // A hold is counted and named on lines of its own. No race tally holds it, so a
  // hold never moves a race's count, a device's, or a verdict.
  const holds = rows.filter((r) => r.held === true).sort((x, y) => x.t - y.t);
  const races = rows.filter((r) => r.held !== true).sort((x, y) => x.t - y.t);
  races.forEach((r) => {
    const f = r.f || {};
    const at = num(f.at_ms);
    const end = num(f.end_ms);
    const ver = byVersion[r.v] || (byVersion[r.v] = { races: 0, handovers: 0, wrong: 0 });
    const cls = byClass[r.c] || (byClass[r.c] = { races: 0, handovers: 0, wrong: 0, devices: {} });
    devices[r.k] = r.a;
    ver.races++;
    cls.races++;
    cls.devices[r.k] = true;
    tally(dial, f.dial || '?');
    tally(old, f.old || '?');
    tally(does, f.does || '?');
    if (f.dial === 'failed') tally(failed, f.err || '?');
    if (num(f.http) !== null) tally(http, String(num(f.http)));
    if (f.dial === 'ready' && num(f.dial_ms) !== null) dialMs.push(num(f.dial_ms));
    if (f.why !== undefined && f.why !== null) tally(why, f.why);
    // A hand-over that was done (P5b). The server's goodbye after it is counted apart
    // and never as wrong: it says the path still delivers to the device, not that the
    // old socket's way up works.
    if (f.acted === true) {
      acted++;
      if (f.wrong === true) actedWrong++;
      if (num(f.bye_ms) !== null) bye++;
    }
    if (f.handover === true) {
      const loop = r.k + ' ' + (f.org || '?');
      handovers++;
      ver.handovers++;
      cls.handovers++;
      tally(keeps, String(f.keeps));
      (byLoop[loop] || (byLoop[loop] = [])).push(r.t.getTime());
      (byDevice[r.k] || (byDevice[r.k] = [])).push(r.t.getTime());
      // After a hand-over that was done the old socket is read the bar's whole 15 s
      // past the rule's moment, and its `end_ms` is the hand-over's own, never today's
      // rule's: it is neither cut short nor a measure of what was saved.
      if (f.wrong === true) {
        wrong++;
        ver.wrong++;
        cls.wrong++;
      } else if (f.acted !== true && at !== null && Math.min(end === null ? WATCH_MS : end, WATCH_MS) - at < WRONG_WITHIN_MS) {
        cutShort++;
      }
      if (f.acted !== true && at !== null && end !== null && end >= at) saved.push(end - at);
    }
    const said1 = FIELDS.filter((n) => f[n] !== undefined && f[n] !== null).map((n) => n + '=' + (typeof f[n] === 'object' ? num(f[n]) : f[n]));
    out.push(['race', r.t.toISOString(), r.a, r.v, 'class=' + r.c].concat(said1).join(' '));
  });
  dialMs.sort((a, b) => a - b);
  saved.sort((a, b) => a - b);
  const loop = busiest(byLoop);
  const device = busiest(byDevice);
  const where = (w) => (w.n ? ' (device ' + devices[w.device.split(' ')[0]] + (w.device.includes(' ') ? ', org ' + w.device.split(' ').slice(1).join(' ') : '') + ', from ' + new Date(w.from).toISOString() + ')' : '');
  out.push('races ' + races.length + ' devices ' + Object.keys(devices).length + ' stored ' + new Date(window.since).toISOString() + ' to ' + new Date(window.until).toISOString());
  out.push('does ' + said(does));
  out.push('dial ' + said(dial) + (Object.keys(failed).length ? ' | failed by ' + said(failed) : '') + (Object.keys(http).length ? ' | http ' + said(http) : ''));
  out.push('dial_ms p50 ' + pick(dialMs, 0.5) + ' p90 ' + pick(dialMs, 0.9) + ' max ' + (dialMs.length ? dialMs[dialMs.length - 1] : '-') + ' over ' + dialMs.length + ' ready dials');
  out.push('old ' + said(old));
  out.push('hand-overs ' + handovers + ' wrong ' + wrong + ' cut-short ' + cutShort + ' keeps ' + said(keeps));
  out.push('acted ' + acted + ' wrong ' + actedWrong + ' bye ' + bye + (Object.keys(why).length ? ' | not acted by ' + said(why) : ''));
  out.push('holds ' + holds.length);
  holds.slice(0, MAX_HOLDS_SAID).forEach((r) => {
    out.push(['hold', r.t.toISOString(), r.a, r.v, 'class=' + r.c, 'org=' + ((r.f || {}).org || '?')].join(' '));
  });
  out.push('saved_ms p50 ' + pick(saved, 0.5) + ' p90 ' + pick(saved, 0.9) + ' over ' + saved.length + ' hand-overs whose old connection ended inside the race');
  out.push('bar-1 wrong ' + wrong + ' of ' + handovers + ' hand-overs, at most 1 in ' + BAR_WRONG_ONE_IN + ': ' + verdictWrong(handovers, wrong));
  out.push('bar-2 most hand-overs by one loop in ' + (BAR_WINDOW_MS + SETTLES_WITHIN_MS) / 1000 + ' s: ' + loop.n + where(loop) + ', at most ' + BAR_PER_LOOP + ': ' + (handovers ? (loop.n > BAR_PER_LOOP ? 'FAILS' : 'HOLDS') : 'NO VERDICT (no hand-over)'));
  out.push('by-device most hand-overs by one device, all its loops, in the same window: ' + device.n + where(device));
  Object.keys(byClass).sort().forEach((c) => {
    out.push('class ' + c + ' devices ' + Object.keys(byClass[c].devices).length + ' races ' + byClass[c].races + ' hand-overs ' + byClass[c].handovers + ' wrong ' + byClass[c].wrong + ': ' + verdictWrong(byClass[c].handovers, byClass[c].wrong));
  });
  Object.keys(byVersion).sort().forEach((v) => {
    out.push('version ' + v + ' races ' + byVersion[v].races + ' hand-overs ' + byVersion[v].handovers + ' wrong ' + byVersion[v].wrong);
  });
  return out;
}

// ------------------------------------------------------------------ mongosh
function agentsOf(env) {
  return (env.HANDOVER_AGENTS || '').split(',').filter(Boolean);
}

// One day of the window. `oid` makes an id of its hex. A daemon uploads its own log
// as `agent` batches (`LogSource::Agent`), and the record is the daemon's line.
function pipelineFor(t0, t1, env, oid) {
  const match = { source: 'agent', created_at: { $gte: new Date(t0), $lt: new Date(t1) } };
  if (env.HANDOVER_TENANT) match.tenant_id = oid(env.HANDOVER_TENANT);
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
    { $project: { _id: 0, a: '$agent_id', v: '$agent_version', h: '$host_id_hash', lines: { $filter: { input: '$lines', as: 'l', cond: { $regexMatch: { input: { $ifNull: ['$$l.msg', ''] }, regex: '^(' + PHRASE + '|' + HOLD_PHRASE + ')' } } } } } },
    { $unwind: '$lines' },
    { $project: { a: 1, v: 1, h: 1, t: '$lines.ts', f: fields, held: { $regexMatch: { input: { $ifNull: ['$lines.msg', ''] }, regex: '^' + HOLD_PHRASE } } } },
    { $limit: MAX_RACES_A_DAY + 1 },
  ];
}

// The index is pinned, never left to the planner, as scripts/rc-path-report.cjs pins
// its own. Each of the three hands the matched batches over in `created_at` order:
// every key before `created_at` is an equality of the match. So the `$sort` is the
// index's own order and never a blocking SORT stage. All three are the fleet module's
// (`agent_logs` in its index plan). A read of one device of one org has an index of
// its own; several devices would need a merge on it, so they take the org's.
function hintFor(env) {
  if (!env.HANDOVER_TENANT) return { created_at: 1 };
  return agentsOf(env).length === 1 ? { tenant_id: 1, agent_id: 1, created_at: -1 } : { tenant_id: 1, source: 1, created_at: -1 };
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
  const until = env.HANDOVER_UNTIL ? new Date(env.HANDOVER_UNTIL).getTime() : now;
  const since = env.HANDOVER_SINCE ? new Date(env.HANDOVER_SINCE).getTime() : until - 7 * DAY;
  if (isNaN(since) || isNaN(until) || since >= until) throw new Error('HANDOVER_SINCE must be before HANDOVER_UNTIL (ISO 8601)');
  if (until - since > MAX_WINDOW_DAYS * DAY) throw new Error('the window is over 8 days; agent_logs keeps 7');
  return { since, until };
}

function connectDb(dbName, env) {
  if (env.HANDOVER_URI) return new Mongo(env.HANDOVER_URI).getDB(dbName);
  const u = env.MONGO_INITDB_ROOT_USERNAME;
  const p = env.MONGO_INITDB_ROOT_PASSWORD;
  if (u && p) return new Mongo('mongodb://' + encodeURIComponent(u) + ':' + encodeURIComponent(p) + '@127.0.0.1:27017/?authSource=admin').getDB(dbName);
  throw new Error('no connection: pass HANDOVER_URI, or run through scripts/prod-mongo-read.sh (it sets the credentials)');
}

function mongoMain() {
  const env = typeof process !== 'undefined' && process.env ? process.env : {};
  const window = windowOf(env, Date.now());
  const database = connectDb(env.HANDOVER_DB || 'roomler2', env);
  const coll = database.getCollection('agent_logs');
  print('OUT est-batches ' + coll.estimatedDocumentCount());
  const options = { maxTimeMS: 240000, allowDiskUse: false, hint: hintFor(env) };
  const oid = (hex) => ObjectId(hex);

  if (env.HANDOVER_EXPLAIN) {
    // `1`: the plan is chosen and nothing is read. `stats` runs that one day as well,
    // so it is a rehearsal's: refused where no HANDOVER_URI names another server.
    const stats = env.HANDOVER_EXPLAIN === 'stats';
    if (stats && !env.HANDOVER_URI) throw new Error('HANDOVER_EXPLAIN=stats runs the query: on a rehearsal only (HANDOVER_URI)');
    const day = pipelineFor(window.since, Math.min(window.since + DAY, window.until), env, oid);
    planLines(coll.explain(stats ? 'executionStats' : 'queryPlanner').aggregate(day, options), stats).forEach((line) => print('OUT ' + line));
    return;
  }

  const rows = [];
  for (let t0 = window.since; t0 < window.until; t0 += DAY) {
    const started = Date.now();
    let n = 0;
    let held = 0;
    coll.aggregate(pipelineFor(t0, Math.min(t0 + DAY, window.until), env, oid), options).forEach((row) => {
      n++;
      if (row.held === true) held++;
      if (n > MAX_RACES_A_DAY) {
        print('OUT STOPPED day ' + new Date(t0).toISOString().slice(0, 16) + ' holds over ' + MAX_RACES_A_DAY + ' races: not read, and no verdict. Narrow it with HANDOVER_TENANT or HANDOVER_AGENTS and find what writes them');
        throw new Error('over ' + MAX_RACES_A_DAY + ' races in one day');
      }
      const a = row.a ? row.a.toHexString() : '-';
      rows.push({ t: new Date(row.t), a, k: keyOf(a, row.h), v: row.v || '-', c: 'unknown', f: row.f || {}, held: row.held === true });
    });
    print('OUT day ' + new Date(t0).toISOString().slice(0, 16) + ' ' + (n - held) + ' races' + (held ? ' and ' + held + ' holds' : '') + ' in ' + (Date.now() - started) + ' ms');
  }

  // What the devices behind those records are, as their rows say it.
  const ids = [...new Set(rows.map((r) => r.a).filter((a) => a !== '-'))];
  const classes = {};
  for (let i = 0; i < ids.length; i += AGENT_ROWS_A_READ) {
    const some = ids.slice(i, i + AGENT_ROWS_A_READ).map((id) => ObjectId(id));
    database.getCollection('agents').find({ _id: { $in: some } }, { os: 1, ephemeral: 1 }).limit(AGENT_ROWS_A_READ).maxTimeMS(60000).forEach((row) => {
      classes[row._id.toHexString()] = String(row.os || 'unknown').toLowerCase() + (row.ephemeral ? '+ephemeral' : '');
    });
  }
  rows.forEach((r) => {
    r.c = classes[r.a] || 'unknown';
  });
  fold(rows, window).forEach((line) => print('OUT ' + line));
}

// ----------------------------------------------------------------- fixtures
// Invented races. `L` hands a number over the way mongosh hands over an int64.
const L = (n) => ({ toNumber: () => n });
const T0 = Date.UTC(2026, 10, 20, 10, 0, 0);
const DEVICES = {
  a: { id: 'a'.repeat(24), host: 'host-a', v: '0.4.241', c: 'windows' },
  b: { id: 'b'.repeat(24), host: 'host-b', v: '0.4.241', c: 'linux' },
  c: { id: 'c'.repeat(24), host: '', v: '0.4.242', c: 'macos+ephemeral' },
  d: { id: 'd'.repeat(24), host: 'host-d', v: '0.4.241', c: 'unknown' },
  e: { id: 'e'.repeat(24), host: 'host-e', v: '0.4.242', c: 'windows' },
};
const ended = { old: 'ended', exit: 'netchange_probe' };
const RACES = [
  // An old socket that answered first keeps its place.
  ['a', 0, { org: 'primary', does: 'shadow', keeps: true, dial: 'ready', dial_ms: L(120), old: 'answered', answer_ms: L(180), pong_ms: L(180), handover: false, at_ms: L(2000) }],
  // Silence through the wait: a hand-over, and the old socket was watched 18 s.
  ['a', 120, { org: 'primary', does: 'shadow', keeps: true, dial: 'ready', dial_ms: 300, ...ended, end_ms: L(20003), handover: true, at_ms: L(2000), wrong: false }],
  // A slow dial moves the look to 6.4 s: under 15 s is left before today's rule ends the watch.
  ['b', 0, { org: 'primary', does: 'shadow', keeps: false, dial: 'ready', dial_ms: 3200, ...ended, end_ms: 20010, handover: true, at_ms: 6400, wrong: false }],
  ['b', 300, { org: 'acme', does: 'shadow', keeps: true, dial: 'failed', dial_ms: 90, err: 'http', http: L(502), old: 'answered', answer_ms: 400, handover: false }],
  ['c', 0, { org: 'primary', does: 'shadow', keeps: true, dial: 'timeout', ...ended, end_ms: 20001, handover: false }],
  // A hand-over the old socket answered after: wrong.
  ['c', 300, { org: 'primary', does: 'shadow', keeps: true, dial: 'ready', dial_ms: 150, old: 'answered', answer_ms: 5200, pong_ms: 5200, handover: true, at_ms: 2000, wrong: true }],
  // A dial too slow for the window leaves the decision to today's rule.
  ['d', 0, { org: 'primary', does: 'shadow', keeps: true, dial: 'ready', dial_ms: 6000, ...ended, end_ms: 20000, handover: false, at_ms: 12000 }],
  // One loop, four hand-overs inside ten minutes.
  ['a', 60, { org: 'acme', does: 'shadow', keeps: true, dial: 'ready', dial_ms: 200, ...ended, end_ms: 20000, handover: true, at_ms: 2000, wrong: false }],
  ['a', 210, { org: 'acme', does: 'shadow', keeps: true, dial: 'ready', dial_ms: 200, ...ended, end_ms: 20000, handover: true, at_ms: 2000, wrong: false }],
  ['a', 360, { org: 'acme', does: 'shadow', keeps: true, dial: 'ready', dial_ms: 200, ...ended, end_ms: 20000, handover: true, at_ms: 2000, wrong: false }],
  ['a', 600, { org: 'acme', does: 'shadow', keeps: true, dial: 'ready', dial_ms: 200, old: 'silent', handover: true, at_ms: 2000, wrong: false }],
];

// Invented races at `act` (P5b), on one device's two loops. After a hand-over that was
// done, `old`, `answer_ms` and `pong_ms` are what the old socket said after it, and its
// connection ended by the hand-over, at the rule's moment.
const handed = { exit: 'handover', end_ms: L(2000) };
const AT_ACT = [
  // Silent at the rule's moment: handed over. The server's goodbye reached the old socket after it, and the hand-over was right.
  ['e', 0, { org: 'primary', does: 'act', keeps: true, dial: 'ready', dial_ms: L(300), old: 'ended', ...handed, handover: true, at_ms: L(2000), wrong: false, acted: true, bye_ms: L(2400) }],
  // The probe's pong came 3 s after the hand-over: the old socket worked after all. Wrong, and the loop's third inside ten minutes (two before these records).
  ['e', 120, { org: 'primary', does: 'act', keeps: true, dial: 'ready', dial_ms: L(250), old: 'answered', answer_ms: L(5000), pong_ms: L(5000), ...handed, handover: true, at_ms: L(2000), wrong: true, acted: true }],
  // The loop is held: it races as at shadow, and its record says why it did not hand over.
  ['e', 300, { org: 'primary', does: 'act', keeps: true, dial: 'ready', dial_ms: L(400), ...ended, end_ms: L(20004), handover: true, at_ms: L(2000), wrong: false, acted: false, why: 'held' }],
  // A connection that keeps no session through its loss is never handed over.
  ['e', 420, { org: 'acme', does: 'act', keeps: false, dial: 'ready', dial_ms: L(350), ...ended, end_ms: L(20005), handover: true, at_ms: L(2000), wrong: false, acted: false, why: 'no_window' }],
];
// The hold that wrong hand-over wrote, right after its record. Its own line, never a race.
const HOLDS = [['e', 120, { org: 'primary', limit: 3, within_s: 600, hold_s: 3600 }]];

function fixtureRows(races, held) {
  return races.map(([d, secs, f]) => ({ t: new Date(T0 + secs * 1000), a: DEVICES[d].id, k: keyOf(DEVICES[d].id, DEVICES[d].host), v: DEVICES[d].v, c: DEVICES[d].c, f, held: held === true }));
}

// The invented lines as `agent_logs` batches, one a line, stamped from `base`: P5a's
// races as they always were, then the races at `act`, then the hold, a WARN as the
// daemon writes it.
function fixtureBatches(base) {
  const batchOf = ([d, secs, f], level, msg) => {
    const fields = {};
    Object.keys(f).forEach((n) => {
      fields[n] = typeof f[n] === 'object' || typeof f[n] === 'number' ? { $numberLong: String(num(f[n])) } : f[n];
    });
    const at = { $date: new Date(base + secs * 1000).toISOString() };
    const batch = { tenant_id: { $oid: 'f'.repeat(24) }, source: 'agent', agent_id: { $oid: DEVICES[d].id }, agent_version: DEVICES[d].v, line_count: 1, created_at: at, lines: [{ ts: at, level, target: 'roomlerd::handover', msg, fields }] };
    if (DEVICES[d].host) batch.host_id_hash = DEVICES[d].host;
    return JSON.stringify(batch);
  };
  const races = RACES.concat(AT_ACT).map((race) => batchOf(race, 'INFO', PHRASE + ': an invented race'));
  return races.concat(HOLDS.map((hold) => batchOf(hold, 'WARN', HOLD_PHRASE + ': an invented hold')));
}

// ---------------------------------------------------------------- self-test
function selfTest() {
  let bad = 0;
  let n = 0;
  const check = (name, got, want) => {
    n++;
    if (got === want) return;
    bad++;
    console.log('FAIL ' + name + '\n  got:  ' + got + '\n  want: ' + want);
  };
  const a = 'a'.repeat(24);
  const lineOf = (out, start) => out.find((l) => l.startsWith(start)) || '(no such line)';

  const WINDOW = { since: T0 - DAY, until: T0 + DAY };
  const out = fold(fixtureRows(RACES), WINDOW);
  check('a race, field by field', out[0], 'race 2026-11-20T10:00:00.000Z ' + a + ' 0.4.241 class=windows org=primary does=shadow keeps=true dial=ready dial_ms=120 old=answered answer_ms=180 pong_ms=180 handover=false at_ms=2000');
  check('a failed dial says its kind', out[7], 'race 2026-11-20T10:05:00.000Z ' + 'b'.repeat(24) + ' 0.4.241 class=linux org=acme does=shadow keeps=true dial=failed dial_ms=90 err=http http=502 old=answered answer_ms=400 handover=false');
  check('races', lineOf(out, 'races '), 'races 11 devices 4 stored 2026-11-19T10:00:00.000Z to 2026-11-21T10:00:00.000Z');
  check('does', lineOf(out, 'does '), 'does shadow=11');
  check('dial', lineOf(out, 'dial '), 'dial failed=1 ready=9 timeout=1 | failed by http=1 | http 502=1');
  check('dial_ms', lineOf(out, 'dial_ms '), 'dial_ms p50 200 p90 6000 max 6000 over 9 ready dials');
  check('old', lineOf(out, 'old '), 'old answered=3 ended=7 silent=1');
  check('hand-overs', lineOf(out, 'hand-overs '), 'hand-overs 7 wrong 1 cut-short 1 keeps false=1 true=6');
  check('saved', lineOf(out, 'saved_ms '), 'saved_ms p50 18000 p90 18003 over 5 hand-overs whose old connection ended inside the race');
  check('bar 1', lineOf(out, 'bar-1 '), 'bar-1 wrong 1 of 7 hand-overs, at most 1 in 20: FAILS');
  check('bar 2', lineOf(out, 'bar-2 '), 'bar-2 most hand-overs by one loop in 635 s: 4 (device ' + a + ', org acme, from 2026-11-20T10:01:00.000Z), at most 3: FAILS');
  check('by device', lineOf(out, 'by-device '), 'by-device most hand-overs by one device, all its loops, in the same window: 5 (device ' + a + ', from 2026-11-20T10:01:00.000Z)');
  check('class linux', lineOf(out, 'class linux'), 'class linux devices 1 races 2 hand-overs 1 wrong 0: THIN (fewer than 20 hand-overs)');
  check('class macos', lineOf(out, 'class macos'), 'class macos+ephemeral devices 1 races 2 hand-overs 1 wrong 1: FAILS');
  check('class unknown', lineOf(out, 'class unknown'), 'class unknown devices 1 races 1 hand-overs 0 wrong 0: NO VERDICT (no hand-over)');
  check('class windows', lineOf(out, 'class windows'), 'class windows devices 1 races 6 hand-overs 5 wrong 0: THIN (fewer than 20 hand-overs)');
  check('version', lineOf(out, 'version 0.4.241'), 'version 0.4.241 races 9 hand-overs 6 wrong 0');
  // P5a's records hold no hand-over that was done and no hold: both lines say so, right after the hand-overs.
  const after = out.indexOf(lineOf(out, 'hand-overs '));
  check('acted and holds follow the hand-overs', out.slice(after, after + 3).join(' | '), 'hand-overs 7 wrong 1 cut-short 1 keeps false=1 true=6 | acted 0 wrong 0 bye 0 | holds 0');
  check('no hold, none named', String(out.some((l) => l.startsWith('hold '))), 'false');

  // P5b: races at `act`, and the hold one of them wrote.
  const e = 'e'.repeat(24);
  const act = fold(fixtureRows(AT_ACT).concat(fixtureRows(HOLDS, true)), WINDOW);
  check('a hand-over that was done, field by field', act[0], 'race 2026-11-20T10:00:00.000Z ' + e + ' 0.4.242 class=windows org=primary does=act keeps=true dial=ready dial_ms=300 old=ended exit=handover end_ms=2000 handover=true at_ms=2000 wrong=false acted=true bye_ms=2400');
  check('a race that did not hand over says why', act[2], 'race 2026-11-20T10:05:00.000Z ' + e + ' 0.4.242 class=windows org=primary does=act keeps=true dial=ready dial_ms=400 old=ended exit=netchange_probe end_ms=20004 handover=true at_ms=2000 wrong=false acted=false why=held');
  check('a hold is no race', lineOf(act, 'races '), 'races 4 devices 1 stored 2026-11-19T10:00:00.000Z to 2026-11-21T10:00:00.000Z');
  check('acted, and why not', lineOf(act, 'acted '), 'acted 2 wrong 1 bye 1 | not acted by held=1 no_window=1');
  check('holds', lineOf(act, 'holds '), 'holds 1');
  check('a hold, named', lineOf(act, 'hold '), 'hold 2026-11-20T10:02:00.000Z ' + e + ' 0.4.242 class=windows org=primary');
  check('a hand-over that was done is never cut short', lineOf(act, 'hand-overs '), 'hand-overs 4 wrong 1 cut-short 0 keeps false=1 true=3');
  check('nor read as time saved', lineOf(act, 'saved_ms '), 'saved_ms p50 18005 p90 18005 over 2 hand-overs whose old connection ended inside the race');
  check('bar 1 counts the hand-overs done with the ones that would have been', lineOf(act, 'bar-1 '), 'bar-1 wrong 1 of 4 hand-overs, at most 1 in 20: FAILS');

  // A hold among P5a's races moves no count and no verdict: every line but the holds' reads as it did without it.
  const withHold = fold(fixtureRows(RACES).concat(fixtureRows(HOLDS, true)), WINDOW);
  const notHolds = (lines) => lines.filter((l) => !/^holds? /.test(l)).join('\n');
  check('a hold changes no race count', lineOf(withHold, 'races '), 'races 11 devices 4 stored 2026-11-19T10:00:00.000Z to 2026-11-21T10:00:00.000Z');
  check('nor any other line', notHolds(withHold), notHolds(out));
  check('and it is counted', lineOf(withHold, 'holds '), 'holds 1');
  // Every hold is counted, and the oldest MAX_HOLDS_SAID are named. Holds alone are no race.
  const twelve = fold(fixtureRows(Array.from({ length: 12 }, (_, i) => ['e', 600 - 10 * i, HOLDS[0][2]]), true), WINDOW);
  check('every hold is counted', lineOf(twelve, 'holds '), 'holds 12');
  check('the oldest ten are named, oldest first', twelve.filter((l) => l.startsWith('hold ')).map((l) => l.split(' ')[1].slice(11, 19)).join(','), '10:08:10,10:08:20,10:08:30,10:08:40,10:08:50,10:09:00,10:09:10,10:09:20,10:09:30,10:09:40');
  check('holds alone are no race', lineOf(twelve, 'races ').split(' stored')[0] + ' | ' + lineOf(twelve, 'bar-1 ').split(': ').pop(), 'races 0 devices 0 | NO VERDICT (no hand-over)');

  // Twenty loops, one hand-over each, one of them wrong: both bars hold. One more wrong fails the first.
  const one = (i, wrong) => ['a', i, { org: 'org-' + i, does: 'shadow', keeps: true, dial: 'ready', dial_ms: 100, ...ended, end_ms: 20000, handover: true, at_ms: 2000, wrong }];
  const twenty = Array.from({ length: 20 }, (_, i) => one(i, i === 0));
  const clean = fold(fixtureRows(twenty), WINDOW);
  check('1 in 20 holds', lineOf(clean, 'bar-1 '), 'bar-1 wrong 1 of 20 hand-overs, at most 1 in 20: HOLDS');
  check('one a loop holds', lineOf(clean, 'bar-2 '), 'bar-2 most hand-overs by one loop in 635 s: 1 (device ' + a + ', org org-0, from 2026-11-20T10:00:00.000Z), at most 3: HOLDS');
  check('2 in 21 fails', lineOf(fold(fixtureRows(twenty.concat([one(20, true)])), WINDOW), 'bar-1 '), 'bar-1 wrong 2 of 21 hand-overs, at most 1 in 20: FAILS');

  // The window is the bar's ten minutes and the 35 s a record settles within: a fourth hand-over 634 s after the first is inside it, one at 635 s is not.
  const four = (last) => fold(fixtureRows([0, 200, 400, last].map((s) => one(s, false)).map((r) => [r[0], r[1], { ...r[2], org: 'acme' }])), WINDOW);
  check('634 s is inside', lineOf(four(634), 'bar-2 ').split(': ').pop(), 'FAILS');
  check('635 s is outside', lineOf(four(635), 'bar-2 ').split(': ').pop(), 'HOLDS');

  // A loop is a device's row and an org's label. Two devices that share a host name are two loops: two hand-overs each hold, where their sum would fail.
  const twins = ['e', 'f'].flatMap((d) => [0, 200].map((s) => ({ t: new Date(T0 + s * 1000), a: d.repeat(24), k: keyOf(d.repeat(24), 'one-host-name'), v: '0.4.241', c: 'linux', f: one(0, false)[2] })));
  check('two devices with one host name are two loops', lineOf(fold(twins, WINDOW), 'bar-2 ').split(': ').pop(), 'HOLDS');
  check('a device is its row', keyOf(a, 'one-host-name'), a);
  check('a batch with no row is its host', keyOf('-', 'one-host-name') + ' ' + keyOf('-', ''), 'one-host-name -');

  const none = fold([], WINDOW);
  check('no race, no verdict 1', lineOf(none, 'bar-1 '), 'bar-1 wrong 0 of 0 hand-overs, at most 1 in 20: NO VERDICT (no hand-over)');
  check('no race, no verdict 2', lineOf(none, 'bar-2 '), 'bar-2 most hand-overs by one loop in 635 s: 0, at most 3: NO VERDICT (no hand-over)');
  // The query: one day on the store-time index, never the text index, and only the record's lines and fields.
  const hex = (h) => 'oid:' + h;
  const day = pipelineFor(T0, T0 + DAY, {}, hex);
  check('a day is the daemons batches of that day by store time', JSON.stringify(day[0]), JSON.stringify({ $match: { source: 'agent', created_at: { $gte: new Date(T0), $lt: new Date(T0 + DAY) } } }));
  check('and read in the index order', JSON.stringify(day[1]), '{"$sort":{"created_at":1}}');
  check('no text search', String(JSON.stringify(day).includes('$text')), 'false');
  check('a day ends one race past the cap, which the read refuses', JSON.stringify(day[day.length - 1]), '{"$limit":' + (MAX_RACES_A_DAY + 1) + '}');
  check('the filter is anchored on the two phrases', day[2].$project.lines.$filter.cond.$regexMatch.regex, '^(control socket hand-over, shadow|control socket hand-over, held)');
  const takes = (regex, msgs) => msgs.map((m) => String(new RegExp(regex).test(m))).join(' ');
  check('it takes a race and a hold, and no line that only holds the words', takes(day[2].$project.lines.$filter.cond.$regexMatch.regex, [PHRASE + ': x', HOLD_PHRASE + ': x', 'control socket hand-over: x', 'x ' + PHRASE]), 'true true false false');
  check('only the record fields leave', Object.keys(day[4].$project.f).join(','), FIELDS.join(','));
  const last = day.filter((stage) => stage.$project).pop().$project;
  check('each of them a field of the line', String(FIELDS.every((name) => last.f[name] === '$lines.fields.' + name)), 'true');
  check('the last project marks a hold', JSON.stringify(last.held), JSON.stringify({ $regexMatch: { input: { $ifNull: ['$lines.msg', ''] }, regex: '^' + HOLD_PHRASE } }));
  check('and the mark tells a hold from a race', takes(((last.held || {}).$regexMatch || {}).regex, [PHRASE + ': x', HOLD_PHRASE + ': x']), 'false true');
  check('and nothing else leaves but the device, its version, its host hash and the line time', Object.keys(last).join(','), 'a,v,h,t,f,held');
  const narrowed = pipelineFor(T0, T0 + DAY, { HANDOVER_TENANT: 't', HANDOVER_AGENTS: 'x,y' }, hex)[0].$match;
  check('an org and its devices narrow the match', JSON.stringify(narrowed.tenant_id) + ' ' + JSON.stringify(narrowed.agent_id), '"oid:t" {"$in":["oid:x","oid:y"]}');
  check('one device is an equality', JSON.stringify(pipelineFor(T0, T0 + DAY, { HANDOVER_TENANT: 't', HANDOVER_AGENTS: 'x' }, hex)[0].$match.agent_id), '"oid:x"');

  // The pinned index: one a shape of read, and each returns a day in store-time order.
  const reads = { fleet: {}, org: { HANDOVER_TENANT: 't' }, 'one device': { HANDOVER_TENANT: 't', HANDOVER_AGENTS: 'x' }, 'two devices': { HANDOVER_TENANT: 't', HANDOVER_AGENTS: 'x,y' }, 'devices of no org': { HANDOVER_AGENTS: 'x' } };
  const pinned = Object.keys(reads).map((name) => name + ' ' + Object.keys(hintFor(reads[name])).join('+'));
  check('each read has its index', pinned.join(', '), 'fleet created_at, org tenant_id+source+created_at, one device tenant_id+agent_id+created_at, two devices tenant_id+source+created_at, devices of no org created_at');
  // An index hands a day over in `created_at` order only when every key before it is an equality of the match.
  const sorted = Object.keys(reads).filter((name) => {
    const keys = Object.keys(hintFor(reads[name]));
    const match = pipelineFor(T0, T0 + DAY, reads[name], hex)[0].$match;
    return keys[keys.length - 1] === 'created_at' && keys.slice(0, -1).every((k) => typeof match[k] === 'string');
  });
  check('and no read sorts', sorted.join(', '), Object.keys(reads).join(', '));

  // An explain, as the server answers one: the plan's stages, and a sort that blocks.
  const scan = { stage: 'FETCH', filter: {}, inputStage: { stage: 'IXSCAN', indexName: 'created_at_1', direction: 'forward' } };
  const rejected = [{ stage: 'SORT', inputStage: { stage: 'COLLSCAN' } }];
  const cursor = (winningPlan, more) => ({ stages: [{ $cursor: { queryPlanner: { winningPlan, rejectedPlans: rejected }, executionStats: { nReturned: 9, totalKeysExamined: 12, totalDocsExamined: 12 } } }, { $project: {} }].concat(more || []) });
  check('a plan on the index', planLines(cursor(scan), false).join(' | '), 'plan FETCH <- IXSCAN(created_at_1, forward) | blocking-sort none');
  check('a sort in the plan blocks', planLines(cursor({ stage: 'SORT', inputStage: scan }), false)[1], 'blocking-sort YES');
  check('a sort left in the pipeline blocks', planLines(cursor(scan, [{ $sort: { sortKey: { created_at: 1 } } }]), false)[1], 'blocking-sort YES');
  check('a rehearsal says what ran', planLines(cursor(scan), true)[2], 'examined keys 12 docs 12 returned 9');
  // The other shape: the whole pipeline in the plan, its tree under `queryPlan` and the slot plan a string.
  const whole = { queryPlanner: { winningPlan: { queryPlan: scan, slotBasedPlan: { slots: '$$RESULT=s5', stages: '[2] nlj inner [] [s1]' } }, rejectedPlans: rejected } };
  check('a plan that holds the whole pipeline', planLines(whole, false).join(' | '), 'plan FETCH <- IXSCAN(created_at_1, forward) | blocking-sort none');
  check('an answer with no plan says so', planLines({ ok: 1 }, true).join(' | '), 'plan none read | blocking-sort none | examined none read');

  // The window: 7 days by default, 8 at the most, and since before until.
  const taken = (env) => {
    try {
      const w = windowOf(env, T0);
      return String((w.until - w.since) / DAY);
    } catch (e) {
      return 'refused';
    }
  };
  check('7 days by default', taken({}), '7');
  check('8 days is taken', taken({ HANDOVER_SINCE: '2026-11-02T00:00:00Z', HANDOVER_UNTIL: '2026-11-10T00:00:00Z' }), '8');
  check('over 8 days is refused', taken({ HANDOVER_SINCE: '2026-11-01T00:00:00Z', HANDOVER_UNTIL: '2026-11-10T00:00:00Z' }), 'refused');
  check('a window turned round is refused', taken({ HANDOVER_SINCE: '2026-11-10T00:00:00Z', HANDOVER_UNTIL: '2026-11-09T00:00:00Z' }), 'refused');

  const seed = fixtureBatches(T0).map((l) => JSON.parse(l));
  const raceSeed = seed.slice(0, RACES.length + AT_ACT.length);
  const holdSeed = seed.slice(RACES.length + AT_ACT.length);
  check('a seed batch a race, and one a hold', String(seed.length) + ' ' + String(holdSeed.length), String(RACES.length + AT_ACT.length + HOLDS.length) + ' ' + String(HOLDS.length));
  check('a seed line starts with the phrase', String(raceSeed.every((b) => b.lines[0].msg.startsWith(PHRASE))), 'true');
  check('a seed hold starts with its own, a WARN of the hand-over', String(holdSeed.length > 0 && holdSeed.every((b) => b.lines[0].msg.startsWith(HOLD_PHRASE) && b.lines[0].level === 'WARN' && b.lines[0].target === 'roomlerd::handover')), 'true');
  check('a seed number is an int64', JSON.stringify(seed[0].lines[0].fields.dial_ms), '{"$numberLong":"120"}');
  const heldSeed = raceSeed[RACES.length + 2];
  check('a seed race at act keeps its flag and its word', JSON.stringify(heldSeed ? [heldSeed.lines[0].fields.acted, heldSeed.lines[0].fields.why] : null), '[false,"held"]');
  check('a seed hold says its rule', JSON.stringify(holdSeed.length ? holdSeed[0].lines[0].fields : null), '{"org":"primary","limit":{"$numberLong":"3"},"within_s":{"$numberLong":"600"},"hold_s":{"$numberLong":"3600"}}');

  console.log(bad ? bad + ' of ' + n + ' checks FAILED' : n + ' checks passed');
  return bad ? 1 : 0;
}

function nodeMain(args) {
  if (args[0] === '--self-test') return process.exit(selfTest());
  if (args[0] === '--fixtures') return fixtureBatches(Math.floor(Date.now() / 1000) * 1000 - 3600e3).forEach((l) => console.log(l));
  if (args[0] === '--fixtures-agents') {
    return ['a', 'b', 'c', 'e'].forEach((d) => console.log(JSON.stringify({ _id: { $oid: DEVICES[d].id }, os: DEVICES[d].c.split('+')[0], ephemeral: DEVICES[d].c.includes('+ephemeral') })));
  }
  console.error('usage: handover-shadow-read.cjs --self-test | --fixtures | --fixtures-agents\n       scripts/prod-mongo-read.sh --mars --yes scripts/handover-shadow-read.cjs   (the read itself)');
  return process.exit(2);
}

if (typeof Mongo === 'function' && typeof print === 'function') {
  mongoMain();
} else {
  nodeMain(process.argv.slice(2));
}
