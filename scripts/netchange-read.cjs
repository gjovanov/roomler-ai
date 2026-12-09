// FR-165 P0: what a network change starts on one device, from `agent_logs`, read against the line before it.
//
// Every published MAJOR network change makes each control loop of a daemon probe its control
// socket and, where the device's key and its server allow, start FR-22's race: a replacement
// socket dialled beside the old one and closed unused. netstate calls a change MAJOR when any
// address was lost, so a container's or a WSL switch's interface ending is one, with
// `control_path=false` (docs/fr/FR-165-off-path-changes.md, "P0: the read"). This read sets each
// race against the netstate line that started it, on up to four devices (one query each) over at
// most a day, so it shows whether a device's races follow Majors that moved nothing on its control path.
//
// It reads six kinds of line of a device's own uploads, each found by the start of its message:
//   nc       `netstate: network changed`: severity, control_path, server_route, absorbed and the
//            summary, which is stored under the field NAME `delta.summary` (so it is read with
//            `$getField`, never by a dotted path). A build before 0.4.243 writes neither
//            control_path nor server_route, and its Majors are counted apart, as `control_path
//            unsaid`. The build that carries #4908 (FR-165 P1) also writes `real_move`, and ends
//            the summary with ` lost=<iface>[,<iface>][,+n]` (before a demotion's suffix): both
//            are read where they are present;
//   route    `netstate: the route to the server moved`: netstate's other line, a move of the route
//            to the server alone. It starts no probe, and it is counted apart;
//   probe    `MAJOR network change — probing the control WS now` (agents/roomlerd/src/signaling.rs),
//            whose field `change` is the summary of the Major that started it: the read joins a probe
//            to its netstate line by that summary;
//   race     FR-22's record of the race (`RECORD_MSG`, agents/roomlerd/src/handover.rs), with the
//            times it holds, and a hold's line (`HOLD_MSG`), which is no race and is counted apart;
//   dropped  the uploader's note of the lines it dropped since its last batch, when its channel was
//            full (crates/agent-core/src/logs_upload.rs): it tells a `missing` race in its hour.
// P0's fourth kind, the pods' `agent WS closed before its hello: an unused hand-over probe`, is
// in the server pods' logs and not in this collection.
//
// A race is paired with its probe by when it started: its record's time less how long it ran,
// which its own times say (`raceRanMs`, after handover.rs's `settles_at`). Its probe is the one
// nearest that start, a moment before it, and not the latest one before the record: a race outlives
// a probe written while it ran, and a probe written after the race began is never its own. A race
// with no probe line in the 2 s before its start is `missing`, and so is one whose probe's Major
// is not in the read: no other Major stands in for the one its probe names.
//
//   scripts/prod-mongo-read.sh --mars --yes --env NETCHANGE_MODE=plan --env NETCHANGE_TENANT=HEX --env NETCHANGE_AGENTS=HEX \
//     --env NETCHANGE_SINCE=ISO --env NETCHANGE_UNTIL=ISO scripts/netchange-read.cjs | grep -o 'OUT .*'
//   (the same with NETCHANGE_MODE=read: the read itself)
//   node scripts/netchange-read.cjs --self-test
//   node scripts/netchange-read.cjs --fixtures --base ISO     # invented lines of four devices as `agent_logs` batches: a rehearsal's seed
//   node scripts/netchange-read.cjs --window --base ISO [--uri URI]  # the settings that read that seed, on the rehearsal's server
//   node scripts/netchange-read.cjs --want --base ISO         # the lines a read of that seed prints, the timed ones aside
// (one --base for all three: without it each takes the hour of its own clock)
//
// Settings, each through the runner's `--env NAME=VALUE`. Every one but the last two is required:
//   NETCHANGE_MODE                  `plan`: the plan of each device's query, and nothing read; `read`: the read;
//                                   `stats`: the plan and what one run examined, on a rehearsal's server only
//                                   (refused without NETCHANGE_URI, and on loopback's port 27017)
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
// The script has no plan gate of its own: a read outside the kit runs its plan step first.
//
// Every printed line is scrubbed: a 24-hex id prints as `…` and its last 4, and an IPv4 or IPv6
// address as `<ip>`. A device is named by its id's last 4, an org's label on a race by its order
// on that device (`loop1`, `loop2`). An interface's name never prints: Windows names are set by a
// user, an admin or a VPN client and can carry a person's or an employer's name, so a name prints
// as its kind (`kindOf`), and an interface index (a number, Windows) as it is.
//
// The daemon's words this read depends on are pinned by Rust tests that include this file, in the
// files that write them: handover.rs (the race and the hold, their fields, the rule's times),
// signaling.rs (the probe and its `change`), logs_upload.rs (the drop note) and netstate.rs (its
// two lines, their fields as the uploader stores them, a Major's word, and the summary's words,
// as `SUMMARY_LOST`, `SUMMARY_DEMOTED` and `SUMMARY_ROUTE` hold them).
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
// The most races and netstate lines listed one by one, a device. Every one is counted.
const MAX_LISTED = 400;
const MAX_SHAPES = 25;
// FR-22's rule (`Rule::FIRST`, agents/roomlerd/src/handover.rs), which says when a race writes its
// record: once its facts settle it (`settles_at`), and never while its dial is out (`raceRanMs`).
const FLOOR_MS = 2000;
const DIAL_FACTOR = 2;
const WRONG_WITHIN_MS = 15000;
const WATCH_MS = 30000;
const PONG_GRACE_MS = 5000;
// The longest a race runs: a frame at the end of the watch, and its grace. No fold reads it: the self-test's
// bound and handover.rs's pin do.
const SETTLES_WITHIN_MS = 35000;
// A race is paired with the probe nearest the start its record gives, this far before it at the most: the probe
// line is written, its ping sent, and then the race starts.
const START_WITHIN_MS = 2000;
// ...and this far after it at the most. The start is the record's time (the wall clock) less a run timed by the
// race's own clock, both to the millisecond, so it can come a little before the race's own probe. A probe written
// later than this after it is another change's, and never the race's own.
const START_SLEW_MS = 250;
// A probe follows the Major that started it at once. It is joined to a Major this far before it at the most.
const PAIR_WITHIN_MS = 40000;
const HINT = { tenant_id: 1, agent_id: 1, created_at: -1 };
const HINT_NAME = 'tenant_id_1_agent_id_1_created_at_-1';
const SUMMARY_FIELD = 'delta.summary';
const DEMOTED = '[major demoted: flap cooldown]';
// The severity a published Major's netstate line says (`?delta.severity`).
const MAJOR = 'Major';
// Three summaries word for word as netstate writes them (`diff`, `lost_suffix` and the flap cooldown's demotion,
// crates/tunnel-core/src/overlay/netstate.rs): three interfaces off the control path end, two named and the rest
// counted; then one more, with a LAN capture, damped by the first; then the route to the server alone moves.
// netstate.rs's test `the_netchange_reader_reads_the_netstate_lines` writes these three from its own snapshots and
// pins them here, and the self-test parses them.
const SUMMARY_LOST = 'default_moved=false v4_default=eth0 addrs +0/-4 ifaces=3 (was 6, addrs 8→4) lost=vEthernet (WSL),veth1a2b,+1';
const SUMMARY_DEMOTED = 'default_moved=false v4_default=eth0 addrs +0/-1 ifaces=2 (was 3, addrs 4→3) lan_capture=192.0.2.0/24 via tun0 lost=veth5e6f [major demoted: flap cooldown]';
const SUMMARY_ROUTE = 'default_moved=false v4_default=eth0 addrs +0/-0 ifaces=2 (was 2, addrs 3→3) server=203.0.113.80 via tun0';
// The kinds of line, by the start of their message. The probe's dash is matched as `\S+` so that
// no byte of the server's regex depends on how this file's text was encoded on its way.
const KINDS = [
  ['nc', '^netstate: network changed'],
  ['route', '^netstate: the route to the server moved'],
  ['probe', '^MAJOR network change \\S+ probing the control WS now'],
  ['race', '^control socket hand-over, shadow'],
  ['hold', '^control socket hand-over, held'],
  ['dropped', '^log upload channel was full'],
];
const ANY_KIND = '^(?:' + KINDS.map((k) => k[1].slice(1)).join('|') + ')';
// The messages as the daemon writes them, for the fixtures and the self-test.
const NC_MSG = 'netstate: network changed';
const ROUTE_MSG = 'netstate: the route to the server moved';
const PROBE_MSG = 'MAJOR network change — probing the control WS now';
const RACE_MSG = 'control socket hand-over, shadow: what the race at this network change saw (FR-22 P5a)';
const HOLD_MSG = "control socket hand-over, held: old sockets answered after this loop's hand-overs, so it hands over no more for a while and today's rule decides (FR-22 P5b)";
const DROPPED_MSG = 'log upload channel was full: lines dropped since the last batch';
// The fields that leave the server, by kind. `summary` is read from `delta.summary`.
const NC_FIELDS = ['severity', 'control_path', 'real_move', 'server_route', 'absorbed'];
const PROBE_FIELDS = ['change'];
const RACE_FIELDS = ['org', 'does', 'dial', 'dial_ms', 'old', 'answer_ms', 'pong_ms', 'exit', 'end_ms', 'handover', 'at_ms', 'wrong', 'acted'];
const DROPPED_FIELDS = ['dropped'];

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

// An interface's kind, read off its name alone, the first that matches: a Hyper-V switch (WSL's or
// another, `vEthernet …`) before a container's `veth`, a tunnel (a VPN's adapter, ours among them)
// before Wi-Fi and wired. A guess: a Mac's Wi-Fi (`en0`), a Windows hotspot's or Wi-Fi Direct's
// adapter (`Local Area Connection* N`) and a TAP adapter left as `Ethernet N` all read `wired`.
const IFACE_KINDS = [
  ['wsl', /^vethernet/],
  ['container', /^(veth|cali|cni|flannel|docker|br-|kube-|cilium|lxc|vxlan|weave|podman|virbr)/],
  ['tunnel', /^(tun|utun|wg|ppp|tap|ipsec|roomler|tailscale|zt)|vpn|tunnel/],
  ['wifi', /^(wl|wi-?fi|wireless)/],
  ['wired', /^(eth|en|em\d|lan|local area connection)/],
];

function kindOf(name) {
  const n = String(name).trim().toLowerCase();
  const hit = IFACE_KINDS.find((k) => k[1].test(n));
  return hit ? hit[0] : 'other';
}

// `v4_default`: an interface index (a number, Windows) as it is, a name as its kind.
function ifaceWord(x) {
  if (x === undefined || x === null || x === '-') return '-';
  return /^\d+$/.test(String(x)) ? String(x) : kindOf(x);
}

// `lost=`: each name as its kind, in the summary's order, and the count of the rest as it is.
function lostWord(lost) {
  return lost
    .split(',')
    .map((name) => (/^\+\d+$/.test(name) ? name : kindOf(name)))
    .join(',');
}

// ---------------------------------------------------------------- the lines

// What a netstate summary says (`diff`, crates/tunnel-core/src/overlay/netstate.rs):
// `default_moved=B v4_default=I[ uplink=I] addrs +A/-R ifaces=N (was M, addrs X→Y)`, then a capture's
// and a server route's notes, from the build that carries #4908 ` lost=…`, and a demotion's suffix last.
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
  return n.sev === MAJOR;
}

// Where a netstate line says the change was: off the control path, on it, or unsaid (a build
// before 0.4.243 writes no control_path).
function pathOf(n) {
  return n.cp === 'false' ? 'off' : n.cp === 'true' ? 'on' : 'unsaid';
}

// What a shape and a listed line say of a netstate line.
function netWords(n) {
  return n.sev + ' control_path=' + n.cp + ' real_move=' + n.real + ' demoted=' + (n.s && n.s.demoted ? 'yes' : 'no') + ' ifaces=' + ifacesOf(n.s) + ' addrs=' + addrsOf(n.s);
}

// The interfaces that lost an address, by kind: last on a line, the one part of it whose length varies.
function lostOf(n) {
  return 'lost=' + (n.s && n.s.lost ? lostWord(n.s.lost) : '-');
}

// How long a race ran, from its probe to its record, as the record's own times say it
// (handover.rs, `Facts::settles_at` and `race`): a race ends at the first moment its facts settle
// it, and never while its dial is out. After a hand-over (`acted=true`) the old socket's pong ends
// the look the record takes, and with none the look runs WRONG_WITHIN_MS past the rule's moment.
// Otherwise the old connection's end or the old socket's pong settles it at once, a frame with no
// pong PONG_GRACE_MS after that frame, and silence at WATCH_MS. `null` where the record says no
// `dial_ms`, which every build that races writes.
function raceRanMs(f) {
  const dial = num(f.dial_ms);
  if (dial === null) return null;
  const frame = num(f.answer_ms);
  const pong = num(f.pong_ms);
  const end = num(f.end_ms);
  if (f.acted === true) {
    const at = num(f.at_ms);
    const look = (at !== null ? at : Math.max(FLOOR_MS, DIAL_FACTOR * dial)) + WRONG_WITHIN_MS;
    return Math.max(dial, pong !== null ? Math.min(pong, look) : look);
  }
  let settles = frame !== null ? frame + PONG_GRACE_MS : WATCH_MS;
  if (pong !== null) settles = Math.min(settles, pong);
  if (end !== null) settles = Math.min(settles, end);
  return Math.max(dial, settles);
}

// The lines of one device, folded. `rows` are what its query returned (`rowOf`), the read's order.
function foldDevice(label, rows, window) {
  const out = [];
  const batches = new Map();
  rows.forEach((r) => {
    if (!batches.has(r.b)) batches.set(r.b, { c: r.c, v: r.v });
  });
  // A device that stored nothing in the window says so, and nothing else: zero lines would read as
  // a quiet device, and a wrong org, device or database reads the same.
  if (!batches.size) return ['NO BATCH ' + label + ': nothing stored in the window (offline, uploads off, or not the org, device or database meant)'];
  // Counts keyed by what the lines say hold no prototype: a word such as `constructor` counts as itself.
  const versions = Object.create(null);
  batches.forEach((b) => tally(versions, b.v));
  // The kinds' lines in the device's own time order; the read's order breaks a tie.
  const lines = rows.filter((r) => r.k !== 'batch' && r.t).map((r, i) => Object.assign({ i }, r));
  lines.sort((x, y) => x.t - y.t || x.i - y.i);
  lines.forEach((r) => {
    if (r.k === 'nc' || r.k === 'route') r.n = netOf(r);
  });
  const kinds = Object.create(null);
  KINDS.forEach((k) => (kinds[k[0]] = 0));
  lines.forEach((r) => tally(kinds, r.k));
  const loops = new Map();
  lines.forEach((r) => {
    if ((r.k === 'race' || r.k === 'hold') && !loops.has(String(r.f.org))) loops.set(String(r.f.org), 'loop' + (loops.size + 1));
  });

  // The hours: a device's lines by its own clock, its batches by their store time.
  const hours = {};
  for (let h = Math.floor(window.since / HOUR) * HOUR; h < window.until; h += HOUR) {
    hours[iso(h).slice(0, 13)] = { batches: 0, nc: 0, major_off: 0, major_on: 0, major_unsaid: 0, minor: 0, demoted: 0, route: 0, probe: 0, race: 0, hold: 0, dropped: 0 };
  }
  batches.forEach((b) => {
    const h = hours[iso(b.c.getTime()).slice(0, 13)];
    if (h) h.batches++;
  });
  let outside = 0;
  let droppedLines = 0;
  lines.forEach((r) => {
    if (r.k === 'dropped') droppedLines += num(r.f.dropped) || 0;
    const h = hours[iso(r.t.getTime()).slice(0, 13)];
    if (!h) {
      outside++;
      return;
    }
    // A drop note counts the lines it says were dropped, in the hour it was written.
    if (r.k === 'dropped') h.dropped += num(r.f.dropped) || 0;
    else h[r.k]++;
    if (r.k !== 'nc') return;
    if (isMajor(r.n)) h['major_' + pathOf(r.n)]++;
    else {
      h.minor++;
      if (r.n.s && r.n.s.demoted) h.demoted++;
    }
  });

  // A probe's Major: the latest published Major at or before it, within PAIR_WITHIN_MS, whose
  // summary is the probe's `change`. A probe whose `change` no such line holds has its Major
  // missing from the read (dropped on upload, or stored outside the window), and no other Major
  // stands in for it. A probe line with no `change` takes the latest published Major in that span,
  // `by time`: the field is as old as the line, so no build writes one, and the read says so if any does.
  const majorOf = (idx, at, change) => {
    for (let j = idx; j >= 0; j--) {
      const x = lines[j];
      if (at - x.t > PAIR_WITHIN_MS) break;
      if (x.k !== 'nc' || x.t > at || !isMajor(x.n)) continue;
      if (change === undefined) return { line: x, by: 'time' };
      if (x.f.summary === change) return { line: x, by: 'summary' };
    }
    return { line: null, by: change === undefined ? 'none' : 'missing' };
  };
  const probes = [];
  const races = [];
  lines.forEach((r, idx) => {
    if (r.k === 'probe') probes.push({ r, m: majorOf(idx, r.t, r.f.change === undefined || r.f.change === null ? undefined : String(r.f.change)) });
    if (r.k === 'race') {
      const ran = raceRanMs(r.f);
      races.push({ r, ran, start: ran === null ? null : r.t.getTime() - ran, probe: null });
    }
  });
  // Each race and the probe nearest its start, from START_WITHIN_MS before it to START_SLEW_MS
  // after it, the nearest pairs first: the probe line is written a moment before its race starts
  // (signaling.rs: the probe's `info!`, its ping, then `handover.probe`). A ping that took longer
  // than START_WITHIN_MS to send leaves its race `missing` when no other probe line lies in that
  // span, and paired with that other line when one does: the read cannot tell the two apart. A
  // probe pairs with one race at the most: a device in two orgs probes and races once in each
  // loop, and a probe written while a race runs starts none.
  const at = probes.map((p) => p.r.t.getTime());
  const near = [];
  races.forEach((x, i) => {
    if (x.start === null) return;
    let lo = 0;
    let hi = at.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (at[mid] < x.start - START_WITHIN_MS) lo = mid + 1;
      else hi = mid;
    }
    for (let j = lo; j < at.length && at[j] <= x.start + START_SLEW_MS; j++) near.push([Math.abs(at[j] - x.start), i, j]);
  });
  near.sort((a, b) => a[0] - b[0] || a[1] - b[1] || a[2] - b[2]);
  const taken = new Set();
  near.forEach(([, i, j]) => {
    if (races[i].probe || taken.has(j)) return;
    taken.add(j);
    races[i].probe = probes[j];
  });
  races.forEach((x) => (x.m = x.probe ? x.probe.m : { line: null, by: 'none' }));
  const classOf = (m) => (m.line ? pathOf(m.line.n) : 'missing');
  const classes = (list) => {
    const c = { off: 0, on: 0, unsaid: 0, missing: 0 };
    list.forEach((x) => c[classOf(x.m)]++);
    return 'after a Major with control_path=false ' + c.off + ', with control_path=true ' + c.on + ', control_path unsaid ' + c.unsaid + ', missing ' + c.missing;
  };

  // The device, then AC1's line: what the races followed.
  out.push('device ' + label + ' batches ' + batches.size + ' versions ' + said(versions) + ' lines ' + KINDS.map((k) => (k[0] === 'dropped' ? 'drop_notes' : k[0]) + '=' + kinds[k[0]]).join(' ') + ' loops ' + loops.size + ' outside-the-hours ' + outside);
  const rby = { summary: 0, time: 0 };
  const rreal = { true: 0, false: 0, '-': 0 };
  races.forEach((x) => {
    if (x.m.by in rby) rby[x.m.by]++;
    if (x.m.line) rreal[x.m.line.n.real]++;
  });
  out.push('races ' + label + ' ' + races.length + ': ' + classes(races) + '; joined by summary ' + rby.summary + ', by time ' + rby.time + '; real_move true ' + rreal.true + ', false ' + rreal.false + ', unsaid ' + rreal['-']);
  out.push('probes ' + label + ' ' + probes.length + ': ' + classes(probes) + '; with a race ' + taken.size + ', without ' + (probes.length - taken.size));
  out.push('holds ' + label + ' ' + kinds.hold);
  // What the uploader dropped: a `missing` race in an hour that dropped lines is told by it.
  out.push('dropped ' + label + ' ' + droppedLines + ' lines dropped on upload, in ' + kinds.dropped + (kinds.dropped === 1 ? ' note' : ' notes'));

  // The published Majors off the control path, and how far apart they came.
  const off = lines.filter((r) => r.k === 'nc' && isMajor(r.n) && r.n.cp === 'false');
  const gaps = [];
  for (let i = 1; i < off.length; i++) gaps.push(Math.round((off[i].t - off[i - 1].t) / 1000));
  gaps.sort((a, b) => a - b);
  out.push('gaps ' + label + ' published Majors off the control path ' + off.length + ', seconds between them p10 ' + pick(gaps, 0.1) + ' p50 ' + pick(gaps, 0.5) + ' p90 ' + pick(gaps, 0.9) + ' max ' + (gaps.length ? gaps[gaps.length - 1] : '-'));

  // The netstate lines by what they said, the commonest first.
  const nc = lines.filter((r) => r.k === 'nc');
  const shapes = Object.create(null);
  nc.forEach((r) => tally(shapes, netWords(r.n) + ' server_route=' + r.n.sr + ' default_moved=' + (r.n.s ? r.n.s.default_moved : '-') + ' ' + lostOf(r.n)));
  const keys = Object.keys(shapes).sort((a, b) => shapes[b] - shapes[a] || (a < b ? -1 : a > b ? 1 : 0));
  keys.slice(0, MAX_SHAPES).forEach((k) => out.push('shape ' + label + ' n=' + shapes[k] + ' ' + k));
  if (keys.length > MAX_SHAPES) out.push('shape ' + label + ' n=' + keys.slice(MAX_SHAPES).reduce((a, k) => a + shapes[k], 0) + ' in ' + (keys.length - MAX_SHAPES) + ' other shapes');
  // The interfaces that lost an address, by kind.
  const lost = Object.create(null);
  let naming = 0;
  nc.forEach((r) => {
    if (!r.n.s || !r.n.s.lost) return;
    naming++;
    r.n.s.lost.split(',').forEach((name) => {
      const more = /^\+(\d+)$/.exec(name);
      if (more) tally(lost, '+more', Number(more[1]));
      else tally(lost, kindOf(name));
    });
  });
  if (naming) {
    const named = Object.keys(lost).sort((a, b) => lost[b] - lost[a] || (a < b ? -1 : a > b ? 1 : 0));
    out.push('lost ' + label + ' ' + naming + ' of ' + nc.length + ' netstate lines name an interface: ' + named.map((n) => n + '=' + lost[n]).join(' '));
  }
  const absorbed = nc.map((r) => r.n.absorbed).filter((x) => x !== null).sort((a, b) => a - b);
  out.push('absorbed ' + label + ' over ' + absorbed.length + ' netstate lines p50 ' + pick(absorbed, 0.5) + ' p90 ' + pick(absorbed, 0.9) + ' max ' + (absorbed.length ? absorbed[absorbed.length - 1] : '-'));

  Object.keys(hours).forEach((h) => {
    const x = hours[h];
    out.push('hour ' + label + ' ' + h + ' batches=' + x.batches + ' nc=' + x.nc + ' major_off=' + x.major_off + ' major_on=' + x.major_on + ' major_unsaid=' + x.major_unsaid + ' minor=' + x.minor + ' demoted=' + x.demoted + ' route=' + x.route + ' probe=' + x.probe + ' race=' + x.race + ' hold=' + x.hold + ' dropped=' + x.dropped);
  });

  // Each race, the oldest first, against the netstate line that started it, to MAX_LISTED.
  races.slice(0, MAX_LISTED).forEach((x) => {
    const f = x.r.f;
    const race = [loops.get(String(f.org)) || 'loop?', f.does || '?', 'dial=' + (f.dial || '?'), 'old=' + (f.old || '?'), 'handover=' + flag(f.handover)];
    if (f.acted !== undefined && f.acted !== null) race.push('acted=' + flag(f.acted));
    const ran = x.ran === null ? 'ran ?' : 'ran ' + secs(x.ran);
    const probe = x.probe ? 'probe ' + secs(x.r.t - x.probe.r.t) + ' before' : 'probe none';
    let major;
    // A Major the probe names was published: never a demoted one. A join by summary is the rule, and a join by time says so.
    if (x.m.line) major = x.m.line.n.sev + ' ' + secs(x.r.t - x.m.line.t) + ' before' + (x.m.by === 'time' ? ', by time' : '') + ': control_path=' + x.m.line.n.cp + ' real_move=' + x.m.line.n.real + ' ifaces=' + ifacesOf(x.m.line.n.s) + ' addrs=' + addrsOf(x.m.line.n.s) + ' ' + lostOf(x.m.line.n);
    else if (x.ran === null) major = 'missing: its record says no dial_ms';
    else if (!x.probe) major = 'missing: no probe line in the ' + START_WITHIN_MS / 1000 + ' s before its start';
    else if (x.m.by === 'missing') major = 'missing: no Major line says its change';
    else major = 'missing: no Major within ' + PAIR_WITHIN_MS / 1000 + ' s';
    out.push('pair ' + label + ' ' + x.r.t.toISOString() + ' ' + race.join(' ') + ' | ' + ran + ', ' + probe + ' | ' + major);
  });
  if (races.length > MAX_LISTED) out.push('listed ' + label + ' the first ' + MAX_LISTED + ' of ' + races.length + ' races; every one is counted above');

  // The netstate lines one by one, both kinds, to MAX_LISTED.
  const net = lines.filter((r) => r.k === 'nc' || r.k === 'route');
  let prev = null;
  net.slice(0, MAX_LISTED).forEach((r) => {
    const s = r.n.s;
    const words = [r.k, label, r.t.toISOString(), netWords(r.n), 'server_route=' + r.n.sr, 'absorbed=' + (r.n.absorbed === null ? '-' : r.n.absorbed), 'default_moved=' + (s ? s.default_moved : '-'), 'v4_default=' + (s ? ifaceWord(s.v4_default) : '-')];
    if (s && s.server) words.push('server=yes');
    if (s && s.capture !== '-') words.push('lan_capture=' + s.capture);
    words.push('after=' + (prev ? Math.round((r.t - prev.t) / 1000) + 's' : '-'), lostOf(r.n));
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
  NC_FIELDS.concat(PROBE_FIELDS, RACE_FIELDS, DROPPED_FIELDS).forEach((n) => {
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
  const out = ['plan ' + label + ' ' + (stages.length ? stages.join(' <- ') : 'none read'), 'blocking-sort ' + label + ' ' + (sort ? 'YES' : 'none')];
  out.push('plan-index ' + label + ' ' + (scans.length ? [...new Set(scans)].join('+') : 'none') + ' ixscan=' + (scans.length > 0) + ' sort-stage=' + sort + ' collscan=' + stages.some((x) => /^COLLSCAN\b/.test(x)));
  if (stats) {
    const ran = examinedOf(plan);
    out.push(ran ? 'examined ' + label + ' keys ' + ran.totalKeysExamined + ' docs ' + ran.totalDocsExamined + ' returned ' + ran.nReturned : 'examined ' + label + ' none read');
  }
  return out;
}

// An IPv4 address in any form a resolver's `inet_aton` takes (`127.0.0.1`, `127.1`, `2130706433`,
// `0x7f.1`, `0177.0.0.1`), as a number, or null.
function ipv4Of(h) {
  const parts = h.split('.');
  if (parts.length > 4 || !parts.every((p) => /^(0x[0-9a-f]+|0[0-7]*|[1-9]\d*)$/.test(p))) return null;
  const nums = parts.map((p) => (p.startsWith('0x') ? parseInt(p.slice(2), 16) : p.length > 1 && p.startsWith('0') ? parseInt(p, 8) : Number(p)));
  const last = nums.pop();
  if (nums.some((n) => n > 255) || last >= 2 ** (8 * (4 - nums.length))) return null;
  return nums.reduce((a, n, i) => a + n * 2 ** (8 * (3 - i)), 0) + last;
}

// An IPv6 address as its eight 16-bit words (a dotted IPv4 tail as the last two), or null.
function ipv6Of(h) {
  const halves = h.split('::');
  if (!h.includes(':') || halves.length > 2) return null;
  const words = (s) => {
    const out = [];
    const parts = s === '' ? [] : s.split(':');
    for (let i = 0; i < parts.length; i++) {
      const v4 = i === parts.length - 1 && /^\d{1,3}(\.\d{1,3}){3}$/.test(parts[i]) ? parts[i].split('.').map(Number) : null;
      if (v4 && v4.every((n) => n <= 255)) out.push(v4[0] * 256 + v4[1], v4[2] * 256 + v4[3]);
      else if (/^[0-9a-f]{1,4}$/.test(parts[i])) out.push(parseInt(parts[i], 16));
      else return null;
    }
    return out;
  };
  const head = words(halves[0]);
  const tail = halves.length === 2 ? words(halves[1]) : [];
  if (!head || !tail) return null;
  if (halves.length === 1) return head.length === 8 ? head : null;
  const fill = 8 - head.length - tail.length;
  return fill >= 1 ? head.concat(Array(fill).fill(0), tail) : null;
}

// Is a host (lower case, its brackets and an IPv6 zone off) loopback, or the unspecified address a
// connect reaches loopback by? By name, an IPv4 address in 127/8 or 0, `::1`, `::`, or an IPv4
// one of those carried in IPv6 (`::ffff:127.0.0.1`, `::127.0.0.1`).
function isLoopback(host) {
  const h = host.replace(/^\[|\]$/g, '').replace(/%.*$/, '').replace(/\.$/, '');
  if (['localhost', 'localhost.localdomain', 'localhost6', 'localhost6.localdomain6', 'ip6-localhost', 'ip6-loopback'].includes(h) || h.endsWith('.localhost')) return true;
  const loop4 = (n) => n === 0 || Math.floor(n / 2 ** 24) === 127;
  const v4 = ipv4Of(h);
  if (v4 !== null) return loop4(v4);
  const v6 = ipv6Of(h);
  if (v6 === null) return false;
  if (v6.slice(0, 7).every((w) => w === 0) && v6[7] <= 1) return true;
  return v6.slice(0, 5).every((w) => w === 0) && (v6[5] === 0xffff || v6[5] === 0) && loop4(v6[6] * 65536 + v6[7]);
}

// Does a URI reach loopback's port 27017, where scripts/prod-mongo-read.sh forwards production?
// A port left out is 27017. A host is read as a resolver reads it (`isLoopback`), percent-decoded,
// after the last `@`. A socket path, an SRV name (whose record names the hosts) and a URI this
// cannot read count as one that does.
function namesTheForward(uri) {
  const m = /^mongodb(\+srv)?:\/\/([^/?]*)/i.exec(String(uri).trim());
  if (!m || m[1]) return true;
  const hosts = m[2].slice(m[2].lastIndexOf('@') + 1);
  if (!hosts) return true;
  return hosts.split(',').some((hostPort) => {
    const hp = /^(\[[^\]]*\]|[^:]*)(?::(\d+))?$/.exec(hostPort.trim());
    if (!hp) return true;
    let host;
    try {
      host = decodeURIComponent(hp[1]).toLowerCase();
    } catch (e) {
      return true;
    }
    if (!host || host.includes('/') || host.endsWith('.sock')) return true;
    const port = hp[2] === undefined ? 27017 : Number(hp[2]);
    return port === 27017 && isLoopback(host);
  });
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
  if (mode === 'stats' && !String(env.NETCHANGE_URI || '').trim()) throw new Error('NETCHANGE_MODE=stats runs the query: on a rehearsal only (NETCHANGE_URI)');
  if (mode === 'stats' && namesTheForward(env.NETCHANGE_URI)) throw new Error("NETCHANGE_MODE=stats runs the query: never on loopback's port 27017, where the runner forwards production");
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
  // Each device is folded as soon as its own query is read, so a device over the cap stops the
  // read after the devices before it were folded.
  for (let i = 0; i < set.agents.length; i++) {
    const started = Date.now();
    const rows = [];
    let n = 0;
    coll.aggregate(pipelineFor(set.since, set.until, set.tenant, set.agents[i], oid, cap), options).forEach((row) => {
      n++;
      if (n > cap) {
        say('STOPPED ' + labels[i] + ' its window holds over ' + cap + ' rows: it is not folded, and no device after it is read. Narrow the window and read again');
        throw new Error('over ' + cap + ' rows for one device');
      }
      rows.push(rowOf(row));
    });
    say('query ' + labels[i] + ' ' + n + ' rows in ' + (Date.now() - started) + ' ms');
    foldDevice(labels[i], rows, set).forEach(say);
  }
}

// ----------------------------------------------------------------- fixtures
// Invented lines of four devices of one org, as `agent_logs` batches in extended JSON, each race
// timed as the daemon times it (`raceRanMs`): a pong 0.18 s on settles a race at once, an old
// connection that ends at its probe's second window at 20 s, silence at 30 s, a frame with no
// pong 5 s after it, and a hand-over at the rule's moment and 15 s more. A Windows device (0.4.246)
// whose WSL switch ends every 7 minutes, then a roam, a real move whose netstate line the uploader
// dropped (the next batch's note says so), a real move and a lookup-only move; a cluster node
// whose key starts no race (its veths, a demotion); a Docker host at `act` whose race hands over
// and outlives a probe written 12 s into it, then a real move and its demoted twin; and a WSL host
// in two orgs, on 0.4.242 (no `control_path`) until it updates, whose first race's lines were
// stored before the window, whose two loops race at one change while a third probe comes 12 s on,
// with a hold and a line uploaded late. The last three write `real_move` and `lost=`, as the
// build that carries #4908 does (here called 0.4.247).
const FX_TENANT = 'fedcba98765432100000f00d';
const FX = {
  w: { id: '0123456789abcdef0000a11c', v: '0.4.246', host: 'h-w' },
  k: { id: '0123456789abcdef0000b22d', v: '0.4.247', host: 'h-k' },
  d: { id: '0123456789abcdef0000c33e', v: '0.4.247', host: 'h-d' },
  s: { id: '0123456789abcdef0000d44f', v: '0.4.247', host: 'h-s' },
};
const FX_HOURS_BEFORE = 1;
const FX_HOURS_AFTER = 3;
const NUM = (n) => ({ $numberLong: String(n) });
const OFF7 = 'default_moved=false v4_default=12 addrs +0/-2 ifaces=6 (was 7, addrs 11→9)';
const BACK7 = 'default_moved=false v4_default=12 addrs +2/-0 ifaces=7 (was 6, addrs 9→11)';

// The invented lines: [device, seconds from the base, kind, fields, its batch, its version].
// Lines with one batch tag share a batch, stored a second after its last line; a line with none
// has a batch of its own, stored a second after it; `{ stored: s }` stores it at that second.
function fixtureLines() {
  const L = [];
  // A netstate line, and the same as a build before 0.4.243 writes it: no control_path, no server_route.
  const nc = (sev, cp, summary, more) => Object.assign({ severity: sev, control_path: cp, server_route: false, absorbed: NUM(1), sample_ms: NUM(3), 'delta.summary': summary }, more || {});
  const nc242 = (sev, summary) => ({ severity: sev, absorbed: NUM(1), sample_ms: NUM(3), 'delta.summary': summary });
  const race = (org, more) => Object.assign({ org, does: 'shadow', keeps: true, dial: 'ready', dial_ms: NUM(120) }, more, { acted: more.acted === true });
  // The old socket's pong answered the probe's ping `ms` after it: the race settles then.
  const answered = (ms) => ({ old: 'answered', answer_ms: NUM(ms), pong_ms: NUM(ms), handover: false, at_ms: NUM(2000) });
  // The old connection ended at the probe's second window: the race settles then.
  const cycled = (endMs, more) => Object.assign({ old: 'ended', exit: 'netchange_probe', end_ms: NUM(endMs), handover: true, at_ms: NUM(2000), wrong: false }, more || {});

  // w: three ends of the WSL switch, 7 minutes apart: each a Major off the control path, its
  // probe, and a race whose old socket's pong answered at 180 ms, all in one batch; the switch
  // is back 3 minutes on.
  [300, 720, 1140].forEach((t) => {
    L.push(['w', t, 'nc', nc('Major', false, OFF7), 'w' + t]);
    L.push(['w', t + 0.002, 'other', {}, 'w' + t]);
    L.push(['w', t + 0.005, 'probe', { change: OFF7 }, 'w' + t]);
    L.push(['w', t + 0.188, 'race', race('primary', answered(180)), 'w' + t]);
    L.push(['w', t + 180, 'nc', nc('Minor', false, BACK7)]);
  });
  // w: a Wi-Fi roam: an address lost on the control path, and a race whose old connection ended at 20 s.
  const ROAM = 'default_moved=false v4_default=12 addrs +1/-1 ifaces=7 (was 7, addrs 11→11)';
  L.push(['w', 1700, 'nc', nc('Major', true, ROAM), 'w1700']);
  L.push(['w', 1700.004, 'probe', { change: ROAM }, 'w1700']);
  L.push(['w', 1720.01, 'race', race('primary', cycled(20004, { dial_ms: NUM(240) }))]);
  // w: the switch ends again 25 s on: its probe starts no race, the last one began under 60 s ago.
  L.push(['w', 1725, 'nc', nc('Major', false, OFF7), 'w1725']);
  L.push(['w', 1725.004, 'probe', { change: OFF7 }, 'w1725']);
  L.push(['w', 1905, 'nc', nc('Minor', false, BACK7)]);
  // w: 36 s on, a real move whose netstate line the uploader dropped (its channel was full). Its
  // probe and its race are stored, and the batch's note says how many lines were dropped.
  const UNREAD = 'default_moved=true v4_default=4 addrs +1/-2 ifaces=6 (was 7, addrs 11→10)';
  L.push(['w', 1761.004, 'probe', { change: UNREAD }, 'w1761']);
  L.push(['w', 1761.21, 'race', race('primary', answered(200)), 'w1761']);
  L.push(['w', 1765, 'dropped', { dropped: NUM(3) }, 'w1761']);
  // w: a real move (Ethernet to Wi-Fi): the lookup moved, and the old connection ended at 20 s.
  const WIFI = 'default_moved=true v4_default=12 addrs +1/-1 ifaces=7 (was 7, addrs 11→11)';
  L.push(['w', 2400, 'nc', nc('Major', true, WIFI), 'w2400']);
  L.push(['w', 2400.004, 'probe', { change: WIFI }, 'w2400']);
  L.push(['w', 2420.012, 'race', race('primary', cycled(20003, { dial_ms: NUM(250) }))]);
  // w: a lookup-only move (a full-tunnel VPN connects): the default route moved and nothing was
  // lost. The old socket stayed silent through the race's watch.
  const VPN = 'default_moved=true v4_default=31 addrs +1/-0 ifaces=8 (was 7, addrs 11→12)';
  L.push(['w', 4200, 'nc', nc('Major', true, VPN), 'w4200']);
  L.push(['w', 4200.004, 'probe', { change: VPN }, 'w4200']);
  L.push(['w', 4230.007, 'race', race('primary', { old: 'silent', handover: true, at_ms: NUM(2000), wrong: false })]);
  // w: the route to the server alone, and a Minor whose server note holds an IPv6 address.
  L.push(['w', 4500, 'route', { severity: 'Minor', control_path: true, server_route: true, absorbed: NUM(0), sample_ms: NUM(2), 'delta.summary': 'default_moved=false v4_default=31 addrs +0/-0 ifaces=8 (was 8, addrs 12→12) server=203.0.113.7 via 31' }]);
  L.push(['w', 4800, 'nc', nc('Minor', true, 'default_moved=false v4_default=31 addrs +1/-0 ifaces=8 (was 8, addrs 12→13) server=2001:db8:0:1::7 via 31', { server_route: true })]);
  L.push(['w', 60, 'other', {}]);
  L.push(['w', 3700, 'other', {}]);
  // k: a cluster node whose key starts no race. A veth ends: a Major off the path, probed, and no race follows.
  const VETH = 'default_moved=false v4_default=eth0 addrs +0/-1 ifaces=40 (was 41, addrs 52→51) lost=veth3a9f1c2';
  L.push(['k', 600, 'nc', nc('Major', false, VETH, { real_move: false }), 'k600']);
  L.push(['k', 600.004, 'probe', { change: VETH }, 'k600']);
  L.push(['k', 640, 'nc', nc('Minor', false, 'default_moved=false v4_default=eth0 addrs +0/-1 ifaces=39 (was 40, addrs 51→50) lost=veth77b0e41 ' + DEMOTED, { real_move: false })]);
  L.push(['k', 660, 'nc', nc('Minor', false, 'default_moved=false v4_default=eth0 addrs +1/-0 ifaces=39 (was 39, addrs 50→51)', { real_move: false })]);
  const IPVS = 'default_moved=false v4_default=eth0 addrs +0/-4 ifaces=37 (was 39, addrs 51→47) lost=kube-ipvs0,veth0c1d2e3,+1';
  L.push(['k', 1800, 'nc', nc('Major', false, IPVS, { real_move: false }), 'k1800']);
  L.push(['k', 1800.004, 'probe', { change: IPVS }, 'k1800']);
  L.push(['k', 3000, 'other', {}]);
  // d: a Docker host at `act`. A bridge ends, and a race the old socket's pong answered.
  const BR = 'default_moved=false v4_default=eth0 addrs +0/-2 ifaces=5 (was 6, addrs 7→5) lost=br-1f2e3d4c5b6a';
  L.push(['d', 1200, 'nc', nc('Major', false, BR, { real_move: false }), 'd1200']);
  L.push(['d', 1200.004, 'probe', { change: BR }, 'd1200']);
  L.push(['d', 1200.187, 'race', race('primary', answered(180)), 'd1200']);
  L.push(['d', 1260, 'nc', nc('Minor', false, 'default_moved=false v4_default=eth0 addrs +2/-0 ifaces=6 (was 5, addrs 5→7)', { real_move: false })]);
  // d: another bridge ends, and its race hands over at the rule's moment (2 s) and looks 15 s
  // more. 12 s in, the uplink moves (a real move, published): its probe, on the new connection,
  // starts no race while that race runs. The race's record comes 17 s after its own probe.
  const BR2 = 'default_moved=false v4_default=eth0 addrs +0/-2 ifaces=5 (was 6, addrs 7→5) lost=br-9a8b7c6d5e4f';
  L.push(['d', 2000, 'nc', nc('Major', false, BR2, { real_move: false }), 'd2000']);
  L.push(['d', 2000.004, 'probe', { change: BR2 }, 'd2000']);
  const UPLINK = 'default_moved=true v4_default=wlan0 addrs +1/-1 ifaces=5 (was 5, addrs 5→5) lost=eth0';
  L.push(['d', 2012, 'nc', nc('Major', true, UPLINK, { real_move: true }), 'd2012']);
  L.push(['d', 2012.004, 'probe', { change: UPLINK }, 'd2012']);
  L.push(['d', 2017.007, 'race', race('primary', { does: 'act', dial_ms: NUM(300), old: 'ended', exit: 'handover', end_ms: NUM(2003), handover: true, at_ms: NUM(2000), wrong: false, acted: true })]);
  // d: a real move (a lease on another address): the old connection ended at 20 s; its demoted twin a minute on.
  const DHCP = 'default_moved=false v4_default=eth0 addrs +1/-1 ifaces=6 (was 6, addrs 7→7) lost=eth0';
  L.push(['d', 3000, 'nc', nc('Major', true, DHCP, { real_move: true }), 'd3000']);
  L.push(['d', 3000.004, 'probe', { change: DHCP }, 'd3000']);
  L.push(['d', 3020.008, 'race', race('primary', cycled(20001))]);
  L.push(['d', 3060, 'nc', nc('Minor', true, DHCP + ' ' + DEMOTED, { real_move: true })]);
  // s: a WSL host in two orgs, on 0.4.242. Its first race's Major and probe were stored before
  // the window, and the race ran its whole watch.
  const before = -FX_HOURS_BEFORE * 3600;
  const EARLY = 'default_moved=false v4_default=9 addrs +0/-3 ifaces=4 (was 5, addrs 8→5)';
  L.push(['s', before - 26, 'nc', nc242('Major', EARLY), 'early', '0.4.242']);
  L.push(['s', before - 25.996, 'probe', { change: EARLY }, 'early', '0.4.242']);
  L.push(['s', before + 4.007, 'race', race('primary', { old: 'silent', handover: true, at_ms: NUM(2000), wrong: false }), undefined, '0.4.242']);
  // s: a Major as 0.4.242 writes it, with no control_path: probed, and a race answered at 170 ms.
  const S242 = 'default_moved=false v4_default=9 addrs +0/-1 ifaces=5 (was 6, addrs 9→8)';
  L.push(['s', 600, 'nc', nc242('Major', S242), 's600', '0.4.242']);
  L.push(['s', 600.004, 'probe', { change: S242 }, 's600', '0.4.242']);
  L.push(['s', 600.178, 'race', race('primary', answered(170)), 's600', '0.4.242']);
  // s: a line written three hours before the window and uploaded inside it.
  L.push(['s', -3 * 3600 + 120, 'nc', nc242('Minor', 'default_moved=false v4_default=9 addrs +3/-0 ifaces=5 (was 4, addrs 5→8)'), { stored: 1000 }, '0.4.242']);
  // s, updated: the WSL switch ends. Each org's loop probes and races: one old socket's pong
  // answers at 190 ms, the other's connection ends at 20 s. 12 s on, the uplink moves; only the
  // loop whose probe has cleared probes it, and its last race began under 60 s ago.
  const WSL = 'default_moved=false v4_default=9 addrs +0/-3 ifaces=4 (was 5, addrs 8→5) lost=vEthernet (WSL)';
  L.push(['s', 1500, 'nc', nc('Major', false, WSL, { real_move: false }), 's1500']);
  L.push(['s', 1500.004, 'probe', { change: WSL }, 's1500']);
  L.push(['s', 1500.006, 'probe', { change: WSL }, 's1500']);
  L.push(['s', 1500.198, 'race', race('acme', answered(190)), 's1500']);
  const SWAP = 'default_moved=true v4_default=4 addrs +1/-1 ifaces=4 (was 4, addrs 5→5) lost=Wi-Fi';
  L.push(['s', 1512, 'nc', nc('Major', true, SWAP, { real_move: true }), 's1512']);
  L.push(['s', 1512.004, 'probe', { change: SWAP }, 's1512']);
  L.push(['s', 1520.015, 'race', race('primary', cycled(20005))]);
  // s: the switch ends again. One loop's dial fails (a front's 502) and its old socket answers
  // with a frame that is no pong: that race settles 5 s after the frame. Then a hold.
  const WSL2 = 'default_moved=false v4_default=4 addrs +0/-2 ifaces=4 (was 5, addrs 7→5) lost=vEthernet (WSL)';
  L.push(['s', 2400, 'nc', nc('Major', false, WSL2, { real_move: false }), 's2400']);
  L.push(['s', 2400.004, 'probe', { change: WSL2 }, 's2400']);
  L.push(['s', 2400.005, 'probe', { change: WSL2 }, 's2400']);
  L.push(['s', 2400.196, 'race', race('primary', answered(190)), 's2400']);
  L.push(['s', 2405.409, 'race', race('acme', { dial: 'failed', dial_ms: NUM(90), err: 'http', http: NUM(502), old: 'answered', answer_ms: NUM(400), handover: false })]);
  L.push(['s', 2460, 'hold', { org: 'primary', limit: NUM(3), within_s: NUM(600), hold_s: NUM(3600) }]);
  L.push(['s', 2000, 'other', {}]);
  return L;
}

// The lines as batches stamped from `base` (ms), as fixtureLines says.
function fixtureBatches(base) {
  const msgOf = { nc: NC_MSG, route: ROUTE_MSG, probe: PROBE_MSG, race: RACE_MSG, hold: HOLD_MSG, dropped: DROPPED_MSG, other: 'logs upload task spawned (default ON; set ROOMLERD_LOGS_UPLOAD_DISABLED=1 to opt out)' };
  const targetOf = { nc: 'tunnel_core::overlay::netstate', route: 'tunnel_core::overlay::netstate', probe: 'roomlerd::signaling', race: 'roomlerd::handover', hold: 'roomlerd::handover', dropped: 'roomlerd::logs_upload', other: 'roomlerd::app' };
  const batches = [];
  let open = null;
  const close = () => {
    if (open) batches.push(open);
    open = null;
  };
  fixtureLines().forEach(([d, t, kind, fields, how, v]) => {
    const at = base + Math.round(t * 1000);
    const line = { ts: { $date: iso(at) }, level: kind === 'hold' || kind === 'dropped' ? 'WARN' : 'INFO', target: targetOf[kind], msg: msgOf[kind] };
    if (Object.keys(fields).length) line.fields = fields;
    const tag = typeof how === 'string' ? d + ':' + how : null;
    if (!open || open.tag !== tag || tag === null) close();
    if (!open) {
      const stored = how && typeof how === 'object' ? base + how.stored * 1000 : at + 1000;
      const id = 'fe0000000000000000' + (batches.length + 1).toString(16).padStart(6, '0');
      open = { tag, batch: { _id: { $oid: id }, tenant_id: { $oid: FX_TENANT }, source: 'agent', agent_id: { $oid: FX[d].id }, host_id_hash: FX[d].host, agent_version: v || FX[d].v, line_count: 0, created_at: { $date: iso(stored) }, lines: [] } };
    }
    open.batch.lines.push(line);
    open.batch.line_count = open.batch.lines.length;
    // A tagged batch is stored a second after its last line.
    if (tag) open.batch.created_at = { $date: iso(at + 1000) };
    else close();
  });
  close();
  return batches.map((x) => x.batch);
}

// The settings that read that seed: its window around the base, and all four devices.
function fixtureEnv(base, mode) {
  return { NETCHANGE_MODE: mode, NETCHANGE_SINCE: iso(base - FX_HOURS_BEFORE * HOUR), NETCHANGE_UNTIL: iso(base + FX_HOURS_AFTER * HOUR), NETCHANGE_TENANT: FX_TENANT, NETCHANGE_AGENTS: ['w', 'k', 'd', 's'].map((d) => FX[d].id).join(',') };
}

// What `--window` prints: the settings that read the seed on a rehearsal's server, `uri` or the
// placeholder for the port the rehearsal's container was given. Never loopback's port 27017.
function windowLines(base, uri) {
  if (uri !== undefined && namesTheForward(uri)) throw new Error("--uri names loopback's port 27017, where the runner forwards production: a rehearsal's server has a port of its own");
  const e = fixtureEnv(base, 'read');
  return ['NETCHANGE_MODE', 'NETCHANGE_SINCE', 'NETCHANGE_UNTIL', 'NETCHANGE_TENANT', 'NETCHANGE_AGENTS'].map((k) => k + '=' + e[k]).concat('NETCHANGE_URI=' + (uri === undefined ? 'mongodb://127.0.0.1:PORT' : uri));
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
// explain that answers with the plan the pinned index gives. `calls` collects each server call.
function standIn(batches, printed, calls) {
  const seen = calls || [];
  const coll = {
    estimatedDocumentCount: () => {
      seen.push({ call: 'estimatedDocumentCount' });
      return batches.length;
    },
    aggregate: (pipeline, options) => {
      seen.push({ call: 'aggregate', pipeline, options });
      if (JSON.stringify(options.hint) !== JSON.stringify(HINT)) throw new Error('the stand-in holds the pinned index only');
      return serverRows(pipeline, batches);
    },
    explain: (verbosity) => ({
      aggregate: (pipeline, options) => {
        seen.push({ call: 'explain', verbosity, pipeline, options });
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

// The review's cases (PR #4912, round 2): each one a device's lines as the daemon writes them, fed
// through the read as production feeds it, and what the read must say of them. `check(name, got,
// want)` takes `got` as a function, so a case that throws fails alone.
function reviewCases(check) {
  const TEN = 'fedcba98765432100000f00d';
  const A1 = '0123456789abcdef0000a11c';
  const A2 = '0123456789abcdef0000b22d';
  const base = Date.UTC(2026, 11, 8, 10, 0, 0);
  const N = (n) => ({ $numberLong: String(n) });
  let seq = 0;
  const batch = (agent, v, storedMs, lines) => {
    seq++;
    return { _id: { $oid: 'fd00000000000000000' + seq.toString(16).padStart(5, '0') }, tenant_id: { $oid: TEN }, source: 'agent', agent_id: { $oid: agent }, agent_version: v, line_count: lines.length, created_at: { $date: iso(storedMs) }, lines };
  };
  const line = (tMs, msg, fields) => ({ ts: { $date: iso(tMs) }, level: 'INFO', target: 'x', msg, fields });
  const nc = (sev, cp, summary, more) => Object.assign({ severity: sev }, cp === undefined ? {} : { control_path: cp, server_route: false }, { absorbed: N(1), sample_ms: N(3), 'delta.summary': summary }, more || {});
  const race = (org, more) => Object.assign({ org, does: 'shadow', keeps: true, dial: 'ready', dial_ms: N(120), acted: false }, more);
  const answered = (ms) => ({ old: 'answered', answer_ms: N(ms), pong_ms: N(ms), handover: false, at_ms: N(2000) });
  const run = (batches, agents, more, maxRows, calls) => {
    const printed = [];
    const env = Object.assign({ NETCHANGE_MODE: 'read', NETCHANGE_SINCE: iso(base - HOUR), NETCHANGE_UNTIL: iso(base + 3 * HOUR), NETCHANGE_TENANT: TEN, NETCHANGE_AGENTS: agents.join(','), NETCHANGE_URI: STAND_IN }, more || {});
    let threw = null;
    try {
      mongoMain(env, base + 4 * HOUR, standIn(batches.map(fromEjson), printed, calls), maxRows);
    } catch (e) {
      threw = e.message;
    }
    return { out: printed.map((l) => l.replace(/^OUT /, '')), threw };
  };
  const first = (out, start) => out.find((l) => l.startsWith(start)) || '(no such line)';
  // A count the races or probes line gives, by its words; `-` where the line does not say it.
  const count = (l, words) => {
    const m = new RegExp(words + ' (\\d+)').exec(l);
    return m ? m[1] : '-';
  };

  // 1. Finding 1: a device on 0.4.242 races, and its netstate line says no control_path. Its race
  // is counted as unsaid, never as one with control_path=true.
  {
    const S = 'default_moved=false v4_default=12 addrs +0/-2 ifaces=6 (was 7, addrs 11→9)';
    const t = base + 600e3;
    const b = [batch(A1, '0.4.242', t + 1000, [line(t, NC_MSG, nc('Major', undefined, S)), line(t + 4, PROBE_MSG, { change: S }), line(t + 180, RACE_MSG, race('primary', answered(170)))])];
    const r = run(b, [A1]);
    const races = first(r.out, 'races …a11c');
    check('review 1: a 0.4.242 race is not counted with control_path=true', () => count(races, 'with control_path=true') + ' ' + count(races, 'control_path unsaid'), '0 1');
    check('review 1: nor its probe', () => count(first(r.out, 'probes …a11c'), 'with control_path=true') + ' ' + count(first(r.out, 'probes …a11c'), 'control_path unsaid'), '0 1');
    check('review 1: its hour says major_unsaid', () => (/major_on=(\d+) major_unsaid=(\d+)/.exec(first(r.out, 'hour …a11c 2026-12-08T10')) || []).slice(1).join(' '), '0 1');
  }
  // 2. Finding 2: a race at `act` hands over at an off-path Major and logs 17 s after its probe;
  // 12 s in, a real move is published and probed (on the new connection, no race). The race
  // pairs with its own probe, and follows the off-path Major.
  {
    const OFF = 'default_moved=false v4_default=eth0 addrs +0/-1 ifaces=40 (was 41, addrs 52→51) lost=veth3a9f1c2';
    const REAL = 'default_moved=true v4_default=wlan0 addrs +1/-1 ifaces=40 (was 40, addrs 51→51) lost=eth0';
    const t = base + 600e3;
    const b = [
      batch(A1, '0.4.247', t + 1000, [line(t, NC_MSG, nc('Major', false, OFF, { real_move: false })), line(t + 4, PROBE_MSG, { change: OFF })]),
      batch(A1, '0.4.247', t + 13000, [line(t + 12000, NC_MSG, nc('Major', true, REAL, { real_move: true })), line(t + 12004, PROBE_MSG, { change: REAL })]),
      batch(A1, '0.4.247', t + 18000, [line(t + 17007, RACE_MSG, race('primary', { does: 'act', dial_ms: N(300), old: 'ended', exit: 'handover', end_ms: N(2003), handover: true, at_ms: N(2000), wrong: false, acted: true }))]),
    ];
    const r = run(b, [A1]);
    check('review 2: the act race follows the Major that started it', () => count(first(r.out, 'races …a11c'), 'with control_path=false') + ' ' + count(first(r.out, 'races …a11c'), 'with control_path=true'), '1 0');
    check('review 2: its pair line names that Major', () => (/\| Major \S+ s before(?:, by time)?: control_path=(\S+) real_move=(\S+)/.exec(first(r.out, 'pair …a11c')) || []).slice(1).join(' '), 'false false');
    check('review 2: the probe 12 s in starts no race', () => first(r.out, 'probes …a11c').replace(/^.*; /, ''), 'with a race 1, without 1');
  }
  // 3. Finding 2: two org loops at one off-path change; one race settles at 190 ms, the other's
  // connection ends at 20 s. A real move 12 s on is probed by one loop only. Both races follow
  // the off-path Major.
  {
    const OFF = 'default_moved=false v4_default=9 addrs +0/-3 ifaces=4 (was 5, addrs 8→5) lost=vEthernet (WSL)';
    const REAL = 'default_moved=true v4_default=4 addrs +1/-1 ifaces=5 (was 5, addrs 8→8) lost=Wi-Fi';
    const t = base + 900e3;
    const b = [
      batch(A1, '0.4.247', t + 1000, [line(t, NC_MSG, nc('Major', false, OFF, { real_move: false })), line(t + 4, PROBE_MSG, { change: OFF }), line(t + 6, PROBE_MSG, { change: OFF }), line(t + 196, RACE_MSG, race('acme', answered(190)))]),
      batch(A1, '0.4.247', t + 13000, [line(t + 12000, NC_MSG, nc('Major', true, REAL, { real_move: true })), line(t + 12004, PROBE_MSG, { change: REAL })]),
      batch(A1, '0.4.247', t + 21000, [line(t + 20010, RACE_MSG, race('primary', { old: 'ended', exit: 'netchange_probe', end_ms: N(20005), handover: true, at_ms: N(2000), wrong: false }))]),
    ];
    const r = run(b, [A1]);
    check('review 3: both loops follow the off-path Major', () => count(first(r.out, 'races …a11c'), 'with control_path=false') + ' ' + count(first(r.out, 'races …a11c'), 'with control_path=true'), '2 0');
    check('review 3: the slow race pairs with its own probe', () => (/ran (\S+ s), probe (\S+ s) before \| Major \S+ s before(?:, by time)?: control_path=(\S+)/.exec(r.out.filter((l) => l.startsWith('pair …a11c'))[1] || '') || []).slice(1).join(' '), '20.0 s 20.0 s false');
  }
  // 4. Finding 3: a probe names a change whose netstate line the uploader dropped, and an
  // off-path Major 36 s before it is in the read. The race is missing, not off the path, and the
  // drop note says how many lines were dropped in that hour.
  {
    const S1 = 'default_moved=false v4_default=12 addrs +0/-2 ifaces=6 (was 7, addrs 11→9)';
    const S2 = 'default_moved=true v4_default=4 addrs +1/-1 ifaces=6 (was 6, addrs 9→9)';
    const t = base + 600e3;
    const b = [
      batch(A1, '0.4.246', t + 1000, [line(t, NC_MSG, nc('Major', false, S1)), line(t + 4, PROBE_MSG, { change: S1 })]),
      batch(A1, '0.4.246', t + 41000, [line(t + 36004, PROBE_MSG, { change: S2 }), line(t + 36210, RACE_MSG, race('primary', answered(200))), line(t + 40000, DROPPED_MSG, { dropped: N(3) })]),
    ];
    const r = run(b, [A1]);
    const races = first(r.out, 'races …a11c');
    check('review 4: a race whose Major line is missing is not joined to another', () => count(races, 'with control_path=false') + ' ' + count(races, 'missing') + ' ' + count(races, 'by time'), '0 1 0');
    check('review 4: its pair line says so', () => first(r.out, 'pair …a11c').replace(/^.*\| /, ''), 'missing: no Major line says its change');
    check('review 4: the drop note is read, by device and by hour', () => first(r.out, 'dropped …a11c') + ' | ' + (/ dropped=(\d+)$/.exec(first(r.out, 'hour …a11c 2026-12-08T10')) || [])[1], 'dropped …a11c 3 lines dropped on upload, in 1 note | 3');
  }
  // 5. Finding 3: a race whose probe line is not in the read, 0.2 s after an off-path Major. It
  // is missing: every race follows its own probe line.
  {
    const S = 'default_moved=false v4_default=12 addrs +0/-2 ifaces=6 (was 7, addrs 11→9)';
    const t = base + 600e3;
    const b = [batch(A1, '0.4.246', t + 1000, [line(t, NC_MSG, nc('Major', false, S)), line(t + 190, RACE_MSG, race('primary', answered(180)))])];
    const r = run(b, [A1]);
    check('review 5: a race with no probe is missing', () => count(first(r.out, 'races …a11c'), 'with control_path=false') + ' ' + count(first(r.out, 'races …a11c'), 'missing'), '0 1');
  }
  // 6. Finding 5: no interface name leaves, in any line: each prints as its kind.
  {
    const S = 'default_moved=false v4_default=eth0 addrs +0/-4 ifaces=4 (was 6, addrs 9→5) lost=vEthernet (WSL),veth1a2b,+1';
    const S2 = 'default_moved=true v4_default=wlp2s0 addrs +1/-1 ifaces=4 (was 4, addrs 5→5) lost=Wi-Fi';
    const t = base + 600e3;
    const b = [
      batch(A1, '0.4.247', t + 1000, [line(t, NC_MSG, nc('Major', false, S, { real_move: false })), line(t + 4, PROBE_MSG, { change: S }), line(t + 190, RACE_MSG, race('primary', answered(180)))]),
      batch(A1, '0.4.247', t + 301000, [line(t + 300000, NC_MSG, nc('Major', true, S2, { real_move: true })), line(t + 300004, ROUTE_MSG, nc('Minor', true, 'default_moved=false v4_default=tun0 addrs +0/-0 ifaces=4 (was 4, addrs 5→5) server=203.0.113.9 via tun0', { server_route: true }))]),
    ];
    const r = run(b, [A1]);
    const all = r.out.join('\n');
    check('review 6: no interface name leaves', () => String(/vEthernet|veth1a2b|Wi-Fi|wlp2s0|eth0|tun0/.test(all)), 'false');
    check('review 6: lost= prints kinds', () => (/lost=(\S+)/.exec(first(r.out, 'pair …a11c')) || [])[1] + ' | ' + first(r.out, 'lost …a11c'), 'wsl,container,+1 | lost …a11c 2 of 2 netstate lines name an interface: +more=1 container=1 wifi=1 wsl=1');
    check('review 6: v4_default prints its kind', () => r.out.filter((l) => /^(nc|route) /.test(l)).map((l) => (/v4_default=(\S+)/.exec(l) || [])[1]).join(','), 'wired,wifi,tunnel');
  }
  // 7. Finding 6: a device that stored nothing in the window fails visibly.
  {
    const r = run([], [A2]);
    check('review 7: a device with no batch says NO BATCH, and no zero lines', () => r.out.filter((l) => /…b22d/.test(l) && !/^(window|query) /.test(l)).join(' | '), 'NO BATCH …b22d: nothing stored in the window (offline, uploads off, or not the org, device or database meant)');
  }
  // 8. Nit 7: the cap reached on the second device: the first one is folded, and the read stops.
  {
    const t = base + 600e3;
    const b = [];
    for (let i = 0; i < 3; i++) b.push(batch(A1, '0.4.247', t + i * 5000, [line(t + i * 5000 - 100, 'other', {})]));
    for (let i = 0; i < 9; i++) b.push(batch(A2, '0.4.247', t + i * 5000, [line(t + i * 5000 - 100, 'other', {})]));
    const r = run(b, [A1, A2], {}, 5);
    check('review 8: the cap on the second device stops the read after the first is folded', () => (r.threw ? 'threw' : 'ran') + ' | ' + r.out.filter((l) => /^(device|STOPPED|races) /.test(l)).map((l) => l.split(' ').slice(0, 2).join(' ')).join(' | '), 'threw | device …a11c | races …a11c | STOPPED …b22d');
  }
  // 9. Nit 8: each plan line names its device, the blocking sort's too.
  {
    const r = run([], [A1, A2], { NETCHANGE_MODE: 'plan' });
    check('review 9: blocking-sort names its device', () => r.out.filter((l) => l.startsWith('blocking-sort ')).join(' | '), 'blocking-sort …a11c none | blocking-sort …b22d none');
  }
  // 10. Nit 11: stats on loopback's port 27017 (the runner's forward to production) is refused.
  {
    const mode = (uri) => {
      try {
        settingsOf({ NETCHANGE_MODE: 'stats', NETCHANGE_SINCE: iso(base - HOUR), NETCHANGE_UNTIL: iso(base), NETCHANGE_TENANT: TEN, NETCHANGE_AGENTS: A1, NETCHANGE_URI: uri }, base + HOUR);
        return 'taken';
      } catch (e) {
        return 'refused';
      }
    };
    check('review 10: stats refuses the forward to production, and takes a rehearsal port', () => ['mongodb://127.0.0.1:27017', 'mongodb://localhost', 'mongodb://u:p@127.0.0.1:27017/?authSource=admin', 'mongodb://[::1]:27017', ' ', 'mongodb://127.0.0.1:41234'].map(mode).join(' '), 'refused refused refused refused refused taken');
  }
  // 11. Nit 13: --window prints the mode and the URI a rehearsal reads with.
  check('review 11: --window prints NETCHANGE_MODE and NETCHANGE_URI', () => windowLines(base, 'mongodb://127.0.0.1:41234').filter((l) => /^NETCHANGE_(MODE|URI)=/.test(l)).join(' '), 'NETCHANGE_MODE=read NETCHANGE_URI=mongodb://127.0.0.1:41234');
  // 12. What the reads cost stays as it was: each server call carries the hint, 120 s and no disk;
  // the stages are the same, the last $project adds the race's five times and the drop count, and
  // plan mode explains once a device and reads nothing.
  {
    const calls = [];
    run([], [A1], {}, undefined, calls);
    const planned = [];
    run([], [A1, A2], { NETCHANGE_MODE: 'plan' }, undefined, planned);
    const q = calls.find((c) => c.call === 'aggregate');
    check('review 12: one read a device, on the hint, 120 s and no disk', () => calls.map((c) => c.call).join(',') + ' ' + JSON.stringify(q.options), 'estimatedDocumentCount,aggregate {"maxTimeMS":120000,"allowDiskUse":false,"hint":{"tenant_id":1,"agent_id":1,"created_at":-1}}');
    check('review 12: the stages are the same six', () => q.pipeline.map((s) => Object.keys(s)[0]).join(','), '$match,$sort,$project,$unwind,$project,$limit');
    check('review 12: the last $project adds the race times and the drop count', () => Object.keys(q.pipeline[4].$project.f).filter((k) => /_ms$|^dropped$/.test(k)).join(','), 'dial_ms,answer_ms,pong_ms,end_ms,at_ms,dropped');
    check('review 12: plan mode explains once a device and reads nothing', () => planned.map((c) => c.call + (c.verbosity ? '(' + c.verbosity + ')' : '')).join(','), 'estimatedDocumentCount,explain(queryPlanner),explain(queryPlanner)');
  }

  // The second review's cases (round 3).
  const OFF = 'default_moved=false v4_default=12 addrs +0/-2 ifaces=6 (was 7, addrs 11→9)';
  const REAL = 'default_moved=true v4_default=4 addrs +1/-1 ifaces=6 (was 6, addrs 9→9)';
  const silent = { old: 'silent', handover: true, at_ms: N(2000), wrong: false };
  // 13. N-1, its case C2: the race's own probe line was dropped on upload, and another Major's probe was written 1.5 s
  // after the race began. A probe written after its race began is never its own: the race is missing.
  {
    const t = base + 600e3;
    const b = [
      batch(A1, '0.4.247', t + 1000, [line(t, NC_MSG, nc('Major', false, OFF, { real_move: false }))]),
      batch(A1, '0.4.247', t + 3000, [line(t + 1500, NC_MSG, nc('Major', true, REAL, { real_move: true })), line(t + 1504, PROBE_MSG, { change: REAL })]),
      batch(A1, '0.4.247', t + 31000, [line(t + 4 + 30000, RACE_MSG, race('primary', silent)), line(t + 30500, DROPPED_MSG, { dropped: N(1) })]),
    ];
    const r = run(b, [A1]);
    const races = first(r.out, 'races …a11c');
    check('review C2: a probe written 1.5 s after the race began is not its own', () => count(races, 'with control_path=true') + ' ' + count(races, 'missing'), '0 1');
    check('review C2: its pair line says why', () => first(r.out, 'pair …a11c').replace(/^.*\| /, ''), 'missing: no probe line in the 2 s before its start');
    check('review C2: that probe started no race', () => first(r.out, 'probes …a11c').replace(/^.*; /, ''), 'with a race 0, without 1');
  }
  // 14. N-1: the window's edges, by how far the race's start (as its record gives it) is after its probe: 2 s pairs,
  // 2.001 s does not (a send that slow); 0.25 s before the probe pairs (the clock's slew), 0.251 s before does not.
  {
    const edge = (gap) => {
      const t = base + 600e3;
      const b = [batch(A1, '0.4.247', t + 33000, [line(t, NC_MSG, nc('Major', false, OFF, { real_move: false })), line(t + 4, PROBE_MSG, { change: OFF }), line(t + 4 + gap + 30000, RACE_MSG, race('primary', silent))])];
      const races = first(run(b, [A1]).out, 'races …a11c');
      return gap + ':' + count(races, 'with control_path=false') + '/' + count(races, 'missing');
    };
    check('review N-1: a probe from 2 s before the start to 0.25 s after it', () => [2000, 2001, -250, -251].map(edge).join(' '), '2000:1/0 2001:0/1 -250:1/0 -251:0/1');
  }
  // 15. N-5: stats refuses loopback's port 27017 in every spelling the second review listed, and their kin, and takes
  // a rehearsal's port, on loopback or not.
  {
    const stats = (uri) => {
      try {
        settingsOf({ NETCHANGE_MODE: 'stats', NETCHANGE_SINCE: iso(base - HOUR), NETCHANGE_UNTIL: iso(base), NETCHANGE_TENANT: TEN, NETCHANGE_AGENTS: A1, NETCHANGE_URI: uri }, base + HOUR);
        return 'taken';
      } catch (e) {
        return 'refused';
      }
    };
    const loopback = [
      'mongodb://[::ffff:127.0.0.1]',
      'mongodb://0',
      'mongodb://localhost.localdomain',
      'mongodb://ip6-localhost',
      'mongodb://%2Ftmp%2Fmongodb-27017.sock',
      'mongodb://[::ffff:7f00:1]:27017',
      'mongodb://[0:0:0:0:0:0:0:1]',
      'mongodb://[::]',
      'mongodb://[::127.0.0.1]',
      'mongodb://[::1%25lo]',
      'mongodb://0.0',
      'mongodb://2130706433',
      'mongodb://0x7f.1',
      'mongodb://0177.0.0.1:27017',
      'mongodb://ip6-loopback',
      'mongodb://localhost6.localdomain6',
      'mongodb://db.localhost',
      'mongodb://LOCALHOST.:27017',
      'mongodb://%6c%6fcalhost',
      'mongodb:///tmp/mongodb-27017.sock',
      'mongodb://u:p@ss@127.0.0.1',
      'mongodb://rehearsal.example.org:41234,127.0.0.1',
      'mongodb+srv://cluster.example.org',
    ];
    check('review N-5: stats refuses every spelling of the forward', () => loopback.filter((u) => stats(u) !== 'refused').join(' ') || 'all refused', 'all refused');
    check('review N-5: and takes a rehearsal', () => ['mongodb://127.0.0.1:41234', 'mongodb://[::1]:41234', 'mongodb://localhost:41234/?directConnection=true', 'mongodb://u:p@10.0.0.7:27017/?authSource=admin', 'mongodb://rehearsal.example.org'].map(stats).join(' '), 'taken taken taken taken taken');
  }
}

function selfTest() {
  let bad = 0;
  let n = 0;
  // `got` is a value, or a function that gives one: a function that throws fails its check alone.
  const check = (name, got, want) => {
    n++;
    let value;
    try {
      value = typeof got === 'function' ? got() : got;
    } catch (e) {
      value = 'threw: ' + e.message;
    }
    if (value === want) return;
    bad++;
    console.log('FAIL ' + name + '\n  got:  ' + value + '\n  want: ' + want);
  };
  const lineOf = (out, start) => out.find((l) => l.startsWith(start)) || '(no such line)';
  const pairs = (out, label) => out.filter((l) => l.startsWith('pair ' + label));
  const base = Date.UTC(2026, 11, 8, 10, 0, 0);
  const env = Object.assign(fixtureEnv(base, 'read'), { NETCHANGE_URI: STAND_IN });
  const seed = fixtureBatches(base).map(fromEjson);
  const printed = [];
  mongoMain(env, base + 4 * HOUR, standIn(seed, printed));
  const out = printed.map((l) => l.replace(/^OUT /, ''));

  // The window and the devices.
  check('the window', lineOf(out, 'window '), 'window 2026-12-08T09:00:00.000Z to 2026-12-08T13:00:00.000Z (4.0 h) devices …a11c,…b22d,…c33e,…d44f mode read');
  check('the size first', out[0], 'est-batches ' + seed.length);
  check('one query a device, each folded right after it', out.filter((l) => /^(query|device) /.test(l)).map((l) => l.split(' ')[0]).join(','), 'query,device,query,device,query,device,query,device');
  // w: three off-path Majors and their races, a roam, a Major whose line was dropped, a real move and a lookup-only move.
  check('w: the device', lineOf(out, 'device …a11c'), 'device …a11c batches 19 versions 0.4.246=19 lines nc=12 route=1 probe=8 race=7 hold=0 drop_notes=1 loops 1 outside-the-hours 0');
  check('w: AC1', lineOf(out, 'races …a11c'), 'races …a11c 7: after a Major with control_path=false 3, with control_path=true 3, control_path unsaid 0, missing 1; joined by summary 6, by time 0; real_move true 0, false 0, unsaid 6');
  check('w: probes', lineOf(out, 'probes …a11c'), 'probes …a11c 8: after a Major with control_path=false 4, with control_path=true 3, control_path unsaid 0, missing 1; with a race 7, without 1');
  check('w: the drop note', lineOf(out, 'dropped …a11c'), 'dropped …a11c 3 lines dropped on upload, in 1 note');
  check('w: gaps', lineOf(out, 'gaps …a11c'), 'gaps …a11c published Majors off the control path 4, seconds between them p10 420 p50 420 p90 585 max 585');
  check('w: the commonest shapes', out.filter((l) => l.startsWith('shape …a11c')).slice(0, 2).join(' | '), 'shape …a11c n=4 Major control_path=false real_move=- demoted=no ifaces=-1 addrs=+0/-2 server_route=false default_moved=false lost=- | shape …a11c n=4 Minor control_path=false real_move=- demoted=no ifaces=+1 addrs=+2/-0 server_route=false default_moved=false lost=-');
  check('w: no line names a lost interface before #4908', String(out.some((l) => l.startsWith('lost …a11c'))), 'false');
  check('w: an off-path race, answered at 180 ms', pairs(out, '…a11c')[0], 'pair …a11c 2026-12-08T10:05:00.188Z loop1 shadow dial=ready old=answered handover=false acted=false | ran 0.2 s, probe 0.2 s before | Major 0.2 s before: control_path=false real_move=- ifaces=-1 addrs=+0/-2 lost=-');
  check('w: the roam, ended at 20 s', pairs(out, '…a11c')[3], 'pair …a11c 2026-12-08T10:28:40.010Z loop1 shadow dial=ready old=ended handover=true acted=false | ran 20.0 s, probe 20.0 s before | Major 20.0 s before: control_path=true real_move=- ifaces=0 addrs=+1/-1 lost=-');
  check('w: the race whose Major line was dropped', pairs(out, '…a11c')[4], 'pair …a11c 2026-12-08T10:29:21.210Z loop1 shadow dial=ready old=answered handover=false acted=false | ran 0.2 s, probe 0.2 s before | missing: no Major line says its change');
  check('w: the real move', pairs(out, '…a11c')[5], 'pair …a11c 2026-12-08T10:40:20.012Z loop1 shadow dial=ready old=ended handover=true acted=false | ran 20.0 s, probe 20.0 s before | Major 20.0 s before: control_path=true real_move=- ifaces=0 addrs=+1/-1 lost=-');
  check('w: the lookup-only move, silent to the end of the watch', pairs(out, '…a11c')[6], 'pair …a11c 2026-12-08T11:10:30.007Z loop1 shadow dial=ready old=silent handover=true acted=false | ran 30.0 s, probe 30.0 s before | Major 30.0 s before: control_path=true real_move=- ifaces=+1 addrs=+1/-0 lost=-');
  check('w: an hour', lineOf(out, 'hour …a11c 2026-12-08T10'), 'hour …a11c 2026-12-08T10 batches=14 nc=10 major_off=4 major_on=2 major_unsaid=0 minor=4 demoted=0 route=0 probe=7 race=6 hold=0 dropped=3');
  check('w: the next hour', lineOf(out, 'hour …a11c 2026-12-08T11'), 'hour …a11c 2026-12-08T11 batches=5 nc=2 major_off=0 major_on=1 major_unsaid=0 minor=1 demoted=0 route=1 probe=1 race=1 hold=0 dropped=0');
  check('w: an hour with no batch says so', lineOf(out, 'hour …a11c 2026-12-08T09'), 'hour …a11c 2026-12-08T09 batches=0 nc=0 major_off=0 major_on=0 major_unsaid=0 minor=0 demoted=0 route=0 probe=0 race=0 hold=0 dropped=0');
  check('w: every hour of the window, and no other', out.filter((l) => l.startsWith('hour …a11c')).map((l) => l.split(' ')[2].slice(11)).join(','), '09,10,11,12');
  check('w: absorbed', lineOf(out, 'absorbed …a11c'), 'absorbed …a11c over 12 netstate lines p50 1 p90 1 max 1');
  check('w: the route line, listed with its server note', lineOf(out, 'route …a11c'), 'route …a11c 2026-12-08T11:15:00.000Z Minor control_path=true real_move=- demoted=no ifaces=0 addrs=+0/-0 server_route=true absorbed=0 default_moved=false v4_default=31 server=yes after=300s lost=-');
  // k: a node that starts no race, its demotion, and its veths by kind.
  check('k: the device', lineOf(out, 'device …b22d'), 'device …b22d batches 5 versions 0.4.247=5 lines nc=4 route=0 probe=2 race=0 hold=0 drop_notes=0 loops 0 outside-the-hours 0');
  check('k: no race', lineOf(out, 'races …b22d'), 'races …b22d 0: after a Major with control_path=false 0, with control_path=true 0, control_path unsaid 0, missing 0; joined by summary 0, by time 0; real_move true 0, false 0, unsaid 0');
  check('k: probes no race follows', lineOf(out, 'probes …b22d'), 'probes …b22d 2: after a Major with control_path=false 2, with control_path=true 0, control_path unsaid 0, missing 0; with a race 0, without 2');
  check('k: the interfaces that lost an address, by kind', lineOf(out, 'lost …b22d'), 'lost …b22d 3 of 4 netstate lines name an interface: container=4 +more=1');
  check('k: a demoted Major, lost= read before the suffix', lineOf(out, 'nc …b22d 2026-12-08T10:10:40'), 'nc …b22d 2026-12-08T10:10:40.000Z Minor control_path=false real_move=false demoted=yes ifaces=-1 addrs=+0/-1 server_route=false absorbed=1 default_moved=false v4_default=wired after=40s lost=container');
  check('k: the demotion counted in its hour', lineOf(out, 'hour …b22d 2026-12-08T10'), 'hour …b22d 2026-12-08T10 batches=5 nc=4 major_off=2 major_on=0 major_unsaid=0 minor=2 demoted=1 route=0 probe=2 race=0 hold=0 dropped=0');
  // d: at act, a race that hands over and outlives a probe written 12 s into it.
  check('d: AC1', lineOf(out, 'races …c33e'), 'races …c33e 3: after a Major with control_path=false 2, with control_path=true 1, control_path unsaid 0, missing 0; joined by summary 3, by time 0; real_move true 1, false 2, unsaid 0');
  check('d: probes', lineOf(out, 'probes …c33e'), 'probes …c33e 4: after a Major with control_path=false 2, with control_path=true 2, control_path unsaid 0, missing 0; with a race 3, without 1');
  check('d: the bridge', pairs(out, '…c33e')[0], 'pair …c33e 2026-12-08T10:20:00.187Z loop1 shadow dial=ready old=answered handover=false acted=false | ran 0.2 s, probe 0.2 s before | Major 0.2 s before: control_path=false real_move=false ifaces=-1 addrs=+0/-2 lost=container');
  check('d: the hand-over pairs with its own probe, not the one 12 s in', pairs(out, '…c33e')[1], 'pair …c33e 2026-12-08T10:33:37.007Z loop1 act dial=ready old=ended handover=true acted=true | ran 17.0 s, probe 17.0 s before | Major 17.0 s before: control_path=false real_move=false ifaces=-1 addrs=+0/-2 lost=container');
  check('d: a real move', pairs(out, '…c33e')[2], 'pair …c33e 2026-12-08T10:50:20.008Z loop1 shadow dial=ready old=ended handover=true acted=false | ran 20.0 s, probe 20.0 s before | Major 20.0 s before: control_path=true real_move=true ifaces=0 addrs=+1/-1 lost=wired');
  check('d: lost by kind', lineOf(out, 'lost …c33e'), 'lost …c33e 5 of 6 netstate lines name an interface: wired=3 container=2');
  // s: 0.4.242 lines, two loops, a race whose lines are before the window, a hold, and a late line.
  check('s: the device', lineOf(out, 'device …d44f'), 'device …d44f batches 10 versions 0.4.242=3 0.4.247=7 lines nc=5 route=0 probe=6 race=6 hold=1 drop_notes=0 loops 2 outside-the-hours 1');
  check('s: AC1', lineOf(out, 'races …d44f'), 'races …d44f 6: after a Major with control_path=false 4, with control_path=true 0, control_path unsaid 1, missing 1; joined by summary 5, by time 0; real_move true 0, false 4, unsaid 1');
  check('s: probes', lineOf(out, 'probes …d44f'), 'probes …d44f 6: after a Major with control_path=false 4, with control_path=true 1, control_path unsaid 1, missing 0; with a race 5, without 1');
  check('s: a race whose probe is before the window', pairs(out, '…d44f')[0], 'pair …d44f 2026-12-08T09:00:04.007Z loop1 shadow dial=ready old=silent handover=true acted=false | ran 30.0 s, probe none | missing: no probe line in the 2 s before its start');
  check('s: a 0.4.242 race, control_path unsaid', pairs(out, '…d44f')[1], 'pair …d44f 2026-12-08T10:10:00.178Z loop1 shadow dial=ready old=answered handover=false acted=false | ran 0.2 s, probe 0.2 s before | Major 0.2 s before: control_path=- real_move=- ifaces=-1 addrs=+0/-1 lost=-');
  check('s: the slow loop pairs with its own probe, not the one 12 s in', pairs(out, '…d44f')[3], 'pair …d44f 2026-12-08T10:25:20.015Z loop1 shadow dial=ready old=ended handover=true acted=false | ran 20.0 s, probe 20.0 s before | Major 20.0 s before: control_path=false real_move=false ifaces=-1 addrs=+0/-3 lost=wsl');
  check('s: a frame with no pong, 5 s on', pairs(out, '…d44f')[5], 'pair …d44f 2026-12-08T10:40:05.409Z loop2 shadow dial=failed old=answered handover=false acted=false | ran 5.4 s, probe 5.4 s before | Major 5.4 s before: control_path=false real_move=false ifaces=-1 addrs=+0/-2 lost=wsl');
  check('s: holds', lineOf(out, 'holds …d44f'), 'holds …d44f 1');
  check('s: the hour of the 0.4.242 Major, and the late line counted outside the hours', lineOf(out, 'hour …d44f 2026-12-08T10'), 'hour …d44f 2026-12-08T10 batches=9 nc=4 major_off=2 major_on=1 major_unsaid=1 minor=0 demoted=0 route=0 probe=6 race=5 hold=1 dropped=0');
  check('s: the race at the window start, in its hour', lineOf(out, 'hour …d44f 2026-12-08T09'), 'hour …d44f 2026-12-08T09 batches=1 nc=0 major_off=0 major_on=0 major_unsaid=0 minor=0 demoted=0 route=0 probe=0 race=1 hold=0 dropped=0');

  // What leaves: no id, no address, no org's label, no interface's name, and no line a kit keeps as a record's.
  const all = printed.join('\n');
  check('no 24-hex id leaves', String(/[0-9a-fA-F]{24}/.test(all)), 'false');
  check('no IPv4 address leaves', String(/203\.0\.113\.7/.test(all)), 'false');
  check('no IPv6 address leaves', String(/2001:db8/.test(all)), 'false');
  check('no org label leaves', String(/primary|acme/.test(all)), 'false');
  check("no interface's name leaves", String(/vEthernet|Wi-Fi|veth[0-9a-f]|br-[0-9a-f]|kube-ipvs|wlan0|eth0/.test(all)), 'false');
  check('no race or hold line, as a kit keeps those', String(/^OUT (race|hold) /m.test(all)), 'false');
  // The kit cuts each line at 260 bytes: the seed's lines, and lines of the longest words each kind can hold.
  const bytes = (l) => Buffer.byteLength(l, 'utf8');
  check('every line is short enough for a kit', String(Math.max(...printed.map(bytes)) <= 260), 'true');
  check('and the longest a line can hold', () => {
    const at = (sec) => new Date(base + sec * 1000);
    const LONG = 'default_moved=true v4_default=vEthernet (WSL) addrs +12/-34 ifaces=40 (was 52, addrs 123→99) server=203.0.113.9 via 12 lan_capture=clear lost=vEthernet (WSL (Hyper-V firewall)),veth1a2b3c4d,+17';
    const row = (sec, k, fl) => ({ b: 'b' + sec, c: at(sec + 1), v: '0.4.247', t: at(sec), k, f: fl });
    const rows = [
      row(600, 'nc', { severity: 'Major', control_path: false, real_move: false, server_route: false, absorbed: 12345, summary: LONG }),
      row(600.004, 'probe', { change: LONG }),
      row(615.004, 'race', { org: 'o2', does: 'shadow', dial: 'timeout', dial_ms: 10000, old: 'answered', answer_ms: 10000, pong_ms: 15000, handover: false, acted: false }),
      row(700, 'nc', { severity: 'Minor', control_path: false, real_move: false, server_route: false, absorbed: 12345, summary: LONG + ' ' + DEMOTED }),
      row(800, 'race', { org: 'o1', does: 'shadow', dial: 'timeout', dial_ms: 10000, old: 'answered', answer_ms: 10000, handover: false, acted: false }),
    ];
    const most = Math.max(...foldDevice('…ab12~2', rows, { since: base, until: base + HOUR }).map((l) => bytes('OUT ' + l)));
    return most <= 260 ? 'at most 260' : most + ' bytes';
  }, 'at most 260');
  check('a word such as constructor counts as itself', () => {
    const at = (sec) => new Date(base + sec * 1000);
    const rows = [{ b: 'b1', c: at(601), v: 'constructor', t: at(600), k: 'race', f: { org: 'constructor', does: 'shadow', dial: 'ready', dial_ms: 120, old: 'silent', handover: true, acted: false } }];
    const o = foldDevice('…x', rows, { since: base, until: base + HOUR });
    return [o[0].split(' versions ')[1].split(' ')[0], (/ (loop\S+) /.exec(o.find((l) => l.startsWith('pair ')) || '') || [])[1]].join(' ');
  }, 'constructor=1 loop1');
  check('scrub: an IPv6 server note', scrub('server=2001:db8:0:1::7 via 31'), 'server=<ip> via 31');
  check('scrub: an IPv6 with no letter and no ::', scrub('x 2001:1234:5678:9:1:2:3:4 y'), 'x <ip> y');
  check('scrub: an IPv4 with a port and a prefix', scrub('203.0.113.7:443 10.0.0.0/8'), '<ip> <ip>');
  check('scrub: a clock time stays', scrub('2026-12-08T10:05:30.200Z 10:05'), '2026-12-08T10:05:30.200Z 10:05');
  check('scrub: an id', scrub('agent 0123456789abcdef0000A11C'), 'agent …a11c');
  check('labels: two devices with one last 4', labelsOf(['aaaaaaaaaaaaaaaaaaaa0001', 'bbbbbbbbbbbbbbbbbbbb0001']).join(','), '…0001,…0001~2');
  check('kinds: one name of each', ['vEthernet (WSL)', 'vEthernet (Default Switch)', 'veth3a9f1c2', 'br-1f2e3d4c5b6a', 'docker0', 'cali12ab', 'flannel.1', 'kube-ipvs0', 'tun0', 'utun3', 'wg0', 'roomler0', 'Contoso VPN', 'Wi-Fi 2', 'wlp2s0', 'WLAN', 'Ethernet 3', 'enp0s31f6', 'eth0', 'lo', "Ann's Phone"].map(kindOf).join(','), 'wsl,wsl,container,container,container,container,container,container,tunnel,tunnel,tunnel,tunnel,tunnel,wifi,wifi,wifi,wired,wired,wired,other,other');
  check('kinds: an index stays a number, the rest of lost= stays a count', ifaceWord('12') + ' ' + ifaceWord('eth0') + ' ' + lostWord('vEthernet (WSL),veth1a2b,+3'), '12 wired wsl,container,+3');

  // The summary as each build writes it.
  const p = parseSummary('default_moved=false v4_default=eth0 addrs +0/-4 ifaces=37 (was 39, addrs 51→47) lost=kube-ipvs0,veth0c1d2e3,+1 ' + DEMOTED);
  check('summary: counts, lost and the demotion', [p.added, p.removed, p.ifaces, p.was, p.before, p.after, p.lost, p.demoted].join(' '), '0 4 37 39 51 47 kube-ipvs0,veth0c1d2e3,+1 true');
  check('summary: an interface with a space in its name', parseSummary('default_moved=false v4_default=9 addrs +0/-3 ifaces=4 (was 5, addrs 8→5) lost=vEthernet (WSL),veth1a2b').lost, 'vEthernet (WSL),veth1a2b');
  check('summary: 0.4.246 names nothing', String(parseSummary(OFF7).lost), 'null');
  check('summary: an uplink note and a capture', JSON.stringify(((s) => [s.v4_default, s.capture, s.added])(parseSummary('default_moved=true v4_default=31 uplink=4 addrs +1/-0 ifaces=8 (was 7, addrs 11→12) lan_capture=10.0.0.0/8 via Ethernet'))), '["31","on",1]');
  check('summary: none', String(parseSummary(undefined)), 'null');
  // The three summaries netstate.rs's test writes and pins to this file, as the read takes them.
  const named2 = parseSummary(SUMMARY_LOST);
  check('summary as netstate writes it: lost= names two and counts the rest', [named2.default_moved, named2.v4_default, named2.added, named2.removed, named2.ifaces, named2.was, named2.before, named2.after, named2.lost, lostWord(named2.lost), named2.demoted].join(' | '), 'false | eth0 | 0 | 4 | 3 | 6 | 8 | 4 | vEthernet (WSL),veth1a2b,+1 | wsl,container,+1 | false');
  const damped = parseSummary(SUMMARY_DEMOTED);
  check("summary as netstate writes it: lost= before the demotion's suffix, after a capture", [damped.removed, damped.ifaces, damped.was, damped.capture, damped.lost, damped.demoted, damped.server].join(' | '), '1 | 2 | 3 | on | veth5e6f | true | false');
  const routed = parseSummary(SUMMARY_ROUTE);
  check('summary as netstate writes it: the route to the server alone', [routed.server, String(routed.lost), routed.demoted, routed.added, routed.removed, routed.capture].join(' | '), 'true | null | false | 0 | 0 | -');
  check('summary as netstate writes it: the three as the read prints them', () => {
    const at = (sec) => new Date(base + sec * 1000);
    const row = (sec, k, sev, flags, summary) => ({ b: 'b' + sec, c: at(sec + 1), v: '0.4.247', t: at(sec), k, f: { severity: sev, control_path: flags[0], real_move: flags[1], server_route: flags[2], absorbed: 0, summary } });
    const rows = [row(600, 'nc', 'Major', [false, false, false], SUMMARY_LOST), row(601, 'nc', 'Minor', [false, false, false], SUMMARY_DEMOTED), row(602, 'route', 'Minor', [true, true, true], SUMMARY_ROUTE)];
    return foldDevice('…x', rows, { since: base, until: base + HOUR })
      .filter((l) => /^(nc|route|lost) /.test(l))
      .map((l) => l.replace(/ \S+Z /, ' '))
      .join(' | ');
  }, 'lost …x 2 of 2 netstate lines name an interface: container=2 +more=1 wsl=1 | nc …x Major control_path=false real_move=false demoted=no ifaces=-3 addrs=+0/-4 server_route=false absorbed=0 default_moved=false v4_default=wired after=- lost=wsl,container,+1 | nc …x Minor control_path=false real_move=false demoted=yes ifaces=-1 addrs=+0/-1 server_route=false absorbed=0 default_moved=false v4_default=wired lan_capture=on after=1s lost=container | route …x Minor control_path=true real_move=true demoted=no ifaces=0 addrs=+0/-0 server_route=true absorbed=0 default_moved=false v4_default=wired server=yes after=1s lost=-');

  // How long a race ran, by each of the rule's ways to settle it.
  const L = (n) => ({ toNumber: () => n });
  check('ran: a pong settles it at once', raceRanMs({ dial_ms: L(120), answer_ms: L(180), pong_ms: L(180) }), 180);
  check('ran: never while the dial is out', raceRanMs({ dial_ms: L(10000), answer_ms: L(400) }), 10000);
  check('ran: a frame with no pong, its grace on', raceRanMs({ dial_ms: L(90), answer_ms: L(400) }), 5400);
  check('ran: an end settles it at once', raceRanMs({ dial_ms: L(250), end_ms: L(20003) }), 20003);
  check('ran: silence, the whole watch', raceRanMs({ dial_ms: L(120) }), WATCH_MS);
  check('ran: a hand-over looks 15 s past the rule', raceRanMs({ dial_ms: L(300), at_ms: L(2000), end_ms: L(2003), acted: true }), 17000);
  check('ran: a hand-over whose old socket answers ends its look', raceRanMs({ dial_ms: L(300), at_ms: L(2000), answer_ms: L(4000), pong_ms: L(4000), acted: true }), 4000);
  check('ran: a record with no dial', String(raceRanMs({ answer_ms: L(180) })), 'null');
  check('ran: never past its bound', String(Math.max(raceRanMs({ dial_ms: L(10000), answer_ms: L(29999) }), raceRanMs({ dial_ms: L(5000), at_ms: L(10000), acted: true })) <= SETTLES_WITHIN_MS), 'true');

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
  check('the filter takes each kind and nothing else', takes(ANY_KIND, [NC_MSG, ROUTE_MSG, PROBE_MSG, RACE_MSG, HOLD_MSG, DROPPED_MSG, 'x ' + NC_MSG, 'netstate: network monitor up (one OS registration, process-wide)', 'control WS unresponsive after a MAJOR network change — cycling now', 'MAJOR network change — probing', 'log upload task spawned (default ON; set ROOMLERD_LOGS_UPLOAD_DISABLED=1 to opt out)']), 'true true true true true true false false false false false');
  check('each kind by its own pattern', KINDS.map((k) => takes(k[1], [NC_MSG, ROUTE_MSG, PROBE_MSG, RACE_MSG, HOLD_MSG, DROPPED_MSG])).join(' | '), ['true false false false false false', 'false true false false false false', 'false false true false false false', 'false false false true false false', 'false false false false true false', 'false false false false false true'].join(' | '));
  check('the summary by its whole name, not a path', JSON.stringify(q[4].$project.f.summary), JSON.stringify({ $getField: { field: 'delta.summary', input: '$lines.fields' } }));
  check('every other field a field of the line', String(Object.keys(q[4].$project.f).filter((k) => k !== 'summary').every((k) => q[4].$project.f[k] === '$lines.fields.' + k)), 'true');
  check('and nothing else leaves but the batch, its store time, its version and the line time and kind', Object.keys(q[4].$project).join(','), 'b,c,v,t,k,f');
  // The dotted path the summary must not be read by: on the server, as here, it reads nothing.
  const dotted = serverRows([{ $project: { s: '$lines.fields.delta.summary', g: { $getField: { field: 'delta.summary', input: '$lines.fields' } } } }], [{ lines: { fields: { 'delta.summary': 'x' } } }]);
  check('a dotted path reads no summary, $getField does', JSON.stringify(dotted), '[{"g":"x"}]');
  check('a stage the stand-in does not know fails', () => {
    try {
      serverRows([{ $group: { _id: null } }], []);
      return 'no';
    } catch (e) {
      return 'yes';
    }
  }, 'yes');

  // The plan: on the pinned index, a sort that blocks, a collection scan.
  const planned = [];
  mongoMain(Object.assign({}, env, { NETCHANGE_MODE: 'plan' }), base + 4 * HOUR, standIn(seed, planned));
  check('plan: the index, and nothing read', planned.filter((l) => /^OUT (plan|blocking)/.test(l)).slice(0, 3).join(' | '), 'OUT plan …a11c PROJECTION_DEFAULT <- FETCH <- IXSCAN(tenant_id_1_agent_id_1_created_at_-1, backward) | OUT blocking-sort …a11c none | OUT plan-index …a11c tenant_id_1_agent_id_1_created_at_-1 ixscan=true sort-stage=false collscan=false');
  check('plan: one a device, and the last line says nothing was read', planned.filter((l) => l.startsWith('OUT plan-index ')).length + ' ' + planned[planned.length - 1], '4 OUT plan-ran nothing: no line read');
  const scanOf = (inner, more) => ({ stages: [{ $cursor: { queryPlanner: { winningPlan: inner, rejectedPlans: [{ stage: 'COLLSCAN' }] } } }].concat(more || []) });
  const ix = { stage: 'FETCH', inputStage: { stage: 'IXSCAN', indexName: HINT_NAME, direction: 'backward' } };
  check('plan: a SORT stage blocks', planLines('…x', scanOf({ stage: 'SORT', inputStage: ix }), false).slice(1).join(' | '), 'blocking-sort …x YES | plan-index …x tenant_id_1_agent_id_1_created_at_-1 ixscan=true sort-stage=true collscan=false');
  check('plan: a $sort left in the pipeline blocks', planLines('…x', scanOf(ix, [{ $sort: { sortKey: { created_at: 1 } } }]), false)[1], 'blocking-sort …x YES');
  check('plan: a collection scan says so', planLines('…x', scanOf({ stage: 'COLLSCAN' }), false)[2], 'plan-index …x none ixscan=false sort-stage=false collscan=true');
  check('plan: a rejected plan is not read', planLines('…x', scanOf(ix), false).join(' | '), 'plan …x FETCH <- IXSCAN(tenant_id_1_agent_id_1_created_at_-1, backward) | blocking-sort …x none | plan-index …x tenant_id_1_agent_id_1_created_at_-1 ixscan=true sort-stage=false collscan=false');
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
  check('a device over the cap stops the read', threw + ' | ' + capped.filter((l) => /^OUT (STOPPED|device|races) /.test(l)).join(' | '), 'yes | OUT STOPPED …a11c its window holds over 5 rows: it is not folded, and no device after it is read. Narrow the window and read again');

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
  const ncFields = ej.find((b) => b.lines[0].msg === NC_MSG && b.agent_version === '0.4.246').lines[0].fields;
  check('the seed: the summary under its dotted name, numbers as int64', Object.keys(ncFields).join(',') + ' ' + JSON.stringify(ncFields.absorbed), 'severity,control_path,server_route,absorbed,sample_ms,delta.summary {"$numberLong":"1"}');
  const old = ej.find((b) => b.agent_version === '0.4.242' && b.lines[0].msg === NC_MSG).lines[0].fields;
  check('the seed: 0.4.242 writes no control_path and no server_route', Object.keys(old).join(','), 'severity,absorbed,sample_ms,delta.summary');
  check('the seed: one batch can hold several lines, and its count says so', JSON.stringify(ej[0].lines.map((l) => l.target)) + ' ' + ej[0].line_count, '["tunnel_core::overlay::netstate","roomlerd::app","roomlerd::signaling","roomlerd::handover"] 4');
  check('the seed: a batch stored before the window, which the read never sees', String(ej.some((b) => Date.parse(b.created_at.$date) < base - HOUR)), 'true');
  check('the seed: every race starts within 10 ms of its own probe', () => {
    const lines = [];
    ej.forEach((b) => b.lines.forEach((l) => lines.push({ d: b.agent_id.$oid, t: Date.parse(l.ts.$date), msg: l.msg, f: fromEjson(l.fields || {}) })));
    return lines.filter((l) => l.msg === RACE_MSG).every((r) => lines.some((p) => p.d === r.d && p.msg === PROBE_MSG && Math.abs(r.t - raceRanMs(r.f) - p.t) <= 10)) ? 'yes' : 'no';
  }, 'yes');
  check('--window, its six settings', windowLines(base).map((l) => l.split('=')[0]).join(','), 'NETCHANGE_MODE,NETCHANGE_SINCE,NETCHANGE_UNTIL,NETCHANGE_TENANT,NETCHANGE_AGENTS,NETCHANGE_URI');
  check('--window refuses the forward to production', () => windowLines(base, 'mongodb://127.0.0.1:27017').join(','), "threw: --uri names loopback's port 27017, where the runner forwards production: a rehearsal's server has a port of its own");

  // The review's cases, each fed through the read.
  reviewCases(check);

  // The daemon's own words, where this file sits in the repository: a rename on one side alone fails here.
  const pins = sourcePins();
  pins.checks.forEach(([name, got]) => check('source: ' + name, got, 'true'));
  console.log(bad ? bad + ' of ' + n + ' checks FAILED' : n + ' checks passed' + (pins.checks.length ? ' (' + pins.checks.length + ' of them against the daemon source)' : ' (the daemon source is not beside this file: ' + pins.why + ')'));
  return bad ? 1 : 0;
}

// What the daemon writes, read from its source when this file is in its repository. The Rust
// tests that include this file pin the race, the hold, the probe, the drop note and netstate's
// lines in CI; these read the same words by hand.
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
  const upload = read('crates/agent-core/src/logs_upload.rs');
  if (netstate === null || signaling === null || handover === null || upload === null) return { checks: [], why: 'no repository around ' + root };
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
      ['the lines say real_move', has(netstate, 'real_move = ')],
      ['the summary ends naming the interfaces that lost an address', String(netstate.includes('format!(" lost={named}")') && netstate.includes('format!(" lost={named},+{more}")'))],
      ['the published delta is the one the line names', String(/%delta\.summary,[\s\S]{0,1600}delta_tx\.send\(delta\)/.test(netstate))],
      ['the probe line is the one matched', has(signaling, 'info!(change = %summary, "' + PROBE_MSG + '");')],
      ['the probe says the published Major\'s summary', has(signaling, 'Ok(d) if d.material && d.severity == Severity::Major => return d.summary,')],
      ['the race record starts with its phrase', String(constOf(handover, 'RECORD_MSG') === RACE_MSG)],
      ['the hold starts with its phrase', String(constOf(handover, 'HOLD_MSG') === HOLD_MSG)],
      ['the race fields read are the record fields', String(RACE_FIELDS.every((f) => new RegExp('\\b' + f + '(,| = )').test(handover)))],
      ['the rule settles a race as this read times it', String(['floor: Duration::from_secs(' + FLOOR_MS / 1000 + ')', 'dial_factor: ' + DIAL_FACTOR + ',', 'wrong_within: Duration::from_secs(' + WRONG_WITHIN_MS / 1000 + ')', 'watch: Duration::from_secs(' + WATCH_MS / 1000 + ')', 'pong_grace: Duration::from_secs(' + PONG_GRACE_MS / 1000 + ')'].every((s) => handover.includes(s)))],
      ['the drop note is the one matched', has(upload, '"' + DROPPED_MSG + '"')],
      ['and it says its count as dropped', has(upload, 'fields.insert("dropped", ')],
    ],
  };
}

function argOf(args, name) {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : undefined;
}

function baseOf(args) {
  const given = argOf(args, '--base');
  if (args.includes('--base')) {
    const t = Date.parse(given || '');
    if (isNaN(t)) throw new Error('--base takes an ISO 8601 time');
    return t;
  }
  // The window around the default base ends an hour ago: a read refuses a future end.
  return Math.floor(Date.now() / HOUR) * HOUR - (FX_HOURS_AFTER + 1) * HOUR;
}

function nodeMain(args) {
  if (args[0] === '--self-test') return process.exit(selfTest());
  if (args[0] === '--fixtures') return fixtureBatches(baseOf(args)).forEach((b) => console.log(JSON.stringify(b)));
  if (args[0] === '--window') return windowLines(baseOf(args), argOf(args, '--uri')).forEach((l) => console.log(l));
  if (args[0] === '--want') return wantLines(baseOf(args)).forEach((l) => console.log(l));
  console.error('usage: netchange-read.cjs --self-test | --fixtures --base ISO | --window --base ISO [--uri URI] | --want --base ISO\n       scripts/prod-mongo-read.sh --mars --yes --env NETCHANGE_MODE=plan|read --env NETCHANGE_TENANT=HEX --env NETCHANGE_AGENTS=HEX \\\n         --env NETCHANGE_SINCE=ISO --env NETCHANGE_UNTIL=ISO scripts/netchange-read.cjs   (the read itself)');
  return process.exit(2);
}

if (typeof Mongo === 'function' && typeof print === 'function') {
  // eslint-disable-next-line no-undef
  mongoMain(process.env, Date.now(), { Mongo, print: (s) => print(s), ObjectId: (hex) => ObjectId(hex) });
} else {
  nodeMain(process.argv.slice(2));
}
