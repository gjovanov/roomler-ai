// FR-165 P0: what a network change starts on one device, from `agent_logs`, read against the line before it.
//
// Every published MAJOR network change makes each control loop of a daemon probe its control
// socket and, where the device's key and its server allow, start FR-22's race: a replacement
// socket dialled beside the old one and closed unused. netstate calls a change MAJOR when any
// address was lost, so a container's or a WSL switch's interface ending is one, with
// `control_path=false` (docs/fr/FR-165-off-path-changes.md, "P0: the read"). This read sets each
// race against the netstate line that started it, on one device over at most a day, so it shows
// whether the device's races follow Majors that moved nothing on its control path.
//
// It reads four kinds of line of a device's own uploads, each found by the start of its message:
//   nc     `netstate: network changed`: severity, control_path, server_route, absorbed and the
//          summary, which is stored under the field NAME `delta.summary` (so it is read with
//          `$getField`, never by a dotted path). From 0.4.247 the line also says `real_move`, and
//          its summary ends ` lost=<iface>[,<iface>][,+n]` (before a demotion's suffix): both are
//          read where they are present;
//   route  `netstate: the route to the server moved`: netstate's other line, a move of the route
//          to the server alone. It starts no probe, and it is counted apart;
//   probe  `MAJOR network change — probing the control WS now` (agents/roomlerd/src/signaling.rs),
//          whose field `change` is the summary of the Major that started it: the read joins a probe
//          to its netstate line by that summary;
//   race   FR-22's record of the race (`RECORD_MSG`, agents/roomlerd/src/handover.rs), and a hold's
//          line (`HOLD_MSG`), which is no race and is counted apart.
// P0's fourth kind, the pods' `agent WS closed before its hello: an unused hand-over probe`, is
// in the server pods' logs and not in this collection.
//
//   scripts/prod-mongo-read.sh --mars --yes --env NETCHANGE_MODE=plan --env NETCHANGE_TENANT=HEX --env NETCHANGE_AGENTS=HEX \
//     --env NETCHANGE_SINCE=ISO --env NETCHANGE_UNTIL=ISO scripts/netchange-read.cjs | grep -o 'OUT .*'
//   (the same with NETCHANGE_MODE=read: the read itself)
//   node scripts/netchange-read.cjs --self-test
//   node scripts/netchange-read.cjs --fixtures [--base ISO]   # invented lines of four devices as `agent_logs` batches: a rehearsal's seed
//   node scripts/netchange-read.cjs --window [--base ISO]     # the settings that read that seed
//   node scripts/netchange-read.cjs --want [--base ISO]       # the lines a read of that seed prints, the timed ones aside
//
// Settings, each through the runner's `--env NAME=VALUE`. Every one but the last two is required:
//   NETCHANGE_MODE                  `plan`: the plan of each device's query, and nothing read; `read`: the read;
//                                   `stats`: the plan and what one run examined, on a rehearsal's server only
//   NETCHANGE_SINCE, NETCHANGE_UNTIL the window, by the batches' store time (ISO 8601 with a zone). Both ends lie
//                                   in the past, and the window is 24 h at the most
//   NETCHANGE_TENANT                the org the devices upload on (hex)
//   NETCHANGE_AGENTS                the devices (hex, comma-separated, at most 4). One query a device
//   NETCHANGE_URI, NETCHANGE_DB     another server and database: a rehearsal's
//
// Its client runs OUTSIDE the Mongo container, through scripts/prod-mongo-read.sh, so its memory
// never counts against the database's own limit (docs/production-mongo-reads.md). The server
// still runs each query inside that limit, so each is bounded by construction:
//   - one device a query, matched on its org, its row and the window, over the device's own
//     index, pinned (`HINT`): every key before `created_at` is an equality of the match, so the
//     `$sort` is the index's order walked backward and never a blocking SORT stage;
//   - a window of at most 24 h, `maxTimeMS` and `allowDiskUse: false`;
//   - only the matching lines leave the server, and only the fields this read uses. A batch
//     with no matching line leaves as one row with no line, so the read can say in which hours
//     the device uploaded anything at all: an hour with no batch is no evidence of a quiet one;
//   - a device's query ends one row past `MAX_ROWS`, and the read then STOPS and says so: a
//     window read in part would be a count over part of it. Narrow the window and read again.
// ⚠️ Never a `$text` phrase: its index scan is an OR over the phrase's words, and "network"
// alone is in enough lines to pull much of the collection through the cache (§5 of that doc).
//
// Every printed line is scrubbed: a 24-hex id prints as `…` and its last 4, and an IPv4 or IPv6
// address as `<ip>`. A device is named by its id's last 4, an org's label on a race by its order
// on that device (`loop1`, `loop2`). An interface's name prints as the daemon wrote it.
//
// ⚠️ The runner hands mongosh this file whole. Fed on stdin instead, mongosh reads it as a REPL,
// so a line that parses alone runs alone.
const HOUR = 3600000;
const MAX_WINDOW_MS = 24 * HOUR;
const MAX_DEVICES = 4;
// The most rows one device's query takes: one for each batch with no matching line and one for
// each matching line. A daemon flushes its log every 5 s at the most, 17 280 batches a day.
const MAX_ROWS = 100000;
const QUERY_MS = 120000;
// The most netstate lines listed one by one, a device. Every one is counted.
const MAX_LISTED = 400;
const MAX_SHAPES = 25;
// The most interface names the `lost` line names. Every one is counted.
const MAX_NAMES = 12;
// FR-22's race settles within 35 s of its probe (the 30 s watch and one pong's 5 s grace,
// scripts/handover-shadow-read.cjs), and a probe follows the Major that started it at once.
// A race is paired with a probe this far before it at the most, and a probe with its Major.
const SETTLES_WITHIN_MS = 35000;
const PAIR_WITHIN_MS = SETTLES_WITHIN_MS + 5000;
const HINT = { tenant_id: 1, agent_id: 1, created_at: -1 };
const HINT_NAME = 'tenant_id_1_agent_id_1_created_at_-1';
const SUMMARY_FIELD = 'delta.summary';
const DEMOTED = '[major demoted: flap cooldown]';
// The kinds of line, by the start of their message. The probe's dash is matched as `\S+` so that
// no byte of the server's regex depends on how this file's text was encoded on its way.
const KINDS = [
  ['nc', '^netstate: network changed'],
  ['route', '^netstate: the route to the server moved'],
  ['probe', '^MAJOR network change \\S+ probing the control WS now'],
  ['race', '^control socket hand-over, shadow'],
  ['hold', '^control socket hand-over, held'],
];
const ANY_KIND = '^(?:' + KINDS.map((k) => k[1].slice(1)).join('|') + ')';
// The messages as the daemon writes them, for the fixtures and the self-test.
const NC_MSG = 'netstate: network changed';
const ROUTE_MSG = 'netstate: the route to the server moved';
const PROBE_MSG = 'MAJOR network change — probing the control WS now';
const RACE_MSG = 'control socket hand-over, shadow: what the race at this network change saw (FR-22 P5a)';
const HOLD_MSG = "control socket hand-over, held: old sockets answered after this loop's hand-overs, so it hands over no more for a while and today's rule decides (FR-22 P5b)";
// The fields that leave the server, by kind. `summary` is read from `delta.summary`.
const NC_FIELDS = ['severity', 'control_path', 'real_move', 'server_route', 'absorbed'];
const PROBE_FIELDS = ['change'];
const RACE_FIELDS = ['org', 'does', 'dial', 'old', 'exit', 'handover', 'acted', 'wrong'];

// A stored int64 reaches mongosh as a Long, which no arithmetic reads.
function num(x) {
  if (x === null || x === undefined) return null;
  if (typeof x === 'object' && typeof x.toNumber === 'function') return x.toNumber();
  const n = Number(x);
  return Number.isFinite(n) ? n : null;
}

function tally(into, key, by) {
  into[key] = (into[key] || 0) + (by === undefined ? 1 : by);
}

function said(counts) {
  const keys = Object.keys(counts).sort();
  return keys.length ? keys.map((k) => k + '=' + counts[k]).join(' ') : '-';
}

function pick(sorted, q) {
  return sorted.length ? sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * q))] : '-';
}

function flag(x) {
  return x === true ? 'true' : x === false ? 'false' : '-';
}

function iso(ms) {
  return new Date(ms).toISOString();
}

function secs(ms) {
  return (ms / 1000).toFixed(1) + ' s';
}

// ---------------------------------------------------------------- privacy

// A device's id as its last 4 hex. Two devices of one read that share them get `~2`, `~3`, ….
function labelsOf(ids) {
  const seen = {};
  return ids.map((id) => {
    const base = '…' + String(id).slice(-4).toLowerCase();
    seen[base] = (seen[base] || 0) + 1;
    return seen[base] === 1 ? base : base + '~' + seen[base];
  });
}

// Every printed line: no 24-hex id, no IPv4 or IPv6 address. A run of colon groups is an IPv6
// address when it holds a hex letter, a `::` or three colons or more: a clock time has two.
function scrub(s) {
  return String(s)
    .replace(/\b[0-9a-fA-F]{24}\b/g, (x) => '…' + x.slice(-4).toLowerCase())
    .replace(/\b\d{1,3}(\.\d{1,3}){3}(:\d+)?(\/\d+)?\b/g, '<ip>')
    .replace(/(?:[0-9a-fA-F]{0,4}:){2,7}[0-9a-fA-F]{0,4}(?:\/\d+)?/g, (x) => (/[a-fA-F]|::/.test(x) || x.split(':').length > 3 ? '<ip>' : x));
}

// ---------------------------------------------------------------- the lines

// What a netstate summary says (`diff`, crates/tunnel-core/src/overlay/netstate.rs):
// `default_moved=B v4_default=I[ uplink=I] addrs +A/-R ifaces=N (was M, addrs X→Y)`, then a capture's
// and a server route's notes, from 0.4.247 ` lost=…`, and a demotion's suffix last.
function parseSummary(s) {
  if (typeof s !== 'string') return null;
  const at = (re) => re.exec(s);
  const out = { default_moved: '-', v4_default: '-', added: null, removed: null, ifaces: null, was: null, before: null, after: null, server: false, capture: '-', lost: null, demoted: false };
  let m = at(/default_moved=(true|false)/);
  if (m) out.default_moved = m[1];
  m = at(/ v4_default=(\S+)/);
  if (m) out.v4_default = m[1];
  m = at(/ addrs \+(\d+)\/-(\d+) /);
  if (m) {
    out.added = Number(m[1]);
    out.removed = Number(m[2]);
  }
  m = at(/ ifaces=(\d+) \(was (\d+), addrs (\d+)\D+?(\d+)\)/);
  if (m) {
    out.ifaces = Number(m[1]);
    out.was = Number(m[2]);
    out.before = Number(m[3]);
    out.after = Number(m[4]);
  }
  out.server = / server=/.test(s);
  if (/ lan_capture=clear/.test(s)) out.capture = 'clear';
  else if (/ lan_capture=/.test(s)) out.capture = 'on';
  out.demoted = s.endsWith(' ' + DEMOTED);
  m = at(/ lost=(.+?)(?: \[major demoted: flap cooldown\])?$/);
  if (m) out.lost = m[1];
  return out;
}

// One netstate line (`nc` or `route`), as the fold reads it.
function netOf(r) {
  const f = r.f || {};
  const s = parseSummary(f.summary);
  return {
    sev: f.severity === undefined || f.severity === null ? '?' : String(f.severity),
    cp: flag(f.control_path),
    real: flag(f.real_move),
    sr: flag(f.server_route),
    absorbed: num(f.absorbed),
    s,
  };
}

function ifacesOf(s) {
  if (!s || s.ifaces === null) return '?';
  const d = s.ifaces - s.was;
  return d > 0 ? '+' + d : String(d);
}

function addrsOf(s) {
  return s && s.added !== null ? '+' + s.added + '/-' + s.removed : '?';
}

// A published Major: severity Major on the line. A demoted one says Minor and carries the suffix.
function isMajor(n) {
  return n.sev === 'Major';
}

// What a pair, a shape and a listed line say of a netstate line.
function netWords(n) {
  return n.sev + ' control_path=' + n.cp + ' real_move=' + n.real + ' demoted=' + (n.s && n.s.demoted ? 'yes' : 'no') + ' ifaces=' + ifacesOf(n.s) + ' addrs=' + addrsOf(n.s) + ' lost=' + ((n.s && n.s.lost) || '-');
}

// The lines of one device, folded. `rows` are what its query returned (`rowOf`), the read's order.
function foldDevice(label, rows, window) {
  const out = [];
  const batches = new Map();
  rows.forEach((r) => {
    if (!batches.has(r.b)) batches.set(r.b, { c: r.c, v: r.v });
  });
  const versions = {};
  batches.forEach((b) => tally(versions, b.v));
  // The kinds' lines in the device's own time order; the read's order breaks a tie.
  const lines = rows.filter((r) => r.k !== 'batch' && r.t).map((r, i) => Object.assign({ i }, r));
  lines.sort((x, y) => x.t - y.t || x.i - y.i);
  lines.forEach((r) => {
    if (r.k === 'nc' || r.k === 'route') r.n = netOf(r);
  });
  const kinds = {};
  KINDS.forEach((k) => (kinds[k[0]] = 0));
  lines.forEach((r) => tally(kinds, r.k));
  const loops = {};
  lines.forEach((r) => {
    if ((r.k === 'race' || r.k === 'hold') && !(String(r.f.org) in loops)) loops[String(r.f.org)] = 'loop' + (Object.keys(loops).length + 1);
  });

  // The hours: a device's lines by its own clock, its batches by their store time.
  const hours = {};
  for (let h = Math.floor(window.since / HOUR) * HOUR; h < window.until; h += HOUR) {
    hours[iso(h).slice(0, 13)] = { batches: 0, nc: 0, major_off: 0, major_on: 0, minor: 0, demoted: 0, route: 0, probe: 0, race: 0, hold: 0 };
  }
  batches.forEach((b) => {
    const h = hours[iso(b.c.getTime()).slice(0, 13)];
    if (h) h.batches++;
  });
  let outside = 0;
  lines.forEach((r) => {
    const h = hours[iso(r.t.getTime()).slice(0, 13)];
    if (!h) {
      outside++;
      return;
    }
    h[r.k]++;
    if (r.k !== 'nc') return;
    if (isMajor(r.n)) h[r.n.cp === 'false' ? 'major_off' : 'major_on']++;
    else {
      h.minor++;
      if (r.n.s && r.n.s.demoted) h.demoted++;
    }
  });

  // A probe's Major: the latest published Major at or before it, within PAIR_WITHIN_MS, whose
  // summary is the probe's `change`; with none, the latest published Major in that span.
  const majorBefore = (idx, at, change) => {
    let byTime = null;
    for (let j = idx; j >= 0; j--) {
      const x = lines[j];
      if (at - x.t > PAIR_WITHIN_MS) break;
      if (x.k !== 'nc' || x.t > at || !isMajor(x.n)) continue;
      if (change !== undefined && x.f.summary === change) return { line: x, by: 'summary' };
      if (!byTime) byTime = { line: x, by: 'time' };
    }
    return byTime || { line: null, by: 'none' };
  };
  const probes = [];
  const races = [];
  lines.forEach((r, idx) => {
    if (r.k === 'probe') {
      const m = majorBefore(idx, r.t, r.f.change === undefined || r.f.change === null ? undefined : String(r.f.change));
      probes.push({ r, idx, m });
    }
  });
  // A race takes the latest probe before it that no race took: a device in two orgs writes two
  // probes and two races at one change, one of each a loop, and the probe line names no loop.
  const taken = new Set();
  lines.forEach((r, idx) => {
    if (r.k !== 'race') return;
    let probe = null;
    for (let j = probes.length - 1; j >= 0; j--) {
      const p = probes[j];
      if (p.r.t > r.t || (p.r.t.getTime() === r.t.getTime() && p.idx > idx)) continue;
      if (r.t - p.r.t > PAIR_WITHIN_MS) break;
      if (taken.has(j)) continue;
      taken.add(j);
      probe = p;
      break;
    }
    const m = probe ? probe.m : majorBefore(idx, r.t, undefined);
    races.push({ r, probe, m });
  });
  const classOf = (m) => (!m.line ? 'none' : m.line.n.cp === 'false' ? 'off' : 'on');

  // The device, then AC1's line: what the races followed.
  out.push('device ' + label + ' batches ' + batches.size + ' versions ' + said(versions) + ' lines ' + KINDS.map((k) => k[0] + '=' + kinds[k[0]]).join(' ') + ' loops ' + Object.keys(loops).length + ' outside-the-hours ' + outside);
  const rc = { off: 0, on: 0, none: 0 };
  const rby = { summary: 0, time: 0, none: 0 };
  const rreal = { true: 0, false: 0, '-': 0 };
  races.forEach((x) => {
    rc[classOf(x.m)]++;
    rby[x.m.by]++;
    if (x.m.line) rreal[x.m.line.n.real]++;
  });
  out.push('races ' + label + ' ' + races.length + ': after a Major with control_path=false ' + rc.off + ', with control_path=true ' + rc.on + ', none found ' + rc.none + '; joined by summary ' + rby.summary + ', by time ' + rby.time + '; real_move true ' + rreal.true + ', false ' + rreal.false + ', unsaid ' + rreal['-']);
  const pc = { off: 0, on: 0, none: 0 };
  probes.forEach((p) => pc[classOf(p.m)]++);
  out.push('probes ' + label + ' ' + probes.length + ': after a Major with control_path=false ' + pc.off + ', with control_path=true ' + pc.on + ', none found ' + pc.none + '; with a race ' + taken.size + ', without ' + (probes.length - taken.size));
  out.push('holds ' + label + ' ' + kinds.hold);

  // The published Majors off the control path, and how far apart they came.
  const off = lines.filter((r) => r.k === 'nc' && isMajor(r.n) && r.n.cp === 'false');
  const gaps = [];
  for (let i = 1; i < off.length; i++) gaps.push(Math.round((off[i].t - off[i - 1].t) / 1000));
  gaps.sort((a, b) => a - b);
  out.push('gaps ' + label + ' published Majors off the control path ' + off.length + ', seconds between them p10 ' + pick(gaps, 0.1) + ' p50 ' + pick(gaps, 0.5) + ' p90 ' + pick(gaps, 0.9) + ' max ' + (gaps.length ? gaps[gaps.length - 1] : '-'));

  // The netstate lines by what they said, the commonest first.
  const nc = lines.filter((r) => r.k === 'nc');
  const shapes = {};
  nc.forEach((r) => tally(shapes, netWords(r.n) + ' server_route=' + r.n.sr + ' default_moved=' + (r.n.s ? r.n.s.default_moved : '-')));
  const keys = Object.keys(shapes).sort((a, b) => shapes[b] - shapes[a] || (a < b ? -1 : a > b ? 1 : 0));
  keys.slice(0, MAX_SHAPES).forEach((k) => out.push('shape ' + label + ' n=' + shapes[k] + ' ' + k));
  if (keys.length > MAX_SHAPES) out.push('shape ' + label + ' n=' + keys.slice(MAX_SHAPES).reduce((a, k) => a + shapes[k], 0) + ' in ' + (keys.length - MAX_SHAPES) + ' other shapes');
  const lost = {};
  let naming = 0;
  nc.forEach((r) => {
    if (!r.n.s || !r.n.s.lost) return;
    naming++;
    r.n.s.lost.split(',').forEach((name) => {
      const more = /^\+(\d+)$/.exec(name);
      if (more) tally(lost, '+more', Number(more[1]));
      else tally(lost, name);
    });
  });
  if (naming) {
    const names = Object.keys(lost).sort((a, b) => lost[b] - lost[a] || (a < b ? -1 : a > b ? 1 : 0));
    const rest = names.slice(MAX_NAMES);
    out.push('lost ' + label + ' ' + naming + ' of ' + nc.length + ' netstate lines name an interface: ' + names.slice(0, MAX_NAMES).map((n) => n + '=' + lost[n]).join(' ') + (rest.length ? ' and ' + rest.length + ' other names=' + rest.reduce((a, n) => a + lost[n], 0) : ''));
  }
  const absorbed = nc.map((r) => r.n.absorbed).filter((x) => x !== null).sort((a, b) => a - b);
  out.push('absorbed ' + label + ' over ' + absorbed.length + ' netstate lines p50 ' + pick(absorbed, 0.5) + ' p90 ' + pick(absorbed, 0.9) + ' max ' + (absorbed.length ? absorbed[absorbed.length - 1] : '-'));

  Object.keys(hours).forEach((h) => {
    const x = hours[h];
    out.push('hour ' + label + ' ' + h + ' batches=' + x.batches + ' nc=' + x.nc + ' major_off=' + x.major_off + ' major_on=' + x.major_on + ' minor=' + x.minor + ' demoted=' + x.demoted + ' route=' + x.route + ' probe=' + x.probe + ' race=' + x.race + ' hold=' + x.hold);
  });

  // Each race, the oldest first, against the netstate line that started it, to MAX_LISTED.
  races.slice(0, MAX_LISTED).forEach((x) => {
    const f = x.r.f;
    const race = [loops[String(f.org)] || 'loop?', f.does || '?', 'dial=' + (f.dial || '?'), 'old=' + (f.old || '?'), 'handover=' + flag(f.handover)];
    if (f.acted !== undefined && f.acted !== null) race.push('acted=' + flag(f.acted));
    const probe = x.probe ? 'probe ' + secs(x.r.t - x.probe.r.t) + ' before' : 'probe none';
    const major = x.m.line ? netWords(x.m.line.n) + ' ' + secs(x.r.t - x.m.line.t) + ' before, by ' + x.m.by : 'no Major within ' + PAIR_WITHIN_MS / 1000 + ' s';
    out.push('pair ' + label + ' ' + x.r.t.toISOString() + ' ' + race.join(' ') + ' | ' + probe + ' | ' + major);
  });
  if (races.length > MAX_LISTED) out.push('listed ' + label + ' the first ' + MAX_LISTED + ' of ' + races.length + ' races; every one is counted above');

  // The netstate lines one by one, both kinds, to MAX_LISTED.
  const net = lines.filter((r) => r.k === 'nc' || r.k === 'route');
  let prev = null;
  net.slice(0, MAX_LISTED).forEach((r) => {
    const s = r.n.s;
    const words = [r.k, label, r.t.toISOString(), netWords(r.n), 'server_route=' + r.n.sr, 'absorbed=' + (r.n.absorbed === null ? '-' : r.n.absorbed), 'default_moved=' + (s ? s.default_moved : '-'), 'v4_default=' + (s ? s.v4_default : '-')];
    if (s && s.server) words.push('server=yes');
    if (s && s.capture !== '-') words.push('lan_capture=' + s.capture);
    words.push('after=' + (prev ? Math.round((r.t - prev.t) / 1000) + 's' : '-'));
    out.push(words.join(' '));
    prev = r;
  });
  if (net.length > MAX_LISTED) out.push('listed ' + label + ' the first ' + MAX_LISTED + ' of ' + net.length + ' netstate lines; every one is counted above');
  return out;
}

// ------------------------------------------------------------------ mongosh

// One device's window. `oid` makes an id of its hex. A daemon uploads its own log as `agent`
// batches (`LogSource::Agent`). Every key of the pinned index before `created_at` is an equality
// here, so the `$sort` walks the index and sorts nothing.
function pipelineFor(t0, t1, tenant, agent, oid, maxRows) {
  const f = {};
  NC_FIELDS.concat(PROBE_FIELDS, RACE_FIELDS).forEach((n) => {
    f[n] = '$lines.fields.' + n;
  });
  // The summary's field name holds a dot: a path would read it as `delta` then `summary`.
  f.summary = { $getField: { field: SUMMARY_FIELD, input: '$lines.fields' } };
  const msg = { $ifNull: ['$lines.msg', ''] };
  return [
    { $match: { tenant_id: oid(tenant), agent_id: oid(agent), source: 'agent', created_at: { $gte: new Date(t0), $lt: new Date(t1) } } },
    { $sort: { created_at: 1 } },
    { $project: { _id: 0, b: '$_id', c: '$created_at', v: '$agent_version', lines: { $filter: { input: '$lines', as: 'l', cond: { $regexMatch: { input: { $ifNull: ['$$l.msg', ''] }, regex: ANY_KIND } } } } } },
    // A batch with no matching line stays, as one row with no line: the hours it was stored in.
    { $unwind: { path: '$lines', preserveNullAndEmptyArrays: true } },
    { $project: { b: 1, c: 1, v: 1, t: '$lines.ts', k: { $switch: { branches: KINDS.map((k) => ({ case: { $regexMatch: { input: msg, regex: k[1] } }, then: k[0] })), default: 'batch' } }, f } },
    { $limit: (maxRows || MAX_ROWS) + 1 },
  ];
}

// A row as the server returns it, as the fold reads it.
function rowOf(row) {
  const b = row.b && typeof row.b.toHexString === 'function' ? row.b.toHexString() : String(row.b);
  return { b, c: new Date(row.c), v: row.v || '-', t: row.t ? new Date(row.t) : null, k: row.k || 'batch', f: row.f || {} };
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

// What an explain says of one device's query. A sort blocks as a SORT stage of the plan, and as
// a `$sort` the server left in the pipeline instead of the plan. `plan-index` says it in one line:
// the index scanned, whether any SORT or collection scan is in the plan.
function planLines(label, plan, stats) {
  const stages = planStages(plan);
  const left = Array.isArray(plan.stages) && plan.stages.some((s) => s && Object.prototype.hasOwnProperty.call(s, '$sort'));
  const sort = left || stages.some((x) => /^SORT\b/.test(x));
  const scans = stages.filter((x) => /^IXSCAN\(/.test(x)).map((x) => x.slice(7).split(',')[0].replace(/\)$/, ''));
  const out = ['plan ' + label + ' ' + (stages.length ? stages.join(' <- ') : 'none read'), 'blocking-sort ' + (sort ? 'YES' : 'none')];
  out.push('plan-index ' + label + ' ' + (scans.length ? [...new Set(scans)].join('+') : 'none') + ' ixscan=' + (scans.length > 0) + ' sort-stage=' + sort + ' collscan=' + stages.some((x) => /^COLLSCAN\b/.test(x)));
  if (stats) {
    const ran = examinedOf(plan);
    out.push(ran ? 'examined ' + label + ' keys ' + ran.totalKeysExamined + ' docs ' + ran.totalDocsExamined + ' returned ' + ran.nReturned : 'examined ' + label + ' none read');
  }
  return out;
}

// The settings, checked before anything reaches a server.
function settingsOf(env, now) {
  const mode = env.NETCHANGE_MODE;
  if (mode !== 'plan' && mode !== 'read' && mode !== 'stats') throw new Error('NETCHANGE_MODE is plan, read or stats');
  const ISO = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(:\d{2}(\.\d{1,3})?)?(Z|[+-]\d{2}:\d{2})$/;
  if (!ISO.test(env.NETCHANGE_SINCE || '') || !ISO.test(env.NETCHANGE_UNTIL || '')) throw new Error('give both ends of the window, NETCHANGE_SINCE and NETCHANGE_UNTIL, in ISO 8601 with a zone');
  const since = Date.parse(env.NETCHANGE_SINCE);
  const until = Date.parse(env.NETCHANGE_UNTIL);
  if (isNaN(since) || isNaN(until) || since >= until) throw new Error('NETCHANGE_SINCE must be before NETCHANGE_UNTIL');
  if (until - since > MAX_WINDOW_MS) throw new Error('the window is over 24 h: one day a read');
  if (until > now) throw new Error('the window ends in the future: both of its ends lie in the past');
  const HEX = /^[0-9a-fA-F]{24}$/;
  const tenant = String(env.NETCHANGE_TENANT || '');
  if (!HEX.test(tenant)) throw new Error('NETCHANGE_TENANT is the org the devices upload on, 24 hex');
  const agents = String(env.NETCHANGE_AGENTS || '').split(',').filter(Boolean);
  if (!agents.length || agents.length > MAX_DEVICES || !agents.every((a) => HEX.test(a))) throw new Error('NETCHANGE_AGENTS is 1 to ' + MAX_DEVICES + ' device ids, 24 hex each, comma-separated');
  const lower = agents.map((a) => a.toLowerCase());
  if (new Set(lower).size !== lower.length) throw new Error('NETCHANGE_AGENTS names a device twice');
  if (mode === 'stats' && !env.NETCHANGE_URI) throw new Error('NETCHANGE_MODE=stats runs the query: on a rehearsal only (NETCHANGE_URI)');
  return { mode, since, until, tenant: tenant.toLowerCase(), agents: lower };
}

function connectDb(dbName, env, MongoOf) {
  if (env.NETCHANGE_URI) return new MongoOf(env.NETCHANGE_URI).getDB(dbName);
  const u = env.MONGO_INITDB_ROOT_USERNAME;
  const p = env.MONGO_INITDB_ROOT_PASSWORD;
  if (u && p) return new MongoOf('mongodb://' + encodeURIComponent(u) + ':' + encodeURIComponent(p) + '@127.0.0.1:27017/?authSource=admin').getDB(dbName);
  throw new Error('no connection: pass NETCHANGE_URI, or run through scripts/prod-mongo-read.sh (it sets the credentials)');
}

// The read. `api` is mongosh's own `Mongo`, `print` and `ObjectId`, or the self-test's stand-ins.
function mongoMain(env, now, api, maxRows) {
  const set = settingsOf(env, now);
  const cap = maxRows || MAX_ROWS;
  const say = (line) => api.print('OUT ' + scrub(line));
  const coll = connectDb(env.NETCHANGE_DB || 'roomler2', env, api.Mongo).getCollection('agent_logs');
  say('est-batches ' + coll.estimatedDocumentCount());
  const labels = labelsOf(set.agents);
  say('window ' + iso(set.since) + ' to ' + iso(set.until) + ' (' + ((set.until - set.since) / HOUR).toFixed(1) + ' h) devices ' + labels.join(',') + ' mode ' + set.mode);
  const options = { maxTimeMS: QUERY_MS, allowDiskUse: false, hint: HINT };
  const oid = (hex) => api.ObjectId(hex);
  // A call to the server sits in a plain loop, never in an array method's callback: the
  // shell awaits its calls in a loop, and the house readers run the same way.
  if (set.mode !== 'read') {
    for (let i = 0; i < set.agents.length; i++) {
      const plan = coll.explain(set.mode === 'stats' ? 'executionStats' : 'queryPlanner').aggregate(pipelineFor(set.since, set.until, set.tenant, set.agents[i], oid, cap), options);
      planLines(labels[i], plan, set.mode === 'stats').forEach(say);
    }
    if (set.mode === 'plan') say('plan-ran nothing: no line read');
    return;
  }
  const devices = [];
  for (let i = 0; i < set.agents.length; i++) {
    const started = Date.now();
    const rows = [];
    let n = 0;
    coll.aggregate(pipelineFor(set.since, set.until, set.tenant, set.agents[i], oid, cap), options).forEach((row) => {
      n++;
      if (n > cap) {
        say('STOPPED ' + labels[i] + ' its window holds over ' + cap + ' rows: nothing of it is folded. Narrow the window and read again');
        throw new Error('over ' + cap + ' rows for one device');
      }
      rows.push(rowOf(row));
    });
    say('query ' + labels[i] + ' ' + n + ' rows in ' + (Date.now() - started) + ' ms');
    devices.push({ label: labels[i], rows });
  }
  devices.forEach((d) => foldDevice(d.label, d.rows, set).forEach(say));
}

// ----------------------------------------------------------------- fixtures
// Invented lines of four devices of one org, as `agent_logs` batches in extended JSON: a
// Windows device whose WSL switch ends every 7 minutes, then a real move and a lookup-only move
// (0.4.246); a cluster node's veths (0.4.247, `real_move` and `lost=`, a demotion, a probe no race
// follows); a Docker host's bridge, then a real move and its demoted twin (0.4.247); and a WSL host
// in two orgs, whose first race's Major was stored before the window, with a hold and a line
// uploaded late (0.4.246).
const FX_TENANT = 'fedcba98765432100000f00d';
const FX = {
  w: { id: '0123456789abcdef0000a11c', v: '0.4.246', host: 'h-w' },
  k: { id: '0123456789abcdef0000b22d', v: '0.4.247', host: 'h-k' },
  d: { id: '0123456789abcdef0000c33e', v: '0.4.247', host: 'h-d' },
  s: { id: '0123456789abcdef0000d44f', v: '0.4.246', host: 'h-s' },
};
const FX_HOURS_BEFORE = 1;
const FX_HOURS_AFTER = 3;
const NUM = (n) => ({ $numberLong: String(n) });
const OFF7 = 'default_moved=false v4_default=12 addrs +0/-2 ifaces=6 (was 7, addrs 11→9)';
const BACK7 = 'default_moved=false v4_default=12 addrs +2/-0 ifaces=7 (was 6, addrs 9→11)';

// The invented lines: [device, seconds from the base, kind, fields, the line's store delay or a batch of its own].
function fixtureLines() {
  const L = [];
  const nc = (sev, cp, summary, more) => Object.assign({ severity: sev, control_path: cp, server_route: false, absorbed: NUM(1), sample_ms: NUM(3), 'delta.summary': summary }, more || {});
  const race = (org, more) => Object.assign({ org, does: 'shadow', keeps: true, dial: 'ready', dial_ms: NUM(120) }, more);
  const answered = { old: 'answered', answer_ms: NUM(180), pong_ms: NUM(180), handover: false, at_ms: NUM(2000) };
  // w: three ends of the WSL switch, 7 minutes apart, each a Major off the control path, its probe and a race the old socket answered.
  [300, 720, 1140].forEach((t) => {
    L.push(['w', t, 'nc', nc('Major', false, OFF7), 'group']);
    L.push(['w', t + 0.002, 'other', {}, 'group']);
    L.push(['w', t + 0.005, 'probe', { change: OFF7 }, 'group']);
    L.push(['w', t + 30.2, 'race', race('primary', answered)]);
    L.push(['w', t + 180, 'nc', nc('Minor', false, BACK7)]);
  });
  // w: a real move (Wi-Fi to Ethernet): the far lookup moved, and the old socket ended.
  const WIFI = 'default_moved=true v4_default=4 addrs +1/-1 ifaces=7 (was 7, addrs 11→11)';
  L.push(['w', 2400, 'nc', nc('Major', true, WIFI)]);
  L.push(['w', 2400.004, 'probe', { change: WIFI }]);
  L.push(['w', 2430.1, 'race', race('primary', { dial_ms: NUM(250), old: 'ended', exit: 'netchange_probe', end_ms: NUM(20003), handover: true, at_ms: NUM(2000), wrong: false })]);
  // w: a lookup-only move (a full-tunnel VPN connects): the default route moved, nothing was lost.
  const VPN = 'default_moved=true v4_default=31 addrs +1/-0 ifaces=8 (was 7, addrs 11→12)';
  L.push(['w', 4200, 'nc', nc('Major', true, VPN)]);
  L.push(['w', 4200.004, 'probe', { change: VPN }]);
  L.push(['w', 4230.3, 'race', race('primary', { old: 'silent', handover: true, at_ms: NUM(2000), wrong: false })]);
  // w: the route to the server alone, and a Minor whose server note holds an IPv6 address.
  L.push(['w', 4500, 'route', { severity: 'Minor', control_path: true, server_route: true, absorbed: NUM(0), sample_ms: NUM(2), 'delta.summary': 'default_moved=false v4_default=31 addrs +0/-0 ifaces=8 (was 8, addrs 12→12) server=203.0.113.7 via 31' }]);
  L.push(['w', 4800, 'nc', nc('Minor', true, 'default_moved=false v4_default=31 addrs +1/-0 ifaces=8 (was 8, addrs 12→13) server=2001:db8:0:1::7 via 31', { server_route: true })]);
  L.push(['w', 60, 'other', {}]);
  L.push(['w', 3700, 'other', {}]);
  // k: a cluster node at 0.4.247. A veth ends: a Major off the path, probed, and no race follows.
  const VETH = 'default_moved=false v4_default=eth0 addrs +0/-1 ifaces=40 (was 41, addrs 52→51) lost=veth3a9f1c2';
  L.push(['k', 600, 'nc', nc('Major', false, VETH, { real_move: false })]);
  L.push(['k', 600.004, 'probe', { change: VETH }]);
  L.push(['k', 640, 'nc', nc('Minor', false, 'default_moved=false v4_default=eth0 addrs +0/-1 ifaces=39 (was 40, addrs 51→50) lost=veth77b0e41 ' + DEMOTED, { real_move: false })]);
  L.push(['k', 660, 'nc', nc('Minor', false, 'default_moved=false v4_default=eth0 addrs +1/-0 ifaces=39 (was 39, addrs 50→51)', { real_move: false })]);
  const IPVS = 'default_moved=false v4_default=eth0 addrs +0/-4 ifaces=37 (was 39, addrs 51→47) lost=kube-ipvs0,veth0c1d2e3,+1';
  L.push(['k', 1800, 'nc', nc('Major', false, IPVS, { real_move: false })]);
  L.push(['k', 1800.004, 'probe', { change: IPVS }]);
  L.push(['k', 3000, 'other', {}]);
  // d: a Docker host at 0.4.247. A bridge ends, a race the old socket answered; then a real move and its demoted twin.
  const BR = 'default_moved=false v4_default=eth0 addrs +0/-2 ifaces=5 (was 6, addrs 7→5) lost=br-1f2e3d4c5b6a';
  L.push(['d', 1200, 'nc', nc('Major', false, BR, { real_move: false })]);
  L.push(['d', 1200.004, 'probe', { change: BR }]);
  L.push(['d', 1230.4, 'race', race('primary', answered)]);
  L.push(['d', 1260, 'nc', nc('Minor', false, 'default_moved=false v4_default=eth0 addrs +2/-0 ifaces=6 (was 5, addrs 5→7)', { real_move: false })]);
  const DHCP = 'default_moved=false v4_default=eth0 addrs +1/-1 ifaces=6 (was 6, addrs 7→7) lost=eth0';
  L.push(['d', 3000, 'nc', nc('Major', true, DHCP, { real_move: true })]);
  L.push(['d', 3000.004, 'probe', { change: DHCP }]);
  L.push(['d', 3030, 'race', race('primary', { old: 'ended', exit: 'netchange_probe', end_ms: NUM(20001), handover: true, at_ms: NUM(2000), wrong: false })]);
  L.push(['d', 3060, 'nc', nc('Minor', true, DHCP + ' ' + DEMOTED, { real_move: true })]);
  // s: a WSL host in two orgs. The first race's Major and probe were stored before the window.
  const before = -FX_HOURS_BEFORE * 3600;
  const EARLY = 'default_moved=false v4_default=9 addrs +0/-3 ifaces=4 (was 5, addrs 8→5)';
  L.push(['s', before - 26, 'nc', nc('Major', false, EARLY), 'early']);
  L.push(['s', before - 25.996, 'probe', { change: EARLY }, 'early']);
  L.push(['s', before + 4, 'race', race('primary', answered)]);
  const WSL = 'default_moved=false v4_default=9 addrs +0/-3 ifaces=4 (was 5, addrs 8→5)';
  L.push(['s', 1500, 'nc', nc('Major', false, WSL), 'group']);
  L.push(['s', 1500.004, 'probe', { change: WSL }, 'group']);
  L.push(['s', 1500.006, 'probe', { change: WSL }, 'group']);
  L.push(['s', 1530.1, 'race', race('primary', answered)]);
  L.push(['s', 1530.5, 'race', race('acme', { dial: 'failed', dial_ms: NUM(90), err: 'http', http: NUM(502), old: 'answered', answer_ms: NUM(400), handover: false })]);
  L.push(['s', 1560, 'hold', { org: 'primary', limit: NUM(3), within_s: NUM(600), hold_s: NUM(3600) }]);
  // s: a line written three hours before the window and uploaded inside it.
  L.push(['s', -3 * 3600 + 120, 'nc', nc('Minor', false, 'default_moved=false v4_default=9 addrs +3/-0 ifaces=5 (was 4, addrs 5→8)'), 'late']);
  L.push(['s', 2000, 'other', {}]);
  return L;
}

// The lines as batches stamped from `base` (ms): one batch a line, stored a second after it,
// except a `group` of consecutive lines (one batch, stored after its last), the `early` ones (a
// batch stored before the window) and a `late` one (stored 90 minutes after the base).
function fixtureBatches(base) {
  const msgOf = { nc: NC_MSG, route: ROUTE_MSG, probe: PROBE_MSG, race: RACE_MSG, hold: HOLD_MSG, other: 'logs upload task spawned (default ON; set ROOMLERD_LOGS_UPLOAD_DISABLED=1 to opt out)' };
  const targetOf = { nc: 'tunnel_core::overlay::netstate', route: 'tunnel_core::overlay::netstate', probe: 'roomlerd::signaling', race: 'roomlerd::handover', hold: 'roomlerd::handover', other: 'roomlerd::app' };
  const batches = [];
  let open = null;
  const close = () => {
    if (open) batches.push(open);
    open = null;
  };
  fixtureLines().forEach(([d, t, kind, fields, how]) => {
    const at = base + Math.round(t * 1000);
    const line = { ts: { $date: iso(at) }, level: kind === 'hold' ? 'WARN' : 'INFO', target: targetOf[kind], msg: msgOf[kind] };
    if (Object.keys(fields).length) line.fields = fields;
    const group = how === 'group' || how === 'early' ? how + d : null;
    if (!open || open.group !== group || open.d !== d || group === null) close();
    if (!open) {
      const stored = how === 'late' ? base + 90 * 60000 : at + 1000;
      const id = 'fe0000000000000000' + (batches.length + 1).toString(16).padStart(6, '0');
      open = { d, group, batch: { _id: { $oid: id }, tenant_id: { $oid: FX_TENANT }, source: 'agent', agent_id: { $oid: FX[d].id }, host_id_hash: FX[d].host, agent_version: FX[d].v, line_count: 0, created_at: { $date: iso(stored) }, lines: [] } };
    }
    open.batch.lines.push(line);
    open.batch.line_count = open.batch.lines.length;
    // A group is stored a second after its last line.
    if (group) open.batch.created_at = { $date: iso(at + 1000) };
    if (!group) close();
  });
  close();
  return batches.map((x) => x.batch);
}

// The settings that read that seed: its window around the base, and all four devices.
function fixtureEnv(base, mode) {
  return { NETCHANGE_MODE: mode, NETCHANGE_SINCE: iso(base - FX_HOURS_BEFORE * HOUR), NETCHANGE_UNTIL: iso(base + FX_HOURS_AFTER * HOUR), NETCHANGE_TENANT: FX_TENANT, NETCHANGE_AGENTS: ['w', 'k', 'd', 's'].map((d) => FX[d].id).join(',') };
}

// Extended JSON as mongosh hands a value over: an id, a date, an int64 (a Long), and the rest as it is.
function fromEjson(x) {
  if (Array.isArray(x)) return x.map(fromEjson);
  if (!x || typeof x !== 'object') return x;
  if (typeof x.$oid === 'string') {
    const hex = x.$oid;
    return { toHexString: () => hex };
  }
  if (typeof x.$date === 'string') return new Date(x.$date);
  if (typeof x.$numberLong === 'string') {
    const n = Number(x.$numberLong);
    return { toNumber: () => n };
  }
  const out = {};
  Object.keys(x).forEach((k) => (out[k] = fromEjson(x[k])));
  return out;
}

// The read's pipeline, evaluated here on batches: what the server hands the client, as far as
// these stages and operators go. Anything else throws, so a pipeline that grows a stage or an
// operator this does not know fails the self-test instead of passing it unread. A dotted path
// is a path here as on the server: `$lines.fields.delta.summary` reads `delta`, then `summary`.
function serverRows(pipeline, batches) {
  const fail = (what, x) => {
    throw new Error('serverRows: ' + what + ': ' + JSON.stringify(x));
  };
  const same = (a, b) => (a && typeof a.toHexString === 'function' && b && typeof b.toHexString === 'function' ? a.toHexString() === b.toHexString() : a === b);
  const path = (doc, p) => {
    let o = doc;
    for (const k of p.split('.')) {
      if (o === null || o === undefined) return undefined;
      if (Array.isArray(o)) fail('a path through an array', p);
      o = typeof o === 'object' && Object.prototype.hasOwnProperty.call(o, k) ? o[k] : undefined;
    }
    return o;
  };
  const ev = (x, vars) => {
    if (typeof x === 'string') {
      if (x.startsWith('$$')) {
        const [v, ...rest] = x.slice(2).split('.');
        if (!(v in vars)) fail('an unknown variable', x);
        return rest.length ? path(vars[v], rest.join('.')) : vars[v];
      }
      return x.startsWith('$') ? path(vars.ROOT, x.slice(1)) : x;
    }
    if (x === null || typeof x !== 'object' || x instanceof Date) return x;
    if (Array.isArray(x)) fail('an array where an expression was', x);
    const ops = Object.keys(x).filter((k) => k.startsWith('$'));
    if (!ops.length) {
      const o = {};
      Object.keys(x).forEach((k) => {
        const v = ev(x[k], vars);
        if (v !== undefined) o[k] = v;
      });
      return o;
    }
    if (ops.length !== 1 || Object.keys(x).length !== 1) fail('an operator beside another key', x);
    const a = x[ops[0]];
    switch (ops[0]) {
      case '$filter': {
        if (Object.keys(a).join(',') !== 'input,as,cond') fail('a $filter of another shape', a);
        const arr = ev(a.input, vars);
        if (arr === null || arr === undefined) return null;
        if (!Array.isArray(arr)) fail('a $filter over no array', a);
        return arr.filter((item) => ev(a.cond, Object.assign({}, vars, { [a.as]: item })) === true);
      }
      case '$regexMatch': {
        if (Object.keys(a).join(',') !== 'input,regex') fail('a $regexMatch of another shape', a);
        const s = ev(a.input, vars);
        if (s === null || s === undefined) return false;
        if (typeof s !== 'string') fail('a $regexMatch on no string', s);
        return new RegExp(a.regex).test(s);
      }
      case '$ifNull': {
        if (!Array.isArray(a) || a.length !== 2) fail('an $ifNull of another shape', a);
        const v = ev(a[0], vars);
        return v === null || v === undefined ? ev(a[1], vars) : v;
      }
      case '$getField': {
        if (Object.keys(a).join(',') !== 'field,input' || typeof a.field !== 'string' || a.field.startsWith('$')) fail('a $getField of another shape', a);
        const o = ev(a.input, vars);
        if (o === null || o === undefined) return null;
        return typeof o === 'object' && Object.prototype.hasOwnProperty.call(o, a.field) ? o[a.field] : undefined;
      }
      case '$switch': {
        if (Object.keys(a).join(',') !== 'branches,default') fail('a $switch of another shape', a);
        for (const b of a.branches) if (ev(b.case, vars) === true) return ev(b.then, vars);
        return ev(a.default, vars);
      }
      default:
        return fail('an operator it does not evaluate', ops[0]);
    }
  };
  let docs = batches.slice();
  pipeline.forEach((stage) => {
    const ops = Object.keys(stage);
    if (ops.length !== 1) fail('a stage of two operators', stage);
    const a = stage[ops[0]];
    if (ops[0] === '$match') {
      docs = docs.filter((d) =>
        Object.keys(a).every((k) => {
          const v = path(d, k);
          const w = a[k];
          if (w && typeof w === 'object' && !(w instanceof Date) && typeof w.toHexString !== 'function') {
            return Object.keys(w).every((op) => {
              if (op === '$gte') return v instanceof Date && v.getTime() >= w.$gte.getTime();
              if (op === '$lt') return v instanceof Date && v.getTime() < w.$lt.getTime();
              if (op === '$in') return w.$in.some((x) => same(v, x));
              return fail('a $match operator it does not evaluate', op);
            });
          }
          return same(v, w);
        }),
      );
    } else if (ops[0] === '$sort') {
      if (JSON.stringify(a) !== '{"created_at":1}') fail('another sort', a);
      docs = docs.map((d, i) => ({ d, i })).sort((x, y) => x.d.created_at - y.d.created_at || x.i - y.i).map((x) => x.d);
    } else if (ops[0] === '$project') {
      docs = docs.map((d) => {
        const o = {};
        Object.keys(a).forEach((k) => {
          if (a[k] === 0) {
            if (k !== '_id') fail('an exclusion beside inclusions', k);
            return;
          }
          const v = a[k] === 1 ? d[k] : ev(a[k], { ROOT: d });
          if (v !== undefined) o[k] = v;
        });
        return o;
      });
    } else if (ops[0] === '$unwind') {
      if (JSON.stringify(a) !== JSON.stringify({ path: '$lines', preserveNullAndEmptyArrays: true })) fail('another $unwind', a);
      const next = [];
      docs.forEach((d) => {
        if (Array.isArray(d.lines) && d.lines.length) d.lines.forEach((l) => next.push(Object.assign({}, d, { lines: l })));
        else {
          const kept = Object.assign({}, d);
          // An empty array leaves the field out; a null stays null.
          if (Array.isArray(kept.lines)) delete kept.lines;
          next.push(kept);
        }
      });
      docs = next;
    } else if (ops[0] === '$limit') {
      docs = docs.slice(0, a);
    } else fail('a stage it does not evaluate', ops[0]);
  });
  return docs;
}

// A stand-in for mongosh around those batches: its `Mongo`, `print` and `ObjectId`, and an
// explain that answers with the plan the pinned index gives.
function standIn(batches, printed) {
  const coll = {
    estimatedDocumentCount: () => batches.length,
    aggregate: (pipeline, options) => {
      if (JSON.stringify(options.hint) !== JSON.stringify(HINT)) throw new Error('the stand-in holds the pinned index only');
      return serverRows(pipeline, batches);
    },
    explain: (verbosity) => ({
      aggregate: (pipeline, options) => {
        const scan = { stage: 'FETCH', filter: { source: { $eq: 'agent' } }, inputStage: { stage: 'IXSCAN', indexName: Object.keys(options.hint).map((k) => k + '_' + options.hint[k]).join('_'), direction: 'backward' } };
        const cursor = { queryPlanner: { winningPlan: { stage: 'PROJECTION_DEFAULT', inputStage: scan }, rejectedPlans: [] } };
        if (verbosity === 'executionStats') cursor.executionStats = { nReturned: 3, totalKeysExamined: 3, totalDocsExamined: 3 };
        return { stages: [{ $cursor: cursor }].concat(pipeline.slice(2)) };
      },
    }),
  };
  function Mongo() {
    return { getDB: () => ({ getCollection: () => coll }) };
  }
  return { Mongo, print: (s) => printed.push(s), ObjectId: (hex) => ({ toHexString: () => hex }) };
}

// The lines a read of the seed prints, the timed ones (`query`) aside: the in-process read.
function wantLines(base, mode) {
  const printed = [];
  mongoMain(Object.assign(fixtureEnv(base, mode || 'read'), { NETCHANGE_URI: STAND_IN }), base + 4 * HOUR, standIn(fixtureBatches(base).map(fromEjson), printed));
  return printed.filter((l) => !/^OUT query /.test(l));
}
const STAND_IN = 'mongodb://stand-in.invalid';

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
  const lineOf = (out, start) => out.find((l) => l.startsWith(start)) || '(no such line)';
  const base = Date.UTC(2026, 11, 8, 10, 0, 0);
  const env = Object.assign(fixtureEnv(base, 'read'), { NETCHANGE_URI: STAND_IN });
  const seed = fixtureBatches(base).map(fromEjson);
  const printed = [];
  mongoMain(env, base + 4 * HOUR, standIn(seed, printed));
  const out = printed.map((l) => l.replace(/^OUT /, ''));

  // The window and the devices.
  check('the window', lineOf(out, 'window '), 'window 2026-12-08T09:00:00.000Z to 2026-12-08T13:00:00.000Z (4.0 h) devices …a11c,…b22d,…c33e,…d44f mode read');
  check('the size first', out[0], 'est-batches ' + seed.length);
  check('one query a device', out.filter((l) => l.startsWith('query ')).length, 4);
  // w: three off-path Majors and their races, a real move and a lookup-only move.
  check('w: the device', lineOf(out, 'device …a11c'), 'device …a11c batches 19 versions 0.4.246=19 lines nc=9 route=1 probe=5 race=5 hold=0 loops 1 outside-the-hours 0');
  check('w: AC1', lineOf(out, 'races …a11c'), 'races …a11c 5: after a Major with control_path=false 3, with control_path=true 2, none found 0; joined by summary 5, by time 0; real_move true 0, false 0, unsaid 5');
  check('w: probes', lineOf(out, 'probes …a11c'), 'probes …a11c 5: after a Major with control_path=false 3, with control_path=true 2, none found 0; with a race 5, without 0');
  check('w: gaps', lineOf(out, 'gaps …a11c'), 'gaps …a11c published Majors off the control path 3, seconds between them p10 420 p50 420 p90 420 max 420');
  check('w: the commonest shapes', out.filter((l) => l.startsWith('shape …a11c')).slice(0, 2).join(' | '), 'shape …a11c n=3 Major control_path=false real_move=- demoted=no ifaces=-1 addrs=+0/-2 lost=- server_route=false default_moved=false | shape …a11c n=3 Minor control_path=false real_move=- demoted=no ifaces=+1 addrs=+2/-0 lost=- server_route=false default_moved=false');
  check('w: no line names a lost interface before 0.4.247', String(out.some((l) => l.startsWith('lost …a11c'))), 'false');
  check('w: an off-path race', out.filter((l) => l.startsWith('pair …a11c'))[0], 'pair …a11c 2026-12-08T10:05:30.200Z loop1 shadow dial=ready old=answered handover=false | probe 30.2 s before | Major control_path=false real_move=- demoted=no ifaces=-1 addrs=+0/-2 lost=- 30.2 s before, by summary');
  check('w: the real move', out.filter((l) => l.startsWith('pair …a11c'))[3], 'pair …a11c 2026-12-08T10:40:30.100Z loop1 shadow dial=ready old=ended handover=true | probe 30.1 s before | Major control_path=true real_move=- demoted=no ifaces=0 addrs=+1/-1 lost=- 30.1 s before, by summary');
  check('w: the lookup-only move', out.filter((l) => l.startsWith('pair …a11c'))[4], 'pair …a11c 2026-12-08T11:10:30.300Z loop1 shadow dial=ready old=silent handover=true | probe 30.3 s before | Major control_path=true real_move=- demoted=no ifaces=+1 addrs=+1/-0 lost=- 30.3 s before, by summary');
  check('w: an hour', lineOf(out, 'hour …a11c 2026-12-08T10'), 'hour …a11c 2026-12-08T10 batches=13 nc=7 major_off=3 major_on=1 minor=3 demoted=0 route=0 probe=4 race=4 hold=0');
  check('w: the next hour', lineOf(out, 'hour …a11c 2026-12-08T11'), 'hour …a11c 2026-12-08T11 batches=6 nc=2 major_off=0 major_on=1 minor=1 demoted=0 route=1 probe=1 race=1 hold=0');
  check('w: an hour with no batch says so', lineOf(out, 'hour …a11c 2026-12-08T09'), 'hour …a11c 2026-12-08T09 batches=0 nc=0 major_off=0 major_on=0 minor=0 demoted=0 route=0 probe=0 race=0 hold=0');
  check('w: every hour of the window, and no other', out.filter((l) => l.startsWith('hour …a11c')).map((l) => l.split(' ')[2].slice(11)).join(','), '09,10,11,12');
  check('w: absorbed', lineOf(out, 'absorbed …a11c'), 'absorbed …a11c over 9 netstate lines p50 1 p90 1 max 1');
  check('w: the route line, listed with its server note', lineOf(out, 'route …a11c'), 'route …a11c 2026-12-08T11:15:00.000Z Minor control_path=true real_move=- demoted=no ifaces=0 addrs=+0/-0 lost=- server_route=true absorbed=0 default_moved=false v4_default=31 server=yes after=300s');
  // k: 0.4.247 lines, a demotion, and probes that no race follows.
  check('k: the device', lineOf(out, 'device …b22d'), 'device …b22d batches 7 versions 0.4.247=7 lines nc=4 route=0 probe=2 race=0 hold=0 loops 0 outside-the-hours 0');
  check('k: no race', lineOf(out, 'races …b22d'), 'races …b22d 0: after a Major with control_path=false 0, with control_path=true 0, none found 0; joined by summary 0, by time 0; real_move true 0, false 0, unsaid 0');
  check('k: probes no race follows', lineOf(out, 'probes …b22d'), 'probes …b22d 2: after a Major with control_path=false 2, with control_path=true 0, none found 0; with a race 0, without 2');
  check('k: the interfaces that lost an address', lineOf(out, 'lost …b22d'), 'lost …b22d 3 of 4 netstate lines name an interface: +more=1 kube-ipvs0=1 veth0c1d2e3=1 veth3a9f1c2=1 veth77b0e41=1');
  check('k: a demoted Major, lost= read before the suffix', lineOf(out, 'nc …b22d 2026-12-08T10:10:40'), 'nc …b22d 2026-12-08T10:10:40.000Z Minor control_path=false real_move=false demoted=yes ifaces=-1 addrs=+0/-1 lost=veth77b0e41 server_route=false absorbed=1 default_moved=false v4_default=eth0 after=40s');
  check('k: the demotion counted in its hour', lineOf(out, 'hour …b22d 2026-12-08T10'), 'hour …b22d 2026-12-08T10 batches=7 nc=4 major_off=2 major_on=0 minor=2 demoted=1 route=0 probe=2 race=0 hold=0');
  // d: a bridge's end and a race, then a real move at 0.4.247.
  check('d: AC1 with real_move', lineOf(out, 'races …c33e'), 'races …c33e 2: after a Major with control_path=false 1, with control_path=true 1, none found 0; joined by summary 2, by time 0; real_move true 1, false 1, unsaid 0');
  check('d: the bridge', out.filter((l) => l.startsWith('pair …c33e'))[0], 'pair …c33e 2026-12-08T10:20:30.400Z loop1 shadow dial=ready old=answered handover=false | probe 30.4 s before | Major control_path=false real_move=false demoted=no ifaces=-1 addrs=+0/-2 lost=br-1f2e3d4c5b6a 30.4 s before, by summary');
  check('d: a real move', out.filter((l) => l.startsWith('pair …c33e'))[1], 'pair …c33e 2026-12-08T10:50:30.000Z loop1 shadow dial=ready old=ended handover=true | probe 30.0 s before | Major control_path=true real_move=true demoted=no ifaces=0 addrs=+1/-1 lost=eth0 30.0 s before, by summary');
  check('d: lost by name', lineOf(out, 'lost …c33e'), 'lost …c33e 3 of 4 netstate lines name an interface: eth0=2 br-1f2e3d4c5b6a=1');
  // s: two loops, a race whose Major is before the window, a hold, and a late line.
  check('s: the device', lineOf(out, 'device …d44f'), 'device …d44f batches 7 versions 0.4.246=7 lines nc=2 route=0 probe=2 race=3 hold=1 loops 2 outside-the-hours 1');
  check('s: AC1', lineOf(out, 'races …d44f'), 'races …d44f 3: after a Major with control_path=false 2, with control_path=true 0, none found 1; joined by summary 2, by time 0; real_move true 0, false 0, unsaid 2');
  check('s: two loops, two probes, each taken by its own race', lineOf(out, 'probes …d44f'), 'probes …d44f 2: after a Major with control_path=false 2, with control_path=true 0, none found 0; with a race 2, without 0');
  check('s: a race whose Major is not in the window', out.filter((l) => l.startsWith('pair …d44f'))[0], 'pair …d44f 2026-12-08T09:00:04.000Z loop1 shadow dial=ready old=answered handover=false | probe none | no Major within 40 s');
  check('s: the second loop', out.filter((l) => l.startsWith('pair …d44f'))[2], 'pair …d44f 2026-12-08T10:25:30.500Z loop2 shadow dial=failed old=answered handover=false | probe 30.5 s before | Major control_path=false real_move=- demoted=no ifaces=-1 addrs=+0/-3 lost=- 30.5 s before, by summary');
  check('s: holds', lineOf(out, 'holds …d44f'), 'holds …d44f 1');
  check('s: the late line counts as outside the hours', lineOf(out, 'hour …d44f 2026-12-08T10'), 'hour …d44f 2026-12-08T10 batches=5 nc=1 major_off=1 major_on=0 minor=0 demoted=0 route=0 probe=2 race=2 hold=1');
  check('s: the race at the window start, in its hour', lineOf(out, 'hour …d44f 2026-12-08T09'), 'hour …d44f 2026-12-08T09 batches=1 nc=0 major_off=0 major_on=0 minor=0 demoted=0 route=0 probe=0 race=1 hold=0');
  check('s: its upload is a batch of its store hour', lineOf(out, 'hour …d44f 2026-12-08T11'), 'hour …d44f 2026-12-08T11 batches=1 nc=0 major_off=0 major_on=0 minor=0 demoted=0 route=0 probe=0 race=0 hold=0');

  // What leaves: no id, no address, no org's label, and no line a kit keeps as a record's.
  const all = printed.join('\n');
  check('no 24-hex id leaves', String(/[0-9a-fA-F]{24}/.test(all)), 'false');
  check('no IPv4 address leaves', String(/203\.0\.113\.7/.test(all)), 'false');
  check('no IPv6 address leaves', String(/2001:db8/.test(all)), 'false');
  check('no org label leaves', String(/primary|acme/.test(all)), 'false');
  check('no race or hold line, as a kit keeps those', String(/^OUT (race|hold) /m.test(all)), 'false');
  check('every line is short enough for a kit', String(printed.every((l) => l.length <= 250)), 'true');
  check('scrub: an IPv6 server note', scrub('server=2001:db8:0:1::7 via 31'), 'server=<ip> via 31');
  check('scrub: an IPv6 with no letter and no ::', scrub('x 2001:1234:5678:9:1:2:3:4 y'), 'x <ip> y');
  check('scrub: an IPv4 with a port and a prefix', scrub('203.0.113.7:443 10.0.0.0/8'), '<ip> <ip>');
  check('scrub: a clock time stays', scrub('2026-12-08T10:05:30.200Z 10:05'), '2026-12-08T10:05:30.200Z 10:05');
  check('scrub: an id', scrub('agent 0123456789abcdef0000A11C'), 'agent …a11c');
  check('labels: two devices with one last 4', labelsOf(['aaaaaaaaaaaaaaaaaaaa0001', 'bbbbbbbbbbbbbbbbbbbb0001']).join(','), '…0001,…0001~2');

  // The summary as each build writes it.
  const p = parseSummary('default_moved=false v4_default=eth0 addrs +0/-4 ifaces=37 (was 39, addrs 51→47) lost=kube-ipvs0,veth0c1d2e3,+1 ' + DEMOTED);
  check('summary: counts, lost and the demotion', [p.added, p.removed, p.ifaces, p.was, p.before, p.after, p.lost, p.demoted].join(' '), '0 4 37 39 51 47 kube-ipvs0,veth0c1d2e3,+1 true');
  check('summary: an interface with a space in its name', parseSummary('default_moved=false v4_default=9 addrs +0/-3 ifaces=4 (was 5, addrs 8→5) lost=vEthernet (WSL),veth1a2b').lost, 'vEthernet (WSL),veth1a2b');
  check('summary: 0.4.246 names nothing', String(parseSummary(OFF7).lost), 'null');
  check('summary: an uplink note and a capture', JSON.stringify(((s) => [s.v4_default, s.capture, s.added])(parseSummary('default_moved=true v4_default=31 uplink=4 addrs +1/-0 ifaces=8 (was 7, addrs 11→12) lan_capture=10.0.0.0/8 via Ethernet'))), '["31","on",1]');
  check('summary: none', String(parseSummary(undefined)), 'null');

  // The query: one device's window on its own index, never the text index, and only the lines and fields it reads.
  const hex = (h) => 'oid:' + h;
  const q = pipelineFor(base, base + HOUR, FX_TENANT, FX.w.id, hex);
  check('the match is one device of one org in the window', JSON.stringify(q[0]), JSON.stringify({ $match: { tenant_id: 'oid:' + FX_TENANT, agent_id: 'oid:' + FX.w.id, source: 'agent', created_at: { $gte: new Date(base), $lt: new Date(base + HOUR) } } }));
  check('read in the index order', JSON.stringify(q[1]), '{"$sort":{"created_at":1}}');
  check('every key of the index before created_at is an equality of the match', String(Object.keys(HINT).slice(0, -1).every((k) => typeof q[0].$match[k] === 'string') && Object.keys(HINT).pop() === 'created_at'), 'true');
  check('the pinned index is the one named', Object.keys(HINT).map((k) => k + '_' + HINT[k]).join('_'), HINT_NAME);
  check('no text search', String(JSON.stringify(q).includes('$text')), 'false');
  check('a device ends one row past the cap', JSON.stringify(q[q.length - 1]), '{"$limit":' + (MAX_ROWS + 1) + '}');
  const takes = (re, msgs) => msgs.map((m) => String(new RegExp(re).test(m))).join(' ');
  check('the filter takes each kind and nothing else', takes(ANY_KIND, [NC_MSG, ROUTE_MSG, PROBE_MSG, RACE_MSG, HOLD_MSG, 'x ' + NC_MSG, 'netstate: network monitor up (one OS registration, process-wide)', 'control WS unresponsive after a MAJOR network change — cycling now', 'MAJOR network change — probing']), 'true true true true true false false false false');
  check('each kind by its own pattern', KINDS.map((k) => takes(k[1], [NC_MSG, ROUTE_MSG, PROBE_MSG, RACE_MSG, HOLD_MSG])).join(' | '), ['true false false false false', 'false true false false false', 'false false true false false', 'false false false true false', 'false false false false true'].join(' | '));
  check('the summary by its whole name, not a path', JSON.stringify(q[4].$project.f.summary), JSON.stringify({ $getField: { field: 'delta.summary', input: '$lines.fields' } }));
  check('every other field a field of the line', String(Object.keys(q[4].$project.f).filter((k) => k !== 'summary').every((k) => q[4].$project.f[k] === '$lines.fields.' + k)), 'true');
  check('and nothing else leaves but the batch, its store time, its version and the line time and kind', Object.keys(q[4].$project).join(','), 'b,c,v,t,k,f');
  // The dotted path the summary must not be read by: on the server, as here, it reads nothing.
  const dotted = serverRows([{ $project: { s: '$lines.fields.delta.summary', g: { $getField: { field: 'delta.summary', input: '$lines.fields' } } } }], [{ lines: { fields: { 'delta.summary': 'x' } } }]);
  check('a dotted path reads no summary, $getField does', JSON.stringify(dotted), '[{"g":"x"}]');
  check('a stage the stand-in does not know fails', (() => {
    try {
      serverRows([{ $group: { _id: null } }], []);
      return 'no';
    } catch (e) {
      return 'yes';
    }
  })(), 'yes');

  // The plan: on the pinned index, a sort that blocks, a collection scan.
  const planned = [];
  mongoMain(Object.assign({}, env, { NETCHANGE_MODE: 'plan' }), base + 4 * HOUR, standIn(seed, planned));
  check('plan: the index, and nothing read', planned.filter((l) => /^OUT (plan|blocking)/.test(l)).slice(0, 3).join(' | '), 'OUT plan …a11c PROJECTION_DEFAULT <- FETCH <- IXSCAN(tenant_id_1_agent_id_1_created_at_-1, backward) | OUT blocking-sort none | OUT plan-index …a11c tenant_id_1_agent_id_1_created_at_-1 ixscan=true sort-stage=false collscan=false');
  check('plan: one a device, and the last line says nothing was read', planned.filter((l) => l.startsWith('OUT plan-index ')).length + ' ' + planned[planned.length - 1], '4 OUT plan-ran nothing: no line read');
  const scanOf = (inner, more) => ({ stages: [{ $cursor: { queryPlanner: { winningPlan: inner, rejectedPlans: [{ stage: 'COLLSCAN' }] } } }].concat(more || []) });
  const ix = { stage: 'FETCH', inputStage: { stage: 'IXSCAN', indexName: HINT_NAME, direction: 'backward' } };
  check('plan: a SORT stage blocks', planLines('…x', scanOf({ stage: 'SORT', inputStage: ix }), false).slice(1).join(' | '), 'blocking-sort YES | plan-index …x tenant_id_1_agent_id_1_created_at_-1 ixscan=true sort-stage=true collscan=false');
  check('plan: a $sort left in the pipeline blocks', planLines('…x', scanOf(ix, [{ $sort: { sortKey: { created_at: 1 } } }]), false)[1], 'blocking-sort YES');
  check('plan: a collection scan says so', planLines('…x', scanOf({ stage: 'COLLSCAN' }), false)[2], 'plan-index …x none ixscan=false sort-stage=false collscan=true');
  check('plan: a rejected plan is not read', planLines('…x', scanOf(ix), false).join(' | '), 'plan …x FETCH <- IXSCAN(tenant_id_1_agent_id_1_created_at_-1, backward) | blocking-sort none | plan-index …x tenant_id_1_agent_id_1_created_at_-1 ixscan=true sort-stage=false collscan=false');
  check('plan: the whole pipeline in the plan', planLines('…x', { queryPlanner: { winningPlan: { queryPlan: ix, slotBasedPlan: { stages: '[2] nlj' } } } }, false)[0], 'plan …x FETCH <- IXSCAN(tenant_id_1_agent_id_1_created_at_-1, backward)');
  check('plan: stats say what ran', planLines('…x', { stages: [{ $cursor: { executionStats: { nReturned: 9, totalKeysExamined: 12, totalDocsExamined: 12 } } }] }, true)[3], 'examined …x keys 12 docs 12 returned 9');

  // The cap: a device over it stops the read, and nothing of it is folded.
  const capped = [];
  let threw = 'no';
  try {
    mongoMain(env, base + 4 * HOUR, standIn(seed, capped), 5);
  } catch (e) {
    threw = 'yes';
  }
  check('a device over the cap stops the read', threw + ' | ' + capped.filter((l) => /^OUT (STOPPED|device|races) /.test(l)).join(' | '), 'yes | OUT STOPPED …a11c its window holds over 5 rows: nothing of it is folded. Narrow the window and read again');

  // The settings, refused before anything reaches a server.
  const refused = (e) => {
    try {
      settingsOf(Object.assign({}, env, e), base + 4 * HOUR);
      return 'taken';
    } catch (x) {
      return 'refused';
    }
  };
  check('the seed window is taken', refused({}), 'taken');
  check('no mode is refused', refused({ NETCHANGE_MODE: '' }), 'refused');
  check('another mode is refused', refused({ NETCHANGE_MODE: 'explain' }), 'refused');
  check('stats without a rehearsal server is refused', refused({ NETCHANGE_MODE: 'stats', NETCHANGE_URI: '' }), 'refused');
  check('stats on a rehearsal server is taken', refused({ NETCHANGE_MODE: 'stats', NETCHANGE_URI: 'mongodb://127.0.0.1:1' }), 'taken');
  check('one end is refused', refused({ NETCHANGE_UNTIL: '' }), 'refused');
  check('a date with no time is refused', refused({ NETCHANGE_SINCE: '2026-12-08' }), 'refused');
  check('a time with no zone is refused', refused({ NETCHANGE_SINCE: '2026-12-08T09:00:00' }), 'refused');
  check('24 h is taken', refused({ NETCHANGE_SINCE: '2026-12-07T13:00:00Z', NETCHANGE_UNTIL: '2026-12-08T13:00:00Z' }), 'taken');
  check('over 24 h is refused', refused({ NETCHANGE_SINCE: '2026-12-07T12:59:59Z', NETCHANGE_UNTIL: '2026-12-08T13:00:00Z' }), 'refused');
  check('a window turned round is refused', refused({ NETCHANGE_SINCE: '2026-12-08T13:00:00Z', NETCHANGE_UNTIL: '2026-12-08T09:00:00Z' }), 'refused');
  check('a window that ends in the future is refused', refused({ NETCHANGE_UNTIL: iso(base + 4 * HOUR + 1000) }), 'refused');
  check('no org is refused', refused({ NETCHANGE_TENANT: '' }), 'refused');
  check('no device is refused', refused({ NETCHANGE_AGENTS: '' }), 'refused');
  check('a device that is not an id is refused', refused({ NETCHANGE_AGENTS: 'abc' }), 'refused');
  check('five devices are refused', refused({ NETCHANGE_AGENTS: Array.from({ length: 5 }, (_, i) => String(i).repeat(24)).join(',') }), 'refused');
  check('one device twice is refused', refused({ NETCHANGE_AGENTS: FX.w.id + ',' + FX.w.id.toUpperCase() }), 'refused');

  // The seed: extended JSON a rehearsal can load, in the shape the server stores.
  const ej = fixtureBatches(base);
  check('the seed: a batch is the stored shape', Object.keys(ej[0]).join(','), '_id,tenant_id,source,agent_id,host_id_hash,agent_version,line_count,created_at,lines');
  const ncFields = ej.find((b) => b.lines[0].msg === NC_MSG).lines[0].fields;
  check('the seed: the summary under its dotted name, numbers as int64', Object.keys(ncFields).join(',') + ' ' + JSON.stringify(ncFields.absorbed), 'severity,control_path,server_route,absorbed,sample_ms,delta.summary {"$numberLong":"1"}');
  check('the seed: one batch can hold several lines, and its count says so', JSON.stringify(ej[0].lines.map((l) => l.target)) + ' ' + ej[0].line_count, '["tunnel_core::overlay::netstate","roomlerd::app","roomlerd::signaling"] 3');
  check('the seed: a batch stored before the window, which the read never sees', String(ej.some((b) => Date.parse(b.created_at.$date) < base - HOUR)), 'true');

  // The daemon's own words, where this file sits in the repository: a rename on one side alone fails here.
  const pins = sourcePins();
  pins.checks.forEach(([name, got]) => check('source: ' + name, got, 'true'));
  console.log(bad ? bad + ' of ' + n + ' checks FAILED' : n + ' checks passed' + (pins.checks.length ? ' (' + pins.checks.length + ' of them against the daemon source)' : ' (the daemon source is not beside this file: ' + pins.why + ')'));
  return bad ? 1 : 0;
}

// What the daemon writes, read from its source when this file is in its repository.
function sourcePins() {
  let fs;
  let path;
  try {
    fs = require('fs');
    path = require('path');
  } catch (e) {
    return { checks: [], why: 'no file access' };
  }
  const root = path.resolve(__dirname, '..');
  const read = (rel) => {
    try {
      return fs.readFileSync(path.join(root, rel), 'utf8');
    } catch (e) {
      return null;
    }
  };
  const netstate = read('crates/tunnel-core/src/overlay/netstate.rs');
  const signaling = read('agents/roomlerd/src/signaling.rs');
  const handover = read('agents/roomlerd/src/handover.rs');
  if (netstate === null || signaling === null || handover === null) return { checks: [], why: 'no repository around ' + root };
  const has = (src, s) => String(src.includes(s));
  const constOf = (src, name) => {
    const m = new RegExp('const ' + name + ': &str =\\s*"((?:[^"\\\\]|\\\\[\\s\\S])*)"').exec(src);
    return m ? m[1].replace(/\\\r?\n\s*/g, '') : '';
  };
  return {
    checks: [
      ['netstate names its line', has(netstate, '"netstate: network changed"')],
      ['and its other line', has(netstate, '"netstate: the route to the server moved"')],
      ['the line says severity, control_path and server_route', String(['severity = ?delta.severity', 'control_path = delta.control_path_moved', 'server_route = delta.server_route_moved'].every((s) => netstate.includes(s)))],
      ['absorbed is a field of the line', String(/\s+absorbed,\s+sample_ms,\s+%delta\.summary,/.test(netstate))],
      ['the summary is the field delta.summary', has(netstate, '%delta.summary,')],
      ['the summary counts as this read parses them', has(netstate, 'addrs +{added}/-{removed} ifaces={} (was {}, addrs {}→{})')],
      ['a demotion appends its suffix', has(netstate, '"{} ' + DEMOTED + '"')],
      ['the probe line is the one matched', has(signaling, 'info!(change = %summary, "' + PROBE_MSG + '");')],
      ['the race record starts with its phrase', String(constOf(handover, 'RECORD_MSG') === RACE_MSG)],
      ['the hold starts with its phrase', String(constOf(handover, 'HOLD_MSG') === HOLD_MSG)],
      ['the race fields read are the record fields', String(['org,', 'does = does.wire(),', 'dial = self.dial,', 'old = self.old,', 'exit = self.exit,', 'handover = self.handover,', 'wrong = self.wrong,', 'acted = self.acted,'].every((s) => handover.includes(s)))],
    ],
  };
}

function baseOf(args) {
  const i = args.indexOf('--base');
  if (i >= 0) {
    const t = Date.parse(args[i + 1] || '');
    if (isNaN(t)) throw new Error('--base takes an ISO 8601 time');
    return t;
  }
  // The window around the default base ends an hour ago: a read refuses a future end.
  return Math.floor(Date.now() / HOUR) * HOUR - (FX_HOURS_AFTER + 1) * HOUR;
}

function nodeMain(args) {
  if (args[0] === '--self-test') return process.exit(selfTest());
  if (args[0] === '--fixtures') return fixtureBatches(baseOf(args)).forEach((b) => console.log(JSON.stringify(b)));
  if (args[0] === '--window') {
    const e = fixtureEnv(baseOf(args), 'read');
    return ['NETCHANGE_SINCE', 'NETCHANGE_UNTIL', 'NETCHANGE_TENANT', 'NETCHANGE_AGENTS'].forEach((k) => console.log(k + '=' + e[k]));
  }
  if (args[0] === '--want') return wantLines(baseOf(args)).forEach((l) => console.log(l));
  console.error('usage: netchange-read.cjs --self-test | --fixtures [--base ISO] | --window [--base ISO] | --want [--base ISO]\n       scripts/prod-mongo-read.sh --mars --yes --env NETCHANGE_MODE=plan|read --env NETCHANGE_TENANT=HEX --env NETCHANGE_AGENTS=HEX \\\n         --env NETCHANGE_SINCE=ISO --env NETCHANGE_UNTIL=ISO scripts/netchange-read.cjs   (the read itself)');
  return process.exit(2);
}

if (typeof Mongo === 'function' && typeof print === 'function') {
  // eslint-disable-next-line no-undef
  mongoMain(process.env, Date.now(), { Mongo, print: (s) => print(s), ObjectId: (hex) => ObjectId(hex) });
} else {
  nodeMain(process.argv.slice(2));
}
