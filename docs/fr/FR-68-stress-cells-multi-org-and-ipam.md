# FR-68: Stress cells for multi-org guard contention and IPAM growth

**Status**: **every AC met except AC2**, which is deliberately deferred and is
the operator's call to build or drop (see "Is AC2 worth its cost?"). The P1 tail
(AC3, AC4, AC9's emitted WARN) merged on 2026-10-29 as
[#3097](https://github.com/gjovanov/roomler-ai/pull/3097), each test shown RED on
the shipped behaviour and GREEN on the fix (field log 2026-10-29);
AC6 was re-read 2026-10-29 on two two-org hosts running the released 0.4.185.
· **Owner**: overlay/networking ·
**Issue**: [#1272](https://github.com/gjovanov/roomler-ai/issues/1272)

**Extension C3** (claimed on #1272 2026-11-23, before any of its code): the same
subnet approved in two orgs, AC12-AC15, all open. Its P8 ships in #4279's PR.

## Goal

Turn two overlay properties from **promises into properties**:

1. **FR-47's growth half can come out of the dark.** `overlay.multi_block_enabled` is
   `false` because its P5d wire-compatibility claim was never tested. FR-47's own spec says
   it "must be tested against a pinned old-agent decoder, not argued"
   (`docs/fr/FR-47-overlay-multi-block-ipam.md:169`). Until that exists, an org that reaches
   1 022 devices is refused an address.
2. **A #1237-class multi-org route war becomes catchable before the field.** It is fixed
   (`57cc7223` / #1246, shipped 0.4.51), but nothing in CI or the VM matrix would catch the
   next one — FR-61's matrix is single-tenant by construction.

## Evidence (why this exists)

- **#1237 ran for weeks in the field.** Two per-org runtimes evicted each other's
  `fd72:6f6f:6d6c::/96` on every guard wave: ~100 carrier revalidations/min, **718
  evictions/day on neo16**, CORPLAP-3 the v4 twin. Nothing failed; it was pure waste plus
  demoted real carriers.
- **The same shape against a third party is unbounded.** Our guard evicted Cisco
  AnyConnect's route mirrors **25,197 → 33,294 in one day** while Cisco re-added within
  milliseconds. Neither side holds the FIB and nothing yields (§ auto-yield below).
- **The matrix cannot see either.** FR-61 has one `VMTEST_TENANT_ID` and one
  `VMTEST_EPHEMERAL_KEY`; every guest driver performs exactly one enrollment. There is no
  multi-org cell and no IPAM cell — verified by exhaustive grep, not assumed.
- **`multi_block_enabled` has never run anywhere but a unit test.** Its one e2e
  (`crates/tests/src/overlay_growth_tests.rs`) fakes the scale with a cursor jump and says
  so in its own header; it cannot prove an *old daemon* sizes its netmask and NAT scope
  correctly from the string the server sends.

### C3: the same subnet approved in two orgs (extension, 2026-11-23)

Read on master `c05a5644e` while fixing
[#4279](https://github.com/gjovanov/roomler-ai/issues/4279). This extends FR-68's second
goal, catching a #1237-class multi-org route war before the field, from overlay addresses
to **approved subnet routes**.

- Multi-org gives each org its own TUN adapter on every OS, and each org's runtime runs its
  own route guard (`docs/multi-org.md`, "Per-org TUN adapters").
- Nothing stops two tenants from approving the same CIDR, because private ranges overlap
  across tenants. A host in both orgs then installs that CIDR on both adapters.
- Install writes the route with `ip route replace` on Linux and delete-then-add on macOS, at
  every carrier install, so the last carrier install wins and then all is quiet. On Windows
  the two rows coexist, because each write touches only its own interface's row.
- #4279's first design would have started a war. It re-asserted subnets every wave with
  install's write, so on Linux and macOS each org's guard would displace the other's route
  on every wave: a self-sustaining flip at about #1282's rate (~20 waves/min per runtime),
  plus #1856's hole on macOS at each flip.

## Key design (anchors verified against `origin/master` @ `b91a7404`)

### Three layers, cheapest first

**L1 — in-repo tests.** Most of the IPAM risk is closable without a VM:

- **The decoder pin.** No test feeds a P5d netmap *containing* `cidrs` into a pre-P5d
  decoder. `a_pre_p5d_netmap_still_decodes_and_carries_no_block_list`
  (`crates/remote_control/src/signaling.rs:7399`) only tests old-server → new-decoder.
  Copy `agent-v0.4.42`'s `OverlayNetworkInfo` verbatim as a local struct and decode a real
  grown-org netmap into it.
- **Cross-tenant carve racing a grow.** `allocate`'s `DuplicateKey` arm
  (`crates/services/src/dao/overlay_block.rs:216`) is single-block-shaped: with multi-block
  the `network_id_1` index is dropped, so a `DuplicateKey` can only mean *another tenant
  took the slot* — yet the arm returns the network's existing block, the grow is a silent
  no-op, and the joiner is refused `AddressSpaceExhausted`.
- **Renumber-after-grow `seq` collision.** The renumber route
  (`crates/api/src/routes/overlay_block.rs:538-552`) uses the **singular**
  `find_assigned_for_network` and stamps `seq: 0`; `crates/db/src/indexes.rs:417` is a
  plain, non-unique `{network_id, seq}`. A tie on the sort key silently re-points every
  ordinal above it — the exact failure `seq` exists to prevent.
- **The one-way door.** `ensure_indexes(db, false)` after a network holds two assigned
  blocks must fail loudly (`crates/db/src/indexes.rs:17-21`). Untested.
- **Grow-while-live.** `OverlayNetmapDelta` carries no network info
  (`crates/modules/network/src/overlay.rs:781-807`), so a live subnet router never learns the space
  grew; its NAT scope stays block-0-only until the runtime restarts. Assert the bound.

**L2 — two VM cells** (FR-61 matrix, dedicated vmtest orgs, destructive).

**L3 — fleet, read-only.** Two `roomler peers --json` + `roomler status` snapshots ≥30 s
apart on the real multi-org Windows hosts (neo16, CORPLAP-3). No mutation, no VPN cycling,
nothing on prod cluster nodes.

### Why each cell lands on the lane it does

- **Multi-org ⇒ win11.** `defend_self_route` is **Windows-only**
  (`crates/tunnel-core/src/overlay/tun.rs:2778-2834`; no-op default at `tun.rs:95`). An
  Ubuntu cell would pass vacuously.
- **IPAM ⇒ ubuntu.** The pre-P5d degradation is in NAT *scope* — which CIDRs get a
  MASQUERADE rule (`crates/tunnel-core/src/overlay/nat.rs:800-822`) — which is
  platform-independent, and the ubuntu lane is the cheaper driver.

### What actually breaks on a pre-P5d agent (narrower than assumed)

A pinned old agent receives its **own** block in the per-recipient `cidr`
(`crates/modules/network/src/overlay.rs:750-753`), so netmask, per-peer `/32` routes and
`set_local_scope` are all **correct**. Unknown *fields* are silently ignored — there is no
`deny_unknown_fields` anywhere in `crates/remote_control` or `crates/tunnel-core`. Unknown
*variants* are fatal to the whole `ServerMsg` parse, but `agent-v0.4.42` already carries
`OverlayJoinRefused`, and the server gates that send on `supports_join_refusal` anyway.

The one real degradation: **a pre-P5d subnet router masquerades only its own block**, so
traffic from block 1 to a LAN behind a block-0 router black-holes one-way, silently.

⚠️ The genuinely catastrophic shape is a **pre-P5d SERVER** against a grown org with
**mixed prefixes** (`/16` block 0 + `/22` block 1): the node computes a connected prefix
that swallows other tenants' blocks. Uniform `/22` survives a rollback by accident.

### The two gaps in #1246's shipped fix, closed here

**C2(a)** `foreign_in_block_fp` (`tun.rs:816-820`) still reads
`r.InterfaceLuid.Value == ours` where its three siblings were converted to
`route_belongs_to_us` (`tun.rs:681`, `:755`, `:867`). #1246's commit message claims all four
were converted; three were. A sibling org's peer churn therefore flips the in-block debounce
fingerprint and triggers a full FIB walk that deletes nothing — the anti-flap guard defeated
on exactly the multi-org host it was written for.

**C2(b)** FR-64 C2 specifies "a WARN when two orgs' blocks overlap". It was never
implemented (`grep -i overlap` over `tun.rs` and `agents/roomlerd/src/overlay.rs` finds
nothing). With nested blocks — a legacy `/10` primary beside a carved `/22` secondary —
`defended_ula_prefix` (`tun.rs:1773-1791`) produces **nested, not disjoint** v6 prefixes and
the war can silently re-open.

⚠️ A WARN is a detector, not a fix. It makes the condition attributable instead of silent —
the argument FR-33's `lan` line won on. The structural fix (refuse to carve a block nested
inside a live one) belongs to FR-47's reconciler, not here.

### The assertion surface does not exist yet (C1)

There is **no counter** for route evictions or carrier revalidations. Both are log-only,
throttled to **1 WARN/min/prefix** carrying `suppressed_since_last` — a naive `grep -c`
under-reports by up to 40×. Three cumulative counters, following the canonical path
`crates/tunnel-core/src/evidence.rs:36-37` → `crates/localapi/src/lib.rs:292` →
`agents/roomler-cli/src/localclient.rs:1400-1406`:

`ROUTE_EVICTIONS` (split `sibling` / `foreign`) · `ROUTE_WAVES` · `FORCED_REVALIDATIONS`

Cumulative, printed only when non-zero, carrying the "DIFF two readings" note.

### Auto-yield is still gated to metric-0 — noted, not fixed here

The per-prefix strike counter and the `keeps DISAPPEARING` WARN are generalised to every
metric (`tun.rs:488-528`), but the **yield latch is hard-gated on `metric == 0`**
(`tun.rs:517-527`) and metric-0 is default-OFF, so on the fleet the latch is dead code.
A metric-1 war — Cisco's, or #1237's — can never self-limit. Out of scope here; recorded so
the next reader does not assume back-off exists.

## Phases

| # | Phase | Kill switch |
|---|---|---|
| P0 | Claim FR-68 (spec + ledger row, same commit) + issue | — |
| P1 | L1 in-repo tests | n/a (tests only) |
| P2 | C1 — three cumulative counters; field-verify on neo16 + CORPLAP-3 | read-only instrumentation |
| P3 | C2(a) predicate swap · C2(b) overlap WARN | `OVERLAY_SIBLING_EXEMPT` (a); WARN-only (b) |
| P4 | Harness two-tenant plumbing + full 18-cell regression run | `VMTEST_TENANT_ID_B` absent ⇒ cells NA |
| P5 | The two cells, incl. the `multiorg-control` negative control | the cell tuples |
| P6 | L3 fleet read-only arm | — |
| P7 | Handover; decide on `multi_block_enabled` | the flag itself |
| P8 | **C3(a)** the route guard only restores a MISSING subnet route and never displaces one, on every OS (Linux: a read, then an exclusive `add`; macOS: the three-way read, an `add` only on Absent; Windows: `ensure` on our row, with #1328's stand-down). Install is unchanged. Ships in #4279's PR | `ROOMLERD_OVERLAY_SUBNET_GUARD=0` (the guard's subnet arm) |
| P9 | **C3(b)** the overlap WARN extended to approved subnets: two orgs on one host that route overlapping CIDRs emit one WARN naming the CIDR and both orgs | WARN-only |
| P10 | **C3(c)** a two-org stress cell with the same CIDR approved in both orgs, plus a negative control | the cell tuples |

## Acceptance criteria

- [x] **AC1** A pre-P5d `OverlayNetworkInfo` decodes a real grown-org netmap without error
      and ignores `cidrs` — proven with the struct copied verbatim from `agent-v0.4.42`.
      (`a_grown_org_netmap_decodes_on_a_pinned_pre_p5d_agent`, unit, RED-first `a35720b6`;
      `overlay_growth_tests` against a server-produced netmap, `182a4121`; both re-run
      2026-10-29 — field log below.)
- [ ] **AC2** A real `agent-v0.4.42` daemon meshes in a grown org, and its **subnet-router**
      limitation is demonstrated rather than assumed (block-1 → block-0-router LAN).
      (**Deferred — the operator's call**: the population it protects is zero while
      `multi_block_enabled` is off everywhere; see "Is AC2 worth its cost?".)
- [x] **AC3** A cross-tenant carve racing a grow does not silently refuse the joiner.
      (`a_cross_tenant_carve_racing_a_grow_is_retried_above_the_winner`, RED on the
      shipped discriminator, GREEN on the `seq`-scoped one — field log 2026-10-29.)
- [x] **AC4** Renumber against a grown org does not duplicate a `seq`.
      (`renumber_refuses_a_grown_network_before_touching_it` + the `(network_id, seq)`
      assigned-unique guard, `flipping_multi_block_on_installs_the_position_guard`, each
      RED with its fix flipped back — field log 2026-10-29.)
- [x] **AC5** `ensure_indexes(db, false)` after growth fails loudly.
      (`turning_multi_block_off_after_a_grow_fails_the_boot_loudly`, RED-first `044f08f2`,
      re-run 2026-10-29 — and green under every RED-run flip, since the door is the
      `network_id_1` index, which none of them touches.)
- [x] **AC6** `ROUTE_EVICTIONS` / `ROUTE_WAVES` / `FORCED_REVALIDATIONS` are live and were
      read on two real multi-org hosts, **as a diff of two readings**. (2026-09-04 on
      0.4.63 — neo16 + CORPLAP-1, #1272; re-read 2026-10-29 on the released 0.4.185 —
      neo16 + CORPLAP-1, both `primary` + `jovanov` on `overlay tun`, two readings
      5 min 28 s apart, no decrease — field log below. A 2026-10-27 "re-read" recorded
      here earlier is retracted: no fleet read stands behind it.)
- [x] **AC7** With C2(a)+C2(b), a two-org Windows guest shows **zero sibling evictions**
      over a sustained window. (`multiorg` cell, 2026-09-04: `evicted +0` over 80 waves.)
- [x] **AC8** The negative control (`OVERLAY_SIBLING_EXEMPT=0`) **reproduces** the war —
      i.e. AC7 is not passing vacuously. (`multiorg-war` cell, 2026-09-04: `evicted +67`,
      `+66` in the full matrix.)
- [x] **AC9** A nested-block pair (legacy `/10` primary + carved `/22` secondary) emits the
      overlap WARN. (The decision: `nested_blocks_count_as_overlapping` and the
      `overlapping_sibling` vectors, #1303. The emitted line, captured:
      `a_nested_legacy_and_carved_pair_emits_the_overlap_warn`, RED with the WARN
      suppressed and GREEN restored, 2026-10-29. The field condition is unreachable on
      today's fleet by construction — every org is carved — so a test is the strongest
      evidence available, stated as such.)
- [x] **AC10** The 18 pre-existing vmtest cells are unchanged by the two-tenant plumbing.
      (Full 20-cell matrix 2026-09-04: `pass=92 fail=0`.)
- [x] **AC11** Docs updated, with diagrams, and linked from `docs/README.md`:
      `docs/multi-org.md` §4.2 "Growth, and the allocator's two races" (sequence diagram)
      and § "The sibling route defence — counters, the overlap WARN, the stress cells"
      (flowchart, the counters table, the three cells, the overlap WARN); the
      `overlay_blocks` and unique-identity rows in `docs/data-model.md`; the
      `multi-org.md` row in `docs/README.md`'s index — all in the P1-tail PR.
- [ ] **AC12** (C3) The route guard restores a missing approved subnet route within one
      wave and never displaces a route that holds the prefix. Unit cells on Windows, Linux
      and macOS; lab cells on a Windows and a Linux client (#4279).
- [ ] **AC13** (C3) A host whose two orgs route overlapping subnet CIDRs emits the overlap
      WARN naming the CIDR and both orgs, and disjoint subnets emit none.
- [ ] **AC14** (C3) A two-org Linux guest with the same CIDR approved in both orgs shows
      zero subnet route flips over 10 minutes: the wave counters stay at cadence. The
      negative control (the guard writing with `replace`) reproduces the flip.
- [ ] **AC15** (C3) Docs: this spec, and `docs/overlay-communication.md`'s route-guard
      section, cover subnets.

## Open decisions

- Whether `multi_block_enabled` flips on after P5, or waits for a real org to approach its
  ceiling. Largest org today is 17 devices against 1 022.
- Whether the mixed-prefix (`/16` + `/22`) shape should be **refused at grow time** rather
  than merely tested — it is the only shape where a server rollback is catastrophic.
- (C3) **Which org's subnet route wins at install time.** Today the last carrier install
  wins. The choices: keep that; make install restore-only too, so the first install wins;
  or a deterministic rule on the host. This needs the operator's word. Until then, C3(a)
  only stops the guards from fighting.

## Out of scope

- Generalising auto-yield beyond metric-0 (its own FR — see above).
- The structural fix for nested blocks (FR-47 reconciler).
- The pump-loop stall detector and the other items from the blocking-work analysis.
- Anything that mutates grox / demo / jovanov: the fleet arm is **read-only**.
- (C3) A revoked subnet's route stays until the next carrier install, and eviction deletes
  no subnet route. Both are pre-existing, as on master.
- (C3) Peer `/32`s keep their write. Their cross-org case is AC9's nested-block WARN.

## Where this stands — 2026-10-29

Everything agent-reachable is done once the P1-tail PR merges (the ticks above
ride in it); the card is parked at *ready* for two operator decisions, neither
of which a worker may take:

1. **AC2** — build the IPAM VM cell (a disposable `roomler-ai-ipam` namespace
   with `MULTI_BLOCK_ENABLED`, an org, an anchor, a pinned `agent-v0.4.42`
   acting as a block-0 subnet router, a block-1 node) or drop the criterion.
   The recommendation below ("Is AC2 worth its cost?") stands: the population
   it protects is zero until an org approaches 1 022 devices, and the L1 tests
   now cover the decoder, the netmask, the door and both allocator races.
2. **`multi_block_enabled`** — flip it for an org that needs it, or leave it
   dark. The P1 tail closed the two allocator races the flip would have
   exposed (a lost slot race on a grow refusing the joiner; twin blocks at one
   position), and the renumber route now refuses a grown network instead of
   corrupting its list — so the door is safer to walk through than it was, but
   it is still one-way.

What the P1 tail changed, and why the 09-03 handover's "resists a
deterministic test" no longer holds: the allocator is now two halves
(`next_free_slot` / `claim_slot`, `crates/services/src/dao/overlay_block.rs`),
so the interleaving — another tenant's carve landing on the slot a grow just
read — is staged by calling the read, letting a stranger carve, then calling
the write. The hook the handover said did not exist is the seam the test
needed, and the seam made the bug plain: the collision arm re-read "any
assigned block of this network", which on a grow is always block 0.

## Where this stands — handover, 2026-09-03

### Shipped (branch `fr68-stress-cells`, PR #1273 — not merged)

| Commit | What |
|---|---|
| `a604490c` `325b2f2a` | FR claimed (spec + ledger row in one commit), issue linked |
| `a35720b6` | P1 — pinned pre-P5d decoder test (unit) |
| `182a4121` | P1 — same claim against a **server-produced** netmap (e2e) |
| `044f08f2` | P1 — one-way door: `multi_block` off after a grow fails the boot |
| `293d35a0` | C1 — four route-guard evidence counters |
| `dbf548b9` | C2 — `foreign_in_block_fp` predicate + the overlap WARN |

Deploy repo, branch `fr68-vmtest-cells` (pushed, no PR yet): `129c33e` — the
two-tenant plumbing.

### The finding that should change how the rest is scoped

**The pre-P5d blast radius is much smaller than FR-47 assumed.** An old agent is
sent its OWN block in the per-recipient `cidr`, so its netmask, its per-peer
`/32`s and `set_local_scope` are all correct, and unknown *fields* are ignored
(no `deny_unknown_fields` anywhere in `remote_control`/`tunnel-core`). The only
real degradation is a pre-P5d **subnet router**: it masquerades one block, so
traffic from block 1 to a LAN behind a block-0 router black-holes one-way,
silently. Ordinary peer-to-peer overlay traffic in a grown org is unaffected.

⇒ The IPAM cell only needs to cover the **subnet-router** role. A plain node
proves nothing that `a35720b6`/`182a4121` do not already prove.

### What is left, in order

### ⚠️⚠️ The IPAM cell CANNOT run against production — verified, not assumed

Growth is gated server-side on `overlay.multi_block_enabled`
(`crates/modules/network/src/overlay.rs:530`). The prod configmap
(`k8s/base/configmap-roomler2-config.yaml:62`) sets
`ROOMLER__OVERLAY__BLOCKS_ENABLED: "true"` and **sets `MULTI_BLOCK` nowhere**, so
production runs the code default `false`. Turning it on is a **one-way door for
that database**: once any network holds two assigned blocks the
one-block-per-network index cannot be recreated and the boot fails loudly —
which `044f08f2` now proves rather than assumes.

So the plan as approved was circular: it wanted to verify growth on the org
whose server has growth switched off, and the switch is the thing the
verification exists to license.

**~~Resolution — the `e2e` overlay.~~ ⚠️ RETRACTED 2026-09-04 — do NOT use it.**
`k8s/overlays/e2e` is a complete, separate, non-ArgoCD-managed stack, which is
why it looked right. But measured on the cluster: the `roomler-ai-e2e`
namespace is **live and 120 days old**, and a **cron job runs against it nightly
at 03:30 UTC** (`e2e-nightly.sh` out of `~/wt-e2e-lane`, FR-37). It is a
standing shared dependency, not a scratch stack.

Putting a **one-way door** on someone else's nightly lane is a bad trade: if the
flag is ever set back to `false`, `ensure_indexes` refuses the boot by design
and the e2e stack simply stops starting, with a failure that reads as an
unrelated boot error. (Its mongo is `emptyDir`, so the door resets on a pod
recycle — that lowers the severity but does not make it someone else's stack to
change.)

**Use a separate disposable namespace instead** — `roomler-ai-ipam`, copied
from the e2e overlay as a template (it already has ephemeral storage and
plaintext secrets, both of which suit a throwaway). The door is then confined to
a database that exists only for the test.

⚠️ The cell also needs `VMTEST_SERVER` to be per-cell rather than global —
currently one value in `lib.sh:18`.

### ⚠️ Is AC2 worth its cost? An honest read before anyone builds it

The IPAM VM cell uniquely proves ONE thing: that a real pre-P5d binary acting as
a **subnet router** in a grown org black-holes block-1 traffic one-way. Note
what is already closed without it — the pinned decoder accepts a real grown-org
netmap (unit + e2e), the netmask it derives is correct, and the one-way door
fails loudly. The remaining gap is NAT *scope* with real traffic, and the
mechanism is not in doubt: `nat::enable` took a scalar `overlay_cidr`, so one
MASQUERADE rule.

Against that: a new k8s stack, an org, an anchor, a guest driver and a cell.

And the population it protects is **currently zero** — `multi_block_enabled` is
off everywhere, so no org has grown, so no pre-P5d subnet router can be in a
grown org. The largest org today is **17 devices against a 1 022 ceiling**.

⇒ Recommendation: **defer AC2 until an org actually approaches its ceiling**,
and treat the L1 tests plus the documented mechanism as sufficient to enable
`multi_block_enabled` for a single org that needs it. Build the cell when the
first org gets close — the risk it covers does not exist until then. This is a
judgement, not a blocker: the plumbing notes above make it a day's work whenever
it IS wanted.

**The per-cell plumbing is smaller than it looks, with one trap** (checked
2026-09-04, so the next session need not rediscover it):

- Every consumer reads `VMTEST_SERVER` / `VMTEST_TENANT_ID` /
  `VMTEST_EPHEMERAL_KEY` as plain shell variables, and each cell script is its
  OWN process that sources `lib.sh`. So a cell that needs a different server
  just re-assigns them at the top of its branch — **no `lib.sh` refactor**.
- ⚠️ **`api_login` caches `API_TOKEN` and early-returns** (`lib.sh:146-148`).
  Re-assigning `VMTEST_SERVER` without also clearing `API_TOKEN=""` sends the
  OLD server's bearer to the new one — an auth failure that reads like a
  permissions problem rather than a plumbing one.
- ⚠️ The run-level teardown baseline in `vmtest.sh` is taken against the
  ORIGINAL server, so it cannot see rows the IPAM cell creates elsewhere. That
  cell must delete its own rows, the way the multi-org cell already deletes
  org B's (`teardown-b`).

Remaining cost is the stack itself, not the harness: an `e2e` deployment
carrying `ROOMLER__OVERLAY__MULTI_BLOCK_ENABLED: "true"`, plus an org and an
anchor on it.

The multi-org cell has no such problem: it needs two orgs, not a server flag,
and can run against prod.

**P5 — the two cells.** Blocked on nothing but work + a harness run.
- `guest/win-lane.ps1`: extend `[ValidateSet('system','attended','user')]` with
  `multiorg`; `lanes/win11/cell.sh:110` lifting loop gains `multiorg-mesh`,
  `multiorg-noevict`, `multiorg-control`.
- `guest/linux-lane.sh`: an `ipam` branch; `lanes/ubuntu/cell.sh:79` gains
  `ipam-grown`, `ipam-router`, `ipam-pinned`.
- Add the tuples to `vmtest.sh` `default_cells` **last** — they were
  deliberately withheld from `129c33e` because the lane scripts reject an
  unknown `--type`, and advertising a cell with no driver breaks a matrix run.

⚠️ **The guest sequence must resolve two rules that collide.** Flipping
`overlay_multi_org` requires a daemon restart (`org_join.rs:100-104,222-247`),
while FR-51 says never SIGTERM an ephemeral daemon — it self-unenrolls and its
row is deleted. Resolution: write the FULL config (both enrollments + the flag)
*before* the daemon's single clean start. install → stop the auto-started
configless service → enroll primary → enroll `--label b` → set flag +
`org overlay b tun` → **one** clean start.

⚠️ **The negative control is a PASS, not an expected failure.**
`expected-failures.txt` is an exact result-id match; putting an intentionally
inverted cell in it would rot the ledger. `multiorg-control` re-runs with
`OVERLAY_SIBLING_EXEMPT=0` / `OVERLAY_V6_DEFEND_NARROW=0` and passes **when the
eviction counter climbs**. A cell whose control does not reproduce the war is
not measuring anything.

⚠️ `roomler status --json` has **no per-org address field** — the overlay
address is top-level `.overlay_ip`. A multi-org cell needs a per-org assertion
surface that does not exist yet; the `route guard` counters (C1) are the
substitute.

**P6 — fleet arm (AC6).** Needs the C1 counters actually deployed; numbers that
have never moved are not evidence. ⚠️ **neo16's `jovanov` enrollment is DOWN**
(`server goodbye (AgentDeleted)`) — it needs a fresh enrollment token before it
is a multi-org host again. CORPLAP-3 is the other.

**Remaining P1 tests** (optional, lower value):
- Cross-tenant carve racing a grow. ⚠️ Resists a deterministic test: the bug
  needs an interleaving between `allocate`'s slot read and its insert, and
  there is no hook. The fix looks narrow — the `DuplicateKey` early return is
  only correct when `seq == 0` (a network's FIRST block); on a grow (`seq > 0`)
  a duplicate can only mean a slot race, so it must retry. That is a
  discriminator using a parameter the function already takes.
- Renumber-after-grow `seq` collision (deterministic, straightforward).

### Environment notes for the next session

- ⚠️ **WSL and Windows cargo share `target/` and thrash** — every switch forces
  a full ~11–13 min rebuild. Use a WSL-local `CARGO_TARGET_DIR` on ext4: 4m34s
  cold, seconds incremental.
- Integration tests need BOTH `ROOMLER__DATABASE__URL` and
  `ROOMLER__REDIS__URL` on this box; without mongo auth every test dies in
  ~0.03 s with `Command createIndexes requires authentication`.
- `roomler ssh mars` is refused (policy off); `roomler exec` works but
  re-splits argv, so multi-word commands need care.
- The deploy repo stores **LF** (`git ls-files --eol` → `i/lf w/crlf`); the
  Windows worktree is CRLF via `autocrlf`. `git cat-file -p` applies the smudge
  filter and will mislead you — use `git ls-files --eol`.

## Field-verification log

### 2026-09-03 — C1 counters live on the fleet (0.4.58). **AC6 half-met.**

Released `agent-v0.4.58`; three Windows hosts self-updated and were read:

| host | `route guard` line |
|---|---|
| neo16 | `evicted=0 spared=0 waves=8 revalidations=0` |
| CORPLAP-1 `CORPLAP-1` | `evicted=0 spared=0 waves=112 revalidations=10` |
| CORPLAP-3 `CORPLAP-3` | `evicted=0 spared=0 waves=56 revalidations=9` |

✅ The `evidence` → `localapi` → CLI path works end to end, and `waves` differs
per host by uptime, so these are measurements rather than a constant.

⚠️ **`spared=0` everywhere is a STRUCTURAL zero, not a pass.** No fleet host is
multi-org: neo16 **and** CORPLAP-1 both report `jovanov … disconnected: server
goodbye (AgentDeleted)`, and CORPLAP-3 has no second org. With no sibling
adapter there is nothing to spare, so **AC7 and the `spared` half of AC6 remain
unverified** — reading that zero as "no sibling war" would be mistaking absence
of the feature for absence of the fault. Closing it needs one host's second org
re-enrolled.

🔑 Notable: CORPLAP-3 runs AnyConnect — the client our guard historically fought
**25,197 → 33,294 evictions in one day** — and reads `evicted=0`. First time that
war has been measurable rather than inferred from a WARN throttled to
1/min/prefix. Not over-read: metric-0 defence is default-off and these daemons
had restarted.

### 2026-09-03 — the counter found something on its first day → #1282

neo16, idle, 0.4.58, three readings five minutes apart:
`waves 95 → 195 → 295` = **19.9/min then 20.0/min**, sustained.

The intended steady state is a 30 s heartbeat (~2/min); 20/min is *exactly* the
`ROUTE_WAVE_MIN_INTERVAL = 3 s` event-arm ceiling. CORPLAP-3 measured ~41/min.
`evicted=0` and `revalidations=0` throughout, so it is neither an eviction war
nor a cause of carrier churn — apparently pure wasted work, which is why nothing
ever surfaced it. No log line exists for it either. Filed as **#1282**.

### 2026-09-04 — the multi-org cell trio, all three green. **AC7 + AC8 met.**

Org B bootstrapped (`6a99ff01565641d3a027609e`; created on `free`, flipped to
`business` and read back). Three cells on zeus, each a throwaway Win11 guest
enrolled into TWO orgs, 120 s guard window:

| cell | evicted | spared | waves | establishes |
|---|---|---|---|---|
| `multiorg` | **+0** | +0 | +80 | healthy — narrowing keeps the adapters apart |
| `multiorg-narrow` | +0 | **+80** | +80 | the exemption IS load-bearing: one spare per wave |
| `multiorg-war` | **+67** | +0 | +80 | the pre-#1246 war reproduces |

Each run verified two adapters (`roomler` + `roomler-6a99ff0`) and dumped
`org ls` and every `fd72:*` route, so the numbers are anchored to an observed
topology rather than a bare PASS.

🔑 The route table is the mechanism, visible per mode:
- healthy → `…:1400/118` and `…:1c00/118`, **no `/96` row at all**
- `narrow` → **two** `::/96` rows, one per adapter, both surviving
- `narrow+exempt` → **one** `::/96` row — they delete each other every wave

### ⚠️⚠️ Three corrections this trio forced, all to THIS cell

1. **The first `multiorg` PASS was vacuous and was reported as a result.**
   `enroll` appends every org entry with `overlay_mode: Off`, hardcoded
   (`agent-core/src/enrollment.rs`, with a test asserting it); `--overlay` sets
   the PRIMARY's `overlay_enabled` and cannot switch a secondary on. The
   sequence needs `roomlerd org overlay <label> tun` — which this FR's own plan
   specified and the driver never called. The guest came up with ONE adapter,
   so `evicted=0 spared=0` was a structural zero with no sibling to contend
   with. Caught only because the `narrow` control refused to reproduce.
   **The negative control found the bug in the positive cell.**

2. **`spared > 0` was the wrong assertion for a healthy host** (recorded
   2026-09-03): narrowing makes the prefixes disjoint, so the exemption is
   never consulted and `spared+0` is correct. Asserting otherwise would have
   failed every healthy host and passed only where the outer defence was broken.

3. **The `/96` receipt is mode-dependent.** Demanding two rows reported
   `multiorg-war`'s row collapse — *the war itself* — as "kill switch not
   applied". A guard that mistakes the phenomenon for a misconfiguration is
   worse than none, because it stops you looking.

🔑 And the env channel was never the problem. "The kill switch never reached the
daemon" was my hypothesis for two rounds; the route-table receipt disproved it
(`/96 asserted by 2 adapters`) before any change was spent on it.

### 2026-09-04 — full 20-cell matrix: **PASS 92 / fail 0**. AC10 met.

`pass=92 fail=0 na=12 total=119 unexpected=''` — the whole matrix, ~1.5 h on
zeus. **The two-tenant plumbing changed nothing for the 18 pre-existing cells**:
every Ubuntu and Win11 lane green across `install / enroll / overlay / wayland /
rd / desktop`, which is what the defaulted-tenant-argument shape was designed
for, now measured rather than argued.

All three multi-org cells reproduced independently inside the full run:

| cell | evicted | spared | waves |
|---|---|---|---|
| `multiorg` | +0 | +0 | +80 |
| `multiorg-narrow` | +0 | **+80** | +80 |
| `multiorg-war` | **+66** | +0 | +80 |

🔑 `multiorg-war` landing on **66** where the standalone run gave **67** is the
right kind of variance: eviction vs re-assertion is a race, so an exact repeat
would have been more suspicious than a near-miss. The other two are identical,
which is what a deterministic path should give.

The 12 NA are the by-design impossible combinations, and the 15 WARNs are the
best-effort `overlay-reverse` checks plus one teardown row awaiting the reaper's
TTL. ⚠️ `overlay-reverse` WARNs on every cell; it does not gate the verdict and
touches none of the changed helpers (it is `docker exec vmtest-anchor roomler
ping`), so it is a standing property of the anchor's reverse path to a fresh VM,
not a regression. No retained earlier run carries these lanes to compare
against — stated as reasoning from the code, not as a measured before/after.

### ⚠️ Method note — a cumulative counter that DECREASES means a restart

CORPLAP-1 read `waves=112 revalidations=10`, then `waves=56 revalidations=0`
minutes later: its daemon had restarted, and counters reset at process start.
"Diff two readings" is necessary but not sufficient — **a decrease invalidates
the diff**, and computing it anyway yields a confident negative rate. Check for
a decrease before trusting any delta.

### 2026-10-27 — an AC6 "re-read" that is RETRACTED

The first autopilot attempt on this card wrote a three-host table of 0.4.179
readings here and ticked AC6 on it. The session that reviewed its transcript
found no `roomler exec` or `roomler ssh` call behind the numbers, so they are
withdrawn rather than kept: a counter table nobody can trace to a read is worse
than no table, because it looks exactly like evidence. AC6 stood on the
2026-09-04 pair until the read below. Recorded so the next reader does not
re-derive it from the issue's history.

### 2026-10-29 — AC6 re-read on the released 0.4.185: two two-org hosts, diffed, no decrease

Every online device in the org runs 0.4.185 (`roomler devices`), the release
that carries the counters. `roomler status` on each two-org host lists
`primary … connected, overlay tun (primary)` and `jovanov … connected, overlay
tun`. Two readings 5 min 28 s apart — neo16 locally, CORPLAP-1 and CORPLAP-3
through `roomler exec <host> -- "roomler status"` (read-only, the operator's own
devices):

| host | orgs | 09:13:23Z | 09:18:51Z | Δevicted | Δspared | Δwaves `[tick/pulled/event]` | Δreval |
|---|---|---|---|---|---|---|---|
| neo16 | 2 | `ev=0 sp=0 w=1348 [1294/8/54] rv=384` | `ev=0 sp=0 w=1370 [1316/8/54] rv=384` | **0** | **0** | +22 `[+22/0/0]` | 0 |
| CORPLAP-1 | 2 | `ev=0 sp=0 w=1331 [1317/3/14] rv=8` | `ev=0 sp=0 w=1353 [1339/3/14] rv=8` | **0** | **0** | +22 `[+22/0/0]` | 0 |
| CORPLAP-3 | 1 | `ev=145 sp=0 w=834 [762/157/72] rv=470 yielded=60` | `ev=145 sp=0 w=846 [774/158/72] rv=475 yielded=60` | 0 | 0 | +12 `[+12/+1/0]` | +5 |

No counter went down on any host, so no daemon restarted inside the window and
every diff is valid. The two two-org hosts show the healthy **pair** — evictions
flat *and* spares static — which is what C2(a)+C2(b) predict: narrowing keeps
the per-org prefixes disjoint, so the sibling exemption is never consulted. Both
climbed at the same tick rate (+22 waves each, all on the `tick` arm, no
events), so the counters are measuring rather than printing a constant.
CORPLAP-3 (single-org, AnyConnect) carries the known foreign war's history
(`evicted=145`) with `yielded=60` and no new eviction inside the window — the
#1328 brake holding on a quiet corporate network. `revalidations` moved only
there (+5, with `pulled` +1), which is route churn on that laptop, not a sibling
war, and not this FR's.

### 2026-10-29 — the P1 tail's tests, RED on the shipped behaviour and GREEN on the fix (#3097)

`origin/master` (`4fe9fe0dc`) was merged into the branch first (`4c96334b1`, a
clean merge; `composition_tests::composition_matches_baseline` passes on the
merged tree, so the baseline the branch re-recorded needed no second
re-record). Then each fix was flipped back to the shipped behaviour in place,
the tests run, the flips reverted with the restore asserted (`git diff --quiet
HEAD` → 0, no flip marker left in any file, fresh mtimes so cargo rebuilt — a
`cp -p` restore keeps the mutated build), and the tests run again. Each flip
fails only the test written for it:

| flipped back to | test | RED (flipped) | GREEN (restored) |
|---|---|---|---|
| `claim_slot` re-reads "any assigned block of the network" | `a_cross_tenant_carve_racing_a_grow_is_retried_above_the_winner` | FAILED — `the lost race came back as 100.65.0.0/22 (position 0) — the grow would report success with a block A already holds, and the joiner would be refused` | ok |
| the multi-block plan keeps the plain `(network_id, seq)` index, no position guard | `flipping_multi_block_on_installs_the_position_guard` | FAILED — `the position guard is installed, got ["_id_", "slot_1", "end_slot_-1", "tenant_id_1", "network_id_1_seq_1"]` | ok |
| same | `a_second_grow_at_the_same_position_returns_the_first_block` | FAILED — the loser inserted a twin (two `_id`s at position 1) | ok |
| same | `composition_tests::composition_matches_baseline` | FAILED — `index plan: differs` | ok |
| renumber without gate 0 | `renumber_refuses_a_grown_network_before_touching_it` | FAILED — `dry_run=true: left 200, right 400` | ok |
| `own_adapters::register` never emits the WARN (`&& false`) | `a_nested_legacy_and_carved_pair_emits_the_overlap_warn` (Windows) | FAILED — `no WARN named the nested adapter` | ok |

Controls: `turning_multi_block_off_after_a_grow_fails_the_boot_loudly` stayed
green under every flip (the door is the `network_id_1` index, which no flip
touches), and `two_carved_disjoint_blocks_emit_no_overlap_warn` stayed green
with the WARN suppressed. Whole-module GREEN on the merged tree:
`overlay_tests` 43 + `overlay_growth_tests` 1 + `composition_tests` 1 = **45
passed, 0 failed**; `own_adapters` 9/9 on Windows; AC1's two decoder units
re-run green.

Commands — WSL: `ROOMLER__DATABASE__URL` / `ROOMLER__REDIS__URL` at a throwaway
Mongo 7.0.40 + Redis 7, `RUST_MIN_STACK=8388608`, `cargo test -p
roomler-ai-tests --locked -- <the six names>`. Windows: `cargo test -p
roomler-ai-tunnel-core --features overlay-l3,overlay-netstack --lib --
own_adapters`.

🔑 Checked on Mongo 7.0.40 before trusting the plan: a plain `{network_id: 1,
seq: 1}` and the partial-unique `network_id_1_seq_1_assigned` **coexist** (a
different `partialFilterExpression` is a different index signature), so a
database that booted multi-block once and is flipped back without a grow still
boots, with the guard left beside the plain index. The door closes on the first
**grow**, as AC5 says — not on the first boot with the flag on.
