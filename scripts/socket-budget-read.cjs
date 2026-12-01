// FR-162: the pods' socket hours, from `stats_sockets`.
//
// As each hour of the clock ends, a pod writes how many sockets each role's identities
// held at most, and what the socket budget did or, at `shadow`, would have done
// (crates/core/src/ws/budget_record.rs). This reads a window of those records and folds
// it into what a role's number is chosen from. Counts only: a record holds no identity.
//
//   scripts/prod-mongo-read.sh --mars --yes scripts/socket-budget-read.cjs | grep -o 'OUT .*'
//   node scripts/socket-budget-read.cjs --self-test
//   node scripts/socket-budget-read.cjs --fixtures   # the self-test's records, stamped into the last hours: a rehearsal's seed (--want: the lines a read of it prints)
//
// Settings, each through the runner's `--env NAME=VALUE`:
//   SOCKETS_SINCE, SOCKETS_UNTIL   the window, by the records' hour (ISO 8601). Default: the last 7 days.
//   SOCKETS_URI, SOCKETS_DB        another server and database: a rehearsal's
//   SOCKETS_HOURS                  `1` also prints one line per hour, pod and role
//
// Its client runs OUTSIDE the Mongo container, through scripts/prod-mongo-read.sh
// (docs/production-mongo-reads.md). The server's side is bounded by construction: the
// collection holds one small document per pod, process and hour and keeps 90 days; the
// read is one `find` over at most 31 days on the `ts` index, sorted by it, with a
// `limit` and a `maxTimeMS`; and past MAX_RECORDS it STOPS and says so, because a
// window folded in part would read as a quiet one.
//
// What it prints for each role:
//   - identity-hours by peak, in the record's buckets, and the most one identity held;
//   - in how many identity-hours a number of 1, 2, 4, 8 or 16 would have been passed,
//     counting every socket (the buckets' tops, so each count is exact);
//   - the same two for sockets with no work yet, a device's before its hello, which is
//     what a device's number is measured against, and the least of the five numbers
//     that no identity passed. A role whose sockets carry work from their first frame
//     has none, and one line says so;
//   - the budget's own counts under the number in force: would end, and of those how
//     many then went on to carry work, which a number must not cause; ended; the
//     youngest socket it ended or marked;
//   - the wait's own counts, apart from the number's (FR-162 P3: a tunnel client's socket
//     and a relay socket wait for their work for a time): sockets still waiting when their
//     wait ran out, how many of those then carried work, which a wait must not cause, and
//     how many it ended. A record written before these counts holds none, and the line
//     says in how many records they are counted.
// And for a person, from the records whose pod counted seats (one for each page, and one
// for each socket that names none): person-hours by the peak of seats and the most one
// person held; in how many a ceiling of 1, 2, 4, 8 or 16 would have been passed; and the
// seat rules' counts, which are sockets that named no page, replaced sockets still held
// when their time had passed or that were the oldest of more than a seat keeps, newest
// pages told, and sockets answered at the ceiling. A ceiling is read from the peaks: they
// are what each person held, whatever number was in force.
// And for each pod the hours on record and the hours missing between its first and its
// last, so a gap is seen and never read as zero. A pod is printed as `pod-1`, `pod-2`:
// its id is its host's address, which no line here carries.
//
// An identity-hour is one identity on one pod in one record. An identity on two pods
// in an hour is two, because the budget is each pod's own.
//
// A number is read from `shadow` hours. There a socket over the number is only marked,
// so a peak is what the identity really held. At `act` the budget ends that socket, so
// no peak with no work yet passes the number in force by more than one, and a larger
// number reads as never passed whether or not it would have been.
//
// The core's test `the_reader_reads_the_record_the_pod_writes` pins this file's
// collection, version, roles, buckets and field names to the writer's.
//
// ⚠️ The runner hands mongosh this file whole. Fed on stdin instead, mongosh reads it
// as a REPL, so a line that parses alone runs alone.
const HOUR = 3600000;
const DAY = 86400000;
const MAX_WINDOW_DAYS = 31;
const MAX_RECORDS = 10000;
const COLLECTION = 'stats_sockets';
const RECORD_VERSION = 1;
const ROLES = ['device', 'person', 'tunnel_client', 'relay'];
const BUCKETS = ['1', '2', '3-4', '5-8', '9-16', '17+'];
// The most sockets a peak in each bucket can be.
const BUCKET_TOP = [1, 2, 4, 8, 16, Infinity];
// The numbers a window is read against: the buckets' tops, so each count is exact.
const NUMBERS = [1, 2, 4, 8, 16];
// A record's fields, and a role's. The core's test holds these lists to what a pod writes,
// so a field the pod gains or renames is one this reader is made to know.
const RECORD = ['v', 'ts', 'from', 'to', 'pod', 'epoch', 'level', 'roles'];
const SUMS = ['identities', 'would_end', 'would_end_then_worked', 'ended', 'ended_then_worked'];
const MOSTS = ['most', 'most_waiting'];
const OTHERS = ['number', 'peaks', 'waiting_peaks', 'youngest_ms'];
// The wait's own counts (FR-162 P3), in every role. A record written before them holds
// none: it reads as not counting them, and never as a zero.
const WAITS = ['waited_out', 'waited_out_ended', 'waited_out_then_worked'];
// A person's seats, inside the person's role (FR-162 P2): one for each page, and one for each
// socket that names none. A pod that counts no seats writes none, and the fold says in how
// many records they are counted.
const SEATS = ['level', 'peaks', 'most', 'unnamed', 'replaced_late', 'replaced_over', 'newest_told', 'answered'];
const SEAT_SUMS = SEATS.filter((k) => !['level', 'peaks', 'most'].includes(k));

// A stored int64 reaches mongosh as a Long, which no arithmetic reads.
function num(x) {
  if (x === null || x === undefined) return null;
  if (typeof x === 'object' && typeof x.toNumber === 'function') return x.toNumber();
  if (typeof x === 'object' && x.$numberLong !== undefined) return Number(x.$numberLong);
  return Number(x);
}

function at(x) {
  if (x === null || x === undefined) return null;
  if (x instanceof Date) return x.getTime();
  if (typeof x === 'object' && x.$date !== undefined) return new Date(x.$date).getTime();
  return new Date(x).getTime();
}

function tally(into, key) {
  into[key] = (into[key] || 0) + 1;
}

function said(counts) {
  const keys = Object.keys(counts).sort();
  return keys.length ? keys.map((k) => k + '=' + counts[k]).join(' ') : '-';
}

// One stored record as plain numbers. A field a record lacks reads as nothing counted.
function plain(row) {
  const roles = {};
  ROLES.forEach((role) => {
    const of = (row.roles && row.roles[role]) || {};
    const peaks = (d) => BUCKETS.map((b) => num((d || {})[b]) || 0);
    const one = { number: num(of.number), peaks: peaks(of.peaks), waiting: peaks(of.waiting_peaks), youngest_ms: num(of.youngest_ms) };
    SUMS.concat(MOSTS).forEach((c) => {
      one[c] = num(of[c]) || 0;
    });
    one.waits = null;
    if (WAITS.some((c) => of[c] !== undefined && of[c] !== null)) {
      one.waits = {};
      WAITS.forEach((c) => {
        one.waits[c] = num(of[c]) || 0;
      });
    }
    one.seats = null;
    if (role === 'person' && of.seats) {
      one.seats = { level: String(of.seats.level || '-'), peaks: peaks(of.seats.peaks), most: num(of.seats.most) || 0 };
      SEAT_SUMS.forEach((c) => {
        one.seats[c] = num(of.seats[c]) || 0;
      });
    }
    roles[role] = one;
  });
  return { v: num(row.v), ts: at(row.ts), from: at(row.from), to: at(row.to), pod: String(row.pod || '-'), epoch: String(row.epoch || '-'), level: String(row.level || '-'), roles };
}

// Identity-hours whose waiting peak was over `n`: every bucket whose top is.
function over(waiting, n) {
  return waiting.reduce((sum, count, i) => sum + (BUCKET_TOP[i] > n ? count : 0), 0);
}

// A person's seats, from the records whose pod counted them. A ceiling is read from the
// peaks, which are what each person held, whatever number was in force.
function seatLines(rows) {
  const persons = rows.filter((r) => r.roles.person.identities);
  const counted = persons.filter((r) => r.roles.person.seats);
  const head = 'person: seats counted in ' + counted.length + ' of ' + persons.length + ' record(s) with a person';
  if (!counted.length) return [head];
  const t = { peaks: BUCKETS.map(() => 0), most: 0 };
  SEAT_SUMS.forEach((c) => {
    t[c] = 0;
  });
  counted.forEach((r) => {
    const of = r.roles.person.seats;
    of.peaks.forEach((n, i) => {
      t.peaks[i] += n;
    });
    t.most = Math.max(t.most, of.most);
    SEAT_SUMS.forEach((c) => {
      t[c] += of[c];
    });
  });
  // A ceiling that was acted on caps the peaks it is read from.
  const acted = counted.filter((r) => r.roles.person.seats.level === 'act' && r.roles.person.number !== null).length;
  const note = acted ? ['NOTE person: ' + acted + ' record(s) with a ceiling in force at act: there a peak of seats is at most the ceiling, so read a ceiling from the other hours'] : [];
  return note.concat([
    head + '; peak ' + BUCKETS.map((b, i) => b + '=' + t.peaks[i]).join(' ') + '; most ' + t.most,
    'person: person-hours over a ceiling of ' + NUMBERS.map((n) => n + ': ' + over(t.peaks, n)).join(', ') + ' (seats)',
    'person: sockets that named no page ' + t.unnamed + '; replaced sockets held past their time ' + t.replaced_late + ', past the count a seat keeps ' + t.replaced_over + '; newest page told ' + t.newest_told + '; answered at the ceiling ' + t.answered,
  ]);
}

function fold(rows, window, perHour) {
  const out = [];
  const iso = (t) => new Date(t).toISOString().slice(0, 16) + 'Z';
  out.push('window ' + iso(window.since) + ' .. ' + iso(window.until) + ' (' + Math.round((window.until - window.since) / HOUR) + ' h)');
  const other = rows.filter((r) => r.v !== RECORD_VERSION);
  if (other.length) {
    const seen = [...new Set(other.map((r) => String(r.v)))].sort().join(',');
    out.push('STOPPED ' + other.length + ' record(s) of another shape (v=' + seen + '): this reader reads v=' + RECORD_VERSION + ' and folds nothing');
    return out;
  }
  const pods = [];
  rows.forEach((r) => {
    if (!pods.includes(r.pod)) pods.push(r.pod);
  });
  const name = (pod) => 'pod-' + (pods.indexOf(pod) + 1);
  const levels = {};
  rows.forEach((r) => tally(levels, r.level));
  const processes = new Set(rows.map((r) => r.pod + '/' + r.epoch)).size;
  out.push('records ' + rows.length + ' from ' + pods.length + ' pod(s), ' + processes + ' process(es); level ' + said(levels));
  if (levels.act) out.push('NOTE ' + levels.act + ' record(s) at act: there a peak with no work yet is at most one over the number in force, so read a number from shadow hours');
  if (!rows.length) {
    out.push('NO RECORD in the window: the budget is off, stats are off, or no hour has ended since the pods started');
    return out;
  }
  pods.forEach((pod) => {
    const mine = rows.filter((r) => r.pod === pod);
    const hours = new Set(mine.map((r) => r.ts));
    const first = Math.min(...mine.map((r) => r.ts));
    const last = Math.max(...mine.map((r) => r.ts));
    const span = Math.round((last - first) / HOUR) + 1;
    const counted = mine.reduce((sum, r) => sum + Math.max(0, r.to - r.from), 0);
    out.push(name(pod) + ': ' + hours.size + ' of ' + span + ' hour(s) from its first record (' + iso(first) + ') to its last (' + iso(last) + '), ' + (span - hours.size) + ' missing; ' + (counted / HOUR).toFixed(1) + ' h counted; ' + new Set(mine.map((r) => r.epoch)).size + ' process(es)');
  });
  ROLES.forEach((role) => {
    const t = { peaks: BUCKETS.map(() => 0), most: 0, waiting: BUCKETS.map(() => 0), most_waiting: 0, youngest: null };
    SUMS.forEach((c) => {
      t[c] = 0;
    });
    const numbers = {};
    rows.forEach((r) => {
      const of = r.roles[role];
      tally(numbers, of.number === null ? 'none' : String(of.number));
      of.peaks.forEach((n, i) => {
        t.peaks[i] += n;
      });
      of.waiting.forEach((n, i) => {
        t.waiting[i] += n;
      });
      SUMS.forEach((c) => {
        t[c] += of[c];
      });
      t.most = Math.max(t.most, of.most);
      t.most_waiting = Math.max(t.most_waiting, of.most_waiting);
      if (of.youngest_ms !== null) t.youngest = t.youngest === null ? of.youngest_ms : Math.min(t.youngest, of.youngest_ms);
    });
    if (!t.identities) {
      out.push(role + ': no identity held a socket');
      return;
    }
    const buckets = (a) => BUCKETS.map((b, i) => b + '=' + a[i]).join(' ');
    const overs = (a) => NUMBERS.map((n) => n + ': ' + over(a, n)).join(', ');
    out.push(role + ': ' + t.identities + ' identity-hours; peak ' + buckets(t.peaks) + '; most ' + t.most);
    out.push(role + ': identity-hours over a number of ' + overs(t.peaks) + ' (all its sockets)');
    if (t.most_waiting === 0) {
      out.push(role + ': no socket was held with no work yet');
    } else {
      out.push(role + ': with no work yet, peak ' + buckets(t.waiting) + '; most ' + t.most_waiting);
      out.push(role + ': identity-hours over a number of ' + overs(t.waiting) + ' (sockets with no work yet)');
      const least = NUMBERS.find((n) => over(t.waiting, n) === 0);
      out.push(role + ': the least of those numbers no identity passed with no work yet: ' + (least === undefined ? 'none, a peak was over 16' : least));
    }
    out.push(role + ': number in force ' + said(numbers) + ' (records); would end ' + t.would_end + ', then worked ' + t.would_end_then_worked + '; ended ' + t.ended + ', then worked ' + t.ended_then_worked + '; youngest ' + (t.youngest === null ? '-' : t.youngest + ' ms'));
    // The wait's counts, from the records that carry them.
    const held = rows.filter((r) => r.roles[role].identities);
    const waited = held.filter((r) => r.roles[role].waits);
    if (waited.length) {
      const w = {};
      WAITS.forEach((c) => {
        w[c] = waited.reduce((sum, r) => sum + r.roles[role].waits[c], 0);
      });
      out.push(role + ': wait ran out ' + w.waited_out + ', then worked ' + w.waited_out_then_worked + '; ended ' + w.waited_out_ended + ' (in ' + waited.length + ' of ' + held.length + ' record(s) with the role)');
    }
    if (role === 'person') seatLines(rows).forEach((line) => out.push(line));
  });
  if (perHour) {
    rows.forEach((r) => {
      ROLES.forEach((role) => {
        const of = r.roles[role];
        if (!of.identities) return;
        out.push('hour ' + iso(r.ts) + ' ' + name(r.pod) + ' ' + role + ' identities=' + of.identities + ' most=' + of.most + ' most_waiting=' + of.most_waiting + ' would_end=' + of.would_end + ' then_worked=' + of.would_end_then_worked + ' ended=' + of.ended + (of.waits ? WAITS.map((c) => ' ' + c + '=' + of.waits[c]).join('') : ''));
        if (of.seats) out.push('hour ' + iso(r.ts) + ' ' + name(r.pod) + ' person seats most=' + of.seats.most + SEAT_SUMS.map((c) => ' ' + c + '=' + of.seats[c]).join(''));
      });
    });
  }
  return out;
}

function windowOf(env, now) {
  const until = env.SOCKETS_UNTIL ? new Date(env.SOCKETS_UNTIL).getTime() : now;
  const since = env.SOCKETS_SINCE ? new Date(env.SOCKETS_SINCE).getTime() : until - 7 * DAY;
  if (isNaN(since) || isNaN(until) || since >= until) throw new Error('SOCKETS_SINCE must be before SOCKETS_UNTIL (ISO 8601)');
  if (until - since > MAX_WINDOW_DAYS * DAY) throw new Error('the window is over ' + MAX_WINDOW_DAYS + ' days');
  return { since, until };
}

function connectDb(dbName, env) {
  if (env.SOCKETS_URI) return new Mongo(env.SOCKETS_URI).getDB(dbName);
  const u = env.MONGO_INITDB_ROOT_USERNAME;
  const p = env.MONGO_INITDB_ROOT_PASSWORD;
  if (u && p) return new Mongo('mongodb://' + encodeURIComponent(u) + ':' + encodeURIComponent(p) + '@127.0.0.1:27017/?authSource=admin').getDB(dbName);
  throw new Error('no connection: pass SOCKETS_URI, or run through scripts/prod-mongo-read.sh (it sets the credentials)');
}

function mongoMain() {
  const env = typeof process !== 'undefined' && process.env ? process.env : {};
  const window = windowOf(env, Date.now());
  const coll = connectDb(env.SOCKETS_DB || 'roomler2', env).getCollection(COLLECTION);
  print('OUT est-records ' + coll.estimatedDocumentCount());
  const rows = [];
  coll.find({ ts: { $gte: new Date(window.since), $lt: new Date(window.until) } }).hint({ ts: 1 }).sort({ ts: 1 }).limit(MAX_RECORDS + 1).maxTimeMS(30000).forEach((row) => {
    rows.push(plain(row));
  });
  if (rows.length > MAX_RECORDS) {
    print('OUT STOPPED the window holds over ' + MAX_RECORDS + ' records: not folded. Narrow it with SOCKETS_SINCE and SOCKETS_UNTIL.');
    throw new Error('over ' + MAX_RECORDS + ' records in the window');
  }
  fold(rows, window, env.SOCKETS_HOURS === '1').forEach((line) => print('OUT ' + line));
}

// ----------------------------------------------------------------- fixtures
// Invented records. `L` hands a number over the way mongosh hands over an int64.
const L = (n) => ({ toNumber: () => n });
const T0 = Date.UTC(2026, 11, 1, 10, 0, 0);
const MIN = 60000;
// One role's hour: its number, identities, peaks, most, the same with no work yet,
// then what the budget would have ended, how many of those then worked, the youngest, and
// the wait's three counts in WAITS' order.
function role(number, ids, peaks, most, waiting, mostWaiting, wouldEnd, thenWorked, youngest, waits) {
  const w = waits || [0, 0, 0];
  const named = (a) => {
    const d = {};
    BUCKETS.forEach((b, i) => {
      d[b] = L(a[i]);
    });
    return d;
  };
  return { number: number === null ? null : L(number), identities: L(ids), peaks: named(peaks), most: L(most), waiting_peaks: named(waiting), most_waiting: L(mostWaiting), would_end: L(wouldEnd || 0), would_end_then_worked: L(thenWorked || 0), ended: L(0), ended_then_worked: L(0), youngest_ms: youngest === undefined ? null : L(youngest), waited_out: L(w[0]), waited_out_ended: L(w[1]), waited_out_then_worked: L(w[2]) };
}
const NOBODY = () => role(null, 0, [0, 0, 0, 0, 0, 0], 0, [0, 0, 0, 0, 0, 0], 0);
// A person's role with its seats: their peaks, the most, then the five counts in SEAT_SUMS' order.
function seated(of, peaks, most, sums, level) {
  of.seats = { level: level || 'shadow', peaks: {}, most: L(most) };
  BUCKETS.forEach((b, i) => {
    of.seats.peaks[b] = L(peaks[i]);
  });
  SEAT_SUMS.forEach((c, i) => {
    of.seats[c] = L(sums[i]);
  });
  return of;
}
// [pod, process, hour, from and to (ms from the hour's start), roles]
const RECORDS = [
  // A person's sockets carry work from their first frame: none of them ever waits.
  ['pod-a-address', 'e1', 0, 20 * MIN, 60 * MIN + 5000, { device: role(4, 10, [7, 2, 1, 0, 0, 0], 3, [8, 1, 1, 0, 0, 0], 3), person: seated(role(null, 5, [4, 0, 1, 0, 0, 0], 4, [0, 0, 0, 0, 0, 0], 0), [4, 1, 0, 0, 0, 0], 2, [3, 2, 1, 0, 0]) }],
  // A pod that stopped inside the hour, and the process after it: two records of one hour.
  ['pod-b-address', 'e2', 0, 10000, 40 * MIN, { device: role(4, 3, [3, 0, 0, 0, 0, 0], 1, [3, 0, 0, 0, 0, 0], 1) }],
  ['pod-b-address', 'e3', 0, 40 * MIN + 30000, 60 * MIN + 4000, { device: role(4, 4, [2, 1, 0, 0, 0, 1], 20, [3, 0, 0, 0, 0, 1], 18, 14, 0, 40) }],
  ['pod-a-address', 'e1', 1, 5000, 60 * MIN + 2000, { device: role(4, 12, [9, 2, 0, 1, 0, 0], 6, [10, 1, 0, 1, 0, 0], 6, 2, 1, 1500) }],
  // A relay socket waits for its registration (FR-162 P3): one's wait ran out, and it then registered.
  ['pod-b-address', 'e3', 1, 4000, 60 * MIN + 1000, { device: role(4, 4, [4, 0, 0, 0, 0, 0], 1, [4, 0, 0, 0, 0, 0], 1), relay: role(null, 2, [2, 0, 0, 0, 0, 0], 1, [1, 0, 0, 0, 0, 0], 1, 0, 0, undefined, [1, 0, 1]) }],
  // Hour 2 is missing for pod a.
  ['pod-a-address', 'e1', 3, 1000, 60 * MIN + 3000, { device: role(4, 9, [9, 0, 0, 0, 0, 0], 1, [9, 0, 0, 0, 0, 0], 1) }],
];

// The invented records as stored documents, their first hour at `base`.
function stored(base) {
  return RECORDS.map(([pod, epoch, hour, from, to, roles]) => {
    const ts = base + hour * HOUR;
    const all = {};
    ROLES.forEach((r) => {
      all[r] = roles[r] || NOBODY();
    });
    return { _id: pod + ':' + epoch + ':' + Math.floor(ts / HOUR), v: RECORD_VERSION, ts: new Date(ts), from: new Date(ts + from), to: new Date(ts + to), pod, epoch, level: 'shadow', roles: all };
  });
}

// A stored document as mongoimport reads it.
function ejson(x) {
  if (x === null) return null;
  if (x instanceof Date) return { $date: x.toISOString() };
  if (Array.isArray(x)) return x.map(ejson);
  if (typeof x === 'object' && typeof x.toNumber === 'function') return { $numberLong: String(x.toNumber()) };
  if (typeof x === 'object') {
    const o = {};
    Object.keys(x).forEach((k) => {
      o[k] = ejson(x[k]);
    });
    return o;
  }
  return x;
}

// What a read of the seed prints, the window's own line aside. A rehearsal on a
// throwaway server compares that server's answer with this.
function seedLines(base, perHour) {
  const rows = stored(base).map((d) => plain(JSON.parse(JSON.stringify(ejson(d)))));
  return fold(rows, { since: base - DAY, until: base + DAY }, perHour).filter((line) => !line.startsWith('window '));
}

// ---------------------------------------------------------------- self-test
function selfTest() {
  let bad = 0;
  let n = 0;
  const check = (name, got, want) => {
    n++;
    const g = JSON.stringify(got);
    const w = JSON.stringify(want);
    if (g !== w) {
      bad++;
      console.log('FAIL ' + name + '\n  got  ' + g + '\n  want ' + w);
    }
  };
  const window = { since: T0, until: T0 + 4 * HOUR };
  const rows = stored(T0).map(plain);
  const lines = fold(rows, window, false);
  const want = [
    'window 2026-12-01T10:00Z .. 2026-12-01T14:00Z (4 h)',
    'records 6 from 2 pod(s), 3 process(es); level shadow=6',
    'pod-1: 3 of 4 hour(s) from its first record (2026-12-01T10:00Z) to its last (2026-12-01T13:00Z), 1 missing; 2.7 h counted; 1 process(es)',
    'pod-2: 2 of 2 hour(s) from its first record (2026-12-01T10:00Z) to its last (2026-12-01T11:00Z), 0 missing; 2.0 h counted; 2 process(es)',
    'device: 42 identity-hours; peak 1=34 2=5 3-4=1 5-8=1 9-16=0 17+=1; most 20',
    'device: identity-hours over a number of 1: 8, 2: 3, 4: 2, 8: 1, 16: 1 (all its sockets)',
    'device: with no work yet, peak 1=37 2=2 3-4=1 5-8=1 9-16=0 17+=1; most 18',
    'device: identity-hours over a number of 1: 5, 2: 3, 4: 2, 8: 1, 16: 1 (sockets with no work yet)',
    'device: the least of those numbers no identity passed with no work yet: none, a peak was over 16',
    'device: number in force 4=6 (records); would end 16, then worked 1; ended 0, then worked 0; youngest 40 ms',
    'device: wait ran out 0, then worked 0; ended 0 (in 6 of 6 record(s) with the role)',
    'person: 5 identity-hours; peak 1=4 2=0 3-4=1 5-8=0 9-16=0 17+=0; most 4',
    'person: identity-hours over a number of 1: 1, 2: 1, 4: 0, 8: 0, 16: 0 (all its sockets)',
    'person: no socket was held with no work yet',
    'person: number in force none=6 (records); would end 0, then worked 0; ended 0, then worked 0; youngest -',
    'person: wait ran out 0, then worked 0; ended 0 (in 1 of 1 record(s) with the role)',
    'person: seats counted in 1 of 1 record(s) with a person; peak 1=4 2=1 3-4=0 5-8=0 9-16=0 17+=0; most 2',
    'person: person-hours over a ceiling of 1: 1, 2: 0, 4: 0, 8: 0, 16: 0 (seats)',
    'person: sockets that named no page 3; replaced sockets held past their time 2, past the count a seat keeps 1; newest page told 0; answered at the ceiling 0',
    'tunnel_client: no identity held a socket',
    'relay: 2 identity-hours; peak 1=2 2=0 3-4=0 5-8=0 9-16=0 17+=0; most 1',
    'relay: identity-hours over a number of 1: 0, 2: 0, 4: 0, 8: 0, 16: 0 (all its sockets)',
    'relay: with no work yet, peak 1=1 2=0 3-4=0 5-8=0 9-16=0 17+=0; most 1',
    'relay: identity-hours over a number of 1: 0, 2: 0, 4: 0, 8: 0, 16: 0 (sockets with no work yet)',
    'relay: the least of those numbers no identity passed with no work yet: 1',
    'relay: number in force none=6 (records); would end 0, then worked 0; ended 0, then worked 0; youngest -',
    'relay: wait ran out 1, then worked 1; ended 0 (in 1 of 1 record(s) with the role)',
  ];
  want.forEach((line, i) => check('line ' + i, lines[i], line));
  check('the line count', lines.length, want.length);
  // An hour in which no identity held two waiting sockets reads its least number.
  const calm = stored(T0).map(plain).filter((r) => r.pod === 'pod-a-address' && r.ts === T0 + 3 * HOUR);
  check('a calm hour: the least number', fold(calm, window, false)[7], 'device: the least of those numbers no identity passed with no work yet: 1');
  check('no pod id leaves', lines.join('\n').includes('address'), false);

  const hours = fold(rows, window, true);
  check('with hours: the line count', hours.length, 36);
  check('with hours: the seats of an hour', hours[29], 'hour 2026-12-01T10:00Z pod-1 person seats most=2 unnamed=3 replaced_late=2 replaced_over=1 newest_told=0 answered=0');
  check('with hours: a restarted pod', hours[31], 'hour 2026-12-01T10:00Z pod-2 device identities=4 most=20 most_waiting=18 would_end=14 then_worked=0 ended=0 waited_out=0 waited_out_ended=0 waited_out_then_worked=0');
  check('with hours: the wait of a relay', hours[34], 'hour 2026-12-01T11:00Z pod-2 relay identities=2 most=1 most_waiting=1 would_end=0 then_worked=0 ended=0 waited_out=1 waited_out_ended=0 waited_out_then_worked=1');
  // A record written before the wait's counts reads as it did: no wait line, and no wait in its hour's line.
  const older = stored(T0).map((d) => {
    const roles = {};
    Object.keys(d.roles).forEach((r) => {
      roles[r] = Object.assign({}, d.roles[r]);
      WAITS.forEach((c) => delete roles[r][c]);
    });
    return plain(Object.assign({}, d, { roles }));
  });
  const asBefore = (perHour) => fold(older, { since: T0, until: T0 + 4 * HOUR }, perHour);
  check('a record with no wait counts: read as before', asBefore(false), lines.filter((l) => !l.includes(': wait ran out ')));
  check('a record with no wait counts: its hours as before', asBefore(true).slice(-9), hours.slice(-9).map((l) => l.replace(/ waited_out=.*$/, '')));
  check('with hours: no pod id leaves', hours.join('\n').includes('address'), false);

  // A record of another shape stops the fold: its fields may mean something else.
  const later = stored(T0).map(plain);
  later[2].v = 2;
  const stopped = fold(later, window, false);
  check('another shape: stops', [stopped.length, stopped[1]], [2, 'STOPPED 1 record(s) of another shape (v=2): this reader reads v=1 and folds nothing']);
  // Hours at `act` are folded, and said: their peaks are capped by the number in force.
  const acting = stored(T0).map(plain);
  acting[0].level = 'act';
  const noted = fold(acting, window, false);
  check('act: said', [noted.length, noted[1], noted[2].slice(0, 24)], [28, 'records 6 from 2 pod(s), 3 process(es); level act=1 shadow=5', 'NOTE 1 record(s) at act:']);
  const none = fold([], window, false);
  check('no record: says so', [none.length, none[1], none[2].slice(0, 9)], [3, 'records 0 from 0 pod(s), 0 process(es); level -', 'NO RECORD']);

  check('over a number', [1, 2, 4, 8, 16].map((k) => over([1, 1, 1, 1, 1, 1], k)), [5, 4, 3, 2, 1]);
  check('the numbers are the buckets tops', NUMBERS, BUCKET_TOP.slice(0, -1));
  check('a top for each bucket', BUCKET_TOP.length, BUCKETS.length);
  // The lists the core's test pins are the fields a fixture has, so a fixture cannot lag the record.
  const fixture = stored(T0)[0];
  check('a fixture has the record fields', Object.keys(fixture).filter((k) => k !== '_id'), RECORD);
  check('a fixture has the role fields', Object.keys(fixture.roles.device).sort(), SUMS.concat(MOSTS, OTHERS, WAITS).sort());
  // A record that lacks a role, or a field, reads as nothing counted.
  const bare = plain({ v: L(1), ts: new Date(T0), from: new Date(T0), to: new Date(T0 + 5), pod: 'p', epoch: 'e', level: 'shadow', roles: { device: { identities: L(3), peaks: { 1: L(3) } } } });
  check('a bare record: device', [bare.roles.device.identities, bare.roles.device.peaks, bare.roles.device.number, bare.roles.device.youngest_ms], [3, [3, 0, 0, 0, 0, 0], null, null]);
  check('a bare record: relay', [bare.roles.relay.identities, bare.roles.relay.most], [0, 0]);
  check('a bare record: no wait counted', [bare.roles.device.waits, bare.roles.relay.waits], [null, null]);
  // A pod that counts no seats writes none: the fold says in how many records they are counted, and reads no zero for them.
  check('a bare record: no seats', [bare.roles.person.seats, bare.roles.device.seats], [null, null]);
  const unseated = stored(T0).map(plain);
  unseated[0].roles.person.seats = null;
  const told = fold(unseated, window, false);
  check('no seats counted: said', [told.length, told[16]], [25, 'person: seats counted in 0 of 1 record(s) with a person']);
  // Every count of the seats is read, and only inside the person's role.
  const full = plain({ v: L(1), ts: new Date(T0), from: new Date(T0), to: new Date(T0 + 5), pod: 'p', epoch: 'e', level: 'shadow', roles: { person: seated({ identities: L(2) }, [0, 1, 1, 0, 0, 0], 3, [5, 6, 7, 8, 9]), device: seated({ identities: L(1) }, [1, 0, 0, 0, 0, 0], 1, [1, 1, 1, 1, 1]) } });
  check('the seats: every count', [full.roles.person.seats, full.roles.device.seats], [{ level: 'shadow', peaks: [0, 1, 1, 0, 0, 0], most: 3, unnamed: 5, replaced_late: 6, replaced_over: 7, newest_told: 8, answered: 9 }, null]);
  // A ceiling in force at act is said: its hours' peaks are capped by it. At act with no number, and at shadow with one, nothing is.
  const ceiling = (level, number) => {
    const rows = stored(T0).map(plain);
    rows[0].roles.person.seats.level = level;
    rows[0].roles.person.number = number;
    return fold(rows, window, false).filter((line) => line.startsWith('NOTE person: ')).length;
  };
  check('a ceiling in force at act: said', [ceiling('act', 8), ceiling('act', null), ceiling('shadow', 8)], [1, 0, 0]);
  check('a fixture has the seat fields', Object.keys(stored(T0)[0].roles.person.seats), SEATS);
  // What a rehearsal imports reads as what the pod stores.
  const first = stored(T0)[0];
  check('the seed reads like the record', plain(JSON.parse(JSON.stringify(ejson(first)))), plain(first));
  check('the seed names its record', ejson(first)._id, 'pod-a-address:e1:' + Math.floor(T0 / HOUR));

  // What a rehearsal compares a real server's answer with.
  const wanted = seedLines(T0, false);
  check('the wanted lines leave the window out', wanted.filter((l) => l.startsWith('window ')).length, 0);
  check('the wanted lines are the fold of the seed', wanted, fold(stored(T0).map(plain), { since: T0, until: T0 + 4 * HOUR }, false).slice(1));
  check('with the hours, a line for each record and role that held a socket, and one for the seats of an hour', seedLines(T0, true).length - wanted.length, 9);

  const now = Date.UTC(2026, 11, 8, 0, 0, 0);
  check('the window: a week by default', windowOf({}, now), { since: now - 7 * DAY, until: now });
  const refused = (env) => {
    try {
      windowOf(env, now);
      return 'taken';
    } catch (e) {
      return 'refused';
    }
  };
  check('the window: over 31 days', refused({ SOCKETS_SINCE: '2026-10-01T00:00:00Z' }), 'refused');
  check('the window: 31 days', refused({ SOCKETS_SINCE: '2026-11-07T00:00:00Z' }), 'taken');
  check('the window: backwards', refused({ SOCKETS_SINCE: '2026-12-09T00:00:00Z' }), 'refused');
  check('the window: not a date', refused({ SOCKETS_SINCE: 'yesterday' }), 'refused');

  console.log(bad ? 'self-test: ' + bad + ' of ' + n + ' FAILED' : 'self-test: ' + n + ' checks passed');
  return bad ? 1 : 0;
}

function nodeMain(args) {
  if (args[0] === '--self-test') return process.exit(selfTest());
  // The seed's first hour: five hours back, or the hour a rehearsal names so that its seed and its wanted lines agree.
  const base = args[1] === undefined ? Math.floor(Date.now() / HOUR) * HOUR - 5 * HOUR : Number(args[1]);
  if (['--fixtures', '--want', '--want-hours'].includes(args[0]) && Number.isInteger(base) && base % HOUR === 0) {
    if (args[0] === '--fixtures') return stored(base).forEach((d) => console.log(JSON.stringify(ejson(d))));
    return seedLines(base, args[0] === '--want-hours').forEach((line) => console.log(line));
  }
  console.error("usage: socket-budget-read.cjs --self-test | --fixtures [HOUR_MS] | --want [HOUR_MS] | --want-hours [HOUR_MS]\n       scripts/prod-mongo-read.sh --mars --yes scripts/socket-budget-read.cjs | grep -o 'OUT .*'");
  return process.exit(2);
}

if (typeof Mongo === 'function' && typeof print === 'function') {
  mongoMain();
} else {
  nodeMain(process.argv.slice(2));
}
