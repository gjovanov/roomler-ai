# FR-165: A network change off the control path wakes no control-path lane and hides no real move

**Issue:** [#4904](https://github.com/gjovanov/roomler-ai/issues/4904) · **Status:** claimed 2026-12-08. P0's line
(`lost=`) and P1 are built, in review. P0's read on production is still owed, and no acceptance criterion is met. The
design below is read from master `8f2bbfbdc`, and every `file:line` in it is at that commit. P0's read on production
comes first: it names what ends on the device that races, and each later phase is held to it. The evidence issue is
[#4755](https://github.com/gjovanov/roomler-ai/issues/4755).

Paths: `netstate.rs`, `runtime.rs`, `lifecycle.rs`, `dns_probe.rs`, `dialer.rs`, `netcheck.rs`, `path.rs` and
`tun.rs` are under `crates/tunnel-core/src/overlay/`, with `establish.rs` under its `runtime/`. `signaling.rs`,
`handover.rs`, `ws_connect.rs` and `updater.rs` are under `agents/roomlerd/src/`. `client_mgr.rs`,
`route_reconciler.rs` and `netwatch.rs` are under `agents/roomlerd/src/tunnel/`.

## Goal

A network change that moves nothing on a device's control path wakes none of the lanes that exist for a move of that
path. Examples of such a change: a container's veth or bridge ending, a WSL or Hyper-V switch, a Kubernetes pod's
interface, or an address lost on an interface that neither the route to the server nor the uplink leaves by.

Such a change also never hides a real move that comes after it, such as a full-tunnel VPN connecting or Wi-Fi giving way
to Ethernet. The bound on published Majors stays where netstate's flap guard puts it today.

## Evidence

### What a container's end does on master

- The sample keeps every non-loopback address, link-local IPv4 and IPv6 included (`netstate.rs:1004-1016`). An
  interface with no address is not in the snapshot.
- `diff` counts IPv4 losses by address and IPv6 losses by count (`netstate.rs:299-315`), and any loss is a Major
  (`:329-333`). A host-side veth whose only address is link-local, a Docker bridge, `kube-ipvs0` dropping a
  ClusterIP and `vEthernet (WSL)` ending are each a Major.
- `control_path_moved` (`:386-388`) is set when one of three things happens:
  - the far lookup or the uplink moved;
  - a route to a server moved;
  - an address was lost on an interface that one of those lookups leaves by, in either snapshot
    (`lost_on_control_path`, `:400-418`).

  A container's end is therefore `severity=Major control_path=false`. The test
  `an_interface_the_lookup_does_not_leave_by_ending_is_a_major_and_not_a_control_path_move` (`:2779-2798`) pins that.

### The device that races

The 7-day read of [FR-22](FR-22-time-to-first-frame.md)'s Part 5 (2026-12-06) shows the effect:

- One Windows device on production made most of the read's Windows races, one every 6 to 9 minutes.
- The pods closed each replacement socket unused, 0.26 s after its upgrade, while the old socket stayed up
  ([#4755](https://github.com/gjovanov/roomler-ai/issues/4755#issuecomment-7499174968)).

Every org loop of the daemon probes its control socket and starts FR-22's race on each published Major
(`signaling.rs:3182-3238`, filter `:586`; `handover.rs:1078-1185`). Neither of the two limits binds at a 6 to 9 minute
interval: the 120 s cooldown (`netstate.rs:96`) and the race's 60 s gap (`handover.rs:154`). So the device races once
per Major.

No record says what ends on that device every 6 to 9 minutes. A WSL machine idling out, a Hyper-V switch, a VPN
client's re-key, a short IPv6 lifetime and our own adapter all fit. P0 reads it.

### What hides a real move

`major_demoted(own_capture_only, since_any, since_network)` (`netstate.rs:427-437`) damps two kinds of Major:

- our own exit's capture, by any recent Major;
- every other Major, by a recent network Major.

The monitor demotes at `:887-897`, adding the suffix `[major demoted: flap cooldown]`, and stamps at `:923-930`.

A container's end has `own_capture_only=false` (`:385`), so it is a network Major and it stamps the network window.
For 120 s after it, every Major that is not our own capture is demoted to Minor, and the lanes skip it. That includes
a full-tunnel VPN connecting and Wi-Fi giving way to Ethernet. Its `control_path_moved` survives (set at `:386`,
stamped undamped at `:936-938`), so only the update gate sees the move.

Master asserts this demotion today: the test
`the_flap_cooldown_does_not_hide_a_control_path_move_behind_a_containers_major` (`:2935-3028`) expects it at `:3003`.

### What else a Major resets, and what a lag does

- **The reconnect ladder's receiver is never drained** (`signaling.rs:1536-1545`, read at `:2059-2067`). It is
  subscribed once and read only while the ladder waits. A Major kept from the connected period ends its first wait.
- **A lagged receiver reads as a Major for a tunnel flow's backoff** (`netstate.rs:668-672`). The flow does not read
  its receiver during a cycle's ladder, so on a busy host a lag alone cuts the backoff.
- **The overlay's DNS probe restarts its waits on each Major** (`runtime.rs:3657-3662`). Those waits grow to 15 min
  and carry jitter, so that a SOC does not read the lookups as a beacon (`dns_probe.rs:30-37`). A Major every few
  minutes undoes that spacing.

### Blind spots of the line today

- The summary names no interface that lost an address (`netstate.rs:366-376`).
- An IPv6 address swapped for another inside one burst keeps the count and is no delta.
- `lost_on_control_path` names the interfaces the lookups leave by, not the interface the control socket is bound to.
  The two differ after a route move that the socket survived.

## Design

### Who reads a Major today, and what each needs

| # | Reader (subscribe; arm) | On a material Major today | What it needs |
|---|---|---|---|
| 1 | Control loop, connected (`signaling.rs:2819-2820`; `:3182-3238`) | resets the slowness treadmill, pings now with a 2×10 s verdict, starts FR-22's race; one receiver per org loop | a move of this socket's path |
| 2 | Reconnect ladder (`:1536-1545`; `:2059-2067`) | ends the wait, restarts the flat redial, resets the treadmill | a control-path move during this wait |
| 3 | Overlay DNS probe (`runtime.rs:2644-2645`; `:3657-3662`) | measures now and restarts its waits | the resolver's path |
| 4 | Overlay roam lane (`runtime.rs:3671-3714`, `lifecycle.rs:592-603`) | every material delta, not Major-keyed | out of scope here: D4 |
| 5 | Overlay Major fast lane (`runtime.rs:3729-3779`) | resets the dialer latch, drops netcheck's vector, wipes path evidence, revalidates every direct carrier | a control-path move, or a plane address lost |
| 6 | Overlay route wave (`runtime.rs:3784-3836`) | every delta, 3 s apart | unchanged |
| 7 | Overlay lag (`runtime.rs:3838-3853`) | regathers and re-selects | unchanged |
| 8 | Tunnel flow backoff (`client_mgr.rs:2150-2166`, `netwatch.rs:69-79`) | retries now | a control-path move during this wait |
| 9 | Tunnel re-upgrade schedule (`client_mgr.rs:2414-2421`) | resets the probe timer | a control-path move |
| 10 | Route reconciler (`route_reconciler.rs:318-335`) | clears every pending route's backoff | a control-path move |
| 11 | Update gate (`updater.rs:6266-6290`) | reads the control-path stamp | unchanged |

Three comments rest on "at most one Major per 120 s" and move with the phase that changes their lane:
`netwatch.rs:13-16`, `lifecycle.rs:270-272` and `handover.rs:134-136`.

### P0: the read, and the interface on the line

- **The read** runs on the current deploy, before any change. Over a day it counts four kinds of line:
  - `severity=Major control_path=false` on netstate's line (`netstate.rs:903-911`);
  - `MAJOR network change — probing the control WS now` (`signaling.rs:3195`);
  - the race's record (`handover.rs:70-71`);
  - on the pods, `agent WS closed before its hello: an unused hand-over probe`
    (`crates/modules/fleet/src/socket_end.rs:208`).

  It reads them on the racing device and on three other kinds of host: a cluster node, a Docker host and a WSL host.
  The reader is `scripts/netchange-read.cjs` (`docs/production-mongo-reads.md` §12); the pods' line is in their logs.
- **The line names where addresses were lost**: a summary suffix `lost=<iface>[,<iface>][,+n]`. With it, a line tells
  a container from a VPN. The census matches the message only (`scripts/fr65-stall-census.cjs:380`), so a suffix
  breaks no reader.

### P1: the cooldown spends the real window only on a real move

- **A real Major** is one that moved the control path and is not only our own exit's capture:
  `real = control_path_moved && !own_capture_only`. It is read after `diff` and before the cooldown.
- **A real Major is damped by the last real Major, and stamps it.**
- **Every other Major is damped by any recent Major, and stamps only that window.** Our own capture and an off-path
  end are both in this group.

This keeps the purpose of the flap guard (`netstate.rs:86-95`):

- A flapping default route still publishes one Major per 120 s, since every flip is real.
- Neither our own capture nor an off-path end can demote a real move after it.
- A storm of off-path ends publishes at most one Major per 120 s, and none within 120 s of any Major.
- The worst case stays at two published Majors per 120 s, the bound the guard already allows.

P1 changes no severity, no control-path stamp and no gate input. The lanes still see an off-path Major until P3 to P5
move them.

**Edge cases P1 keeps.** P1 changes which window a Major spends, and not how a Major is classified. The independent
review of P1 found these cases, and the field read expects them:

- **Our own capture and an off-path loss in one burst are a real move, as before P1.** `own_capture_only` is false
  whenever any address was lost (FR-97 N14's `removed == 0`). So when an exit comes or goes in the same 0.75 to 3 s
  burst in which a veth or the WSL switch ends, the burst spends the real window, and a full-tunnel VPN that connects
  in the next 120 s is demoted.
- **An off-path end is damped by any recent Major, so P1 demotes some ends that were published before it.**
  - Our own capture at 0 s, an off-path end at 10 s: before P1 the end was published, and P1 demotes it.
  - An off-path end at 0 s, a real move at 10 s, an off-path end at 125 s: P1 publishes the move and demotes the
    second end. Before P1 the move was demoted and the second end published.
- **A real move can take the window from a later real move.** An off-path end at 0 s, a real move at 10 s, a real
  move at 121 s: P1 publishes the move at 10 s and demotes the one at 121 s. Before P1 it was the reverse.
- **Under both kinds of churn at once, two Majors per 120 s can go on for as long as the churn does.** The review's
  model ran a route war (a real flip every 7 s) beside a pod veth ending every 11 s, for 20 minutes. Before P1 that
  published 10 Majors, and P1 publishes 15, in pairs such as an off-path end at 124 s and a real move at 126 s. The
  heavy lanes then fire up to twice per 120 s. That is the host class of the first flap incident, a corporate-VPN
  laptop with WSL or Hyper-V. It is P1's intended trade, since a real flip is no longer hidden, and the field read
  looks for it.

### P2: the control socket's own interface, and an unknown path

- **The socket's local address is noted** beside its peer when it connects (`ws_connect.rs:411-427`). It is
  canonicalised, so a v4-mapped address compares as IPv4.
- **netstate keeps those addresses** (`ControlPeers`, `netstate.rs:531-567`). The sample records which interfaces hold
  one (`sample_snapshot`, `:994-1051`), and so does the control-peer baseline (`:827-852`). `lost_on_control_path`
  adds those interfaces to the path. This needs no extra route lookup: the sample already lists every address.
- **`NetDelta::control_known`** is true when the earlier snapshot held a route to a server or a socket's interface. It
  is false in three cases: with the server-route switch off (`netstate.rs:519-521`, `crates/tunnel-core/src/env.rs:313-319`),
  with P2's switch off, and before the first connect.
- **`MoveKind::ControlPathMajor`** (beside `netstate.rs:680-706`) is a material Major with
  `control_path_moved || !control_known`. A lag counts as one, and a closed stream does not.

**Why P2 comes before P3.** Windows keeps a socket opened on Wi-Fi on Wi-Fi after Ethernet takes the far lookup. When
Wi-Fi then ends, the loss is off the path in both snapshots, and the line reads `control_path=false` today. If P3
shipped without P2, that socket would not be probed and would wait for its keepalive, 50 to 65 s
(`signaling.rs:464-481`).

### P3 to P5: each lane reads a control-path Major

- **P3, the control loop.**
  - `next_major_netchange` (`signaling.rs:579-600`) reads `ControlPathMajor` and still absorbs a lag (`:587`).
  - The ladder takes a fresh receiver at each wait, so a change from the connected period cannot end it.
  - The treadmill resets (`:3186`, `:2065`) follow the same rule, so container churn no longer re-arms cycling on a
    throttled corporate path (`:487-501`).
- **P4, the overlay.**
  - The DNS kick (`runtime.rs:3657`) reads `ControlPathMajor`.
  - The fast lane (`:3729`) runs on `ControlPathMajor`, or on a published Major after which an address in
    `direct_ctx.my_ips` is gone. The snapshot is sent before the delta (`netstate.rs:939-940`).
- **P5, tunnel flows and the route reconciler.**
  - `netstate::next_major` gains a sibling, `next_control_major`, with the same lag rule.
  - Each backoff starts on a fresh receiver (`client_mgr.rs:2150`), and the reconciler takes one after each pass
    (`route_reconciler.rs:320-324`).

The integration race (`crates/tests/src/agent_handover_tests.rs:511-516`, through `simulate::major_netchange`,
`signaling.rs:625`) needs no change: a simulated change is a control-path move by definition.

### What must hold, by environment

| Environment | What must hold across every phase |
|---|---|
| Full-tunnel corporate VPN that reroutes and reaps routes | Connect and disconnect move the far lookup and the server route. Each is a real Major that no off-path Major demotes. A default-route flap still fires the heavy lanes once per 120 s. Reaped routes keep their wake-up (row 6). Classification stays structural, never by name: the adapter of one such VPN is named "Ethernet" (`netstate.rs:118-123`). |
| Split tunnel that takes only the server's address (#4776) | Connect is a material Minor with `control_path=true`, and no lane runs for it, as today until D1 is ruled. Disconnect loses an address on the server route's interface, so it is a real Major that probes, as today. |
| A socket bound to an address that vanished | Its interface is on the path (P2): IPv4 by address, IPv6 by count. An IPv6 swap inside one burst stays invisible, as today (D3). |
| Wi-Fi to Ethernet | The lookup's move is a real Major. Wi-Fi's later end probes when the socket is on Wi-Fi. A direct carrier bound to the Wi-Fi address is revalidated (P4). |
| Kubernetes or OpenShift node, pod veths churning | A veth ending and `kube-ipvs0` churn are off the path. They are damped by any Major, spend nothing, and fire no control, overlay or tunnel lane. A VIP on the uplink stays a control-path move. |
| Docker host | A veth or bridge ending is off the path. A control socket through a proxy on a bridge address puts that bridge on the path by its route, not by its name. |
| Windows with WSL or Hyper-V | The WSL switch or the Default Switch ending is off the path. Our own adapter (`tun.rs:7633-7646`) is on the path only while an exit makes it the far lookup. |
| IPv6 temporary addresses rotating | A new address is a Minor. An expired one on the uplink is a control-path Major, about one a day per interface, as today. |
| Server-route switch off | There is no server route and no socket interface, so `control_known=false` and every changed lane reads today's Major. |

### Tests, RED first

Each cell fails on master first. The netstate cells use the module's own helpers:

- `snap`, `under_exit` and `Logs` (`netstate.rs:1808`, `:1841`, `:2303-2343`);
- `Nic`, `host` and `not_as_wanted` (`:2719-2753`);
- the step-sampler monitor that `:2935-3028` uses.

| Phase | Cells |
|---|---|
| P0 | `a_change_names_the_interfaces_that_lost_an_address`: a veth and the WSL switch ending name themselves in `lost=`, and a lookup move names none |
| P1 | `an_interface_ending_off_the_control_path_does_not_spend_the_cooldown_a_real_move_needs` (pure, beside `:1904-1920`). The cell at `:2935` inverted and renamed `a_containers_major_does_not_spend_the_cooldown_a_real_move_needs`. `a_storm_of_container_ends_publishes_one_major_a_window_and_a_real_move_still_publishes`. `a_flapping_default_route_still_publishes_one_major_a_window` (green on master: a guard). With the switch off, master's demotion: `with_the_path_cooldown_switch_off_a_containers_major_demotes_a_real_move_as_before`, through the monitor. `each_line_says_whether_its_change_is_a_real_move`: the line's `real_move`, and AC2's read |
| P2 | `an_address_lost_on_the_control_sockets_own_interface_is_a_control_path_move`. `a_new_control_socket_records_its_interface_as_a_baseline`. `with_the_server_route_switch_off_the_control_path_is_unknown`. `a_control_path_major_is_seen_and_a_containers_is_not`. `a_connected_socket_notes_its_local_address` (`ws_connect.rs:433`) |
| P3 | `a_containers_major_does_not_probe_the_control_socket` (master returns the first, off-path summary). `a_major_with_the_control_path_unknown_still_probes`. `a_ladder_wait_is_not_ended_by_a_change_from_before_it`. Run with `cargo test -p roomlerd --lib --features overlay-l3` |
| P4 | `the_major_lane_runs_for_a_control_path_move_or_a_plane_address_and_not_for_a_containers_end`. `a_containers_major_does_not_kick_the_dns_probe` |
| P5 | `next_control_major_skips_a_containers_major`. `a_backoff_is_not_cut_by_changes_queued_before_it` |

CI green is not the result. Each phase rolls, and then the environment table is read on the fleet:

- a full-tunnel corporate laptop that connects and disconnects;
- a split tunnel;
- a cluster node;
- a Docker host;
- a WSL host;
- a laptop that goes from Wi-Fi to Ethernet.

Each switch is also shown to restore master's lines.

## Phases

| Phase | What | Kill switch (proposed names, D5) |
|---|---|---|
| P0 | the read on the current deploy, and `lost=` on the line. **The line is built, in review:** `diff`'s summary ends with the interfaces that `lost_ifaces` (`netstate.rs`) finds, two named and then a count, and `lost_on_control_path` reads the same list. **The read is still owed** | none: log text only |
| P1 | the cooldown spends the real window only on a real move. **Built, in review:** `spends_real_window` decides it after `diff` and before the cooldown, and `major_demoted` damps a real Major by the last real one and any other by any recent one (`netstate.rs`). The pure cell, the inverted cell, the storm's and the switch's failed on master first, and the flapping default route's passes on both, as a guard. The cell the inverted one replaces keeps its name and FR-156 D6's point, with our own exit's capture as the move the cooldown demotes: a demoted move of the control path still stamps it. Both of the monitor's lines say `real_move`, the window the change spends under the switch as set, so AC2's read tells our own capture's demotion from a real move's. The monitor is handed the switch, and a cell runs it off end to end | `ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN=0` restores master's split (`path_cooldown_enabled`; the suffix is `OVERLAY_NETMON_PATH_COOLDOWN` in `crates/tunnel-core/src/env.rs`). It is read from the process's environment, and a Windows service does not hand it on to its worker (D5) |
| P2 | the control socket's own interface, and `control_known` | `ROOMLERD_OVERLAY_NETMON_CONTROL_IFACE=0` (also off with `ROOMLERD_UPDATE_SERVER_ROUTE=0`); off makes `control_known` false, which reverts P3 to P5's narrowing at once |
| P3 | the control loop and its ladder read control-path Majors | `ROOMLERD_CONTROL_NETCHANGE_PATH=0` |
| P4 | the overlay's DNS kick and Major fast lane | `ROOMLERD_OVERLAY_NETCHANGE_MAJOR_PATH=0` |
| P5 | tunnel flows and the route reconciler | `ROOMLERD_TUNNEL_NETWAKE_PATH=0` |
| P6 | docs | — |

## Acceptance criteria

- [ ] **AC1 (P0).** The read names what ends on the racing device, by its `severity=Major control_path=false` lines
  against its races over a day. The same counts are read on a cluster node, a Docker host and a WSL host. The read is
  RED first: on the current deploy, the races follow off-path Majors.
- [ ] **AC2 (P1).** RED-first cells:
  - a real move after an off-path Major publishes as a Major;
  - a storm of off-path ends publishes at most one Major per 120 s;
  - a flapping default route still publishes one Major per 120 s;
  - with the switch off, master's demotion.

  On the fleet, after the roll, on netstate's `network changed` lines:
  - every `severity=Minor … real_move=true … [major demoted: flap cooldown]` line has a published `real_move=true`
    Major in the 120 s before it. Published means `severity=Major` with no demotion suffix. Allow a second for the
    time a line takes to write. `real_move` names the window the cooldown read, so a line demoted with
    `control_path=true real_move=false`, our own exit's capture after another Major, is not counted;
  - no line says `control_path=false real_move=true`. One that does runs with the switch off, where `real_move` reads
    the split from before P1;
  - on a full-tunnel corporate laptop that also runs containers or WSL, a VPN connect publishes
    `severity=Major control_path=true real_move=true`.
- [ ] **AC3 (P2).** An address lost on the control socket's own interface is a control-path move. On a docked Windows
  laptop whose Wi-Fi ends after Ethernet took over, the line reads `control_path=true`, where master's reads false.
  `control_path=true` lines per day on the same hosts barely move.
- [ ] **AC4 (P3).** An off-path Major probes no control socket and starts no race. On the racing device, the pods'
  unused hand-over probes fall from one per Major to its control-path count. A full-tunnel connect still cycles a dead
  socket within 20 s.
- [ ] **AC5 (P4, P5).** Each of these runs only after a control-path Major, or after a lost plane address:
  - the overlay's DNS kick;
  - its Major fast lane: `from_major=true` on the forced revalidation (`establish.rs:550-555`) and netcheck's
    invalidation (`netcheck.rs:129`);
  - a tunnel flow's retry now (`client_mgr.rs:2159-2162`);
  - the reconciler's pass (`route_reconciler.rs:334`).

  On a cluster node the forced revalidations per hour drop. Each switch restores master's lines.
- [ ] **AC6 (P6). Docs.** The docs of what it built are in, in house style, with a `docs/README.md` row: netstate's
  severities, the control path and the cooldown in `docs/overlay-communication.md`, and the control socket's wake in
  `docs/real-time.md`.

## Open decisions

- **D1 ([#4776](https://github.com/gjovanov/roomler-ai/issues/4776)).** Should a move of the route to the server
  alone probe the control socket? If so, is it damped by the real-move window, or by the race's own 60 s gap? A yes
  adds a phase after P3.
- **D2.** When an address is lost and comes back within 120 s, should the return be exempt from the window the loss
  spent? The bound would stay at two published Majors per 120 s.
- **D3.** Does an address lost on a path interface stay a control-path move? It is a superset today: a VIP moving or
  an IPv6 temporary address expiring costs a ping, and each spends the real window. The alternative is to narrow it to
  the socket's own address. That needs IPv6 addresses in the snapshot instead of a count, and it would also close the
  IPv6-swap blind spot.
- **D4.** On a cluster node, the overlay's roam lane pokes every direct carrier at each container delta with no quiet
  gate, and each re-arm postpones the verdicts on dead carriers (`lifecycle.rs:240-244`). Is that part of this FR, or
  an issue of its own?
- **D5.** The switches: their names, and whether remote config reaches them as well as the environment. **Decided
  2026-12-08 by the operator, as recommended:** P1's `ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN` is handed on with
  `LIVE_WORK_SWITCHES` (`crates/tunnel-core/src/env.rs:341`), as FR-156's `UPDATE_SERVER_ROUTE` is: on Windows netstate
  runs in the worker the service starts as the person, whose environment holds none of the service's, so a switch set
  on the service reaches it only that way. Remote config reaching FR-165's switches is a phase of its own, before P3
  changes the control loop. A later phase's switch is named when that phase is built.
- **D6.** Which production devices P0 reads, and when. The racing device's owner is not the operator, so its own lines
  are read from what it uploaded, by bounded reads on the production database. **Decided 2026-12-08 by the operator:**
  reading what the racing device uploaded is approved. P0 reads it and one cluster node, one Docker host and one WSL
  host, in a slot the release owner names.

## Out of scope

- No severity is renamed, and no route lookup is added.
- FR-22's hand-over is unchanged. Only what starts its race changes.
- Classifying an interface by its name. Classification stays structural.
- The roam lane (row 4), unless D4 brings it in.

## Related

- [FR-22](FR-22-time-to-first-frame.md) (#819): the race this narrows, and the 7-day read that found the device.
- [FR-156](FR-156-update-never-cuts-live-work-by-surprise.md) (#4491): the control-path stamp.
- [FR-162](FR-162-socket-budget-per-identity.md) (#4686): it counts each race's socket.
- #4755 is the evidence, and #4776 is D1.

## Field log

| Date | Where | What |
|---|---|---|
| 2026-12-06 | production | FR-22's 7-day read: one Windows device made most of the Windows races, one every 6 to 9 minutes, each replacement socket closed unused 0.26 s after its upgrade while the old one stayed up (#4755) |
| 2026-12-08 | — | Claimed. Nothing is built and nothing is measured |
| 2026-12-08 | — | P0's line and P1 built, in review. The P0 cell and P1's pure, inverted, storm and switch cells failed on master's code, each on its own assertion (the pure and the switch cells through `spends_real_window` giving master's split), and pass with the change. The flapping default route's cell passes on both, as the guard it is. On no device yet, and P0's read is still owed |
| 2026-12-08 | — | The independent review's round (MERGE-WITH-NITS). Both of netstate's lines say `real_move=`, and AC2's fleet clause reads it: our own capture, demoted after a published off-path Major, read like the demotion AC2 forbade. The monitor is handed the switch, and the inverted cell's sequence runs with it off and reads master's demotion. Each new cell failed without its change first: the line's cell without the field, and the switch's with the monitor reading the environment in place of the switch it is handed. The edge cases P1 keeps are named under P1. On no device yet. D5 stays open |
| 2026-12-08 | — | The operator decided D5 and D6, as recommended. P1's switch is handed on to the worker with FR-156's (`LIVE_WORK_SWITCHES`), so a Windows service's `ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN=0` reaches the netstate its worker runs, as `UPDATE_SERVER_ROUTE`'s does. The new cell failed without the entry first. On no device yet |
| 2026-12-09 | a throwaway server | P0's reader rehearsed on a throwaway mongod 7.0.31 seeded with its own invented fixtures: each device's plan a backward index scan with no SORT stage, keys examined equal to documents, the read equal to its expected output line for line (`docs/production-mongo-reads.md` §12) |
| 2026-12-09 | production | **P0's read, the 24 h to 15:59Z, on the racing device and a cluster node, a Docker host and a WSL host (0.4.245 and 0.4.246, no line dropped on upload).** The racing device made 110 races: 2 after an off-path Major (an adapter ending, its address lost) and 108 after a control-path Major. 102 of those Majors read `default_moved=true` with `ifaces=0 addrs=+0/-0 server_route=false`: the default moved while no interface, no address and no route to the server changed, every 2 to 8 minutes (at times exactly the 120 s cooldown apart), in 14 of the 24 hours. `v4_default` reads the same on every line returned, so the line does not show what moved. Every race was a shadow the old socket answered. A default move alone is a control-path move (`crates/tunnel-core/src/overlay/netstate.rs:395-397`), so P1 to P3 as specced end 2 of those 110 races. The cluster node had no change; the Docker host made 4 races with no Major line stored (a blind spot of the read); the WSL host had 5 Majors (1 off-path) and no probe or race line. **AC1's RED-first sentence does not hold; the premise for the racing device awaits a decision before P3** (#4904) |
