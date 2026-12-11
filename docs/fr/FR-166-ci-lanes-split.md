# FR-166: A warm CI run takes at most 12 minutes, its long lanes split over the organisation's runners

**Issue:** [#4928](https://github.com/roomler/roomler-ai/issues/4928) · **Status:** claimed 2026-12-10, on the operator's
word that evening ("do A"), after #4927 had moved the integration suite onto the organisation's runner pool. P0, the
claim, is merged (#4929), and P1 (#4930): the shard planner and its runner, `fallback-family` on the cache restore, and
the Linux agent lane as three shards beside a job of its other steps. P2 (#4938) is merged: the Windows agent lane
the same way, its suite's shards under the bind audit. P3 and P4 (#4939) are merged: the Windows clippy, Windows
recorder and macOS lanes as matrices of three parts. P6 is built, in review: the docs, with a diagram of the lanes. No
acceptance criterion is met yet. It
follows [FR-6](FR-6-ci-release-build-speed-slo.md) (#773, closed 2026-10-30), whose goal for pull-request CI it takes up
again on the pool the repository has had since 2026-12-08.

**Anchors:** master `ba3b4bb86` (2026-12-10): the evidence and the design read the lanes as they were before P1. Where
the docs say what a phase built, they anchor the code it left.

Paths: `ci.yml` and `integration-tests.yml` are under `.github/workflows/`, `ci-seed-restore` and `ci-seed-save` under
`.github/actions/`.

## Goal

A warm `ci.yml` run, on a pull request or on master, finishes in at most 12 minutes on the clock, and no job in it takes
longer warm. The work stays as it is: every test and every check that runs today still runs, each exactly once.

FR-6 held pull-request CI at 4.9 to 7 min under a 10-minute goal (wave 14, 2026-09-28). The lanes have grown since. While
the repository lived in an account that ran at most 20 jobs at once, splitting a lane cost queue time, so FR-6 weighed
every new job against those 20 slots (its waves 24 and 27). Since 2026-12-08 the organisation's Enterprise pool starts
every job of a run within seconds: two runs of 33 and 34 jobs waited at most 4 and 5 s for a runner (#4927). A split now
costs runner minutes, which a public repository's standard runners do not bill, and no wall time.

## Evidence

### The baseline: eight green master runs

Runs 48643081444, 48642891727, 48594757169, 48517521512, 48347282226, 48281668049, 48266127466 and 48261510163,
2026-12-08 to 12-10, each job from its start to its end:

| Job | Median | Range |
|---|---|---|
| Windows agent unit tests | 22.7 min | 20.0 to 23.7 |
| Windows recorder identity (FR-85) | 21.1 | 13.4 to 22.6 |
| Windows overlay clippy | 19.9 | 12.8 to 21.1 |
| Agent tests (vp9-444, overlay, kernel TUN) | 18.5 | 17.5 to 19.7 |
| macOS overlay compile check | 17.7 | 13.8 to 21.9 |
| ffmpeg-encoder compile + dispatch locks | 11.1 | 10.2 to 12.6 |
| Recorder tests (FR-85) | 11.1 | 10.0 to 12.1 |
| Rust lint (fmt, clippy) | 11.0 | 8.4 to 12.3 |

A run is as long as its longest job. A pull request skips the master-only steps: #4927's two CI runs took 18.8 and 19.6
min (48632885218, 48637958652).

### Each long job is a series of steps on one runner

From run 48637958652, cargo's own `Finished … in` for the build and libtest's `finished in` for the run:

| Job | Steps | Where the time goes |
|---|---|---|
| Agent tests (`rust-agent`, `ci.yml:646-830`) | the vp9-444 check, the vp9-444 suite, tunnel-core, the CLI, the kernel TUN tests, DERP | the suite (`:752`): 3.0 min building, 8.7 running |
| Windows agent unit tests (`windows-agent-sessions`, `:2115-2292`) | the whole `--lib` suite under the bind audit, the real clipboard, the desktop-handle cells, tunnel-core's and the CLI's audited runs | the suite (`:2206`): 5.2 building, 7.6 running; the clipboard build 4.5 |
| Windows overlay clippy (`windows-overlay-clippy`, `:1929-2113`) | eight clippy steps over tunnel-core, roomlerd, roomlerdw, the LocalAPI, the MSI's DLL, the wizard, the companion | 0.7 to 4.7 min each, all of it building |
| Windows recorder identity (`windows-recorder`, `:2294-2428`) | two feature sets of roomlerd, clippy and tests of each | 0.6 to 4.1 min each |
| macOS overlay compile check (`macos-overlay-check`, `:1552-1927`) | about twenty `cargo check` and `cargo test` steps over several feature sets | one `cargo check -p roomlerd --lib --bins` of 7.7 min |

### The agent suites wait on six real-time tests

- **Linux**, "Test agent under vp9-444" (`ci.yml:752`): 5,449 tests in 524 s on run 48637958652. 1,500 finished in the
  first 60 s and 1,541 between 90 and 150 s. Then only 21 finished in 150 s, while the six
  `media_delivery::shaped_link::tcp_shape` tests held all four test threads: two `relay_writer` cells of 220 s
  (`agents/roomlerd/src/media_delivery.rs:13343-13352`) and four shallow-queue controls of 65 s (`:10114-10132`). The
  last 2,374 finished in 224 s.
- **Windows**, "Agent unit tests on Windows (the whole --lib suite)" (`ci.yml:2206`): 5,194 tests in 459 s, with the same
  stall: 25 tests finished between 90 and 240 s.
- Those six shape a real loopback link in real time, twenty samples of a second each (`media_delivery.rs:7406-7407`).
  More cores do not shorten them. A shard of their own takes them out of the other tests' way.
- Without the stall, the rest of the Linux suite takes about 374 s on four threads, and the Windows suite about 310 s.
  Split in two, each half takes about 3 min, beside the slow shard's 220 s.

### A shard cannot be handed its test names on Windows

The integration suite deals test names to shards and runs each with `--exact` (`integration-tests.yml:393-403`). The
agent suites' names average 70.3 characters, so a third of the Windows suite is about 120 KB of arguments, and a Windows
command line holds 32,767 characters. A shard is therefore handed a few module filters. libtest matches a filter as a
substring anywhere in a test's name, so a module's filter can take other modules' tests too: `tests::`, the filter of a
top-level module of two tests, matches 5,125 others in the Linux suite, and eight more modules' filters match 9 to 80
tests outside them. The plan below stays exact whatever a filter matches.

## Design

### The shard planner: each test in one shard, by construction

`scripts/test-shard-plan.cjs` (new) reads a suite's listing (`<test binary> --list --format terse`) and prints each
shard's libtest arguments, the same for every shard that reads the same listing:

1. Shard 1 takes every test whose name contains the slow set's filter, `media_delivery::shaped_link::tcp_shape::`.
2. The other tests are grouped by top-level module. A module whose `<module>::` filter matches no test outside it is
   clean. Every other module, and every test whose name has no `::`, goes to the last shard.
3. The clean modules are dealt to shards 2 to K by test count, the largest first, each to the shard with the fewest.
4. Shard j runs its own filters and skips the slow set's filter and every filter of the shards before it. The last shard
   runs no filter and skips all of them.

A test therefore runs in the first shard whose filter it contains, or in the last: in exactly one, whatever the filters
match. Two checks hold the plan to the binary's own filtering:

- Before its run, each shard lists every shard's arguments through the test binary (`--list` honours filters and
  skips), and fails unless the lists together hold the whole listing, each test once.
- After its run, the shard's `test result` must count exactly the tests it was handed, as the integration suite's
  shards already do.

A filter that grows stale (a slow test renamed, a module split) costs balance, never a test.

### A job split off a lane starts warm

`ci-seed-restore` gains an input `fallback-family`. When the job's own family has no assets on the `seed-cache` release
yet (`action.yml:99-103`, where it builds cold today), it restores the family of the lane the job was split from, and
says so. Its key and `exact` stay its own, so the first master run publishes the new family. A pull request never
publishes (FR-6 wave 14), so without the fallback a new job's first runs, its PR's own and master's first, would build
cold.

### The phases

- **P1, the Linux agent lane.** `rust-agent` becomes a matrix of three shards of "Test agent under vp9-444", named
  `Agent tests (vp9-444) N/3`. Each restores the lane's family `agent`, builds the suite's test binary and runs its
  share, and shard 1 publishes. A new job takes the lane's other steps: the vp9-444 check, tunnel-core, the CLI, the
  kernel TUN tests and DERP, with its own family falling back to `agent`. `Rust checks` (`ci.yml:1513-1550`) needs both.
  Expected: about 9 min a job (setup 2, build 3, tests 4).
- **P2, the Windows agent lane.** The whole-suite step becomes three shards under the bind audit, family
  `windows-sessions`. The desktop-handle cells run on shard 2, from the suite's binary as now: replayed from run
  48637958652's finish times, the plan gives shard 2 the least test time (about 115 s, against 239 for the slow set and
  144 for the last shard). The real clipboard and tunnel-core's and the CLI's audited runs move to a job of their own,
  falling back to `windows-sessions`. Expected: about 10 min (setup 1.5, build 5.2, tests at most 4).
  The audit fails an image that made no bind, as a binary that never ran under it, and shard 1's `tcp_shape` cells
  bind nothing: shard 1's audit takes `-MayBindNothing`, and shards 2 and 3, which run the same binary under the same
  pattern, keep the rule.
- **P3, Windows overlay clippy and the Windows recorder.** Each becomes a matrix of three parts, each part a job on a
  runner of its own. Each step runs in one part (its `if` names `matrix.part`), the parts grouped by the builds their
  steps share, and each part has a cache family of its own that falls back to its lane's. Measured per step, the
  clippy lane's longest part is the setup wizard and its EXE, 357 s of steps on run 48637958652, and the recorder's is
  clippy with the identity rule's units, 437 s on master run 48643081444. Two parts a lane would leave 8 to 10 min of
  steps in a part, and master's runners run the recorder's steps about 1.5 times as long as that PR run's did (the
  field log), so a part is sized for the slower runner.
- **P4, the macOS overlay check**, the same way, in the same pull request as P3. The Mac-only units' step loses its
  no-features check to a step of its own in another part, so that part is the units' test build alone: about 515 s of
  steps on master run 48643081444, where the step took 581 s with the check.
- **P5, the jobs at 11 to 12 min** (ffmpeg-encoder, the recorder tests, lint), if master's medians stay over 12 after P4.
- **P6, docs**: `docs/testing.md` and `docs/build-caches.md`.

## Phases

| Phase | What | Kill switch | Status |
|---|---|---|---|
| P0 | This spec, the registry row, #4928 | — | merged (#4929) |
| P1 | `fallback-family`, the planner and its self-test, the Linux agent lane | revert its PR | merged (#4930) |
| P2 | The Windows agent lane | revert its PR | merged (#4938) |
| P3 | Windows overlay clippy, the Windows recorder | revert its PR | merged (#4939) |
| P4 | The macOS overlay check | revert its PR (P3's) | merged (#4939) |
| P5 | The 11 to 12 min jobs, if needed | revert its PR | not started |
| P6 | Docs, with a diagram of the lanes | — | built, in review |

## Acceptance criteria

- [ ] AC1: each agent suite runs in shards whose plans partition its listing, checked at runtime against the test
      binary, and each shard runs exactly the tests it was handed, on the PR runs and on master.
- [ ] AC2: a job split off a lane restores a warm cache on its first run (its log names the fallback family), and the
      next master run publishes its own family.
- [ ] AC3: over eight consecutive green master runs after the last phase, every job's median is at most 12 min warm,
      and so is the median run. The baseline above fails it: five jobs have medians of 17.7 to 22.7 min.
- [ ] AC4: the same on the next five pull requests that run the heavy lanes.
- [ ] AC5: docs: `docs/testing.md` and `docs/build-caches.md` say what this built (the shards, the planner, the
      fallback families), with a diagram of the lanes, and `docs/README.md` links them.

## Open decisions

- **D1: shards per suite.** Three to start, the count being the matrix's length. Each shard builds the test binary
  itself, so a fourth costs a build of runner time and saves little: the slow shard's 220 s is the floor.
- **D2: the slow set is a named filter**, not a file of measured durations. A stale filter costs balance, never a test.
- **D3: larger runners**, billed even for a public repository: the operator's decision, not taken here.
- **D4: the six real-time tests' own length** belongs to FR-148, whose cells they are. Not changed here.

## Out of scope

- What any test or check does, and which runner image it runs on.
- The release workflows: `release-agent.yml` takes about 7 min on the clock since FR-6 wave 29.
- `integration-tests.yml`, which #4927 put on eight shards (12.3 to 12.6 min a run).

## Related

[FR-6](FR-6-ci-release-build-speed-slo.md) (#773), #4927 (the runner pool and the integration suite's eight shards),
FR-148 (the `tcp_shape` cells).

## Field log

- 2026-12-10: the baseline above, eight master runs. Against AC3 it fails: five jobs have medians of 17.7 to 22.7 min,
  three more of 11.0 to 11.1.
- 2026-12-10, P1's PR run (48658558920): the Linux shards took 8.5, 6.8 and 19.5 min, and `rust-agent-overlay` 7.4.
  Each shard's listings partitioned the 5,449 tests as planned (51 + 2,699 + 2,699), and each ran exactly the tests it
  was handed. Shard 3 drew a slow runner: its build of the same 17 crates took 13 min 40 s, against 2 min 21 s and 3 min
  25 s on the other two, while its 2,699 tests took 157 s. `rust-agent-overlay` restored `agent` through the fallback.
- 2026-12-10, master run 48663282428 (P1's merge): the Linux shards took 8.2, 8.0 and 5.5 min and `rust-agent-overlay`
  7.5. Shard 1 published `agent`, and `rust-agent-overlay` its own family, `agent-overlay`, on the `seed-cache` release.
- 2026-12-10, P2's PR run (48663659790): shards 2 and 3 took 9.2 and 8.8 min, and `windows-agent-extras` 9.2, having
  restored `windows-sessions` through the fallback. Each shard's listings partitioned the 5,194 tests as planned (51 +
  2,572 + 2,571). Shard 1's 10 tests passed (41 ignored on Windows) in 241 s, and its audit failed it: "No bind and no
  listen by a process named `roomlerd-*.exe`: it never ran under the audit". The report takes an image with no bind
  for a binary that never ran, and the `tcp_shape` cells bind nothing: of the 109 events in the window, none was the
  test binary's. Shard 1's audit now takes `-MayBindNothing`, under which a bind off loopback still fails.
- 2026-12-10, P2's PR run on its fixed head (48666712801, `758a717d1`): the shards took 9.5, 8.6 and 9.6 min and
  `windows-agent-extras` 10.4. Shard 1's audit said that its tests may bind nothing, and shards 2 and 3's that every bind
  was on loopback; each shard ran exactly the tests it was handed. Merged as `55ec2eca1`.
- 2026-12-10: master run 48643081444's Windows recorder restored its cache exactly (`same key`, 3,334 MB) and still
  ran each step about 1.5 times as long as PR run 48637958652's: clippy 169 s against 112, the identity rule's units
  266 against 167, keep busy's host 230 against 145. The same lane took 21.1 min on that master run and 14.0 on the PR
  run. A lane's range on master is its runners, not its cache, so P3 and P4 size their parts for the slower runner.
- 2026-12-10, P3's PR runs. On 48663962405 (head `c5cf5c5a9`, over P2's first head) all nine parts were green: clippy
  7.8, 8.6 and 7.6 min, the recorder 8.9, 8.6 and 7.9, macOS 10.2, 7.5 and 7.2. Part 1 of each lane restored the lane's
  family, and parts 2 and 3 restored it through the fallback. On 48667409007 (head `076848cbd`, over P2's fixed head)
  every job of the run was green, and its longest was `ffmpeg-encoder` at 12.1 min.
- 2026-12-10, P3 and P4 merged as `bb90dcc96`. PR run 48670804583 (head `30c89bcf3`), the first with every phase in
  place: its first job started and its last ended 10.7 min apart, and its longest job was `ffmpeg-encoder` at 10.5 min.
  The split lanes' jobs took 4.8 to 10.4 min. `docs/testing.md` holds the table, against the lanes' baseline medians.
