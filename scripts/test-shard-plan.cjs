#!/usr/bin/env node
// FR-166 (#4928): the shard plan of one libtest suite, so that a long suite runs
// as several jobs, each test in exactly one of them.
//
//   node scripts/test-shard-plan.cjs plan   --shards K [--slow F]... --dir DIR
//   node scripts/test-shard-plan.cjs verify --shards K --dir DIR
//   node scripts/test-shard-plan.cjs count  --shard I --dir DIR --log FILE
//   node scripts/test-shard-plan.cjs --selftest
//
// scripts/test-shard.sh runs the three around the suite; read it first.
//
// `plan` reads DIR/all.txt, the suite's listing (`--list --format terse`), and
// writes DIR/args.J, shard J's libtest arguments one a line, and DIR/tests.J,
// the tests those arguments select, for J in 1..K. A shard is handed path
// filters, never its tests' names: the agent suite's names average 70
// characters, so a third of it is ~120 KB of arguments, and a Windows command
// line holds 32,767 characters.
//
//   1. With a slow set (`--slow`, K of 2 or more), shard 1 runs the tests that
//      contain one of its filters. FR-148's tcp_shape cells shape a real link in
//      real time (two of ~220 s, four of ~65 s), so more cores do not shorten
//      them, and a shard of their own keeps them out of the other tests' way.
//   2. Every other test belongs to a unit: the shortest path prefix `a::b::` of
//      its name that only tests starting with it contain. libtest matches a
//      filter as a substring anywhere in a name, so the prefix of a top-level
//      module `tests` (two tests) takes 5,125 tests of other modules, and
//      `busy::` takes `keep_busy::`'s; a prefix that only its own tests contain
//      takes exactly them. A test with no such prefix has no unit.
//   3. The units are dealt by test count, the largest first, each to the
//      least-loaded of the general shards and the last shard, which starts with
//      the tests that have no unit. A unit dealt to the last shard needs no
//      filter.
//   4. A general shard runs its units' prefixes and skips the slow set's filters
//      and the prefixes of every general shard before it. The last shard runs
//      no filter and skips all of them. A general shard dealt no unit runs
//      NOTHING, a filter no test name holds: with no filter, libtest would run
//      every test.
//
// A test therefore runs in the first shard whose filters it contains, or in the
// last: in exactly one, whatever a filter matches. A filter that grows stale (a
// slow test renamed, a module split) costs balance, never a test. DIR/tests.J
// is what libtest's own rule selects with DIR/args.J, not what the dealing
// meant to give the shard.
//
// `verify` reads DIR/listed.J, the test binary's own listing under shard J's
// arguments, and fails unless those partition DIR/all.txt and each equals
// DIR/tests.J. `count` reads a shard's run and fails unless it printed one
// `test result:` line that counts exactly DIR/tests.J, and the rest as filtered
// out.
'use strict';

const fs = require('fs');
const path = require('path');

// No Rust path holds an empty segment, so no test name holds four colons.
const NOTHING = '::::';
// Of the 32,767 characters a Windows command line holds, what one shard's
// arguments may take, leaving the rest for cargo, its options and the wrapper.
const ARG_BUDGET = 24000;

function parseListing(text) {
  const names = [];
  for (const raw of text.split('\n')) {
    const line = raw.replace(/\r$/, '');
    const m = /^(.+): (test|bench)$/.exec(line);
    if (m) names.push(m[1]);
  }
  return names;
}

// libtest's selection without --exact: a test runs when it contains one of the
// positional filters (or there are none), and none of the --skip filters.
function select(names, args) {
  const pos = [];
  const skip = [];
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--skip') {
      if (i + 1 >= args.length) throw new Error('a --skip with no filter after it');
      skip.push(args[++i]);
    } else {
      pos.push(args[i]);
    }
  }
  return names.filter(
    (n) => (pos.length === 0 || pos.some((f) => n.includes(f))) && !skip.some((s) => n.includes(s)),
  );
}

function byteOrder(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

function plan(listing, k, slow) {
  if (!Number.isInteger(k) || k < 1 || k > 64) throw new Error(`the shard count must be 1 to 64, not ${k}`);
  for (const f of slow) {
    // An empty filter matches every test, and a space would split in a shell.
    if (!f || /\s/.test(f)) throw new Error(`a slow filter must be non-empty and hold no space: '${f}'`);
  }
  const names = [...listing].sort(byteOrder);
  for (let i = 1; i < names.length; i++) {
    if (names[i] === names[i - 1]) throw new Error(`the listing names ${names[i]} twice`);
  }
  const hasSlow = slow.length > 0 && k >= 2;
  const slowF = hasSlow ? [...slow] : [];
  const last = k - 1;
  const general = [];
  for (let j = hasSlow ? 1 : 0; j < last; j++) general.push(j);

  const rest = names.filter((n) => !slowF.some((f) => n.includes(f)));
  const cleanMemo = new Map();
  const clean = (p) => {
    if (!cleanMemo.has(p)) cleanMemo.set(p, rest.every((n) => !n.includes(p) || n.startsWith(p)));
    return cleanMemo.get(p);
  };
  const units = new Map();
  let loose = 0;
  for (const n of rest) {
    const seg = n.split('::');
    let unit = null;
    for (let d = 1; d < seg.length && unit === null; d++) {
      const p = `${seg.slice(0, d).join('::')}::`;
      if (clean(p)) unit = p;
    }
    if (unit === null) loose += 1;
    else units.set(unit, (units.get(unit) || 0) + 1);
  }

  const bins = [...general, last];
  const load = new Map(bins.map((j) => [j, 0]));
  load.set(last, load.get(last) + loose);
  const filters = new Map(bins.map((j) => [j, []]));
  const dealt = [...units.entries()].sort((a, b) => b[1] - a[1] || byteOrder(a[0], b[0]));
  for (const [unit, count] of dealt) {
    let best = bins[0];
    for (const j of bins) if (load.get(j) < load.get(best)) best = j;
    load.set(best, load.get(best) + count);
    if (best !== last) filters.get(best).push(unit);
  }

  const args = Array.from({ length: k }, () => []);
  if (k > 1) {
    if (hasSlow) args[0] = [...slowF];
    const before = [...slowF];
    for (const j of general) {
      const own = filters.get(j).length ? filters.get(j) : [NOTHING];
      args[j] = [...own, ...before.flatMap((f) => ['--skip', f])];
      before.push(...filters.get(j));
    }
    args[last] = before.flatMap((f) => ['--skip', f]);
  }
  const tests = args.map((a) => select(names, a));
  const slowCount = hasSlow ? names.length - rest.length : 0;
  return { names, args, tests, units: units.size, loose, slowCount, hasSlow };
}

function verify(names, planned, listed) {
  const faults = [];
  const owner = new Map();
  planned.forEach((plannedJ, j) => {
    const seen = new Set();
    for (const n of listed[j]) {
      if (seen.has(n)) faults.push(`shard ${j + 1} lists ${n} twice`);
      seen.add(n);
      if (owner.has(n)) faults.push(`${n} is in shard ${owner.get(n)} and in shard ${j + 1}`);
      else owner.set(n, j + 1);
    }
    const want = new Set(plannedJ);
    for (const n of seen) if (!want.has(n)) faults.push(`the test binary puts ${n} in shard ${j + 1}, and the plan does not`);
    for (const n of want) if (!seen.has(n)) faults.push(`the plan puts ${n} in shard ${j + 1}, and the test binary does not`);
  });
  const all = new Set(names);
  for (const n of names) if (!owner.has(n)) faults.push(`${n} is in no shard`);
  for (const n of owner.keys()) if (!all.has(n)) faults.push(`${n} is in a shard and not in the whole listing`);
  return faults;
}

const RESULT = /test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out/g;

function count(logText, handed, total) {
  const rows = [...logText.matchAll(RESULT)];
  if (rows.length !== 1) return [`the run printed ${rows.length} test results, not one`];
  const [passed, failed, ignored, measured, filtered] = rows[0].slice(1).map(Number);
  const ran = passed + failed + ignored + measured;
  const faults = [];
  if (ran !== handed) {
    faults.push(
      `the shard ran ${ran} tests (${passed} passed, ${failed} failed, ${ignored} ignored, ${measured} measured) and was handed ${handed}`,
    );
  }
  if (ran + filtered !== total) faults.push(`${ran} run and ${filtered} filtered out are not the listing's ${total}`);
  return faults;
}

// ---- the command line ----------------------------------------------------------------

function readLines(file) {
  return fs
    .readFileSync(file, 'utf8')
    .split('\n')
    .map((l) => l.replace(/\r$/, ''))
    .filter((l) => l !== '');
}

function options(argv) {
  const o = { slow: [] };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const v = argv[i + 1];
    if (v === undefined) throw new Error(`${a} needs a value`);
    if (a === '--shards') o.shards = Number(v);
    else if (a === '--shard') o.shard = Number(v);
    else if (a === '--slow') o.slow.push(v);
    else if (a === '--dir') o.dir = v;
    else if (a === '--log') o.log = v;
    else throw new Error(`unknown option ${a}`);
    i += 1;
  }
  return o;
}

function cmdPlan(o) {
  const listing = parseListing(fs.readFileSync(path.join(o.dir, 'all.txt'), 'utf8'));
  if (listing.length === 0) throw new Error('the listing holds no test');
  const p = plan(listing, o.shards, o.slow);
  p.args.forEach((a, j) => {
    const chars = a.reduce((sum, x) => sum + x.length + 3, 0);
    if (chars > ARG_BUDGET) {
      throw new Error(`shard ${j + 1}'s arguments take ${chars} characters, over the ${ARG_BUDGET} a Windows command line leaves them`);
    }
    fs.writeFileSync(path.join(o.dir, `args.${j + 1}`), a.map((x) => `${x}\n`).join(''));
    fs.writeFileSync(path.join(o.dir, `tests.${j + 1}`), p.tests[j].map((x) => `${x}\n`).join(''));
  });
  console.log(
    `${p.names.length} tests in ${o.shards} shards: ${p.units} units, ${p.loose} tests with no unit` +
      (p.hasSlow ? `, ${p.slowCount} in the slow set (${o.slow.join(' ')})` : ''),
  );
  p.args.forEach((a, j) => {
    const skips = a.filter((x) => x === '--skip').length;
    console.log(`  shard ${j + 1}: ${p.tests[j].length} tests, ${a.length - 2 * skips} filters, ${skips} skips`);
  });
  if (p.hasSlow && p.slowCount === 0) {
    console.log(`::warning title=Slow set is stale::no test contains ${o.slow.join(' or ')}, so shard 1 runs nothing (FR-166)`);
  }
}

function cmdVerify(o) {
  const names = parseListing(fs.readFileSync(path.join(o.dir, 'all.txt'), 'utf8'));
  const planned = [];
  const listed = [];
  for (let j = 1; j <= o.shards; j++) {
    planned.push(readLines(path.join(o.dir, `tests.${j}`)));
    listed.push(parseListing(fs.readFileSync(path.join(o.dir, `listed.${j}`), 'utf8')));
  }
  const faults = verify(names, planned, listed);
  if (faults.length) {
    for (const f of faults.slice(0, 40)) console.log(`::error::${f}`);
    if (faults.length > 40) console.log(`::error::and ${faults.length - 40} more`);
    process.exit(1);
  }
  console.log(`the test binary's own listings partition the ${names.length} tests as planned: ${listed.map((l) => l.length).join(' + ')}`);
}

function cmdCount(o) {
  const total = parseListing(fs.readFileSync(path.join(o.dir, 'all.txt'), 'utf8')).length;
  const handed = readLines(path.join(o.dir, `tests.${o.shard}`)).length;
  const faults = count(fs.readFileSync(o.log, 'utf8'), handed, total);
  if (faults.length) {
    for (const f of faults) console.log(`::error::${f}`);
    process.exit(1);
  }
  console.log(`shard ${o.shard} ran the ${handed} tests it was handed, and left the other ${total - handed} to its peers`);
}

// ---- the self-test ---------------------------------------------------------------------

function selftest() {
  let failures = 0;
  const expect = (cond, what) => {
    if (!cond) {
      failures += 1;
      console.log(`FAIL: ${what}`);
    }
  };
  const throws = (fn, what) => {
    try {
      fn();
      expect(false, `${what}: it did not throw`);
    } catch {
      expect(true, what);
    }
  };
  const partitions = (p, what) => {
    const seen = new Map();
    p.tests.forEach((t, j) => t.forEach((n) => seen.set(n, (seen.get(n) || 0) + 1)));
    expect(p.names.every((n) => seen.get(n) === 1), `${what}: every test in exactly one shard`);
    expect(verify(p.names, p.tests, p.tests).length === 0, `${what}: verify passes the plan's own selection`);
  };
  const shard = (p, n) => p.tests.findIndex((t) => t.includes(n)) + 1;

  // A suite with every trap the planner must survive.
  const suite = [
    // a module whose prefix other modules' names contain (`tests::`)
    'tests::one',
    'tests::two',
    'alpha::tests::a1',
    'alpha::tests::a2',
    'alpha::inner::a3',
    'beta::tests::b1',
    'beta::b2',
    // a prefix inside another module's name (`busy::` in `keep_busy::`)
    'busy::tests::x1',
    'busy::tests::x2',
    'keep_busy::tests::k1',
    'keep_busy::tests::k2',
    'keep_busy::tests::k3',
    // a dirty top-level module whose submodule is clean
    'peer::files_channel::p1',
    'peer::files_channel::p2',
    'peer::p3',
    'node::peer::n1',
    // a test at the root, with no module
    'root_test',
    // the slow set, inside a clean module
    'media::shaped::tcp_shape::slow1',
    'media::shaped::tcp_shape::slow2',
    'media::shaped::m1',
    'media::fast::m2',
    'media::fast::m3',
  ];
  const slow = ['media::shaped::tcp_shape::'];

  for (const k of [1, 2, 3, 4, 5, 8]) {
    const p = plan(suite, k, slow);
    partitions(p, `K=${k} with a slow set`);
    if (k >= 2) {
      expect(p.tests[0].length === 2 && p.tests[0].every((n) => n.includes('tcp_shape')), `K=${k}: shard 1 is the slow set`);
      expect(shard(p, 'media::shaped::m1') !== 1, `K=${k}: a slow test's module-mates are not in the slow shard`);
    }
    const q = plan(suite, k, []);
    partitions(q, `K=${k} with no slow set`);
  }
  {
    const p = plan(suite, 3, slow);
    // `tests::`, `busy::` and `peer::` select other modules' tests, so theirs have no unit
    // and run in the last shard; `peer::files_channel::` is clean, so it is a unit.
    for (const n of ['tests::one', 'tests::two', 'busy::tests::x1', 'peer::p3', 'root_test']) {
      expect(shard(p, n) === 3, `K=3: ${n} has no unit and runs in the last shard`);
    }
    expect(!p.args.flat().includes('tests::'), 'K=3: no shard is handed the dirty prefix tests::');
    expect(!p.args.flat().includes('busy::'), 'K=3: no shard is handed the dirty prefix busy::');
    expect(!p.args.flat().includes('peer::'), 'K=3: no shard is handed the dirty prefix peer::');
    expect(p.loose === 6, `K=3: six tests have no unit, not ${p.loose}`);
    expect(p.units === 6, `K=3: six units (alpha beta keep_busy peer::files_channel node media), not ${p.units}`);
    // Shard 2 skips the slow set: its media:: unit would otherwise take the slow tests.
    const s2 = p.args[1];
    if (s2.includes('media::')) expect(s2.includes('--skip') && s2.includes(slow[0]), 'K=3: shard 2 skips the slow set');
    expect(p.args[2].every((a, i) => (i % 2 === 0 ? a === '--skip' : true)), 'K=3: the last shard only skips');
  }
  {
    // More shards than units: a general shard dealt nothing runs NOTHING, never the whole suite.
    const p = plan(['a::t1', 'a::t2', 'b::t3'], 6, ['zzz::']);
    partitions(p, 'K=6 over two units');
    const empty = p.args.findIndex((a, j) => j > 0 && j < 5 && a[0] === NOTHING);
    expect(empty > 0 && p.tests[empty].length === 0, 'K=6: an empty general shard runs NOTHING');
    expect(p.slowCount === 0 && p.tests[0].length === 0, 'K=6: a stale slow set runs no test');
  }
  {
    // A prefix that is clean among the rest once the slow set is out.
    const p = plan(['x::slow::a::t', 'a::t2', 'a::t3'], 3, ['x::slow::']);
    partitions(p, 'a prefix clean once the slow set is out');
    expect(p.args.slice(1).flat().includes('a::'), 'a::, held by a slow test, is still a unit for the others');
  }
  {
    // The dealing balances by count, the largest unit first.
    const names = [];
    for (let i = 0; i < 50; i++) names.push(`big::t${i}`);
    for (let i = 0; i < 30; i++) names.push(`mid::t${i}`);
    for (let i = 0; i < 20; i++) names.push(`small::t${i}`);
    const p = plan(names, 3, []);
    const sizes = p.tests.map((t) => t.length).sort((a, b) => a - b);
    expect(sizes.join(',') === '20,30,50', `balance: units 50/30/20 deal one a shard, not ${sizes.join(',')}`);
  }
  throws(() => plan(['a::x', 'a::x'], 2, []), 'a listing with a name twice is refused');
  throws(() => plan(['a::x'], 0, []), 'zero shards are refused');
  throws(() => plan(['a::x'], 2, ['']), 'an empty slow filter is refused');
  throws(() => plan(['a::x'], 2, ['a b']), 'a slow filter with a space is refused');
  throws(() => select(['a'], ['--skip']), 'a --skip with no filter is refused');

  // libtest's selection, the rule every shard's arguments are written for.
  expect(select(['a::b', 'c::d'], []).length === 2, 'select: no filter runs every test');
  expect(select(['a::b', 'c::a::e', 'c::d'], ['a::']).join() === 'a::b,c::a::e', 'select: a filter matches anywhere in a name');
  expect(select(['a::b', 'a::c'], ['a::', '--skip', 'c']).join() === 'a::b', 'select: a skip removes what it contains');
  expect(select(['a::b'], [NOTHING]).length === 0, 'select: NOTHING selects no test');

  // verify names each fault it must catch.
  {
    const names = ['a::1', 'a::2', 'b::3'];
    const planned = [['a::1', 'a::2'], ['b::3']];
    expect(verify(names, planned, [['a::1', 'a::2'], ['b::3']]).length === 0, 'verify: a partition passes');
    expect(verify(names, planned, [['a::1', 'a::2'], ['b::3', 'a::2']]).some((f) => f.includes('in shard 1 and in shard 2')), 'verify: a test in two shards');
    expect(verify(names, planned, [['a::1'], ['b::3']]).some((f) => f.includes('a::2 is in no shard')), 'verify: a test in no shard');
    expect(verify(names, planned, [['a::1', 'a::2'], ['b::3', 'c::4']]).some((f) => f.includes('not in the whole listing')), 'verify: a test the whole listing lacks');
    expect(verify(names, planned, [['a::1', 'a::2', 'a::2'], ['b::3']]).some((f) => f.includes('twice')), 'verify: a test listed twice');
    expect(verify(names, [['a::1'], ['a::2', 'b::3']], [['a::1', 'a::2'], ['b::3']]).some((f) => f.includes('the test binary puts a::2 in shard 1')), 'verify: the binary and the plan disagree');
  }

  // count reads libtest's result line.
  {
    const ok = 'running 3 tests\ntest result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 7 filtered out; finished in 1.00s\n';
    expect(count(ok, 3, 10).length === 0, 'count: the handed tests, the rest filtered out');
    expect(count(ok, 4, 11).some((f) => f.includes('was handed 4')), 'count: a shard that ran fewer than it was handed');
    expect(count(ok, 3, 11).some((f) => f.includes("not the listing's 11")), 'count: a listing that does not add up');
    expect(count('no result here\n', 3, 10).some((f) => f.includes('0 test results')), 'count: a run with no result line');
    expect(count(ok + ok, 3, 10).some((f) => f.includes('2 test results')), 'count: a run with two result lines');
    const failed = 'test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 8 filtered out; finished in 1.00s\n';
    expect(count(failed, 2, 10).length === 0, 'count: a failed run still counts its tests');
  }

  // The listing parser keeps tests and benches, and drops cargo's other lines and CRs.
  expect(
    parseListing('a::b: test\r\nc::d: bench\n\nwarning: x\n3 tests, 0 benchmarks\n').join() === 'a::b,c::d',
    'parseListing: names, without CRs or summaries',
  );

  if (failures) {
    console.log(`${failures} self-test case(s) failed`);
    process.exit(1);
  }
  console.log('self-test: every case holds');
}

function main(argv) {
  const [cmd, ...rest] = argv;
  if (cmd === '--selftest') return selftest();
  const o = options(rest);
  if (cmd === 'plan' && o.dir && o.shards) return cmdPlan(o);
  if (cmd === 'verify' && o.dir && o.shards) return cmdVerify(o);
  if (cmd === 'count' && o.dir && o.shard && o.log) return cmdCount(o);
  console.error('usage: test-shard-plan.cjs plan|verify|count|--selftest; see the head of this file');
  process.exit(2);
}

if (require.main === module) {
  try {
    main(process.argv.slice(2));
  } catch (e) {
    console.log(`::error::test-shard-plan: ${e.message}`);
    process.exit(1);
  }
}

module.exports = { plan, select, verify, count, parseListing, NOTHING };
