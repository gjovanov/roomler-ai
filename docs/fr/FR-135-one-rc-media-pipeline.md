# FR-135: One RC media pipeline — one capture contract, one encode loop, every transport a sink, and the patch-work deleted

**Issue:** [#3293](https://github.com/gjovanov/roomler-ai/issues/3293) · **Status:** claimed 2026-11-02; decisions taken at the recommendations in §10 under the operator's standing approval, each open to being overturned; Wave A first · **Owner:** the agent's capture, encode and session path, and the viewer's decode path · **Anchors:** master `de6571f1a` (0.4.195), a doc-level pin: every `file:line` below is at that commit, and a later PR does not shift them · **Debt ledger:** [`docs/plans/rc-media-debt.tsv`](../plans/rc-media-debt.tsv), same SHA · **Builds on:** [FR-70](FR-70-media-pipeline-leaves-the-runtime.md), [FR-98](FR-98-input-to-photon-budget.md), [FR-63](FR-63-one-delay-based-rate-controller.md), [FR-62](FR-62-encoder-rate-changes-without-an-idr.md), [FR-119](FR-119-high-refresh-streaming.md), [FR-132](FR-132-zero-copy-by-default.md), [FR-77](FR-77-encoder-chroma-matrix.md), [FR-78](FR-78-d3d12-vulkan-video-encode.md), [FR-38](FR-38-idle-keepalive-spend.md), [FR-22](FR-22-time-to-first-frame.md), [FR-28](FR-28-derp-drain-on-pod-roll.md) · **Amends:** [FR-118](FR-118-gpu-resident-frames.md) §4.3 ("one device, shared") · **Supersedes:** FR-65's one-line narrowing of the send-wait reading

## Summary, for the operator

**Asked.** A proper architecture for low-latency, flawless remote desktop at 30, 60, 120 and 144 fps, zero-copy included, on every codec and chroma, with less patch-work and debt.

**What the hours say.** FFmpeg DC is 99 % of the 71.9 h of interactive use, and 66 % of those hours are a still screen or someone typing. `hevc_qsv` holds 47.6 h and only 3.0 of the 23.3 moving hours. About 95 % of its hours are on a class of Intel office desktops that no worker can reach and no config push has ever reached. An earlier draft led with that cell; the plan's independent review showed its hours are nearly all still, and this version follows the review. So on most hours the largest measured costs are not frame rate: the table's first three rows.

Motion is elsewhere: `hevc_videotoolbox` 47 % of moving hours, `av1_nvenc` 22 %, `av1_qsv` 14 %, `hevc_qsv` 13 %. RTP is 0.4 h, VP9 0.3 h, above 60 fps 3.3 h, relays 21 % of hours and about 4 moving ones. The population is small, so a different mix would change the order.

**What is wrong in the code.** Three copied pumps, 6,315 of `peer.rs`'s 15,610 lines, answer the same questions differently (§2.2). Capture and encode run in series (§2.3). `Ok(None)` has six meanings (§2.4). The DC mutex hides the wait every threshold is tuned on (§2.5). Advertising and opening are separate code (§2.6). Input-to-paint has a baseline in 2 of 27 live cells, none above 60 (§3.4).

**The proposal.** No new architecture: this finishes FR-70's planes. Capture owns pacing on its own thread. One encode loop feeds every transport as a sink. One table drives probe, hello, pick and open. One stats struct and one message say what a session got. Two D3D11 devices let zero-copy hosts really wait. 18 phases in four waves, each with a kill switch and a RED-first field proof. **Approve Wave A only: R0's first week replaces these weights with real ones, and then B and C are decided together (D13).** R4a, FR-98's own cut, is not held.

| What | Today | After | How sure |
|---|---|---|---|
| A still screen on QSV | 6.9-8.9 Mbit/s, 16 encodes a second, about 3.6 GB an hour; `av1_nvenc` costs 0.20 | ≤ 0.2 Mbit/s | measured, cause unread; FR-38's, by D14 |
| A session when the server rolls | ends: 10 in the window, 9 inside a promote run, 6-24 s for a person each time | survives | measured; a new FR, by D15 |
| A frame presented between capture polls, CPU path off macOS, 54.1 h, 9.3 moving | waits out the pump's sleep | about 1.9 ms mean, 3.8 ms maximum less | reasoned; R4a, #3275 |
| Decode error, time to recover | 9.4-10.2 s | ≤ 500 ms | measured; may rarely fire (2 of 107 sessions, with forced errors in the window). R1 shipped 2026-11-02 and reads a median of 149-188 ms, with tails over 500 ms (AC3) |
| `hevc_qsv` on the GPU form (FR-132) | CPU path | in motion 2.4-4.5 ms a frame, a third less CPU; a keystroke's frame 2-3 ms | reasoned from `av1_qsv`; waits, by D2 and D16 |
| Input to paint, 60 fps, LAN, sparse update | 40.1 ms | 37 ms | a target; `hevc_qsv` direct is unread, and moving content is read only in a session to the same host (§3.4) |
| 2880×1800 on the CPU path | 37.6-38.6 fps | ≥ 50 fps | reasoned; about 1 moving hour |
| 120 and 144 fps | 0.9-42.1 % of windows reach 90 % of target | ≥ 95 % of the granted rate on cells that fit, 25 and 23 ms to paint | the first L4 there, at 1080p in a session to the same host: 21.3 / 29.6 ms at 120, 21.5 / 38.1 at 144 (§3.4) |
| A black page | no reason given | names the reason | R2 shipped 2026-11-02 and names it, read on a guest and on a real GPU (§13) |
| Media-path code; `peer.rs` | 74,163; 13,243 lines | about 64,600, −13 %, or −9 % if the new code doubles; about 6,930 | ±30 % |
| Env knobs, read per frame | 199, 40 | about 40, 0 | |

**What it costs.** About 46 PRs and 144 engineer-days of judgement, R17's included. At least 16-20 weeks on two lanes, mostly soak, excluding M3b, B2, B3 and A4 (§7.4). **The code grows by about 1,600 lines before it shrinks,** and stopping at that peak is the one bad outcome (§7.6). FR-63's B2 slips about three weeks. Two devices add 0.3-0.5 ms a frame. Two temporary config keys.

**How safe it is, plainly.** The fleet-wide kill switch is a config push, and 33 of 37 agents have never been asked to take one, nor have any of the 5 `hevc_qsv` hosts. On the classes holding most hours the real rollback is a forward release, so they flip last (§7.1, D17). R0 drills the push. No old path is deleted before 14 days, a traffic floor, and each session-proven cell read on the new path or listed for the operator to sign.

**What it gives up.** FR-132's largest population waits, for a gain of milliseconds. `peer.rs` stays near 6,900 lines. 4K above 60 is not committed. AMD panel + NVIDIA under SYSTEM stays on the CPU path, visibly, until D5's cross-adapter copy (B, phase R17 in §6.3) is on: R17 PR 3 (#4851) built it behind `cross_adapter`, off by default. At 144 even the best cell misses its host-half allotment (§3.2). 10-bit and HDR are out. Latency stays at about two frame times at 60. Wave A alone gives up a planning horizon.

**Not known yet.** 25 of 27 input-to-paint baselines, motion beyond a session to the same host, hardware 4:4:4 text, two devices on Intel, anything on phones, the enterprise-VPN path. §12 names who can read each.

**Decisions** (§10, recommendation in bold). D13 how far to commit: **Wave A only**, and after R0's first week the operator approved Waves B and C together (2026-11-14). D2 FR-132's flips: **by cell; `hevc_qsv` and `h264_qsv` wait**. D16 how the office desktops flip: **hold, as FR-132's decision 9 proposes**. D14 the idle cut: **FR-38 resumes now**. D15 a session surviving a control-socket loss: **FR-28's redial now, a new FR next**. D17 opt-in on corporate and office hosts: **a person, where the owner agrees; otherwise a release**. D8 L4 where `roomler exec` is barred: **a person starts it, in a window the operator picks**. D4 **M3b, R7, a shadow week, then B2; R8 waits for B2 at most four weeks past that week**. D3 retire Media Foundation: **yes, after the reach read**. D18 the transfer S11 read no gain from: **off, and kept in the code until R13's per-browser reads** (the operator, 2026-11-08). D5 the AMD panel + NVIDIA class under SYSTEM: **B, a cross-adapter copy**, on S2b's measurements (the operator, 2026-12-02); not built yet, so the class runs the CPU path, visibly, until it ships, and phase R17 builds it (§6.3). D19 when R17's proof captures its one real frame: **in the first consented session after an update or a driver change, which moves to the route a few seconds in** (C, the operator, 2026-12-02). D1, D6, D7, D9, D10 and D12 confirm a default.

**How to read the tags.** `[M]` measured, source named. `[R]` read from code at the pinned SHA. `[reasoned]` my inference: attack these first. Nothing here is a promise about a cell no session has run. A status word in §5 means exactly what its table says.

**How to read the anchors.** A bare path is relative to `agents/roomlerd/src/`. A bare `:N` continues the file just named. `useRemoteControl.ts`, `videoCells.ts` and `rcBench.ts` are under `ui/src/composables/`, `rc-*-worker.ts` under `ui/src/workers/`. Every other path is from the repository root. An anchor is at the commit its text was written on. The plan's are at `de6571f1a`, where a script checked them (§13, 2026-11-02), and a step's are at its own merge. Master moves, so open an anchor at its commit, or search for the name beside it.

## 1. Goal

The operator's request, verbatim:

> "invoke a senior dev/architect worker to reduce the patch-work, technical debt and code smells and design a proper architectural solution low latency, high fps (30, 60, 120, 144) flawless remote desktop (including zero copy) with all codecs, chromas and ."

The sentence stops there. This spec reads the missing end as *every backend, transport and OS* and designs for that (decision D1).

**What the goal is, in one paragraph.** Every session, on every cell a host can run, goes through one capture contract, one encode loop and one transport interface. Each decision has one owner, each fallback is visible to the person watching, each stage reports the same typed numbers, and a stated latency and smoothness budget holds per frame-rate tier and path (§3). Moving there removes more code than it adds (§4.4), in phases of one or two PRs that each ship alone, because the daemon updates itself across a fleet running as SYSTEM or root (§7).

**What it is not.** It is not a new architecture. [FR-70](../plans/media-pipeline-architecture.md)'s three planes stand: media, transport, control, one owner each, no synchronous coupling. FR-70 moved the encoder off the runtime and put make-before-break on it. It stops at the FFmpeg DataChannel pump, and capture stayed on the pump's clock. This FR finishes those planes across every transport and the capture side, then deletes what that makes obsolete. Its one refinement to FR-70's words is that the media plane is two threads, not one (§6.1), because one thread cannot pipeline.

## 2. Evidence

All at `de6571f1a`. Fleet numbers are one generated pass of bounded server-side reads over `agent_logs`, `remote_sessions` and `ws_sessions`, window 2026-10-26 01:30Z to 2026-11-01 22:30Z (6 d 21 h), with `RESTARTS` on the database pod unchanged at 1. The plan's independent review re-derived §2.1's counts from the raw reads and found them exact. Field tests are included.

### 2.1 What the fleet actually runs [M]

| Measure | Count |
|---|---|
| Sessions, session-hours | 711, 73.1 h; duration p50 23 s, p95 1,380 s |
| By pump | FFmpeg DC 434 (61 %) · VP9 libvpx DC 129 (18 %) · DC with no heartbeat 81 (11 %) · RTP 55 (8 %) · none 12 |
| By cell | libvpx VP9 129 · `hevc_qsv` 108 · `hevc_nvenc` 92 · `av1_nvenc` 79 · `hevc_videotoolbox` 68 · `av1_qsv` 57 · RTP OpenH264 20 · RTP MF H.264 16 · `h264_nvenc` 8 · `h264_qsv` 8 · RTP AV1 Noop 7 · `h264_vaapi` 6 · `hevc_vaapi` 4 · `h264_videotoolbox` 3 · RTP `hevc_qsv` 2 · `vp9_qsv` 1 · RTP `hevc_vaapi` 1 |
| Host OS | Windows 392 · macOS 106 · Linux 51 · unknown 162 |
| Capture arm (inferred from lines) | SystemContext DXGI + GDI 319 · DRM 152 · scrap 122 · WGC 43 · portal 12 |
| FFmpeg DC input path | CPU `switch_off` 209 · field absent 129 · GPU 44 · `no_gpu_cell` 38 · `adapter_mismatch` 7 · denied 4 · `cpu_frames` 2 |
| Network path | direct 296 · relay or constrained 272 · mixed 41 · unknown 102 |
| Carrier | direct 492 · TURN 88 · DERP 68 · overlay direct 27 |
| Viewer (inferred through `ws_sessions`) | Chrome Windows 490 · Chrome macOS 67 · Chrome Android 57 · Edge 45 · Chrome Linux 31 · Safari iOS 17 · Safari macOS 4 |
| Above 60 fps | 123 sessions asked (28.3 % of FFmpeg DC); 103 ran at ≥ 120. Refused: `Refresh` 48, `Constrained` 15, `Unproven` 14 |
| Live agents seen in the window | 30: Windows 16 (QSV 12, NVENC 4, AMF 1), Linux 12 (VAAPI 4, NVENC 2), macOS 2 |

**Session counts mislead, so this plan orders by hours of interactive use** [M S15, offline over the same raw reads]. Automated test sessions inflate the session count and barely touch the hours. The split is in the private annex, and every number below stands without it.

| Weighted by hours, the 71.9 h of interactive use | Reading |
|---|---|
| Pump | FFmpeg DC 71.2 h (**99 %**) · RTP 0.4 h · VP9 0.3 h |
| Cell (FFmpeg DC, 70.0 h) | `hevc_qsv` 47.6 h (**68 %**) · `hevc_videotoolbox` 11.3 h (16 %) · `av1_nvenc` 5.5 h · `av1_qsv` 4.1 h · `hevc_nvenc` 0.9 h · everything else ≤ 0.3 h |
| Highest target fps | 60: 52.1 h (74 %) · 30: 14.6 h (21 %) · 120: 2.6 h (4 %) · 144: 0.7 h (1 %) |
| Geometry | to 1920×1080: 47.9 h · 1920×1200: 7.0 h · 2560×1600: 2.0 h · 5-6 MP: 12.9 h |
| Input path | CPU 65.0 h (93 %) · GPU 4.9 h (7 %) |
| Carrier, all pumps | direct 56.6 h · TURN 11.4 h · DERP 3.5 h · overlay direct 0.4 h, so relays are **21 %** of hours and 38 % of sessions |

**Hours are not all motion** [M, the 2 s windows that carry a rate: 69.2 h, where the session sums above read 70.0]. This plan calls a window capturing under 5 fps **sparse** (a still screen, or someone typing) and 5 fps or more **moving**. The 5 fps boundary is my reasoning, so the table shows the split and a reader can move it.

| Cell | Hours | < 1 fps | 1-4 fps | Moving | Moving share of the cell | Share of all moving |
|---|---|---|---|---|---|---|
| `hevc_qsv` | 46.9 | 26.6 | 17.3 | 3.0 | 6.5 % | 13 % |
| `hevc_videotoolbox` | 11.2 | 0.2 | 0.0 | 11.0 | 98 % | 47 % |
| `av1_nvenc` | 5.3 | 0.1 | 0.1 | 5.1 | 96 % | 22 % |
| `av1_qsv` | 4.4 | 0.5 | 0.5 | 3.3 | 76 % | 14 % |
| `hevc_nvenc` | 0.9 | 0.1 | 0.0 | 0.8 | 93 % | 3 % |
| **All** | **69.2** | **27.7** | **18.2** | **23.3** | **34 %** | |

| The same windows, split | Hours | Moving |
|---|---|---|
| Input path: CPU, or the field absent on older builds | 64.0 | 19.0 |
| Input path: GPU | 5.2 | 4.3 |
| CPU off macOS (R4a's real reach, since the Mac waits for R12's event wake) | 54.1 | 9.3 |
| DXGI GPU today (`av1_qsv`) | 2.8 | 2.1 |
| Target above 60 (3.3 h at session level) | 3.0 | 2.81: 2.35 on the MacBook, 0.46 on neo16 |
| Long edge 1920 | 47.95 | 8.41 |
| Long edge 2880 or more | 12.76 | 12.21, of which VideoToolbox 11.01 |
| Long edge 2560 | 1.96 | 1.87 |
| Long edge 1366-1600 | 3.84 | 0.57 |
| Long edge 1280 or less | 2.70 | 0.24 |
| Constrained path | 14.55 | 12.51, about 4 without the stretch named below |

What follows from that.

- **Two-thirds of the hours are one cell, and that cell is nearly always still.** `hevc_qsv` holds 47.6 h and only 3.0 moving hours, 13 % of all motion. These are real use: one 7.68 h session carries 62,425 input events. But it is someone typing: within sparse, 60.6 % of windows capture under 1 fps. About 95 % of the cell's hours sit on a class of Intel office desktops, whose logs name UHD Graphics 730 on three and HD Graphics 530 (6th generation) on one [M], and one corporate laptop holds the rest. There, a keystroke's frame, the cost of a still screen (§3.5) and a session that does not end (§8.1) matter more than a frame rate the cell already reaches. It has no GPU-form proof and no direct L4.
- **Motion is somewhere else.** `hevc_videotoolbox` 47 %, `av1_nvenc` 22 %, `av1_qsv` 14 %, `hevc_qsv` 13 %. Even that overstates the Mac: 8.52 of its 11.03 moving hours are one target-30 constrained stretch at 0.26 Mbit/s, because that arm returns a frame on every ask. Without that stretch moving is 14.8 h, and `hevc_qsv` is about 20 %, behind `av1_nvenc` and `av1_qsv`.
- **Relays are real and thin.** 14.84 h by session, 8.71 of them that MacBook, and 10.50 h average under 0.5 Mbit/s. Moving constrained windows without the Mac's stretch total about 4 h.
- **VP9's 129 sessions are mostly automated test sessions.** Interactive VP9 is 0.3 h, nearly all on two Linux hosts whose only DC transport is `vp9-444`. So libvpx is a software floor with little measured use, and merging its pump is justified by deletion and by those hosts, not by volume. This answers the question the first draft left open.
- **RTP is 0.7 h with automated sessions counted**, so RTP work earns its place by deleting code alone.
- **74 sessions came from phones** while no spec records a decode read on a real phone (§5.5). Their hours were not split out here.

The population is small, so a different mix would change §7's order, which is why the cell summary in N16 matters.

### 2.2 Three pumps, three sets of answers [R]

`peer.rs` is 15,610 lines, and its three media pumps are 6,315 of them: RTP `media_pump` `agents/roomlerd/src/peer.rs:2329-3506` (1,178), VP9 `media_pump_vp9_444_dc` `:3816-5202` (1,387), FFmpeg `media_pump_ffmpeg_dc` `:6180-9929` (3,750). The FFmpeg pump declares 99 `let mut` before its loop, has 34 awaits in the loop, and is 42 % comment-only lines. Of VP9's 557 code lines, 316 (57 %) are verbatim in FFmpeg.

| Question | RTP | VP9 DC | FFmpeg DC |
|---|---|---|---|
| Target fps | `:111-129` | `:10036-10052` | `:10069-10074` |
| After `Ok(None)` | 0 ms sleep `:2912` | floor ÷ 2 `:4463` | 2 ms `:8132` |
| Keepalive | 1,000 ms `:2756` | 60 ms `:3931` | 60 ms `:6582` |
| Lock overlay | yes `:3007` | yes `:4596` | none |
| `rc:quality` | honoured | honoured | ignored: `_quality_state` `:6187` |
| Encoder open | inline on a runtime worker `:3029` | inline `:4636` | `spawn_blocking` `:8693` |
| Quick probe in the daemon | on a runtime worker `:2581` | n/a | n/a |
| Replacing an encoder | inline | inline | make-before-break |
| Heartbeat | every 30 packets | every 30 packets | every 2 s |
| Encode error | return | return | ladder |
| `avg_capture_ms` | delivered frames `:2850` | every call | every call, gate sleeps included `:7928` |
| Rate apply | direct | direct | five arms `:9148-9298` |
| A pump's exit | silent | silent | silent: nothing watches the `JoinHandle` and no `rc:media-unavailable` follows |

None of these differences was chosen. Each is a fix that reached one copy. This is the same finding as the RTP review of 2026-11-01 ("`next_frame` has no contract, three copied pump loops answer differently, advertising and opening are separate code"), and the rest of this section tests that view against the whole path. It holds, with two additions: the pump is serial (§2.3), and the DC mutex hides the wait everything else is tuned on (§2.5).

### 2.3 The pump is serial, so the slower half sets the rate [R, M]

On pull arms (SystemContext DXGI, X11, macOS scrap) the pump asks for a frame and awaits it, then encodes and awaits that (`peer.rs:7927`, `:9329`). Only WGC captures off the pump's clock. So on a pull arm, throughput is 1 / (capture + encode). The 2880×1800 laptop on the CPU path spends 8.16 ms in readback and 17.23 ms encoding, 25.4 ms a frame, and measured 37.6-38.6 fps with 0 of 564 windows at ≥ 50 fps [M FR-118 §9.10]. With capture on its own thread the rate is bounded by 1 / max(stage), about 58 fps with no zero-copy at all [reasoned on M]. The same arithmetic gives `av1_qsv` 1920×1200 on the CPU path a ceiling of 97 fps instead of 68.

**Who that rate gain actually reaches: about 1 moving hour of this week.** The CPU path is 93 % of FFmpeg DC session-hours (65.0 of 70.0 h: `switch_off` 22.9, field absent on older builds 41.5, the rest named) [M §2.1], but a stage split only raises the rate where the serial work exceeds the period, on a pull arm. The 5-6 MP hours are 11.3 h of `hevc_videotoolbox` on one MacBook, where capture is the wait (§5.6), and 1.6 h of `av1_qsv` on one laptop. The windows that fit the rule are `av1_qsv` at 2880 or more on the CPU path, 0.66 h moving, plus 0.46 h of non-VideoToolbox windows above 60. Those are all on neo16, whose attended form is WGC, already off the pump's clock [M on the hours, reasoned on the arm]. `hevc_qsv` to 1080p at 60 has a serial 10.2-10.7 ms against a 16.7 ms period: it already fits, so the split gives it no rate. It may give it less jitter, which R4b reads and does not assume. So the split does not earn its place by hours. It earns it by the reopen fix, the contract, and being what R8 and R12 stand on (§7.3).

"Sums to the frame time" is therefore a throughput statement, and only for what is serial. Latency is another matter: the one measured direct cell runs 40.1 ms input-to-paint at 60 fps, 2.4 frame times [M FR-98 §9]. §3 keeps two budgets for that reason.

### 2.4 Capture has no contract [R]

- `ScreenCapture::next_frame` has no doc (`agents/roomlerd/src/capture/mod.rs:498`). W-1's PR #3274 writes one and adds `capture/pace.rs`. This plan treats that as landed before its first agent phase.
- `Ok(None)` has six meanings: idle, gate not due, frame stuck, device lost, mismatch, parked. The pump cannot tell them apart.
- Waits differ per arm: WGC gate then a 100 ms notify (`capture/wgc_backend.rs:89`), DXGI `AcquireNextFrame(0)` (`system_context/dxgi_direct.rs:1174`) with no gate and an empty `set_target_fps` (`system_context/capture_pump.rs:285`), GDI never idle, scrap a gate plus a 2 ms poll, X11 waits in xcb, DRM its own period, portal and mutter a helper with 250 ms and a cap of 60, Noop 3,600 s.
- **Reopen builds before it releases.** Five sites assign `capturer = open_default_async(…).await` with the old capturer alive (`peer.rs:2938`, `:3202`, `:4476`, `:7462`, `:8153`). On DXGI that meets `E_INVALIDARG`: 15 of 16 reopens fell to GDI [M #3272]. `unavailable()` is read only at first open (`peer.rs:2693`, `:3897`, `:6482`), so a reopen landing on Noop parks one hour and tells nobody.
- WGC has no `Err` path and never calls `Recreate`: a lost session or mode change reads as idle.
- `monotonic_us` is the encoder's PTS and has three bases (since open, worker start, wall clock). `LastPresentTime` and `displayTime` are not used.
- No thread on any OS has raised priority: no `SetThreadPriority`, MMCSS, waitable high-resolution timer or `SetGPUThreadPriority`. `timeBeginPeriod(1)` is process-wide. macOS QoS default off (`encode/clock.rs:56`), Linux `uclamp` only on `drm-capture` and encoders.
- A DXGI CPU frame allocates a new `Vec<u8>` per frame (`system_context/dxgi_direct.rs:1085`, `:893`): 20.7 MB at 2880×1800, 60 times a second, no recycling. What that costs is not measured; the page faults sit inside the 7.9 ms readback [reasoned].

### 2.5 The DC mutex [R, reasoned]

The send task holds the `video_bytes_dc` mutex for a frame's whole chunked send (`peer.rs:7045`; the guard is the `if let` scrutinee). The pump locks the same mutex after every encode and before `try_send` (`peer.rs:9502`, comment `:9498-9500`). Pump and sender therefore run in lock-step: one frame on the wire, one parked. Four things come out of that:

1. The channel depth of 6 or 4 is close to unreachable, and `frames_dropped_backpressure` reads 0 on all 11 encoders [M]. That zero says nothing about the network. The neighbouring `frames_skipped_backpressure`, counted when a pump skips a frame ahead of the channel, is not zero: 900 in the window [M].
2. The wait falls before the wire timestamp (`peer.rs:9556`) and before `send_wait`, so neither `age` nor `send_wait` contains it.
3. `AgentStalled` is partly this wait, FR-79's flagship 12:15 event included. FR-65's narrowing would re-arm that cut.
4. Every threshold tuned since was tuned on numbers with this wait removed.

`dc_lock` is reported only on STALL lines since 2026-10-30, and 2 of 1,324 name it dominant [M], so the size of the wait outside stalls is unknown. Instrument R0 reads it before the fix (§7).

### 2.6 Eight readers of "which encoder" [R]

Probe (`encode/caps.rs`), pick (`signaling.rs:3492`), RTP track bind (`peer.rs:13344`), RTP open (`encode/mod.rs:1613`), DC dispatcher (`peer.rs:2420-2638`), DC open (`peer.rs:5247`), GPU plan (`encode/ffmpeg/gpu_input.rs:130`), viewer (`ui/src/composables/videoCells.ts`, `ui/src/composables/useRemoteControl.ts:3471`), and the bench's mirror (`encode/bench.rs:808`). Twenty named divergences between them are listed in §5.7. The three that cost the most:

- `chosen_codec` is bound before the transport and without it (`signaling.rs:3491-3507`), so a session can bind a codec no opener on that transport has: #3245, 7 sessions on one laptop in 7 days, connected and black, the watchdog looping [M].
- `codecs` is a union of what MF and FFmpeg opened on RTP or DC, read by one consumer that means RTP (`encode/caps.rs:1860`, `:1917`, `:1939`, `:2186`, `:2209`).
- A probe proves different things by phase: FFmpeg's base and `444` phases open at 480×270 and drop it, no frame encoded, while `docs/encoders.md` calls it a real-bytes trial. `av1_vulkan` opened, encoded and did not decode [M FR-78].

### 2.7 The viewer [R, M]

- No message tells the viewer the negotiated transport or codec. A mismatch falls through to the track: black canvas, watchdog happy, because it counts counters and not pixels.
- A decode error after the first frame stops the worker, with no reconnect, until the 10 s watchdog: 9.4-10.2 s measured [M FR-132 §8]. The gap path does not re-arm the keyframe gate (`ui/src/workers/rc-vp9-444-worker.ts:465-474`).
- The main thread is in the path: `dc.onmessage` (`useRemoteControl.ts:8319`) then a `postMessage` per 16 KiB chunk, 690 messages a second at 90 Mbit/s [reasoned from the chunk size]. `RTCDataChannel` is transferable on Chrome ≥ 130, Firefox ≥ 144, Safari ≥ 15, and worker `requestAnimationFrame` exists on Chrome ≥ 69, Firefox ≥ 99, Safari ≥ 16.4 [M browser-compat-data, fetched 2026-11-01]. Neither is used.
- `fps` is the decode rate. The viewer never learns its refresh, so a 60 Hz viewer can ask for 144. `queueMs` is sampled after paint (`rc-vp9-444-worker.ts:545`), so decode backlog reads as link growth.
- The RTP script-transform worker is gated off on Chromium ≥ 148 (`useRemoteControl.ts:4768`), so every current Chrome RTP session is `<video>`. RTP has no `rc:decodestat`.
- HEVC on RTP has never had its paint read on a current build, and the fleet ran it in the week [M].

### 2.8 Rate and recovery [R, M]

- **The 25 M ceiling.** The ladder tops at 25 M (`encode/aimd.rs:299`). Replacements open at `coarsen_bitrate` ≤ 25 M (`encode/ffmpeg/encoder.rs:2583`), FR-119's fps swaps included, while the heartbeat prints above 100 M. After a first rung crossing an in-place backend caps at 25 M for the session. There is no maxrate in the heartbeat. Whether viewers see this is unknown; 28 % of FFmpeg DC sessions ask above 60 fps, 3.3 h, where the ceiling matters.
- No pacer on the wire. Keyframes are unbounded except by HRD (8.6 MB is legal at AV1 34.56 M), and ~625 KB blocks the wire about 72 ms [M FR-119 §4.12].
- SCTP: `RTO_MIN` 1 s, initial 3 s (`crates/vendored/webrtc-sctp/src/timer/rtx_timer.rs:9-11`), T3 drops cwnd to one MTU, a 128 KiB pending semaphore shared by control, cursor and clipboard per ordering class (`crates/vendored/webrtc-sctp/src/queue/pending_queue.rs:22`), initial cwnd 4,380 B. `peer.rs` never sets the receive buffer. Measured DC throughput is loopback only, 275-376 Mbit/s; a real path at high rates is unknown.
- Every repair is a full IDR or a new session. Time to recover from a lost frame has no number anywhere.
- All nine IDR rationers and all eight estimators from FR-70's 2026-09-04 count still exist. Today's count is 80 rows and 3 shadows, 19-33 switches, 11 estimators; the baseline list was lost, so it is not a clean ratio.
- `encode/**` went from 18,742 lines on 2026-09-03 to 27,855 non-test lines today, 50,591 with tests: ×2.7 in 8.5 weeks counting tests [M `wc`, git].

### 2.9 What is healthy, and stays

These are load-bearing, and nothing here argues with them: the child-process probe; FR-118's `FrameData`, proof child and `zero_copy_deny`; FR-132's default-per-cell with a clean week; FR-79's gate and FR-71's classifier; FR-70's encoder thread and make-before-break; FR-119's grant, split and clock pin; FR-130's colour; FR-77's cells and denylist; WGC's own-thread capture; the libvpx path's `tune=screen`.

## 3. "Flawless", in numbers

An SLO here is a target with an instrument and today's reading beside it. Where today's reading is unknown, the row says unknown. Target numbers are [reasoned] from the stage arithmetic in §3.3 unless a source is named. **A move takes the operator's sign-off with its measurement, and never goes below today's baseline. A miss with no signed move stays open.** Rows owned elsewhere name their owner: FR-22, FR-38, the endings FR (D15).

**End to end means input to paint.** L4 (FR-98, `roomler-rc-bench`) stops at the paint stamp in the viewer. Input to photon is paint + D, with D the display's own delay. D has never been measured here (instrument N14, a 240 fps camera). Reasoned: about 12 ms at 60 Hz, 6 at 120, 4-5 at 144 or 240 Hz. Every number below is to paint, and the gap between that and photon is D.

### 3.1 Two budgets, because one cannot do both jobs

The brief asks for a per-stage budget that sums to the frame time. That holds for one thing only, the **host half as a latency allotment**. It does not describe throughput or end-to-end latency, and pretending otherwise is how the 25.4 ms serial pump went unquestioned:

- **Throughput rule.** Each stage alone stays at or below 90 % of the period at p90: 30.0, 15.0, 7.5, 6.25 ms, which is FR-119's trial limit (`encode/frame_rate.rs:326-328`). Stages run in parallel once §6 lands, so they do not add up against the period.
- **Host-half allotment.** From a present to bytes handed to the sink. This table sums to the period at each tier, as asked. A stage may run over its line while another runs under; the sum is what binds.
- **End-to-end latency.** A separate table (§3.3), in milliseconds, not tied to the period. It is 2.4 frame times at 60 today, and no design could make it one.

### 3.2 Host half, present to sink: sums to the frame time [reasoned]

| Stage, mean ms | 33.3 | 16.7 | 8.3 | 6.9 | Today, measured |
|---|---|---|---|---|---|
| Wake after present | 1.0 | 1.0 | 0.5 | 0.5 | ≤ 2 ms poll floor on DXGI (`peer.rs:8132`); WGC `FrameArrived` p50 2.1-2.8 [M FR-118 §9.4] |
| Capture work | 1.0 | 0.5 | 0.3 | 0.3 | GPU form 0.26-0.44 [M FR-118 §9.3, §9.7]; CPU form 3.4-7.9, and it must leave this line above 60 |
| Hand-off + convert | 1.3 | 1.0 | 0.5 | 0.3 | 0.03 NVENC GPU, 0.46 QSV GPU, 1.3 `hevc_qsv` CPU [M FR-118 §9.5]; two devices +0.3-0.5 [M S8] |
| Encode | 20 | 11 | 5.5 | 4.5 | `av1_nvenc` 2560×1600 5.05-5.13, `av1_qsv` 1920×1200 11.31, `hevc_qsv` 1080p 5.2 [M FR-118] |
| Sink hand-off | 0.5 | 0.2 | 0.2 | 0.1 | unknown: hidden behind the mutex (§2.5) |
| Reserve | 9.5 | 3.0 | 1.3 | 1.2 | |
| **Sum** | **33.3** | **16.7** | **8.3** | **6.9** | |

**At 144 this allotment is missed, and no phase changes that.** The best measured host half is 2.1-2.8 wake + 0.26 capture + 0.03 hand-off + 5.05-5.14 encode + 0.1 sink, 7.5-8.3 ms against 6.9, and nothing here lowers WGC's wake. The throughput rule and 23 / 32 are not missed by it.

### 3.3 End to end, LAN, RTT 3 ms, to paint, hardware decode

| Stage, mean ms | 30 | 60 | 120 | 144 | Today, cell 3: `av1_qsv` 1920×1200, Wi-Fi LAN, GPU path [M FR-98 §9, FR-118 §9.3] |
|---|---|---|---|---|---|
| Pointer coalescer (real pointer only; L4 bypasses it) | 4 | 4 | 2 | 2 | 0-8 by design (`useRemoteControl.ts:6853`, `:6866-6872`); no read. Above 60 its 8 ms gap is a full period |
| Input leg | 1.5 | 1.5 | 1.5 | 1.5 | RTT/2, unread |
| Injection + window paint + host compositor + cadence wait | 22 | 14 | 7 | 6 | inside a ~19 ms residual (48 % of p50), unsplit |
| Host half to the sink, less reserve | 23.8 | 13.7 | 7 | 5.7 | 10.8 encode stage during L4, 0.43-1.0 capture |
| Wire, including main → worker | 5.5 | 5.5 | 5.5 | 5.5 | transit 9, Wi-Fi, unsplit |
| Decode + paint call | 1.5 | 1.5 | 1.5 | 1.5 | viewer 1, whole-ms rounding; a software decoder is unread above this |
| **Sum to paint, L4's reading** | **54** | **36** | **23** | **20** | **40.1 p50 at 60**, outside the viewer's Wi-Fi bursts |

**The 60 fps target is 37 / 50, not this table's 36.** 40.1 less about 1.5 for the wake on that GPU cell (the wait replaces a 2 ms poll floor) and about 0.9 for a keepalive no longer in the way leaves about 37.7, and the main-thread hop (R3) and the sink are unmeasured, so 37 asks them for under a millisecond. S8 proves the wake's mechanism, and nobody has split the transit. If N6, N7 and N9 show the budget is wrong, the SLO moves by §3's rule.

### 3.4 Input-to-paint SLO per tier × resolution × path

**Two modes.** **Sparse update** is a keystroke's frame on a still screen: it is what L4's target mode reads, and 66 % of hours are there (§2.1). **Moving** is content that changes every frame, and it first reads with N1.

| Mode at 60 fps | Hours | Target p50 / p95 | Today | Who can read it |
|---|---|---|---|---|
| Sparse update | 45.9 | 37 / 50 | 40.1 / 49.1 on `av1_qsv` GPU; `hevc_qsv` direct 45.6 / 103.5 raw on a corporate laptop's CPU form [M §13 2026-11-08] | L4 on the office-desktop class itself needs a person (D8) |
| Moving | 23.3 | reasoned, no reading | 24.2 / 33.8 at 1080p and 33.9 / 47.4 at 2560×1600, `av1_nvenc` CPU form, in a session to the same host [M §13 2026-11-08]; `hevc_qsv` direct 54.8 / 139.6 raw at 1920×1200 on a corporate laptop's CPU form [M §13 2026-11-09] | N1, in R0; read 2026-11-08 on the dev box, 2026-11-09 on `hevc_qsv` |

The rows below are L4 p50 / p95, hardware decode. A row with a reading names its mode, and those are all sparse today. The p95 is read outside bursts a ping monitor names, with the raw p95 beside it: 49.1 and 90.1 in the one LAN baseline. **WAN direct** = LAN + RTT at p50, LAN + 1.5×RTT at p95. **Relay** = RTT + 45 at p50, RTT + 90 at p95 (baseline at RTT 80: 131 / 206, outside bursts 130 / 144-149). A cell whose encode does not fit a tier does not get that tier's SLO: its `max_tier` in the cell table says so, and that session's SLO is the tier below (§6.5). 4K above 60 is not committed (D6): no panel in the fleet reads it.

Codes. **B** a real baseline in this cell. **b** partial: a proxy, the host half only, a settled read, or one run. **I** an instrument exists, no baseline. **Iw** an instrument exists only for a Windows host on a release build. **X** no instrument. **R** refused on this path by design. **R(hw)** refused on the hardware pump (`peer.rs:10069-10074`); software and RTP on a relay may run a 60 target, with no measurement of one [R].

| Tier | Resolution | Path | SLO p50 / p95 | Today p50 / p95 | I2P | Stage | Drop | Frz | Jit | Col | Txt |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 30 | 1080p | LAN | 55 / 80 | unknown | Iw | I | I | I | I | I | I / X |
| 30 | 1080p | WAN direct | +RTT / +1.5×RTT | unknown | Iw | b | b | I | I | I | I / X |
| 30 | 1080p | Relay | RTT+45 / RTT+90 | **131 / 206** at RTT 80 (130 / 144-149 outside bursts) [M FR-98 §9 cell 4] | **B** | b | I | b | I | I | I / X |
| 30 | 1440p, 1600p | LAN | 55 / 80 | unknown | Iw | I | I | I | I | I | I / X |
| 30 | 1440p, 1600p | WAN direct | +RTT / +1.5×RTT | unknown | Iw | I | I | I | I | I | I / X |
| 30 | 1440p, 1600p | Relay | RTT+45 / RTT+90 | unknown; ~28-29 fps at 3024×1964 relayed [M FR-118] | Iw | b | b | I | I | I | I / X |
| 30 | 4K | LAN | 55 / 80 | unknown | Iw | I | I | I | I | I | I / X |
| 30 | 4K | WAN direct | +RTT / +1.5×RTT | unknown | Iw | I | I | I | I | I | I / X |
| 30 | 4K | Relay | RTT+45 / RTT+90 | unknown | Iw | I | I | I | I | I | I / X |
| 60 | 1080p | LAN | 37 / 50 | **40.1 / 49.1** outside bursts, 40.0 / 90.1 raw, near-static [M FR-98 §9 cell 3]; `hevc_qsv` CPU form 45.6 / 103.5 raw, sparse update [M §13 2026-11-08], and 54.8 / 139.6 raw in motion [M §13 2026-11-09] | **B** | b | b | b | I | **B** | b |
| 60 | 1080p | WAN direct | +RTT / +1.5×RTT | unknown; 56.2 fps at 2048×1080 [M FR-112] | Iw | b | b | I | I | I | I / X |
| 60 | 1080p | Relay | none, see D12 | refused on hardware | R(hw) | R(hw) | R(hw) | R(hw) | R(hw) | R(hw) | R(hw) |
| 60 | 1440p, 1600p | LAN | 37 / 50 | **33.9 / 47.4** in motion, a session to the same host, CPU form [M §13 2026-11-08]; 57-58 fps at 2560×1600 [M FR-118 §9.7] | b | b | b | I | I | **B** | I / X |
| 60 | 1440p, 1600p | WAN direct | +RTT / +1.5×RTT | unknown | Iw | I | I | I | I | I | I / X |
| 60 | 1440p, 1600p | Relay | none, see D12 | refused on hardware | R(hw) | R(hw) | R(hw) | R(hw) | R(hw) | R(hw) | R(hw) |
| 60 | 4K | LAN | 37 / 50 | unknown; no hardware encoder has a 4K row [R docs] | Iw | I | b | I | I | I | I / X |
| 60 | 4K | WAN direct | +RTT / +1.5×RTT | unknown | Iw | I | I | I | I | I | I / X |
| 60 | 4K | Relay | none, see D12 | refused on hardware | R(hw) | R(hw) | R(hw) | R(hw) | R(hw) | R(hw) | R(hw) |
| 120 | 1080p | LAN | 25 / 35 | **21.3 / 29.6** in motion, a session to the same host, `av1_nvenc` CPU form [M §13 2026-11-08]; 119.8-120.1 fps viewer-read at 1662×1078 [M FR-119 AC4] | b | b | **B** | I | **B** | I | I / X |
| 120 | 1080p | WAN direct | +RTT / +1.5×RTT | unknown | Iw | I | I | I | I | I | I / X |
| 120 | 1080p | Relay | refused | refused | R | R | R | R | R | R | R |
| 120 | 1440p, 1600p | LAN | 25 / 35 | unknown; on the AMD panel + NVIDIA class's CPU form it cannot run: trial failed at 58.1 fps, p90 encode 17.6 ms [M §13 2026-11-08]; trial 112.4-117.0 fps [M FR-119 §8] | Iw | b | b | I | b | b | I / X |
| 120 | 1440p, 1600p | WAN direct | +RTT / +1.5×RTT | unknown | Iw | I | I | I | I | I | I / X |
| 120 | 1440p, 1600p | Relay | refused | refused | R | R | R | R | R | R | R |
| 120 | 4K | LAN | not committed | unknown; needs a 120 Hz 4K host panel | Iw | I | I | I | I | I | I / X |
| 120 | 4K | WAN direct | not committed | unknown | Iw | I | I | I | I | I | I / X |
| 120 | 4K | Relay | refused | refused | R | R | R | R | R | R | R |
| 144 | 1080p | LAN | 23 / 32 | **21.5 / 38.1** in motion, a session to the same host, `av1_nvenc` CPU form; trial 148.3 fps [M §13 2026-11-08] | b | b | I | I | I | I | I / X |
| 144 | 1080p | WAN direct | +RTT / +1.5×RTT | unknown | Iw | I | I | I | I | I | I / X |
| 144 | 1080p | Relay | refused | refused | R | R | R | R | R | R | R |
| 144 | 1440p, 1600p | LAN | 23 / 32 | unknown; trial 141.4 fps on AV1 [M FR-119 §8] | Iw | b | b | I | b | I | I / X |
| 144 | 1440p, 1600p | WAN direct | +RTT / +1.5×RTT | unknown | Iw | I | I | I | I | I | I / X |
| 144 | 1440p, 1600p | Relay | refused | refused | R | R | R | R | R | R | R |
| 144 | 4K | LAN | not committed | unknown | Iw | I | I | I | I | I | I / X |
| 144 | 4K | WAN direct | not committed | unknown | Iw | I | I | I | I | I | I / X |
| 144 | 4K | Relay | refused | refused | R | R | R | R | R | R | R |

**The count.** 36 cells: 9 refused on the hardware path, 27 live. I2P has a baseline in **2 of 27**, none above 60, none on WAN direct. Partial readings in motion now cover 3 more cells, 2 of them above 60: a session to the same host on the dev box, with no network in the path (§13, 2026-11-08). Jitter has a full baseline in 1 of 27, colour in 2, and text a partial one in 1. Motion text has no instrument. The hidden axes are all unknown for I2P: both real-host L4 cells are Windows QSV laptops; the network is home Wi-Fi and one forced relay, with no CGNAT, symmetric NAT or VPN path; no Linux or macOS host on a release build; signed-in desktop only; one Chrome on one Wi-Fi; no sustained motion.

### 3.5 Everything else that "flawless" means

| Metric | SLO, all tiers unless stated | Instrument | Today | Gap |
|---|---|---|---|---|
| Delivered rate | ≥ 95 % of the granted fps at p50 of moving windows, ≥ 90 % at p5 | heartbeat + N3 (keepalive split) | Windows ≥ 0.9 × target: `av1_qsv` 2880×1800 GPU at 60 78.6 %, CPU 0 %; `hevc_videotoolbox` 2880 CPU at 120 40.8 %, GPU 0.9 %; `av1_nvenc` 2560 at 144 42.1 %; `hevc_nvenc` 2560 at 144 3.1 % [M fleet; idle windows mixed in]. In motion, `hevc_videotoolbox` 3024×1964 CPU at 120: 46 of 46 windows [M §13 2026-11-08] | large on most high tiers |
| Idle spend: what a still screen costs | ≤ 0.2 Mbit/s, FR-38's goal, with its "time to crisp not worse" | N3's `keepalive_bytes`, per window | `hevc_qsv` sparse p50 6.89 Mbit/s; direct at 1920 p10 6.32, p50 8.19, p90 10.62, about 64 KB a keepalive, 16 encodes a second, about 3.6 GB an hour. `av1_qsv` 8.93. `av1_nvenc` 0.20, goal met. `hevc_qsv` wrote 169 GB in the window [M]. FR-38's August numbers were 3-6.5 KB a keepalive on a relay, so the direct case is 10-20 × worse. Cause unread: FR-38's P0 bisect and P0b QP telemetry are open | ×34-45 on QSV. Owner: FR-38 (D14) |
| Backpressure drops | 0 outside a real overflow | `frames_dropped_backpressure`, meaningful only after R7 | 0 everywhere, and that reading is empty (§2.5) | unknown until R7 |
| Superseded frames | reported, not a drop while encode ≥ the granted rate | new `frames_superseded`, from R4b | does not exist | new |
| Freeze: paint gap > 200 ms on moving content | ≤ 1 per 10 min direct, ≤ 1 per 5 min relay | N11: the data-channel worker's counter, which since #3875 counts a paint gap only by what it adds to the host's own longest framing pause (below); `getStats` on `<video>` | relay proxy 2 in 181 s and 8 in 247 s [M FR-98]. **R0's week, the first fleet read (§13, 2026-11-14):** in the moving 2 s windows of 60 FFmpeg DC sessions the counter reads 41.3 per 10 min direct and 15.5 per 5 min on a relay, and the viewer's arrival gaps of 256 ms or more read 15.4 and 7.2. Both count the gap where motion stops inside a window, so neither is a freeze rate. VP9's and RTP's heartbeats carry no viewer fields. **The first qualified read (§13, 2026-11-15):** one Windows host on `hevc_nvenc`, direct, every heartbeat of its 3 sessions on the fixed build: 1.97 per 10 min moving, with 22 freezes beside 23 arrival gaps of 256 ms or more. The same host and path read 6.37 before the fix, with 148 beside 30 [M] | ×2 direct on the one host read, and what remains are arrival gaps of 256 ms or more (R14, R8). A relay and the hosts that frame few keepalives are unread until a week of the fixed build. Before #3875, Wave B's first step (D13), the worker counted every paint gap over 200 ms outside a media hold (`ui/src/workers/rc-dc-worker.ts:571`) |
| Jitter | arrival interval p99 ≤ 2 periods in ≥ 90 % of 60 s windows | N10 | FR-119 AC4: 65 of 104 windows under, at 120 [M] | 1 cell |
| Recovery after a keyframe ask | ≤ 150 ms LAN; on a relay ≤ RTT + keyframe bytes at the link rate + 100 ms, since 625 KB takes 1.7 s at 3 Mbit/s | N12, which also reads relay keyframe sizes | no number anywhere; no read shows relay keyframe sizes | unknown |
| Recovery after a decode error | ≤ 500 ms | N12 + `decode_errors` | 9.4-10.2 s before R1 [M FR-132 §8]. With R1: Chromium median 188 ms, Firefox 62-116 ms, HEVC on Chrome's hardware decoder median 149.5 ms [M §13] | the tails: 4 of 22 Chromium rounds and 2 of 12 HEVC rounds over 500 ms (AC3) |
| Time to first frame | p50 ≤ 800 ms, p95 ≤ 2,000 ms | `ttff` already stored, N16 by cell | 873, 4,134 ms, n = 548 first foreground attempts [M fleet] | p95 ×2. Owner: FR-22, which traced the 10-15 s case to a half-open control socket; its part 5 is proposed, not built |
| A session ended with the host healthy | 0 on a server roll | N16 + S19's classes (§8.1) | 10 in 71.9 h, 9 of them inside a promote run. It costs a person 6-24 s each time [M S19]. **Since FR-138 (closed 2026-11-13, scope `all`):** a pod-delete roll kept 4 of 4 sessions on their rows, and the first promote after it kept its test session; AC7 counted 0 at both [M FR-138; §13 2026-11-14] | met. FR-138's watch on every promote runs to 2026-11-20 22:47Z and reopens #3604 on a regression |
| Reconnects after a drop | ≤ 0.2 per session-hour that reached a session | `rc.connect` records | **0.71 per session-hour**: 51 attempts reached a session in 71.9 h, 48 of them to first frame. The other 246 of 297 `after_drop` records stalled at `session_created` against an agent already offline (192 `agent_offline`, 54 abandoned), 198 of the 297 from hidden tabs, so they say nothing about media [M S9] | ×3.5. `agent_disconnect` ended 32 sessions, and S19 classifies them (§8.1) |
| Pump death | every exit reaches the viewer with a reason | `StageEvent` + `rc:media-plan` | silent (§2.2) | new |
| Colour | worst channel ≤ 2 in every session-proven cell | FR-130's bars (N0 brings them into the repo) | 1 on libvpx + lever 2, OpenH264, NVENC, QSV, VideoToolbox; MS MF 20; AMF, VAAPI unread [M FR-130 §8] | MF retires (D3); AMF, VAAPI read |
| Text, settled | 4:4:4 ≥ 95 % within ±8; 4:2:0 ≥ 70 % within ±8; sharp ≤ 1 s after motion stops, direct | FR-74's delta histogram, N15 | libvpx 4:4:4 96.8 %, `av1_qsv` 4:2:0 73 %, on one host at 1920×1200 [M FR-74]; hardware 4:4:4 unknown | hardware 4:4:4 unknown |
| Text, in motion | SSIM p5 stated per chroma once N15 exists | N15 | no instrument | new |

Chroma is why text has two SLOs: 4:2:0 cannot carry a 1 px coloured glyph, and 13.6 % of its pixels sit over 32 on text in FR-74's read, which is a property of the format and not a defect.

**What the freeze row counts (N11, #3875).** From the viewer build that carries #3875, the data-channel worker counts a gap between two painted frames as a freeze only when it is more than 200 ms longer than the host's own longest pause in framing between them (`createFreezeCounter`, `ui/src/workers/rc-freeze.ts:95`). The pauses come from the frames' wire timestamps, the agent's clock at framing (`ui/src/workers/rc-dc-worker.ts:24-30`). Every header the worker sees counts as framed, painted or not (`ui/src/workers/rc-dc-worker.ts:1004`), so a wait at the key-frame gate, whose deltas were dropped, is a freeze, and the gap where motion stops, a caret's blink or a host framing 4 times a second is not. The rule compares an interval on the worker's clock with one on the agent's, so no clock offset enters it. It reads framing time, not the capture time D13 named: a capture or encode stall shows as a framing pause either way, and the agent counts it (`pump_stalls`, `iter_ms_max`, `open_ms_max`), as it counts a frame its source gate kept from being made (`frames_skipped_backpressure`). `freezes` keeps its name and changes meaning in place, so a read tells the builds apart by the `build` on the session's `rc.connect` record (#3582), compared with `/version.json` after the roll. Three choices go with it:

- **A keepalive counts like any frame.** The frame header carries only the key-frame bit, and no guess on the viewer holds: payload size fails on `hevc_qsv`, whose keepalives are about 64 KB (the idle row above), the size of a motion delta, and cadence fails on real frames at the viewer-rate cap or a 15 fps capture, 66-83 ms apart against the keepalive's 60-62. So a stall over a still screen that the host fills with keepalives counts, though nobody saw it. So does a slow key frame that only re-encodes the still picture: the settle key frame about 60 ms after motion stops (off on a relay by default, FR-10's thrift) and idle refine's sharper one. Each counts when it paints more than 200 ms later than a small frame would, as a 300 KB key frame does on a direct uplink under about 12 Mbit/s. A read of this row therefore takes the moving windows (§2.1), and even there a still stretch inside a window can add one. Marking keepalives on the wire takes a spare flag bit and an agent release, and would still miss a capture that returns a frame on every poll, whose unchanged frames the pump counts as real.
- **A hidden tab counts like a visible one.** The worker paints from the decoder's output, not from `requestAnimationFrame`, so its gaps there are the path's. The read's denominator, the agent's moving windows, cannot leave hidden time out, so a count that did would read low.
- **A media hold still restarts the clock** (`ui/src/workers/rc-dc-worker.ts:571`), though the pumps frame nothing during one, so the rule already reads it as the host's pause.

So a 2 s window where the host framed under 5 real frames a second should read 0 after the roll, except where the viewer lengthened one of the host's pauses by more than 200 ms: a sparse update, such as a caret or a keystroke, that painted late, or, on a host that frames a keepalive about every 62 ms, a delivery, decode or paint stall over about 260 ms on a still screen, or a settle or refine key frame that took that long to arrive, which nobody saw. Before the roll the same window counted every paint gap over 200 ms: on a host whose still screen frames few frames, nearly every gap, and on any host, its own capture and encode stalls over 200 ms. What the rule cannot see: a frame that lost a chunk on the unordered channel (an opt-in) never reaches the assembler, so the host's pause around it reads longer, and a stall the agent itself causes after framing (a frame shed at its send queue, or by a follower's queue on a shared pipeline) reads as the host's.

### 3.6 Instruments: what exists, and what this plan adds

**Exists.** L4 (FR-98, Windows host only, 3.75 probes a second, so a p99 needs 4.4 minutes). `roomler-rc-bench` and FR-16's levels. The two DC heartbeats (`encode`, `capture`, `readback`, `input_path`, `age_split`). `rc:session.stats` into `remote_sessions`. `plan_divergences` (FR-70 M3a). FR-130's bars, FR-74's delta histogram, FR-118's fps pattern (the last three are scripts kept outside the repo, N0 moves them in).

**New, in the order they unlock things.** Days are one engineer who knows this repo, with a red-first check, excluding field runs: a judgement from the surfaces touched, no velocity data behind it. Each additive wire field follows FR-132's pattern: absent means not counted, never zero.

| # | Closes | Smallest thing | Where | Days | Phase |
|---|---|---|---|---|---|
| N0 | runs are not repeatable | Colour, motion and text pages into `scripts/rc-bench/` | repo | 0.5 | R0 |
| N1 | I2P above 60 and in motion | No code: L4 target beside the pattern at 120 and 144, plus a 60 arm on the same pair | field | 0.5 a cell | R0 |
| N2 | `rc.l4` needs a join; logs age out in 7 d | `target_fps`, dims, codec, chroma, carrier, render path, decoder hw on the record | `ui/src/composables/rcBench.ts:371-431` | 0.5 | R0 |
| N3 | arm and keepalive share unseen | `capture_backend`, `frames_keepalive`, `keepalive_bytes` on both DC pumps | `peer.rs:9745-9760`, `:5133` | 0.5 | R0 |
| N7 | age starts at hand-off | capture → hand-off p50/p95 on the heartbeat, one epoch | `peer.rs:9365`, `:9553` | 1 | R0 |
| N8 | VideoToolbox's encode is on no timer | pts → submit map, `enc_latency_ms` at packet out, every backend | `encode/ffmpeg/encoder.rs:2370`, `:2820`, `:2978` | 1 | R0 |
| N9 | decode and paint are HUD-only | `dec_ms`, `paint_ms`, `fwd_ms`, `backlog_ms`, `chunk_gaps`, `decoder_hw` on `rc:decodestat`; shared with FR-63's v2 fields | `useRemoteControl.ts:2366-2428`, `peer.rs:10684-10757` | 1 | R0 |
| N10 | jitter is a console paste | arrival and hand-off interval histograms, log buckets, per 2 s window | workers, heartbeat | 1.5 | R0 |
| N11 | no freeze counter | worker counts paint gaps > 200 ms, cumulative; since #3875 only the part the host's own framing does not explain: a gap more than 200 ms longer than the host's longest pause between the two painted frames, every header the worker saw counted as framed (§3.5); `freezeCount` from `getStats` on `<video>` | workers (`ui/src/workers/rc-freeze.ts`), `session_telemetry.rs`, `crates/remote_control/src/signaling.rs:737` | 1.5 | R0; qualified in Wave B (#3875) |
| N12 | recovery is unknown | gate armed → first painted frame; keyframe ask → key frame queued | workers, `peer.rs:9580-9582` | 1 | R0 |
| N16 | log scrapes, the 7-day TTL | per-session summary in `rc:session.stats`, extending FR-132 P1d's struct (#3284: `encoder`, `capture` and the input form into `remote_sessions.video`, newest reading, absent never meaning CPU, absent on a follower). It adds `moving_s`, `sparse_s`, the cell id, frames encoded and painted, followers named, and `ttff` by cell. This is what turns a session into proof of a cell (§6.5) | `signaling.rs:737`, `crates/services/src/dao/remote_session.rs:129-141` | 3 | R0, built from `MediaWindowStats` |
| N6 | the 19 ms residual | `probe-target` stamps QPC at `WM_MOUSEMOVE` and `EndPaint`; the agent at input receipt and `SendInput` return | `probe_target.rs:254-305`, `peer.rs:10076` | 2.5 | R1-R3 window |
| N13 | viewer vsync | worker rAF on the OffscreenCanvas, `viewer_hz`, paints overwritten between ticks; rVFC on `<video>`. Spike: does worker rAF report real cadence under `desynchronized`? | workers | 0.5 + 1.5 | R2 |
| N4 | the coalescer cannot be read | continuous-motion L4 at a chosen rate | `rcBench.ts:213-231`, `useRemoteControl.ts:7051` | 2 | R12 |
| N5 | cursor path cannot be read | `probe-target` sets a cursor per cell; move sent → cursor message received | `probe_target.rs:247` | 1.5 | R12 |
| N14 | display latency, D | 240 fps camera, once per panel class | a person (D9) | 0.5 a cell | R12 |
| N15 | text in motion | whole-pixel scroll with a frame number; block luma SSIM at 1:1 | `scripts/rc-bench/`, `bench_marker.rs` | 4 | R12 |
| N17 | L4 is Windows-only | `probe-target` on macOS and X11; Wayland has no way to place the window | `probe_target.rs:127-132` | 4.5 | R12 |
| N18 | lock screen, nobody signed in | a marker in the agent's own lock frame in bench mode; reads less than `probe-target`, and says so | `lock_overlay`, `peer.rs:3007`, `:4596` | 1.5 | R12 |
| N19 | corporate laptops and office desktops are out of reach | a person starts `probe-target`, or a device-owner key does (D8) | policy | 0 or 2 | D8 |
| N22 | WAN direct has no L4 | L4 on a host at another site at a stated RTT | field | 0.5 a cell | R4a onward |

Sum of the code items except N17 and N19: about 24 days [calc]. N0, N1, N2, N3 alone give the first I2P above 60 for about 1.5 days plus field time, which is why R0 leads.

## 4. Patch-work inventory

The ledger is [`docs/plans/rc-media-debt.tsv`](../plans/rc-media-debt.tsv): 1,051 rows, each with id, kind, scope, anchors, what it is, owner after this design, retiring phase, and the condition that retires it. It is a TSV for two reasons: GitHub renders it as a searchable table, and the docs' anchor shifter reads only `*.md`, so 1,886 pinned anchors do not burden every later `peer.rs` PR. Each phase in §7 burns its rows down in the same PR that makes them obsolete.

**How it was built.** Four read-only inventories (`peer.rs`; capture and `system_context`; `encode/`; the viewer's transport pick and decode path), merged mechanically. **Content check [M]:** for each of the 698 rows naming a backticked identifier, that identifier must occur within ±3 lines of a cited line, case-insensitively: 627 pass (89.8 %), 35 of the misses within ±25 lines, 24 elsewhere in the cited file, 12 not in it. I opened 23 of the 71 by hand. Each was the right line, and the miss came from the row describing an absence ("no `set_output_cap`"), a helper with another spelling (`cpu_used_from_env` for `VP9_CPU_USED`), or a placeholder (`startX`). No wrong anchor turned up in that sample, and the other 48 misses are unopened. The plan's independent review opened 32 more rows by a fixed stride, all right, and checked 131 env names in code against the ledger: one real miss, `SESSION_WATCHDOG`, now row `peer:E47`. Limits: misleading-log and misleading-comment rows come from word greps and are floors; dead-or-unreachable was not compiled; per-backend rows in `encode/` cover five files.

### 4.1 Counts [M]

| Kind | `peer.rs` | capture | `encode/` | viewer | Total |
|---|---|---|---|---|---|
| Env knob | 47 | 52 | 100 | | 199 |
| Stored or URL knob | | | | 47 | 47 |
| Special case | 38 | 54 | 1 | 59 | 152 |
| Per-backend branch | 25 | 18 | 46 | | 89 |
| Per-browser, per-codec branch | | | | 40 | 40 |
| Copied loop or code | 33 | 16 | | 16 | 65 |
| No-op trait method or hook | 12 | 19 | 9 | 14 | 54 |
| Misleading log (floor) | 14 | 11 | 11 | 12 | 48 |
| Misleading comment (floor) | 46 | 55 | 24 | 32 | 157 |
| String match | 16 | 13 | 55 | 27 | 111 |
| Inline blocking on a runtime worker | 20 | 13 | | | 33 |
| Duplicate list | | | 26 | | 26 |
| Dead or unreachable | 7 | | 13 | | 20 |
| File size | 10 | | | | 10 |
| **Total** | **268** | **251** | **285** | **247** | **1,051** |

| Owner after this design | Rows | Of which stay | Retire in |
|---|---|---|---|
| `CellTable` | 217 | 29 | R10 179, R9 9 |
| `CaptureStage` | 172 | 7 | R4b 145, R12 12, R11 6, R11b 1, R5 1 |
| delete outright | 163 | 0 | R15 63, R13 44, R8 33, R11 12, R10 11 |
| `Plan` | 108 | 14 | R8 84, R11 7, R6 (FR-70 M3b) 3 |
| `MediaWindowStats` | 80 | 14 | R0 66 |
| `EncodeStage` | 58 | 6 | R8 47, R11 4, R11b 1 |
| keep (a kill switch that stays, a real difference, a browser fact) | 55 | 55 | named |
| `RateController` | 53 | 1 | FR-63 B2 and B3 48, FR-62 A4 4 |
| `TransportPick` (viewer) | 53 | 4 | R13 49 |
| `ViewerSession` | 38 | 15 | R3 19, R1 2, R2 2 |
| `DecodeWorker` | 37 | 7 | R3 30 |
| `PacketSink` | 17 | 3 | R7 11, R11 3 |

**One phase a row, by rule, and a PR may move a row.** A row's phase comes from what it names: on `CaptureStage`, R11 on RTP, R5 if it names the D3D11 device or its lock, R12 for gates and cadence, R4b otherwise; the other owners follow their scope the same way. **About 155 rows stay,** the 55 `keep` rows and 100 whose own condition says keep, and `stays` with its reason is their end (AC16). Every `retire_when` states its condition.

Forty knob rows are read per pass or per frame [R]. `PlanKnobs` claims to hold every one (`encode/plan.rs:90-94`), but it omits the `rate_plan` inputs (`encode/plan.rs:183-192`). Each read on a miss costs two `format!` and two `std::env::var`, then the config map (`crates/tunnel-core/src/env.rs:254-263`). At 144 fps that is a heap allocation budget nobody chose.

### 4.2 The rows that matter

Bare paths are relative to `agents/roomlerd/src/`; `:N` continues the file just named. Ledger ids in the first column. Everything is [R].

| Ledger | Anchor | What it is | Replaced by | Retires when |
|---|---|---|---|---|
| peer:F01, C01-C33 | `peer.rs:2329-3506`, `:3816-5202`, `:6180-9929` | Three copied pumps, 6,315 lines | one `EncodeStage` loop + `PacketSink`s | R8's and R11's delete PRs, each on §7.1's delete gate |
| peer:C01, B20 | `peer.rs:2369-2659` | Dispatcher: four arms with 16 positional args, 13 `cfg`s | `CellTable` lookup | R10 |
| peer:M24 | `peer.rs:2420`, `:2461`, `:2505`, `:2553` | Transport chosen by string | typed `path` on the row | R10 |
| cap:SPC-01 | `peer.rs:2912`, `:4463`, `:8132` | Three answers to `Ok(None)`: 0 ms, floor ÷ 2, 2 ms | `CaptureEvent` | R4b (DC), R11 (RTP) |
| peer:S26, cap:SPC-41 | `peer.rs:2938`, `:3202`, `:4476`, `:7462`, `:8153` | Reopen builds before release; `unavailable()` unread | stage reopen: release, then open, one notice | R4b |
| peer:N06 | `peer.rs:7462` | Flip reopens capture for a rate the open ignores | `CaptureSource::apply` | R4b |
| — | `peer.rs:111-129`, `:10036-10052`, `:10069-10074` | Three unrelated target-fps policies | `Plan.fps`, one producer | R8, R11 |
| — | `peer.rs:2756`, `:3931`, `:6582` | Keepalive 1 s on RTP, 60 ms on DC. The 60 ms is load-bearing: it is the sparse-input drain, so the last keystroke paints (`peer.rs:6572-6581`), and it clocks the polish loop (`docs/rate-control.md:841-843`). `peer.rs:6581` still says "near-zero-byte", which §3.5's idle row contradicts | `Plan.keepalive`, set once from the path, keeping the drain and whatever FR-38 lands | R8 |
| — | `peer.rs:3007`, `:4596` | Lock overlay on RTP and VP9, not FFmpeg | encode stage, for every path | R8 |
| — | `peer.rs:6187` | `_quality_state`: FFmpeg ignores `rc:quality` | one `Plan` input | R8 |
| — | `peer.rs:3029`, `:4636`, `:8693`, `:2581` | Encoder open inline on a runtime worker; a probe in the daemon | opens on the encode stage's helper; probes only in a child | R8, R11 |
| peer:S34, S35 | `peer.rs:7045`, `:9502`, `:9556` | DC mutex held across a chunked send; stamp after the wait | `DcSink` owns the channel | R7 |
| cap:LOG-11, peer:L01 | `peer.rs:2850`, `:7928`, `:3494` | `avg_capture_ms` two meanings; "≈1s window" is 30 frames | `MediaWindowStats` | R0 reads both; R8 removes the old lines |
| cap:ENV-01 | `capture/gate.rs:47-50` | Two capture gates by env | `FrameCadence` | R12 |
| cap:SPC-31 | `capture/scrap_backend.rs:389-392`, `capture/drm_backend.rs:1176-1178` | Pointer rides capture asks; hidden after 2 s of none | stage's bounded wait keeps asking on those arms | stays as a contract line, then a pointer thread if a later FR wants one |
| cap:NOP-19 | `peer.rs:2847`, `:4400` | RTP never caps output; RTP and VP9 never set the rate | `apply` from the `Plan`, for every path | R8, R11 |
| — | `system_context/capture_pump.rs:285`, `system_context/dxgi_direct.rs:1174` | `set_target_fps` empty on DXGI; `AcquireNextFrame(0)` | cadence on the stage; a real wait with two devices | R4b, R5 |
| — | `encode/ffmpeg/encoder.rs:2843`, `:2860` | Encoder reopens when the capture device changes, 0.6-0.9 s on Iris Xe | encoder device by LUID; the capture device is free to churn | R5 |
| — | `encode/ffmpeg/gpu_input.rs:111`, `:130` | GPU form by name; proof on the wrong adapter | `CellSpec.input_forms` + `CellProof` keyed by arm | R10 |
| — | `signaling.rs:3491-3507` | `chosen_codec` before transport | `pick(path, …)` | W-1 PR 2 starts it, R10 finishes |
| — | `encode/caps.rs:1860`, `:1917`, `:1939`, `:2186`, `:2209` | `codecs` is a union | derived RTP column | R9 |
| enc:I005 | `encode/ffmpeg/encoder.rs:3148-3149` | `is_hardware` always true | `CellSpec.hw`, per backend | R10 |
| enc:I185 | `encode/caps.rs:2044` | A `vp9_vaapi` cell takes `hw` from a QSV check | same | R9 |
| enc:I177 | `encode/ffmpeg/encoder.rs:411` | Every QSV name's `low_power` comes from the `vp9_qsv` verdict | per-row verdict | R10 |
| — | `encode/caps.rs:1883-1894` | `mf-h264-hw` says hardware for the software MFT | labels generated from the row | R9 |
| enc:I172 | `encode/mod.rs:307`, `:345`, `:374`, `:547` | Knob values have nine spellings | one parser | R0 |
| enc:I253 | `encode/plan.rs:90-94` | "Every knob": it is not every knob | the producer holds them | R6 |
| — | `encode/mod.rs:1740` | RTP AV1 is MF-only, so it Noops | no RTP AV1 row | W-1 PR 2, R10 |
| enc:I010 | `encode/mod.rs:1356-1370` | `NoopEncoder`: looks alive, ships nothing | a typed open failure | R11 |
| — | `encode/mod.rs:1279`, `encode/thread.rs:58` | Two encoder front doors, three "encoder on a thread" copies. `recording/`, `app.rs:6353`, `:6474` and `encode/bench.rs:923` use them too | `EncoderBackend` | R8, R11, then R11b |
| — | `encode/mod.rs:1301`, `:1322` | `request_reference_invalidation` is a keyframe; `set_roi_hints` is nothing | deleted until a backend does either | R8 |
| — | `peer.rs:2336`, `:2667`, `:2676`, `:3033` | `encoder_preference` binds RTP only | a filter in `pick`, both paths | R10 |
| — | `encode/aimd.rs:299`, `encode/ffmpeg/encoder.rs:2583` | Ladder tops at 25 M and replacements honour it | rungs to 160 M; ceiling from the `Plan` | R12 |
| — | `encode/frame_rate.rs:94-108` | Fps verdict cache key has no chroma or input path | column on the row | R10 |
| — | `ui/src/composables/useRemoteControl.ts:3471` | Rank in one function, five readings of it | one rank over cells | R13 |
| view:M01, C16 | `useRemoteControl.ts:3481`, `:3485` | `enc.includes('ffmpeg-vp9_qsv')` | a cell field | R13 |
| — | `ui/src/composables/videoCells.ts:41-109`, `:286` | Legacy derivation; picker and rank disagree on VP9 | server-side intake; one `decodes()` | R13 |
| view:S17 | `useRemoteControl.ts:11163-11184` | Worker start results ignored | started or says why | R3 |
| — | `useRemoteControl.ts:8165`, `:8458`, `ui/src/workers/rc-vp9-444-worker.ts:465-474` | Decode error waits for a 10 s watchdog; a gap does not re-arm the gate | in-place recovery | R1 |
| — | `useRemoteControl.ts:8319` | Main thread in the path, a `postMessage` per chunk | DC in the worker | R3 |
| — | `rc-vp9-444-worker.ts`, `ui/src/workers/rc-hevc-worker.ts` | Two DC workers, 573 shared lines | one DC worker | R3 |
| — | `rc-vp9-444-worker.ts:545`, `:559` | `queueMs` sampled after paint, so decode backlog reads as link growth. The live law and FR-63's shadow both read it (`peer.rs:10749-10756`, `encode/viewer_rate.rs:560-573`, `encode/ratectl.rs:199`) | A new field read at arrival, beside it; FR-63's B2 chooses | R3 adds the field, B2 retires the old one |
| — | `useRemoteControl.ts:4768`, `ui/src/workers/rc-webcodecs-worker.ts` | Transform path gated off on current Chrome | delete | R13, when its reach reads zero |
| — | `useRemoteControl.ts:3600` | "webrtc H.264 fallback" while the agent ranks H.265 first | H.264 first on RTP | W-1 PR 2 |

### 4.3 Knobs and switches at the end

| Measure | Today [M] | After [reasoned] |
|---|---|---|
| Env-knob rows in the media path | 199 | About 40: session-open reads that stay (the ledger's keep rows, plus the Plan's inputs resolved once) |
| Knobs read per frame | 40 rows | 0 |
| Rate-control switches in the registry | 18 | ≤ 4, FR-70's own M5 target; FR-63 and FR-62 own this |
| Viewer stored and URL knobs | 47 | About 15: the kept 12 and one merged pick |
| Ways to say which encoder ran | 8 readers | 1 table, 1 message |

This plan adds two configuration keys, both temporary: the pushable list `rc_media_legacy` and the local-only list `rc_media_canary` (§7.1). Each entry has a retire condition, and when a list is empty its key goes too.

### 4.4 Size, before and after

"Today" is measured at the pinned SHA: lines before a file's first `#[cfg(test)] mod tests`. That undercounts, since production code can follow a test module: the real non-test counts are `peer.rs` 13,665, capture + `system_context` 23,473, the agent 69,150. AC15 uses this same method on both sides, so it compares like with like. The viewer rows are raw lines. "After" is [reasoned], ±30 %, from what each row removes.

| Area | Today | After | Change | Comes from |
|---|---|---|---|---|
| `peer.rs` | 13,243 | ~6,930 | −6,315 | the three pumps |
| new `media/`: stages, controller, sinks, cadence, stats | 0 | ~3,000 | +3,000 | R0, R4b, R7, R8 |
| `media_share.rs` | 1,355 | ~1,100 | −255 | fan-out becomes a sink (R7, R8) |
| `encode/`, MF excluded | 28,493 | ~26,890 | −1,600 | FR-63 and FR-62 −1,500; lists and caps −500; no-ops and Noop −100; `CellTable` +500 |
| `encode/mf/` | 2,118 | 0 | −2,118 | D3 |
| `capture/` + `system_context/` | 20,059 | ~19,960 | −100 | oneshot layers and copied notices −500; two devices +400 |
| **Agent** | **65,268** | **~57,880** | **−7,390** | |
| `useRemoteControl.ts`, video part | 4,564 | ~3,600 | −960 | rank readings −800; transform −313; media plan +150 |
| Workers (DC ×2, transform, FSR, hop, framing, config) | 3,879 | ~2,670 | −1,210 | one DC worker −760; transform worker −446 |
| `videoCells.ts` | 452 | ~450 | 0 | |
| **Viewer** | **8,895** | **~6,720** | **−2,170** | |
| **Total** | **74,163** | **~64,600** | **−9,560, −13 %** | |

Without D3 (MF stays), −7,440, −10 %. Without FR-63's and FR-62's share, −8,060. Without both, −5,940, −8 %. So it is a net reduction on any of those readings, though `peer.rs` stays large: about 6,900 lines remain, of which `AgentPeer::new` is 1,314 and `attach_control_handler` 598. Splitting those is out of scope, and this plan says so rather than claiming it.

**The new-code line is the weak one.** The pumps' union is 1,850 unique code lines, about 3,200 at the FFmpeg pump's 42 % comment density, so +3,000 for `media/` assumes most of that logic leaves for somewhere else, and every size PR in §7.6 added far more than it removed, tests included. So −13 % is the central reading. If `media/` doubles the total is −6,560, −9 %, and AC15 keeps about 620 lines of margin. A net reduction is likely; −13 % is not promised. `recording/` is about 15,200 lines with tests, outside this table, and changes little (R11b).

**What the count hides.** The FFmpeg pump's 1,576 comment-only lines hold incident knowledge: 7 `⚠️` lines and 276 FR or rc references. A delete PR must carry each into the stage, into a test or into `docs/remote-control.md`, or name it obsolete in the PR (R8's acceptance). New stage tests will grow non-counted test lines: FR-118 P2-1 ran 781 lines added against 78 removed, and tests make up part of that.

## 5. The whole cell matrix

The cross product of capture × encoder × codec × chroma × transport × OS and session × browser is not a matrix anyone could fill, and most of it does not exist. So this section gives the cells that do exist, joined table by table. What it counts is the point: **49 live encoder cells, 11 denied ones and 8 GPU input forms exist. 26 of the 49 and 4 of the 8 have ever been proven in a session** (§5.1 lists them, §6.5 makes that a query instead of a hand read).

**Status words, exact.**

| Word | Meaning |
|---|---|
| **S** session-proven | A viewer decoded this encoder's bytes in a live session, on a named build and host class. `encoder-smoke`, `--bench`, `stage_bench`, recordings and sweeps do not count. An `S` earned on a pump that has since been deleted does not carry over: §7.1's delete gate re-proves it on the new path or downgrades it on a signed list |
| **P** probe-only | A probe child opened it on a real host, no session recorded. On FFmpeg's base and `444` forms that means `avcodec_open2` at 480×270, no frame encoded |
| **D** denied | The built-in list or the cascade refuses it |
| **N** not-built | No code path can open it in a release build |
| **U** unknown | Nothing recorded: no host has opened it, or the read was never taken |

Hello counts are this window's live agents (Windows 16, Linux 12, macOS 2) [M]; a hello is a probe's answer, so it never upgrades a status. Sessions are the 7-day counts in §2.1 [M]. Tier evidence is §5.6. **10-bit is `N` in every row** (no converter, pixel format or option asks for it; `encode/ffmpeg/hwframes.rs:100` is a comment), and §5.8 keeps it out (D10). Decision words: **keep**, **build** (add the missing proof or form), **retire**.

### 5.1 Encoder cells

**Windows x86_64** (16 FFmpeg encoders in the tree, `.github/workflows/vendor-ffmpeg-windows.yml:116`).

| Encoder | 4:2:0 | 4:4:4 | GPU form | Transport | Hello | Sessions | Evidence and trap | Decision | Proof needed |
|---|---|---|---|---|---|---|---|---|---|
| `h264_nvenc` | P, 3 sessions with chroma unread [M FR-132 §8] | S [M FR-77, FR-130 §8] | P [M FR-118 §9.6] | DC | 4 | 8 | No split mode: p90 9.24 at 120 [M FR-119 §4.12]; driver floor 570 | keep | A 4:2:0 session with chroma read; a GPU-form session |
| `hevc_nvenc` | S [M FR-118 §9.5, FR-119 §8] | S [M FR-77, FR-119 §8] | 4:2:0 P; 4:4:4 N: `gpu_cell` refuses it | DC; RTP opens, paint unknown | 4 | 92 (+) | 21.7 ms on the host where `av1_nvenc` takes 9.9; P5 clock above 60, so pin; split above 60 | keep, **build** the 4:4:4 GPU form (§5.8) | GPU-form session at 4:2:0; a measured 4:4:4 GPU form, because the default Sharper dial lands here |
| `av1_nvenc` | S [M FR-118 §9.7, FR-119 §8] | N: not on the attempt list | S [M FR-118 §9.7] | DC only | 4 | 79 | 141.4 fps trial at 144, unread at the viewer | keep | 144 read at the viewer |
| `h264_qsv` | S [M FR-130 §8] | N | S [M FR-132 §8] | DC | 12 | 8 | Rate moves rebuild, 340 ms to 2.2 s on the family | keep | A rate read |
| `hevc_qsv` | S [M FR-118 §9.5, FR-98 §9] | D `encode/cells.rs:47`, never run | U: 36 `switch_off`, 0 on GPU | DC; RTP opens, paint unknown | 11 | 108 (+2 RTP) | The fleet's top QSV cell. MFX Reset fails on Iris Xe; 29.4 fps peak at 2880×1800 | keep, **build** the 4:4:4 test | A GPU-form pair, on the office-desktop class if D16 says yes; FR-77's owed 4:4:4 test in the `444` child |
| `av1_qsv` | S [M FR-118 §9.3, §9.10] | N | S [M same] | DC only | 3 | 57 | `send_frame` ~16 ms at 2880×1800 caps near 62 fps. Nothing above 60 possible there | keep | None for 60 |
| `vp9_qsv` | S [M FR-130 §8] | D 0xc0000005 on the VUYX open [M FR-77] | N | DC via `data-channel-vp9-444` | 10 | 1 | 23.7 ms at 1080p, where `hevc_qsv` takes 7.3; a second encoder opened in the daemon as a probe (`peer.rs:2575-2584`) | keep 4:2:0; **retire** the 4:4:4 attempt | Whether any host needs it next to AV1 or HEVC QSV |
| `h264_amf` | P [M FR-77; S7] | N | N | DC | 3 | 0 | Writes matrix 2 [M FR-130 P1]; rebuild class | keep | A steered session (`encoder_cells_deny`); colour read |
| `hevc_amf` | P [M FR-77] | N | N | DC | 3 | 0 | Rebuild 41-55 ms, IDR 20 of 20 [M FR-62]; same driver family as #3267 | keep | As above |
| `av1_amf` | U | N | N | DC | 0 | 0 | One failed open | keep | An RDNA3+ host |
| `h264_d3d12va` | S [M FR-78] | N | N | DC | 12 | 0 | 18 ms at 2016×1260; rebuild class | keep | A rate read |
| `hevc_d3d12va` | S [M FR-78] | N | N | DC | 11 | 0 | 16.7-19.1 ms on Meteor Lake; CORPLAP-3's only HEVC | keep | A rate read above 55 fps |
| `av1_d3d12va` | P: 3 hellos [M fleet]; refused on the dev box and CORPLAP-3 [M FR-78] | N | N | DC | 3 | 0 | Newer than the docs' record | keep | A steered session |
| `h264_vulkan` | S [M FR-78] | N | N | DC | 4 | 0 | Device walk ~430 ms per process | keep | Whether any host opens Vulkan and not D3D12 |
| `hevc_vulkan` | D since 0.4.195 (`encode/cells.rs:72-73`) | D | N | none | 1 (older build) | 0 | AMD driver 32.0.21043 faults in the base child and cost a host every hardware cell [M #3267] | **retire** on Windows | None |
| `av1_vulkan` | D `encode/cells.rs:64`: opens and encodes, frames do not decode [M FR-78] | N | N | none | 0 | 0 | The canonical "probe proves an open" | keep denied | Smoke dump plus a session, per driver |
| libvpx VP9 | P on Windows | S [M FR-16, 0.4.134] | N | DC only, own pump | 16 | 129 across OSes | 30 fps on Windows unless `ROOMLERD_SW_FPS_60=1`; `dc:vp9:444` reads `fallback` in the bench | keep: the software floor on DC | A named 4:2:0 session; a live session at 60 |
| OpenH264 | S [M FR-98 P5, FR-130 §8] | N | N | RTP, recording; never DC | 16 | 20 | **Live profile is the crate default: `Quality`, `CameraVideoRealTime`, skip-frame on, AQ on** [R] | keep: the universal floor, **build** the screen profile | L4 on real hardware, not only the Basic Render guest |
| MF H.264 hardware | U: no winner in 7 days [M #3272's plan] | N | N | RTP only | label always, cell honest | 0 | Label lies; fps constant 30; async MFTs skipped | **retire** if the reach read stays zero (D3) | The reach read |
| MF H.264 software | S with a defect: worst colour 20 [M FR-130 §8] | N | N | RTP only | 16 | 16 | ~850 ms L4 on Basic Render [M FR-16, FR-98]; probe eats the opening IDR; GOP 60 | **retire** from Auto, then entirely (D3) | L4 on `sw` with a GPU behind it, against OpenH264 |
| MF HEVC | U, last read 0.1.34 | N | N | RTP only, no data channel | 0 | 0 | FFmpeg outranks it | **retire** | None |
| MF AV1 | U | N | N | RTP's only AV1 opener | 0 | 0 | Its absence is #3245's Noop | **retire**, with RTP AV1 | None |
| Noop | not a cell | | | RTP, fail-closed | never | 7 | Connected and black (#3245); 14 WARN lines | **retire**: open failure is a typed answer | Viewer told why |
| VP8, x264, x265, SVT-AV1, libaom, VAAPI + VT names | N | N | N | VP8 is an RTP placeholder that carries no frame (`peer.rs:13388-13397`) | never | 0 | CI fails if x264 or x265 appears | keep the placeholder; build none | None |

**Linux x86_64 and arm64** (17 and 10 FFmpeg encoders; arm64 has no QSV or AMF).

| Encoder | 4:2:0 | 4:4:4 | Transport | Hello | Sessions | Evidence and trap | Decision | Proof needed |
|---|---|---|---|---|---|---|---|---|
| `h264_nvenc` | P | S on arm64 [M FR-122 §8] | DC | 2 | see Windows row | SDK 12.1 pin = driver floor 530.41 | keep | A 4:2:0 session; x86_64 bare metal |
| `hevc_nvenc` | S [M FR-45] | P | DC; RTP opens, paint unknown | 2 | | WSL's libcuda stub segfaults with no driver, contained by the child | keep | 4:4:4 from a hardware-RExt viewer |
| `av1_nvenc` | S [M FR-122, linux-capture §6] | N | DC only | 2 | | 11.4 ms on WSL mutter | keep | Bare metal |
| `*_qsv` ×4 | U: no Intel Linux host [R docs] | HEVC, VP9 D; H.264, AV1 N | DC | 0 | 0 | The first such host runs an unread path | keep | Any Intel Linux host |
| `*_amf` ×3 | U | N | DC | 0 | 0 | Runtime only with AMD's proprietary driver | keep until a class says otherwise | A proprietary-driver host |
| `h264_vaapi` | P; 6 sessions by heartbeat, paint unread [M fleet] | N: refused | DC, recording | 4 | 6 | Colour not read | keep | Session read with colour |
| `hevc_vaapi` | S [M FR-78, FR-118 §9.5] | D `encode/cells.rs:48` | DC; RTP opens, paint unknown | 4 | 4 (+1 RTP) | Unfed flush SEGV fixed by `frame_count > 0`; every read is one 1600×900 virtual desktop | keep | A real panel above 41 fps; Intel iHD |
| `av1_vaapi`, `vp9_vaapi` | U | D on VP9; else N | DC | 0 | 0 | `vp9_vaapi`'s `hw` borrows the QSV flag; invisible to the rank | keep; fix in R9, R13 | Any host |
| `h264_vulkan`, `hevc_vulkan` | S on RADV under a drop-in [M FR-78] | HEVC D `encode/cells.rs:54` | DC | 2 | 0 | Needs `RADV_PERFTEST`, unset on purpose; software ICDs waste 2.5 s of probe | keep | NVIDIA bare metal, arm64 |
| `av1_vulkan` | D | N | none | 0 | 0 | RADV on VCN 4/5 would have it as its only AV1 | keep denied | VCN 4/5 per driver |
| libvpx VP9 | S [M FR-112 §2] | S [M FR-112, FR-130 §8, FR-122 §8] | DC only | 10 | see Windows row | The clock: 27 fps without `uclamp_min`, 56 with [M FR-112]; lever 2 is DC's only colour fix | keep | A host class between Asahi and mars |
| OpenH264 | S [M FR-112, FR-107, FR-130] | N | RTP, recording | 10 | | Assembly on x86 only | keep | None |
| Noop | not a cell | | RTP: `rtp:av1` always, `rtp:h265` on some hosts [M FR-16 L1] | never | | | **retire** | Viewer told why |

**macOS arm64** (no FFmpeg but VideoToolbox; probe ~120 ms, no cache; on a supervised Mac the worker encodes and the root half advertises, Dv17).

| Encoder | 4:2:0 | 4:4:4 | GPU form | Transport | Hello | Sessions | Evidence and trap | Decision | Proof needed |
|---|---|---|---|---|---|---|---|---|---|
| `h264_videotoolbox` | S [M FR-130 §8] | N | P [M FR-118 §9.9] | DC | 2 | 3 | Every GPU buffer carries the BT.601 matrix [M FR-118 §5.8] | keep | GPU-form session; bench rows |
| `hevc_videotoolbox` | S [M FR-119 AC4, FR-118 §9.9] | N | S [M FR-118 §9.9] | DC; RTP opens, paint unknown | 2 | 68 | **`AV_CODEC_FLAG_LOW_DELAY` never set, so `EnableLowLatencyRateControl` stays off** [reasoned from FFmpeg source]; needs launchd `ProcessType=Interactive`; encode is after `send_frame` returns, so 0.12 ms is not its cost | keep, **build** the flag and N8 | 120 proven at 1080p; 3024×1964 stops at 88 fps |
| `av1_videotoolbox` | N: not in the registry on current SDKs | N | N | none | 0 | 0 | First SDK to carry it lights up with no code | keep the name | Vendor job says PRESENT |
| libvpx VP9 | P | P | N | DC only | 2 | see above | Bench 3.4 ms at 1080p, 9 at 3024×1964 [M FR-112] | keep | A live session |
| OpenH264 | S [M FR-130 §8] | N | N | RTP | 2 | | Doubled at 30 fps cadence | keep | None |
| LoginWindow | N: out of scope by FR-97 | | | | | | | keep out | — |

### 5.2 GPU input forms

| Capture form | QSV | NVENC | AMF | VAAPI | D3D12, Vulkan | VideoToolbox | MF, OpenH264, libvpx |
|---|---|---|---|---|---|---|---|
| D3D11 from DXGI | S: `av1_qsv`, `h264_qsv`. U: `hevc_qsv` | refused on a hybrid, `adapter_mismatch` [M FR-118 §9.8]. Panel on NVIDIA: U, the code allows it (`gpu_input.rs:150-154`) | N | n/a | N | n/a | N |
| D3D11 from WGC | U: every QSV host captures through DXGI | S: `av1_nvenc`. P: `hevc_nvenc`, `h264_nvenc` | N, deferred [FR-118 §9.4] | n/a | N | n/a | N |
| IOSurface | n/a | n/a | n/a | n/a | n/a | S: `hevc_videotoolbox`. P: `h264_videotoolbox` | N |
| dma-buf | N | N | N | N, deferred: 1.2 of 4.1 ms [M FR-118 §9.5] | N | n/a | N |

**Decision:** keep all; R5 changes the hand-off, not the set. Build `hevc_qsv`'s proof (FR-132 owes it). NVENC 4:4:4 GPU is the one form worth adding. No dma-buf (§6.3).

### 5.3 Capture arm × OS × session

**Windows.**

| Arm | Form | Attended (user worker) | SYSTEM (SystemContext worker) | Locked | Nobody signed in | Decision | Proof needed |
|---|---|---|---|---|---|---|---|
| WGC | CPU, or GPU with `zero_copy` | S both forms [M FR-118 §9.7]; 24H2 caps 58 fps until `MinUpdateInterval` [M FR-119 §8] | D: `0x80070424`, cascade routes to DXGI | D: overlay, input suppressed | D: no worker | keep; **build** a real `Lost` (it has no `Err`, §2.4) | Lost-session test on a mode change |
| DXGI direct, CPU | CPU, readback on its thread | n/a | S [M FR-118 §9.3, §9.10] | S through DXGI → GDI → back [M FR-118 §9 soak] | U by arm | keep | Winlogon pre-logon arm read |
| DXGI direct, GPU | D3D11 | n/a | S on QSV | S: 145 heartbeats all `gpu` across a lock [M FR-118 §9] | U | keep; **R5** | Two-device form on Intel and on an NVIDIA-driven panel |
| DXGI scrap | CPU | U | U today; hybrids cannot use it | U | U | keep as the last DXGI rung | A read, or retire if it never runs |
| GDI | CPU | n/a | S, ~85 ms a frame, ~12 fps [R doc]; 15 of 16 bad reopens landed here [M #3272] | S: the lock screen's arm | U | keep: it is how SYSTEM sees a lock | Viewer told it is on GDI |
| synthetic | CPU | N in releases | N | N | N | keep for CI | None |

Windows, RDP: the supervisor tracks only `WTSGetActiveConsoleSessionId` (`win_service/supervisor.rs:177-187`), so an RDP session gets no worker from it. Field behaviour U. Nobody signed in, swap off: no worker at all (`win_service/supervisor.rs:1749-1755`).

**Linux.**

| Arm | Form | X11 session | GNOME Wayland | KDE Wayland | Root | Headless, container, WSL, k8s node | Decision | Proof needed |
|---|---|---|---|---|---|---|---|---|
| X11 scrap (XShm + XDamage) | CPU | S [M FR-107 §8, FR-29] | D: Xwayland guard | D | n/a by default | S on `ROOMLERD_VIRTUAL_DESKTOP=1` [M FR-130, FR-122]. k8s node with no virtual desktop: `no_display` by design | keep | k8s session read |
| DRM, CPU | CPU row bands | S on the arm, path unstated [M FR-113] | P `capture-smoke` only [M FR-107 §9] | U | the root arm; needs linear scanout | U: no CRTC, no arm | keep | State the path in N3 |
| DRM, EGL | CPU after EGL + GLES | U which path FR-113 ran | S [M FR-107 AC1] | S [M FR-95 §8] | refuses `llvmpipe` | N without a GPU | keep | same |
| portal | CPU over a pipe | n/a | P [M linux-capture §6] | S [M FR-93] | off by default | wlroots on WSL2: U | keep | None new |
| mutter | CPU over a pipe | n/a | S [M FR-93] | n/a | off by default | S on WSL2 `mutter --headless` [M linux-capture §6] | keep | None new |

Locked: DRM sees it. Portal and mutter refuse while locked; mutter resumes 2.8 s after unlock [M]. Nobody signed in: DRM with `drm_capture = true`, a greeter session U. WSLg `DISPLAY` is Xwayland, refused [reasoned]. Container with `/dev/dri` passed through: U.

**macOS.** Quartz `CGDisplayStream`, CPU or IOSurface: GUI session S [M FR-118 §9.9, FR-119 AC4]. A missing Screen Recording grant opens anyway and gives wallpaper-only frames. Locked: capture continues by doc, status U for a named encoder. Logged out: `no_display`, out of scope by FR-97. **Decision:** keep; replace the 2 ms `try_lock` poll with an event wake (R12).

### 5.4 Fallback and selection facts this design binds to

Cascade in `open_with` (`capture/mod.rs:2893`): synthetic, SystemContext, WGC, auto mutter then portal, DRM, `portal_capture` key, Xwayland refusal, scrap, Noop. Windows worker choice: `decide_spawn` (`win_service/supervisor.rs:768`). `planned_arm` and `arm_facts` only predict and are kept in step by hand (`capture/mod.rs:1345-1346`). The prediction cannot go: `pick` runs at session create (`signaling.rs:3491-3507`), before any capture opens (`peer.rs:6482`). So R10 puts both behind one function that returns a predicted `CaptureFacts`, and an open source's `facts()` reports any mismatch.

### 5.5 Transport × codec × browser decode

Fleet viewers from §2.1. "Recorded" means a session on that browser in a spec. **There is no recorded decode read on a real phone, though 74 fleet sessions came from one**, and no release Firefox has been recorded at all. N16's summary (R0) turns each of these from a hand read into a query.

| Transport, codec, chroma | Chrome, Edge desktop (633) | Firefox (none in the window) | Safari macOS (4) | Chrome Android (57) | Safari iOS (17) | Decision | Proof needed |
|---|---|---|---|---|---|---|---|
| DC H.264 4:2:0 | S [M FR-130 §8] | U | U | U | U | keep | Phone and Safari reads |
| DC H.264 4:4:4 | S, software decode only [M FR-77, FR-122] | U | U (table says N) | U | U | keep for a viewer with no RExt | Owed scroll read |
| DC HEVC 4:2:0 | S [M FR-78, FR-119 AC4]. MC says yes and WebCodecs refuses `hev1` on some Edge: `viewerHevcDecodable` | U | U | U | U | keep | Same |
| DC HEVC 4:4:4 | S [M FR-77, FR-119 §8]; no Chromium software HEVC | U | U | U | U | keep | Same |
| DC AV1 4:2:0 | S, hardware and dav1d; 21-55 fps in software [M FR-119 §8] | U | U | U | U | keep | Same |
| DC VP9 4:2:0 | S [M FR-130 §8] | S, one Playwright run, paint unread [M FR-101] | U | U | U | keep | Release Firefox |
| DC VP9 4:4:4 | S; software decode; default on Sharper + libvpx | N: profile 0 only (R13's RED, R-A) | U (table says N) | U | U | keep | Release Firefox |
| DC 10-bit, AV1 4:4:4 | N | N | N | N | N | out (D10) | — |
| RTP H.264 4:2:0 `<video>` | S [M FR-98 P5, FR-130 §8]; whether Chrome accepts High on the `42e01f` track is U | U with OpenH264; without it `no_common_codec` | S, one run [M FR-101] | U | U | keep: the only RTP row we commit to | A phone read; FFmpeg H.264 on the track |
| RTP HEVC 4:2:0 `<video>` | U: paint never read on a current build; fleet ran it | U | U | U | U | **retire** unless a row is proven (R11) | One painted session, or none |
| RTP AV1 | D in effect: Noop (#3245) | U | U | U | U | **retire** | None |
| RTP VP9, VP8 | N; VP8 is a placeholder | placeholder answers a Firefox with no H.264 [M FR-101] | N | N | N | keep the placeholder | None |
| RTP 4:4:4 | N | N | N | N | N | keep out | — |

Above 60 fps is DC only: the receive-side RTP transform hits a 64 Hz metronome (7.8 ms median) [prior art §H2] and is gated off anyway (§2.7). `rc:media-plan` (§6.7) tells the viewer which row it got.

Two more session types cross these tables. A second viewer on one pipeline (`media_share`) is 5 sessions, 1.8 h in the window [M]; R7 and R8 read it. A recording opens encoders of its own, and R11b reads it on each OS.

### 5.6 Frame-rate tiers: encode stage against the throughput limit

Encode stage is `avg_encode_ms` or `stage_bench`, compared with 30.0, 15.0, 7.5, 6.25 ms. Rate-dependent on NVENC, mostly submission on VideoToolbox, and it excludes capture and readback. `max_tier` in the cell table (§6.5) comes from this table, keyed by chroma and input form.

| Cell | Input, arm | Geometry | Highest rate in the field | Encode stage ms | Fits |
|---|---|---|---|---|---|
| `hevc_videotoolbox` 4:2:0 | CPU, quartz | 1662×1078 | **120 viewer-read**, 119.8-120.1 [M FR-119 AC4] | 3.2-5.8 | all |
| `hevc_videotoolbox` 4:2:0 | GPU, quartz | 3024×1964 | 88 median at 120 asked; capture is the wait [M FR-118 §9.9] | 0.12, hardware unread | unknown until N8 |
| `av1_nvenc` 4:2:0 | CPU, WGC, split + pin | 2560×1600 | **144 trial 141.4**, viewer unread [M FR-119 §8] | p90 4.73 | all |
| `av1_nvenc` 4:2:0 | GPU, WGC | 2560×1600 | 58 median at 60 asked, WGC's 16 ms interval [M FR-118 §9.7] | 5.14-5.23 | all |
| `hevc_nvenc` 4:4:4 | CPU, WGC, split + pin | 2560×1600 | **120 trial 112-117**; 144 **Failed** 101.5-130.6 [M FR-119 §8] | p90 6.91-8.31 | 60; 120 marginal |
| `hevc_nvenc` 4:2:0 | CPU | 2560×1600 | 120 granted, taken back on `pipe` in 7 s | bench p90 6.08 | 144 by bench only |
| `hevc_nvenc` 4:2:0 | CPU | 1920×1200 on CORPLAP-2's GPU | 31.8 | 21.7 | 30 |
| `h264_nvenc` 4:2:0 | CPU | 2560×1600 | not recorded | p90 9.24 at 120 | 60 |
| `av1_qsv` 4:2:0 | GPU, DXGI | 2880×1800 | **60.0**, 594 of 596 windows ≥ 50 [M FR-118 §9.10] | 16.34 | 30; 60 at the period |
| `av1_qsv` 4:2:0 | CPU, DXGI | 2880×1800 | 38 median | 17.23-17.74, readback 7.91 in series | 30 today; ~58 fps after R4b [reasoned] |
| `av1_qsv` 4:2:0 | GPU, DXGI | 1920×1200 | 60.04 [M FR-118 §9.3] | 11.87 | 60 |
| `hevc_qsv` 4:2:0 | CPU, DXGI | 1920×1080 | 60.1 peak | 7.3, p90 11.3 | 60 |
| `hevc_qsv` 4:2:0 | CPU, DXGI | 2880×1800 | 29.4 peak | 24.4 | 30 |
| `vp9_qsv` 4:2:0 | CPU, DXGI | 1920×1080 | ≤ 42 by arithmetic | 23.7 | 30 |
| `hevc_d3d12va` 4:2:0 | CPU | 1920×1200 Meteor Lake | paced 50-55 | 16.7-19.1 | 30 |
| `hevc_vaapi` 4:2:0 | CPU, virtual desktop | 1600×900 | 41.1 max | 4.1 | all, unread above 41 |
| libvpx VP9 4:4:4 | CPU, DRM EGL + clock | 2048×1080 Asahi | **56.2**, capture-bound [M FR-112] | 7.2-8.1 | 60 |
| OpenH264 | CPU, DRM EGL + clock | 2048×1080 Asahi | **56.2**, capture-bound | 5.2 | 120 by stage, unread |
| MF H.264 SW | CPU | 1280×720 bench | L4 ~850 ms, the MFT holds frames | 2.26-2.59 | the stage hides the hold |

**So, per tier.** 30: every session-proven cell with a recorded rate. 60: `av1_qsv`, `hevc_qsv` to 1080p, `av1_nvenc`, `hevc_nvenc`, `hevc_videotoolbox`; libvpx and OpenH264 at 56. 120: `hevc_videotoolbox` viewer-read; `hevc_nvenc` 4:4:4 trial only. 144: `av1_nvenc` trial only. **Nothing above 60 has been run on QSV, AMF, VAAPI, D3D12, Vulkan or any software path.** Above 60 the population is NVENC on a high-refresh panel and the MacBook; `refresh` refuses otherwise.

### 5.7 Where probe, pick, open and advertisement diverge

The anchors live in `rc-media-debt.tsv` under `CellTable`. Each is a reason for one table.

| # | Divergence | What one table does |
|---|---|---|
| Dv1 | `chosen_codec` bound before the transport: #3245, #3256 | Pick reads the path first; only the RTP column binds |
| Dv2 | `codecs` is a union | Generated from the RTP column |
| Dv3 | `rtp_track_codec`, `rtp_track_unanswerable`, `transportForSession` patch the bind: #2231, #2251, #3167 | Bind derives from the row |
| Dv4 | Legacy labels lie: `mf-h264-hw` | Labels render from the row |
| Dv5 | The rank reads strings and cells in one function | Cells only |
| Dv6 | VP9 probe is first-opener-only and borrows a flag | VP9 walks the same loop |
| Dv7 | Cells with no transport are offered in the picker: #3167 | Picker lists rows with a path |
| Dv8 | Picker and rank disagree on one browser | One `decodes(codec, chroma, profile)` |
| Dv9 | `legacyCells` re-implements the probe in TS | Move to server intake, or sunset on a census |
| Dv10 | What a probe proves differs by phase | `proof: opened, encoded, decoded` with build and date |
| Dv11 | Gates at unequal entry points | One predicate every open calls |
| Dv12 | GPU proof off the wire, keyed wrong | Proof per `(arm, encoder, chroma)` |
| Dv13 | Fps verdict cache has no chroma or input path | Tier column keyed by them |
| Dv14 | `encoder_preference` binds RTP only | A filter at lookup on both paths |
| Dv15 | "H.264" is four cascades | `(path, codec)` → ordered backends |
| Dv16 | Docs and rank say RTP is H.264; code binds best-of | H.264 first in the RTP column |
| Dv17 | A supervised Mac advertises from the process that does not encode | The worker's probe is the row; root relays it |
| Dv18 | One child, one fate (#3267: #3271 on master for this) | Per-row last open and last fault, visible to the server |
| Dv19 | Colour is a per-cell fact with no cell | `describes` column |
| Dv20 | Rate-move behaviour resolved far from the cell | `rate_move` column |

### 5.8 Candidates to add or retire

| Candidate | Decision | Why, and what it costs |
|---|---|---|
| 10-bit HEVC, AV1 | **Out, own FR with HDR** (D10) | Capture is 8-bit BGRA and FP16 is tone-clipped; every converter is 8-bit BT.601 limited with a compile-time assertion. New GPU conversion, description set, workers. A 10-bit SDR cell buys banding only |
| AV1 4:4:4 | Retire from consideration | No hardware encoder; software means libaom or SVT-AV1, neither built |
| HEVC 4:4:4 on QSV | **Build the field test** | **AC22** carries it: FR-77's P3 named it on 2026-09-08 and moved here when FR-77 closed on 2026-11-28. The `444` child contains the fault. Run on an Iris Xe class host; leaves the list only on a pass |
| HEVC 4:4:4 on AMF; H.264 4:4:4 outside NVENC; VP9 profile 1 hardware | Retire | No surface on AMF; x264 is GPL; `vp9_qsv` costs 23.7 ms and decode is software anyway |
| NVENC 4:4:4 GPU form | **Build and measure, after R5** | Sharper is the default, so a hardware pair lands on HEVC 4:4:4 and misses FR-118's saving; 10-23 % of its stage is conversion [M FR-118 §9.5] |
| VVC, HEVC SCC | Retire from consideration | No encoder in the vendored FFmpeg |
| AV1 screen-content tools | **Measure only** | Read `seq_choose_screen_content_tools` from `encoder-smoke --dump` per AV1 backend: one hour, spike S10 |
| SVT-AV1 or libaom as software | Not now | libvpx and OpenH264 are the floor; revisit with a measured gain per CPU |
| MF HEVC, MF AV1, RTP AV1 | **Retire** | Removes `open_for_codec_av1`, `heavy_codec` and #3245's class |
| MF H.264 | **Retire after the reach read** (D3) | OpenH264 is proven, L4 37 ms against ~850 |
| `hevc_vulkan` on Windows | **Retire** | Denied since 0.4.195; sits below four vendor cells; cost a host every hardware cell |
| `pick_best_codec` rungs `vp9`, `vp8`; `RcPreferredCodec` `vp9`, `vp8` | **Retire** | They can never fire (`encode/caps.rs:2949`) |
| GPU input on AMF, VAAPI, D3D12, Vulkan | Stay deferred | FR-118 §9.4 and §8 hold; dma-buf is 1.2 of 4.1 ms on VAAPI |
| `av1_amf`, `av1_d3d12va`, `av1_vaapi`, `vp9_vaapi`, Linux QSV, Linux AMF, `av1_videotoolbox` | Keep compiled | One failed open each, under 1 MB (ADR 0001). Say `unknown`, never "supported" |

## 6. The architecture

Five rules. Each removes a class of bug seen above, and every interface below exists to hold one of them.

1. **A stage never awaits, and the runtime never blocks.** Capture and encode run on their own OS threads. Opens and teardown leave the runtime too.
2. **Capture owns pacing.** There is one cadence, on the capture stage. Nothing downstream sleeps to pace.
3. **One producer for each decision.** The controller publishes a `Plan`; stages read it at frame boundaries. A stage reports what happened and never decides rate, geometry or fps.
4. **What is advertised is what opens.** Probe, hello, pick, bind, open, bench and recording read one table.
5. **Every fallback names itself.** A step down reaches the viewer and the stats with a reason, or it is a bug.

### 6.1 One session media graph

```mermaid
flowchart LR
  subgraph RT["Async runtime: control plane and transport plane"]
    SC["SessionController: one rate law, publishes Plan"]
    SIG["signalling, rc:* control, ICE, DTLS, SCTP"]
    DS["DcSink task: 16 KiB chunks"]
    RS["RtpSink task: write_sample"]
    FS["FanOutSink: shared pipeline, followers"]
  end
  subgraph CAP["Capture stage: own OS thread"]
    SRC["CaptureSource: DXGI, WGC, scrap, X11, DRM, portal, mutter, GDI"]
    FC["FrameCadence: first present at or after each tick"]
  end
  SLOT[("LatestSlot: one frame, latest wins")]
  subgraph ENC["Encode stage: own OS thread, today's media thread"]
    CONV["scale and convert"]
    EB["EncoderBackend: FFmpeg, libvpx, OpenH264"]
  end
  HELP["Replacement builder: transient thread, make-before-break"]
  SRC --> FC --> SLOT --> CONV --> EB
  EB -- "access unit" --> DS
  EB -- "access unit" --> RS
  EB -- "access unit" --> FS
  HELP -. "adopt at a frame boundary" .-> EB
  SC -. "Plan, read wait-free at frame boundaries" .-> FC
  SC -. "Plan" .-> CONV
  SRC -- "StageEvent" --> SC
  EB -- "StageEvent, MediaWindowStats" --> SC
  DS -- "SinkState" --> SC
  SIG --> SC
```

`SinkState` also reaches the encode stage directly, as an atomic plus a thread unpark: the stage must not wait for the runtime to learn the wire has room. No lock is shared between the sink's task and a stage across an await.

| Thread or task | Owns | May block on | Must never | Today |
|---|---|---|---|---|
| Capture stage, 1 per pipeline | `CaptureSource`, `FrameCadence`, slot writer, reopen | an acquire with a timeout, an event, a bounded xcb wait | touch the encoder or a sink | Exists per arm as a private worker, reached by a oneshot round trip per frame |
| Encode stage, 1 per pipeline | scaler, converter, `EncoderBackend`, slot reader, keepalive, lock overlay | the slot, the encoder, a bounded park on a full sink | decide rate or geometry; await | `media_thread`, encoder only; the loop is on the runtime |
| Replacement builder, transient | one driver open | the driver | touch the frame path | FFmpeg only (FR-70 M2) |
| Runtime | `SessionController`, signalling, ICE, DTLS, SCTP, DC and RTP writes | async I/O | run an encoder open, a capture open, a driver call or a stage's teardown | Runs all three pumps, with inline opens on two (§2.2) |

**One pipeline, 1..N sinks.** `media_share.rs` today makes the first session's pump the owner and later same-profile sessions followers. That stays, as a pipeline with several sinks. Per-viewer inputs still merge as floors in the controller, a congested follower still gates production, and joiner gating and spill keep their behaviour. No frame is dropped per viewer after encode, for the reason the module gives (`media_share.rs:1-48`). R7 and R8 carry this, each with a two-viewer read. FR-132's P1d reads absent on a follower, so N16 names followers rather than leaving an absence.

**Teardown leaves the runtime.** The controller signals stop and awaits a oneshot with a timeout. If a stage does not answer (a driver hung inside `avcodec_close`), it emits `stage_stuck`, the session ends with a reason, and the thread is leaked and counted. The process stays up, because a stuck driver thread cannot be killed, and that has a bound. A leaked capture stage keeps the DXGI seat, so later sessions would meet `E_INVALIDARG` and fall to GDI (§2.4). So with three leaked stages [reasoned] and no live session, the daemon takes the existing watchdog exit: `app.rs:4493-4494` registers `encoder` and `capture` pumps that nothing gates (`watchdog.rs:314`). It does so only where a supervisor will relaunch it. An orphan never exits, by `docs/remote-config.md` §7b's rule, and stays up, counted, until someone restarts it. A per-session media process would isolate all this, and it is not in this plan (§6.14).

**FR-70's words, refined.** FR-70 says one media thread per session owning capturer, scaler and encoder. That loses pipelining: on a pull arm throughput stays 1 / (capture + encode). Two threads with a latest-wins slot give 1 / max(stage). Its invariant stands unchanged: *the media thread never makes a rate or geometry decision; it reads a plan.*

### 6.2 Capture and pacing

```rust
/// What one capture arm promises. Blocking, bounded, and on the stage's thread.
pub trait CaptureSource: Send {
    /// Blocks until a frame or `until`, whichever is first. Never spins: a
    /// return before `until` carries a frame or a reason.
    fn wait_frame(&mut self, until: Instant) -> CaptureEvent;
    /// Applies fps and output cap in place, or says it cannot.
    fn apply(&mut self, c: &CaptureConfig) -> Applied;
    fn facts(&self) -> &CaptureFacts;
}

pub enum CaptureEvent {
    Frame(Frame),
    Idle(IdleWhy),       // nothing changed on screen, and the arm can tell
    Waiting(WaitReason), // not due, seat held, a lock edge in progress
    Lost(LostWhy),       // device, session or mode gone: the stage reopens
    Stopped(StopReason), // no_display, permission, wayland_not_enabled: tell the viewer, end
}

pub struct CaptureFacts {
    pub backend: CaptureBackend,      // the arm, by type, not a string
    pub refresh_hz: Option<u32>,
    pub input_forms: InputForms,      // Cpu, D3d11Shared, IoSurface
    pub adapter: Option<AdapterLuid>,
    pub clock: ClockBase,             // what `presented_at` means on this arm
    pub pointer_rides_asks: bool,     // X11, DRM: bound the wait so the pointer keeps moving
}

/// The one pacer. Encode the first present at or after each tick and never hold
/// a frame for its tick; the grid advances by exactly one interval, so a late
/// frame does not shift it and the long-run rate is exact.
pub struct FrameCadence { interval: Duration, next_tick: Instant }
impl FrameCadence {
    pub fn admit(&mut self, now: Instant) -> bool;
    pub fn set_fps(&mut self, fps: u32);
}

/// One frame. `publish` hands back what it replaced, so a pool can recycle it.
pub struct LatestSlot<T> { /* mutex held for the swap only, condvar for the reader */ }
impl<T> LatestSlot<T> {
    pub fn publish(&self, value: T) -> Option<T>;
    pub fn take_until(&self, deadline: Instant) -> Option<T>;
}
```

**`Ok(None)`'s six meanings become typed.** The stage owns what every pump does today by hand, each differently: the cadence, the reopen, the counters and the notice.

- **Reopen is release, then open, then one notice.** A reopen that lands on `Noop` reports `Stopped`, instead of parking an hour. This ends the "15 of 16 reopens fell to GDI" class [M #3272].
- **Frame clock.** The stage stamps `captured_at` on one epoch at hand-off, and that becomes the encoder's PTS. An arm may add `presented_at` from `LastPresentTime` or `displayTime`. N7 reads the gap between them.
- **Frame memory.** A superseded CPU frame returns to a pool, which ends the 20.7 MB allocation per frame (§2.4). What that gains is measured in R4b, not assumed.
- **Pull vs push.** WGC already runs off the pump's clock. On a pull arm the stage asks continuously, so capture stops being on the encoder's clock.
- **R4b's stage runs the CPU form only.** The encoder opens on the capture's device (`peer.rs:8690-8692`). Today capture and encode alternate on it. With two threads they would contend on one device lock, and S8 measured a waiter against a sampler, not that. So a GPU-form session stays on the pump's clock until R5 gives it a device of its own, or until a read in R4b shows the contention costs nothing. R17's landed frames are the exception: they sit on the encoder's own device, on another adapter, so its PR 3 lets them onto the stage (§6.3).
- **Damage is judged on the stage.** The pump judges damage area on every captured frame, upstream of the viewer-rate skip, so tracked motion counts even when a frame is later shed (`peer.rs:7955-7973`). `LatestSlot` would lose that exactly when encode is slow, and `idle_refine` would under-read motion. So the stage counts motion as it captures, and `publish` unions a superseded frame's damage into its replacement.
- **Facts are predicted first.** `facts()` needs an open source, and `pick` runs before one exists, so `pick` reads the prediction of §5.4 and the stage reports any mismatch when it opens.

**Wasted work is bounded by the cadence.** Latest-wins means a frame captured while the encoder is busy may be replaced before it is read. On the GPU form that costs 0.26-0.44 ms. On the CPU form it could cost a whole readback, so a stage reads back only frames `FrameCadence` admits. At a granted 60 with 17 ms encodes that wastes about 3 % of readbacks [reasoned]. If the encoder falls well behind, `FpsPace` lowers `Plan.fps` as today, and the cadence follows.

**Latency of the pipelined CPU path, honestly.** At 2880×1800: capture 8.2 + slot wait 0-17 + encode 17.2, about 34 ms mean. Today, serial: present age 0-16.7 before the ask + 8.2 + 17.2, about 33 ms mean [reasoned]. So the gain is in rate, and latency is about level. R4b's acceptance holds L4 within ±10 %.

**Per arm.** Migration wraps today's `ScreenCapture::next_frame` first (`Handle::block_on` on the stage thread), so nothing in a backend changes in R4b. Then arms go native one at a time, and their private oneshot round trips vanish.

| Arm | Wait after moving | Trap to honour |
|---|---|---|
| DXGI direct | `AcquireNextFrame(timeout)` on its own device (R5); until then W-1's rule: 16 ms off zero-copy, the 2 ms floor on it | `rects_trustworthy` and rotation fall back to CPU; desktop rebind; `ACCESS_LOST` |
| WGC | `FrameArrived` event; a real `Lost` | 24H2 `MinUpdateInterval`; `Recreate` |
| GDI | a timer at the cadence | never idle, so it must not spin |
| scrap on Windows, macOS | event wake instead of a 2 ms `try_lock` poll on macOS | a missing TCC grant still opens |
| X11, DRM | bounded wait, because `pointer_rides_asks`: hidden after 2 s with no ask | XDamage on X11; linear scanout on DRM |
| portal, mutter | the pipe; `set_target_fps` is a no-op, so `apply` says so | capped 60 by the helper; refuse-while-locked |
| Noop | gone: `Stopped(reason)` | the 10 s watchdog stops being the only signal |

### 6.3 Zero-copy, on each OS and backend

FR-118's contract stands: `FrameData`, the proof child, `zero_copy_deny`, and FR-132's default per cell. This FR amends one line of it: FR-118 §4.3 "one device, shared".

**The problem.** On one D3D11 device, a thread waiting in `AcquireNextFrame` holds the device's multithread lock. Every encoder call behind it waits [M #3272 S1, S8 control: lock p50 4-19 ms, p99 ≈ 1 s]. So a zero-copy host cannot wait, and stays on a 2 ms poll floor: about 15,500 calls per 30 s (W-1's decision, #3272). There are costs beyond the polling: lock tails, and an encoder that reopens when the capture device churns, 0.6-0.9 s on Iris Xe at a lock edge (`encode/ffmpeg/encoder.rs:2843`, `:2860`).

**The change: two D3D11 devices on one adapter, sharing a pool.** Sunshine does this (`Sunshine@c31fa9a src/platform/windows/display_vram.cpp:875-886`, `:1001-1005`, `:1975-1979`, `:2004-2008`, `:2139-2153`).

```mermaid
sequenceDiagram
  participant C as Capture stage, device A
  participant P as Shared pool, keyed mutex
  participant E as Encode stage, device B
  C->>C: AcquireNextFrame(timeout): a real wait, holds only A's lock
  C->>P: AcquireSync(slot's key, timeout), CopyResource(desktop to slot n), ReleaseSync(1), Flush
  C->>E: LatestSlot publish (slot n, key 1)
  E->>P: AcquireSync(1, timeout) on B, via a per-texture open cache
  E->>E: convert and encode on B
  E->>P: ReleaseSync(0)
```

A superseded slot's key is 1, not 0, so capture acquires with the slot's real key, and each acquire carries a timeout: a wait that never ends would be the hang this design removes.

- **Keyed-mutex timeouts** (S13, #4807). `IDXGIKeyedMutex::AcquireSync` is called through the vtable and compared with `S_OK`. windows-rs 0.58 maps `WAIT_TIMEOUT` and `WAIT_ABANDONED` to `Ok`, because every HRESULT ≥ 0 counts as success. Master calls `AcquireSync` nowhere today.
- **Slots open at setup** (S13, #4807). Every slot opens on the encode device at setup, not at its first frame. The first open cost 0.8-3.0 ms on the Radeon and 0.08-0.21 ms on the 5090 [M #4807].
- **Measured [S8, one machine].** With a thread waiting on A, a sampler on B reads lock p50 1 µs, p99 3 µs, against 4-19 ms and ~1 s on one device. Readback p50 4.6 ms against 14.4 ms, p99 5.7-7.8 ms against up to 1 s. The hand-off costs **+0.28 ms (RTX 5090) and +0.49 ms (Radeon 610M) p50 per frame at 2560×1600**, of which +0.1 ms on the capture thread. Not measured: Intel (QSV's population, spike S13), an NVIDIA-driven panel, FFmpeg's real encoder surfaces, a SYSTEM token. Sunshine runs this in a service session by its source.
- **Gives.** A real wait on zero-copy hosts, so W-1's floor arm retires. No lock tails. The encoder no longer reopens when the capture device churns: device B is created by LUID with `D3D_DRIVER_TYPE_UNKNOWN` (the trap Sunshine documents) and outlives A while that LUID holds.
- **A changed LUID.** A dock, a MUX switch or a driver reset can move the adapter, and a shared handle cannot cross adapters. So the pool is torn down, and device B is rebuilt make-before-break on the new LUID, as `follow_capture_device`'s `moved` does today (`encode/ffmpeg/encoder.rs:2849-2865`). Frames use the CPU form meanwhile, and the step is a ladder entry.
- **Costs.** +0.3-0.5 ms a frame against a 2.5 ms-class poll saving, and 400 lines. If Intel measures worse, R5 stays on one device there, by cell.
- **A new input form gets its own proof.** A keyed-mutex shared texture opened on a second device and fed into QSV or NVENC surfaces is not what FR-118's `gpu` child proves: that child opens on the capture adapter's device and feeds `probe_gpu_frame(device, pool, i)`, one device (`encode/caps.rs:874`, `:929`). A fault there would land in the daemon, under SYSTEM, the 0xc0000005 class the rule exists for (`.claude/skills/encoder-cells/SKILL.md:61`, `:80-83`). So R5's first PR is a `gpu-shared` child phase: two devices on the adapter, a keyed-mutex shared texture, real frames through device B into the encoder's own surfaces. Its proof is keyed on that form and read at every open, and a host whose `gpu-shared` child has not passed stays on one device. R5's second PR is the hand-off.
- **Fallback.** The kill switch `zero_copy_shared` restores today's one device and floor. Both stay until a fleet week reads clean.
- **Scope.** DXGI only at first, because that is where the wait is. WGC is event-driven and does not hold the lock in a driver wait; its 0.26 ms pool copy on one device is session-proven, and it moves only if lock tails show there.
- **No handle leaves the process.** It stays inside `roomlerd`, with no new privilege and no hook for an EDR to read.

**Adapter mismatch, per host class.** Desktop Duplication cannot run on a dGPU for a panel wired to the iGPU: S2 reproduced `0x887A0004` first hand; Sunshine says so at `display_base.cpp:397-405`.

| Host class | Who sees it | Decision | What is given up |
|---|---|---|---|
| One adapter (all-Intel laptop; desktop with the panel on NVIDIA) | Most QSV hosts | Two-device zero-copy | Nothing. An NVIDIA-driven panel has no session read yet |
| Hybrid, panel adapter has a GPU cell (Intel + NVIDIA) | CORPLAP-2 class | Use the panel adapter's cell where its stage cost fits the tier. Under SYSTEM that is QSV zero-copy. Sunshine's answer too. The pick reads the predicted `CaptureFacts.adapter` and measured stage cost, not a vendor order. It changes the pick on that class, so it has R10's switch and a RED of its own (§7.5) | NVENC's speed on that host, when QSV is enough for the tier; the row's `CellProof` decides |
| Attended hybrid, WGC | neo16's user-session form | GPU form to the dGPU; WGC's OS copy is 0.3-0.6 ms, session-proven [M FR-118 §9.7] | Nothing |
| SYSTEM on an AMD panel + NVIDIA | The dev box; **7 of 711 sessions** [M] | **A cross-adapter copy, by D5's answer (B, 2026-12-02), built in R17 PR 3 (#4851), off by default**: the panel adapter's COPY queue copies each frame into a buffer in a cross-adapter heap, and the 5090's copy queue into a texture on the encoder's device, behind the switch `cross_adapter`, off by default, and the probe proof `gpu-cross`: phase R17, at this section's end. Until `cross_adapter` is on, the CPU path, visibly: `input_reason=adapter_mismatch`; with it on, a refused step takes the CPU path too, and names the step. R17 also gives that path the COPY-queue readback, `copy_readback`, where its proof passes. R4b lifts its rate to about 82 fps (1 / 12.06) with no zero-copy | Until B is on: 18.26 ms of work a frame (12.06 encode, 6.23 readback) against 5.14 on the GPU form [M FR-118 §9.7]. The brief's "about 14 ms" is this class in another cut; I found no 14 in the sources, so this spec uses the measured pair. **S2b measured a cross-adapter copy on neo16 at 120** (2026-12-02): the frame is a texture NVENC can take 5.55 ms p50 after the acquire, at 119.9/s with the 5090's link mostly at Gen2, and 2.55 at Gen4, against 10.3-10.9 ms on today's CPU path at 111/s; under a heavier desktop load, 6.09 (3.2-3.9 at Gen4) against 11.6-12.3 at 93/s [M #4784; the CPU path's figures are sums of p50s]. That is about 5 ms a frame at today's load and about 10 in #4769's field, and D5's answer builds it. An AMF GPU form waits for a population |
| Zero-copy unavailable for any reason (rotation, FP16, GDI, a denied cell) | Any | CPU form, recycled buffers, the reason in `rc:media-plan` | FR-118's saving on that frame or session |

**Other OSes.** macOS: IOSurface stays (FR-118 P5), session-proven on `hevc_videotoolbox`. Linux: CPU forms stay. A dma-buf form is deferred: on VAAPI convert + upload is 1.2 of 4.1 ms [M FR-118 §9.5], and DRM's EGL path already reads back to BGRA. The portal's two copies stay. 4K on Linux is the case that could reopen this, and no row measures it.

**The default.** FR-132 keeps default-per-cell, a clean week each. D2 orders its flips against R5.

#### SYSTEM on an AMD panel + NVIDIA: the cross-adapter copy (D5 = B)

This is phase R17, built on D5's answer (the operator, 2026-12-02). Its anchors and `[R]` tags are at master `af3177d14`, not at the header's pin, and "#4782's branch" is R4b's head `8b85d451c`. Its figures are spike S2b's, from benches outside the daemon on neo16 at 2560×1600 [M #4784]. PR 1's proof has since run on a release: on 0.4.244, field step 2's case A proved `copy_readback`, and `cross_adapter` for `hevc_nvenc`, `av1_nvenc` and `h264_nvenc`, in one 962 ms run [M #4812]. The route itself has run only in PR 3's `#[ignore]` tests on neo16, outside a session (§13, 2026-12-04). AC23 is its first session.

**Who it is for.** A SYSTEM-context worker whose duplication runs on an adapter with no GPU-input cell, while the encoder's proven cells are NVENC's on another adapter. The DXGI-direct arm opens on the adapter that owns the primary output (`system_context/dxgi_direct.rs:1322`), and on neo16 that is the Radeon. GPU-input cells are QSV's and NVENC's 4:2:0 encoders alone (`encode/ffmpeg/gpu_input.rs:108-117`), and `gpu_frame::preferred_vendor` puts the GPU form on NVIDIA (`capture/gpu_frame.rs:73-75`). So NVENC refuses every GPU frame that capture hands out today (`encode/ffmpeg/gpu_input.rs:276-285`, `adapter_mismatch`) [R]. Every other class keeps its row in the table above, Intel + NVIDIA hybrids (whose panel adapter has a cell) and attended hybrids (WGC's GPU form) included.

**FR-132's gate stays the only road to GPU frames.** The route runs only where the capture opens with GPU frames (`capture/gpu_frame.rs:94-100`): `zero_copy` on, or an NVENC cell on FR-132's default list, which ships empty (`capture/mod.rs:137-144`) [R]. R17 is one more form under that gate, so "FR-118's contract stands" holds. **What that gives up:** the class's sessions with `zero_copy` unset get `copy_readback` alone, until their owner turns `zero_copy` on or FR-132 lists an NVENC cell. The other road, R17's flip opening GPU frames for the class by itself, would be a second road to GPU frames for one class. §2.1's 7 `adapter_mismatch` sessions are the class's sessions with GPU frames on; a class host with `zero_copy` unset or off counts under `switch_off`, `cpu_frames` or "field absent". **This comes back as a D row** if the fleet read in the field plan finds hosts of the class beyond neo16 with real session hours.

**The route, each frame,** all of it on the capture thread, inside `DxgiDirectBackend`:

```mermaid
sequenceDiagram
  participant T as Capture thread, the panel's D3D11 device
  participant R as The panel adapter's D3D12 COPY queue
  participant H as Cross-adapter heap, one buffer
  participant N as The 5090's D3D12 copy queue
  participant L as Landing texture, the encoder's D3D11 device
  T->>T: AcquireNextFrame on the panel's adapter, as today
  T->>R: signal the acquire fence, which R waits on
  R->>H: copy the surface into the buffer, then signal the copy fence
  N->>L: wait on the copy fence, copy the buffer into the texture, signal
  T->>T: the CPU sees the copy fence, reads the damage, ReleaseFrame
  T->>L: the CPU sees the 5090's fence, and a GpuFrame on the landing texture goes out
```

- **Measured [M #4784, part 2b].** From the acquire's return until the CPU sees the 5090's fence: **5.55 / 7.02 ms p50 / p90 at 119.9/s**, and 6.09 / 8.98 under a heavier desktop load, also at 119.9/s, for 0.38 ms of CPU a frame. By step: the Radeon's copy starts 0.22 / 2.13 after the acquire (0.65 / 3.92 heavier) and takes 0.70 / 0.96 on its copy engine, the hop is 0.12, and the 5090's copy of 16.4 MB is 4.47 at its Gen2 link (1.14 at Gen4, 8.94 at Gen1). It takes none of the Radeon's 3D engine, 7-10 % of its copy engine, and 27-37 % of the 5090's copy engine at Gen2. Every route was checked byte for byte against D3D11's copy of the same frame.
- **What it replaces.** In the SYSTEM service at 120 with a self-viewer, part 2a read a readback of 7.75-11.46 ms p50, a convert of 0.97-1.19 and a submit, the upload inside it, of 3.48-3.69 [M #4784]. The route replaces the readback, the convert moves to the 5090 as on any GPU form (`encode/ffmpeg/gpu_input.rs:294-295`), and the upload goes. So do the service's own copies, 13.5-16.7 % of the Radeon's 3D engine there.
- **Not measured:** the route inside the SYSTEM worker, a session's link state, a GPU-ordered release under motion, and a lock or a secure desktop (S2b's own list). NVENC on a landed texture was opened and fed by the `gpu-cross` child on 0.4.244 [M #4812], and the route's copies were timed in PR 3's `#[ignore]` tests, outside a session (§13, 2026-12-04). AC23 and AC25 cover the rest.

**The shape, each choice from S2b part 2b** [M #4784]:
- **A buffer, not a texture.** On the Radeon's copy engine a row-major cross-adapter texture took 2.53 ms and a buffer 0.70. A committed cross-adapter buffer is refused (`E_INVALIDARG`), so the buffer is placed in a `SHARED | SHARED_CROSS_ADAPTER` heap that both adapters open.
- **BGRA crosses.** NV12 cannot be a row-major cross-adapter texture, and a convert on the Radeon would need its 3D engine, the busy one. The 5090 converts, as on any GPU form.
- **The surface is opened once per duplication,** by `IDXGIResource1::CreateSharedHandle` with read access, then `ID3D12Device::OpenSharedHandle`. The duplication hands out one surface, keyed-mutex and NT-handle shared. The other ways into D3D12 are dead ends (§6.14).
- **The CPU orders the release.** It sees the Radeon copy's fence, then calls `ReleaseFrame`. A GPU-ordered release also measured fine, but its byte check held its frame, so it is not proven under motion.
- **One buffer, and a wait for each frame:** 119.9/s measured. Two buffers in flight are modelled at 120 with 5.5 ms, and not built.
- **A smaller box scales on the encoder's adapter.** When the pump asks for one, the native frame crosses, and the landing device's VideoProcessor scales it, as `gpu_frame` does on the panel's device today (`system_context/dxgi_direct.rs:851-863`). The panel adapter's busy 3D engine is what the route exists to avoid [reasoned].
- **FP16 and rotation keep the CPU path.** Only a BGRA8 desktop takes the route, as only one takes today's GPU form (`system_context/dxgi_direct.rs:799-808`).
- **Landing textures open once.** Each texture of the landing pool is opened on the 5090's D3D12 device when the pool makes it, not at its first frame, as S13 found for R5's slots [reasoned].
- **What lives across a rebuild.** The panel's D3D12 device, the heap, the fences, and the landing device with its pool live in the capture worker, beside the backend, while both adapters' LUIDs hold. So they outlive `reset`, as `Kept` keeps today's device (`system_context/dxgi_direct.rs:228-260`, `:1259-1277`), and the GDI fallback, which drops the backend whole (`system_context/capture_pump.rs:1072-1079`). The re-climb's fresh build (`:929-946`) finds them, where today it makes a new device (`cap:SPC-14`). So a lock edge, an unlock and a cap lift cost the encoder no reopen. The surface is opened again with each duplication.
- **Handles.** The surface's and the heap's NT handles are made and opened inside the worker, and closed once opened. "No handle leaves the process" holds: nothing crosses a process or a privilege boundary, which a WGC helper on the person's token would change (§11).
- **D3D12 is resolved at run time.** The agent's `windows` features have no `Win32_Graphics_Direct3D12` today (`agents/roomlerd/Cargo.toml:581-618`). PR 1 adds it for the types, and resolves `D3D12CreateDevice` from `d3d12.dll` when a switch first asks, as `gpu_clock.rs` loads NVML (`gpu_clock.rs:35-38`). The binary's imports stay as they are, and a session with both switches off never loads it [reasoned].

**The wait and the lock.** A capture that waits keeps its frames off the GPU today (`system_context/dxgi_direct.rs:1190-1204`), and R4a holds a session on GPU frames on its pump's sleeps (`capture/pace.rs:94-111`), because a waiting acquire holds the duplication device's lock and the encoder reads GPU frames on that device. A landed frame is on another device, on another adapter, which the capture thread does not lock while it waits: it writes the landing texture through the 5090's D3D12 copy queue, and the frame goes out only after that copy's fence [reasoned]. So in the SYSTEM worker on a class host with `cross_adapter` on, R17 lifts both for landed frames: its capture waits and still hands out landed frames, and R4a's `gpu_frames` hold does not apply to them. A User worker's session (WGC or scrap) keeps the hold: `capture::open_with` gives the DXGI arm to the SYSTEM worker alone, so only that worker's frames land. With the switch on, the capture never hands out a GPU frame on the panel's adapter (the tables below), so the lift needs no proof to be safe. The class is written where the SYSTEM capture's backend opens. R4a's pump reads it, or walks the adapters while nothing is written, in the SYSTEM worker alone (`capture::pace::lands`, `walk_in`), and a walk that fails keeps the hold. This is §6.3's two-device principle across adapters: R5 puts capture and encoder on two devices of one adapter with a keyed-mutex pool, and R17 on two adapters with a buffer and fences, the CPU ordering the hand-off.

**A frame the encoder does not take.** The capture decides its form at its open, before the session's codec is known (FR-132's contract). On a class host with the route on, a SYSTEM session on VP9 or 4:4:4, or on a denied cell, gets landed frames and reads each back through `GpuFrame::cpu` (`capture/gpu_frame.rs:224-244`), across the 5090's link. That is the contract every GPU form keeps, and it adds no line to three pumps. One VP9 session and one 4:4:4 session on neo16 under SYSTEM, read with R17 on and off, gate the flip (AC25). If either reads worse, the pump tells the capture its encoder's form, in a PR of its own, before the flip.

**Its own proof: the `gpu-cross` child phase.** The `gpu` child proves NVENC on frames it fills itself on an NVIDIA device (`encode/caps.rs:2205-2298`). No child copies a duplicated frame with D3D12 or carries one across adapters, and a fault in either would land in the daemon, under SYSTEM, the class the probe's child exists for (`.claude/rules/remote-desktop.md:76-80`). So R17's first PR is a `gpu-cross` child phase, beside R5's `gpu-shared`:
1. It duplicates the output on the panel's adapter, as the worker does, and takes one frame.
2. It reads that frame back through the panel adapter's COPY queue and compares the bytes with D3D11's copy and `Map` of the same frame: `copy_readback`'s proof.
3. It carries the frame through the heap to a landing texture on an NVIDIA device and compares again, then feeds landed frames to each proven NVENC GPU cell's own surfaces: `cross_adapter`'s proof, cell by cell.

- **The child** is the same signed binary, under the same SYSTEM worker token, in the same session, so an EDR sees no new process shape. Its one frame stays in memory, is compared there, and is never stored or sent.
- **The key.** The verdict is cached under stable ids: both adapters' PCI vendor, device and subsystem ids, both driver versions, the build, and the OS build with its update revision (UBR), read as today's key reads them. DXGI and the D3D12 runtime ship with Windows, so a Windows update can change the very call the child proves. **Never a LUID**, which is assigned at each boot: LUIDs are resolved at every open, by R5's LUID rule above. Today's cache key covers the GPUs, drivers, OS build and knobs (`encode/caps_cache.rs:60-68`, `encode/hwid.rs:3-21`), but not which adapter owns the panel. So the pair is part of the verdict, and a pair that differs at an open reads as unproven.
- **A fault.** A crash or a timeout in the child caches "refused" under that key, and the route stays off until the key changes, visibly (the tables below). Two other outcomes cache nothing the first two times under a key, and the third caches them until the key changes: a death that is no fault and that the daemon did not cause, such as a security product's kill or an out-of-memory end, cached as "refused: killed"; and "could not try", cached with its reason (no panel output, a duplication that would not open, or a desktop the child could not bind). Without that bound, a host where either one repeats would spawn the child at every session. A session that ends first stops the child, and that stop counts toward neither bound. A session that starts on `Winlogon` waits for `Default` before it tries, and the wait counts toward nothing.
- **When it runs is D19: C with C1,** the operator's answer (2026-12-02). The child runs at the first consented session on a host after its key changes, and only in a session with `cross_adapter` or `copy_readback` on. That session starts on the CPU path. A session's path is decided at its open and never changes mid-flight (`media_paths.rs:19-21`): what moves is the form inside the new code. Once the child passes, the verdict is cached first, and then the capture hands out its first landed frame. The encoder follows it as it follows a `late` GPU frame today (`encode/ffmpeg/encoder.rs:2861-2913`), with one reopen and one key frame. The order matters, because a device the encoder's reopen was refused on is never tried again (`:2872-2878`, `:2900-2902`). `copy_readback` moves with no reopen, since its frames are CPU frames either way. The move reads as a climb back on the ladder (§6.9), and the session's stats name the form before, the form after, and when. `cross_adapter` off means no move, whatever the child says. If the session ends first, the child is ended and nothing is cached, so no capture runs outside a consented session. No session, no proof.
- **What the child costs its session.** In S2b part 2a a second duplication beside the session's own opened in 13 of 13 runs, with no reopen, `ACCESS_LOST` or GDI fallback in the daemon, and raised the service's readback by 0.5-1.9 ms while it ran [M #4784], here for the child's few seconds.
- **A gate at every entry point** (`.claude/rules/remote-desktop.md:81-83`). The capture reads the verdict at its open and before the move. For a landed frame, the encoder's plan reads the cell's `gpu-cross` verdict beside the `gpu` proof it reads today (`encode/ffmpeg/gpu_input.rs:148-150`). A cell without it is `unproven`, and its encoder reads the landed frames back.
- **A probe proves an open; only a session proves the cell** (`.claude/rules/remote-desktop.md:84`). AC23 is a session.

**Switches.** Two media paths, each a kill switch in §7.1's table. Both are off by default, on from the device's `rc_media_canary`, and sent back by a pushed `rc_media_legacy`, matched by equality. Neither stands on another path, so neither forces one. The vocabulary grows to fourteen names, one bit of a `u16` each (`media_paths.rs:28-31`, `:133-135`), and a name is never reused.

| Entry | New code | Old code: what `rc_media_legacy` gives |
|---|---|---|
| `cross_adapter` | the route, in the SYSTEM worker on a class host with `zero_copy` on, where `gpu-cross` passed for the pair and an NVENC cell | today's path: GPU frames on the panel's adapter, NVENC's `adapter_mismatch`, and the CPU path |
| `copy_readback` | the COPY-queue readback, for a SYSTEM-context DXGI frame read to the CPU, where `gpu-cross` proved it | D3D11's `CopyResource` and `Map` (`system_context/dxgi_direct.rs:1081-1098`) |

The DC pumps already hand R4a's answer to the capture's open (`capture/mod.rs:2986-2991`; `peer.rs:4090-4097`, `:6933-6934`). R17 widens that answer in `capture/pace.rs` to carry its two entries, so a pump's call changes by a line or not at all, under the ratchet. The RTP pump keeps today's capture: it waits, so it takes no GPU frame (`system_context/dxgi_direct.rs:1200-1201`), and it carries 0.7 of 73.1 session-hours (§6.7).

**`copy_readback`'s scope.** The native readback of the SYSTEM-context DXGI-direct arm (`system_context/dxgi_direct.rs:1081-1157`), on any host where its proof passed: the ruling's "every host outside the class", and the class's own CPU path on any refusal. The COPY queue copies into a READBACK buffer, the CPU sees its fence, `ReleaseFrame` runs, and the rows are copied out. The scaled readback (`:1076-1079`) and an FP16 desktop (`:1104-1128`) keep D3D11, as do the scrap rung, GDI and WGC. **The buffers are recycled:** PR 2's arm hands a frame's buffer back to its pool when the frame drops, as `TexturePool` does for textures (`capture/gpu_frame.rs:261-328`). `FrameData::Cpu` holds a plain `Vec<u8>` today (`capture/mod.rs:326-328`), and its accessors match without a wildcard, so the compiler finds every reader (`:323-324`). That settles, for this arm, R4b's deferral of the pool to "the phase that moves the readback onto the stage" (`docs/remote-control.md` on #4782's branch). S16 read a recycled buffer 1.4-1.7 ms a frame better at 2880×1800 [M #4782], and S2b part 1 1.16-1.18 at 2560×1600 [M #4784]. D3D11's `Map` arm keeps today's buffer, so off is today's path exactly. **Measured** [M #4784, part 2b]: 2.59 / 4.33 ms p50 / p90 at 119.9/s, and 3.67 / 6.95 under the heavier load, also at 119.9/s. D3D11's readback with a reused buffer read 5.81 / 9.46 at 111/s and 7.19 / 14.66 at 93-101/s on the same host. It costs 1.5 ms of CPU a frame, 1.27 of it the copy out, and none of the Radeon's 3D engine. It ran on that Radeon's driver alone, so the proof decides per host, and the flip is per arm, by §7.1 (b): each panel-adapter vendor is an arm, and joins the default in a line of its own after its read.

**States.**

| State | What R17 does | Read |
|---|---|---|
| Unlocked, the input desktop `Default` | the route | AC23 |
| Locked, Ctrl+Alt+Del, a UAC prompt, nobody signed in: the input desktop is `Winlogon` (`system_context/desktop_rebind.rs:168`) | Today's path to `Winlogon` runs: `AccessLost`, `reset`, GDI after 8, the re-climb every 5 s (`system_context/capture_pump.rs:89-100`, `:1060-1079`, `:929-946`). R17's objects live through it, and each new duplication's surface is opened again. GDI's frames reach the encoder's GPU input as uploads, with no reopen (`encode/ffmpeg/encoder.rs:2938-2951`). A `Winlogon` surface is unmeasured: if its shared open refuses, that duplication takes the CPU path, visibly, and the route comes back with `Default` | AC25, on neo16 |
| A cap lift at rest, a mode change | A new duplication, as today (`system_context/dxgi_direct.rs:1180-1186`). The buffer and the landing pool follow the new size. A rotated or FP16 desktop takes the CPU path | AC25 |
| A LUID change: a dock, a MUX switch, a driver reset | `Kept`'s check (`system_context/dxgi_direct.rs:241-259`) covers both adapters. A moved panel adapter rebuilds the panel's half. A moved 5090 rebuilds the landing device, and the encoder follows it once (`follow_capture_device`'s `moved`, `encode/ffmpeg/encoder.rs:2867-2870`): one reopen and a key frame. A pair that no longer matches the proof's key is unproven. A MUX that moves the panel onto the 5090 makes a one-adapter host, and R17 steps aside | a unit test; a driver reset by hand if one happens |
| The 5090 removed or reset | The step fails: CPU frames, and a retry after `VP_RETRY_AFTER`, 60 s (`system_context/dxgi_direct.rs:226`), on a rebuilt landing device | a unit test with a planted step |
| The link, by P-state | Above 60 on NVENC, FR-119's HighRate pin locks the 5090's clocks (`gpu_clock.rs:14-26`). Part 2a read P4 through both its sessions, and part 2b read every P4 sample at Gen4, where the 5090's copy takes 1.14 ms [M #4784]. No session has read the route's own link. At 60 and below there is no pin, and the link follows demand: ready 5.70 / 7.68 at 60/s, at Gen2, and 10.03 / 11.31 at 30/s, where the link falls to Gen1 within about 5 s [M #4784]. Gen1 cannot carry 120 at this size: its copy alone allows 112/s [reasoned: 1 / 8.94 ms] | AC23 reads the link beside the rate |
| A refused step | The D3D12 device on either adapter, the surface's open, the heap or the placed buffer, a fence, a fence not seen within 100 ms [reasoned: about ten times the worst p90, 8.98], the landing texture, `ACCESS_LOST`. A fence not seen in time releases the frame and drops it. Every refusal takes the CPU path for `VP_RETRY_AFTER` and writes one line naming the step | a planted fault per step, in the child and in unit tests |

**What a SYSTEM session says,** on a class host with GPU frames on:

| | The capture hands out | The capture's kind (the SYSTEM worker's 30 s `backend=` line) | `input_path`, `input_reason` | `rc:media-plan` |
|---|---|---|---|---|
| `cross_adapter` off (the default, or legacy) | GPU frames on the panel's adapter, as today | `dxgi-direct-gpu` | `cpu`, `adapter_mismatch` | the path on its old code |
| on, the route open, the cell proven | landed frames, on the encoder's adapter | `dxgi-direct-cross` | `gpu`, none | the path on its new code |
| on, the route open, the cell without a `gpu-cross` verdict | landed frames, which the encoder reads back | `dxgi-direct-cross` | `cpu`, `unproven` | the path on its new code |
| on, the pair not proven or refused, or a step failed | CPU frames: the COPY queue where `copy_readback` is on and proven, else `Map` | `dxgi-direct` | `cpu`, `cpu_frames` | §6.9's GPU-to-CPU arrow, with `cross_adapter:<step>` as its reason |

Under the SYSTEM service the heartbeat's `capture_backend` reads `system-context` in every row, because it names the arm, so AC23 reads the arm from the worker's line and from the capture rung in `rc:media-plan`. With GPU frames off at the open, the route never runs, `input_reason` reads `default_off` or `switch_off` as today, and only `copy_readback` applies. A fall from the route mid-session, or the move onto it, is a capture rung, `dxgi-direct-cross` to `dxgi-direct` or back. Under R4b's stage that is a ladder step "in place", since `rung_family` strips only `-fp16` (`capture/stage.rs:568-573`, `:1196-1218` on #4782's branch).

**With R4b and R5.**
- **R4b.** R17 needs no R4b code to run, but its PR 3 changes R4b's stage. §6.2 keeps that stage to the CPU form, because capture and encode would contend on one device's lock, and R4b's own test holds a session on GPU frames off the stage (`capture/stage.rs:3374-3405` on #4782's branch). Landed frames do not contend: they are on the encoder's device. They carry the duplication's tracked damage, as every GPU frame must (`system_context/dxgi_direct.rs:800-802`), so the stage's bytes leg never reads one back. A frame the stage holds back costs the landing pool nothing it cannot make: the pool makes a texture when none is free, and keeps up to six (`capture/gpu_frame.rs:44-46`, `:301-315`). So PR 3 lands after R4b, opens its stage to landed frames alone, and keeps that test, whose doc now names landed frames as the one exception, beside a new one in which landed frames enter (`a_session_on_landed_frames_enters_the_stage`). 120 at the 5090's Gen2 link needs the stage: on the pump's clock a landed frame gives about 96 fps there, and 120 at Gen4 [reasoned: 1 / (5.55 + 4.8) and 1 / (2.55 + 4.8) ms, the route's ready time and S2b's encode at P4, sums of p50s, the acquire's own wait left out]. With 120/s pacing the route alone ran at 119.9/s, and S2b's model under R4b gives 119.5-119.6 [M #4784]. AC23 is read with `capture_wait`, `capture_stage` and `cross_adapter` all on.
- **R5.** Independent both ways. `zero_copy_shared` needs a GPU cell on the capture's own adapter, which this class lacks, so no host runs both. Each has its own child phase, `gpu-shared` and `gpu-cross`. R4a's hold waits "once the capture has a device of its own (R5)" (`capture/pace.rs:101-102`), and R17 gives this class's SYSTEM sessions that first.
- **FR-132 and R10.** FR-132's gate decides GPU frames at all (above). `cap:BRN-18`'s two adapter rules meet in this class: DXGI stays on the panel's adapter, and its frames land on the encoder's, as WGC's do. R10's one adapter rule still owns that row.

**PRs.** Sizes as §7.6 counts them. Each PR carries its own docs.

| PR | What | Size | Red first |
|---|---|---|---|
| 1 | The `gpu-cross` child phase: the D3D12 module (the panel's COPY-queue readback, the heap buffer, the fences, the landing texture), D3D12 resolved at run time, the child that runs both on one real frame and feeds NVENC, the verdict under the pair's stable ids, and its run at a session (D19: C). Both switches are built in it, off by default, with the proof run as their only new code, so a canary reads the child under SYSTEM before PR 2 and PR 3 add the readback and the route. No frame a session sends changes. `docs/encoders.md` | L | With both switches off, no child runs. A planted fault in the child costs `gpu-cross` and not the daemon. A verdict cached before a reboot holds after it, under new LUIDs. A driver version change asks again. A session that ends first leaves nothing cached. Two kills, or two could-not-tries, cache nothing, and the third does |
| 2 | `copy_readback`: the native readback through the COPY queue, the release ordered by the CPU, the recycled buffers, the switch, the capture's line. `docs/remote-control.md` | M | Off is `Map` exactly. The bytes equal D3D11's on the dev box. FP16 and a scaled box keep D3D11 |
| 3 | `cross_adapter`: the route on the capture thread, the landing pool, the objects kept across `reset` and the GDI fallback, the hold lifted in `capture/pace.rs` for the SYSTEM worker's landed frames (a User worker's session keeps it), R4b's stage opened to landed frames, the encoder's gate on the verdict, the move a few seconds into a session (D19's C1), `dxgi-direct-cross`, the ladder's entries. `docs/remote-control.md` | M | With the switch on and no verdict, a class host never hands out a GPU frame on the panel's adapter. The hold lifts and the stage opens for landed frames alone, in the SYSTEM worker alone. A User worker's session keeps the hold whatever the adapters. A landed frame without its cell's verdict reads `unproven`. The first landed frame goes out only after the verdict is cached |
| flips | `cross_adapter` by default, one line. `copy_readback` per panel-adapter vendor, a line each | S | after AC23-AC25 |
| delete | `cross_adapter`'s old code, the class's GPU frames on the panel's adapter, and both switches | S | §7.1's gate, on forced sessions |

That is three PRs, as S2b part 2c costed this route, then the flips and the delete.

**Ledger and ratchet.** R17 burns no row outright. Its PRs add two:
- `r17:READ-1`: the COPY-queue readback beside D3D11's `Map`, a fifth readback loop beside `cap:CPY-02`'s four. It folds into that row's one helper. The two readbacks stay, one per proof verdict, a real difference between hosts.
- `r17:XA-1`: the class's two GPU paths, the route beside GPU frames on the panel's adapter. It retires at `cross_adapter`'s delete.

`cap:BLK-08` (`Map` waits between the acquire and the release) stays R4b's: the COPY queue still waits there, for less. If a pump's call grows, the PR raises its count in the ratchet's baseline and names `r17:XA-1`. R17 adds no knob a person sets.

**Field plan.**
1. **RED, on the release then current, before PR 3 merges:** neo16 under SYSTEM at 120, `zero_copy` on, the field's motion window, and a viewer on neo16 itself, by the operator's ruling of 3 December. A self-session draws its viewer on the Radeon (S2b part 2a), so roomlerd's own share of the Radeon's 3D engine is read per process, the service host and its SYSTEM worker apart from the browser's GPU process and DWM. The viewer-rate cap episodes are counted, and every figure is reported over all windows and again outside the episodes. Read the rate, `input_reason`, encode p90 and the Radeon's 3D engine by process. Part 2a's self-session read 58.9-75.8 frames captured and 45.3-75.8 encoded a second, and the service's copies at 13.5-16.7 % of that engine [M #4784]. The release's RED read 38.9 encoded a second at p50 in FR-119's trial and 36.9 after its `Failed` verdict, `adapter_mismatch` in every window, and the SYSTEM worker at 14.6 % and 11.3 % of that engine [M #4812].
2. **PR 1 on neo16:** the verdict for the pair, a planted fault, the verdict across a reboot. Read on 0.4.244 on 2026-12-04 (§13), all but the reboot: one child run of 962 ms proved every form for the pair; a fault planted by hand through `gpu-cross-smoke` at each of the child's seven steps cost every form the child had not proven before that step, and not the daemon; a session with the stored verdict ran no child, and one on a locked console waited, with nothing stored [M #4812]. The verdict across a reboot is owed (AC25): it waits for a reboot of neo16.
3. **PR 2 on neo16** with `rc_media_canary=copy_readback`: the readback against `Map`, the Radeon's 3D engine, and the rate at 120 with R4b's stage on and off.
4. **PR 3 on neo16** with `rc_media_canary=capture_wait,capture_stage,cross_adapter`: AC23, the states and the move in AC25, a VP9 and a 4:4:4 session on and off, and the kill switch by a push. AC23's read is the build's first 120 session on neo16, or one that comes more than an hour after a `Failed` verdict on that build (`encode/fps_class_cache.rs:35-40` at agent-v0.4.243). A failed trial is a RED read, never a skip.
5. **neo16 first. The class's other hosts:** a fleet read (devices, session hours, and the class found by the hello's adapters, not by `adapter_mismatch`), owed before `cross_adapter` flips. Each host is read, or named with its owner. On the operator's devices a person at the device turns the canary on, and an opted-in push is the kill switch. On anyone else's, the device's owner decides.
6. **`copy_readback` by panel vendor:** AMD on neo16 first. SYSTEM installs on Intel panels, the corporate and office classes, are read through `agent_logs` and never `roomler exec` (§6.13). Each vendor stays on `Map` until its read.
7. After each roll, `CLAUDE.md`'s verification.

**Docs owed,** each in the PR that builds it: `docs/encoders.md` (the `gpu-cross` phase and its key), `docs/remote-control.md` (the SYSTEM arm's route, its switches, its states and what a session says), and FR-135's field log for each read. No new doc, so no `docs/README.md` row.

### 6.4 Encoder surface

Today there are two front doors and three copies of "an encoder on its own thread" (`encode/mod.rs:1279`, `encode/thread.rs:58`). After:

```rust
pub trait EncoderBackend: Send {
    /// One frame in, zero or more packets out. Blocks the encode stage only.
    fn encode(&mut self, frame: &Frame, force_idr: bool) -> Result<Vec<EncodedPacket>, EncodeFault>;
    /// In place, or says a replacement is needed. Never reopens inline.
    fn apply_rate(&mut self, bps: u32, maxrate: u32) -> RateApplied; // InPlace | NeedsReplacement
    /// A builder for a replacement at new dims, fps or rate, run off the frame
    /// path. `None`: this backend must rebuild on the stage's own thread (MF until it retires).
    fn spec_for(&self, w: u32, h: u32, fps: u32, bps: u32) -> Option<ReplacementBuilder>;
    fn adopt(&mut self, replacement: Box<dyn EncoderBackend>) -> Result<(), Refused>;
    fn facts(&self) -> &EncoderFacts; // cell id, input form in use and why, hw, rate_move
    fn stats(&self) -> EncoderWindowStats;
}
```

`libvpx` and `OpenH264` become backends, and `set_roi_hints`, `request_reference_invalidation` and `NoopEncoder` go. An open failure is a typed answer the pick handles. FR-70's make-before-break serves every rebuild backend, not just FFmpeg, so VP9's inline rebuild stalls end: 225 dims-rebuild lines in the week [M].

**The one loop.** This is what replaces 6,315 lines. Each comment names a behaviour from §2.2 that today has several answers.

```rust
loop {
    let plan = plan_rx.load();                          // one read per pass, no knob reads
    if sink.state().is_full() {                         // the gate moves BEFORE encode
        park_until_ready_or(plan.keepalive);            // capture stays latest-wins meanwhile
        continue;
    }
    let frame = match slot.take_until(now + plan.keepalive) {
        Some(f) => { last = Some(f.clone()); f }
        None => match &last { Some(f) => f.clone(), None => continue }, // the keepalive, one value per path
    };
    adopt_ready_replacement(&mut backend);              // never blocks: make-before-break
    apply_plan_if_epoch_moved(&plan, &mut backend, &mut builder); // rate, dims, fps, chroma
    let frame = overlay_and_scale(frame, &plan);        // lock overlay on every path
    let au = backend.encode(&frame, idr_due(&plan))?;   // a fault climbs the ladder, §6.9
    sink.submit(au, stamp_now());                       // wire stamp here, so age contains the wait
    stats.record(...);                                  // MediaWindowStats, one meaning per field
}
```

**The keepalive is not a constant to tidy.** The 60 ms on DC drains sparse input, so the last keystroke paints (`peer.rs:6572-6581`), and it clocks the polish loop (`docs/rate-control.md:841-843`). R8 keeps both, along with whatever FR-38 has landed by then (D14). It is also the largest measured cost on the hours: 16 encodes a second on a still screen, 6.9-8.9 Mbit/s on QSV against 0.20 on `av1_nvenc` (§3.5). And a keepalive encode can be in the way of a real frame (`docs/fr/FR-98-input-to-photon-budget.md:127`): 6.89 ms × 16/s is 11 % duty on `hevc_qsv`, about 0.4 ms mean and up to 6.9 ms on a keystroke; on `av1_qsv` 17 %, about 0.9 ms, up to 10.8 ms [reasoned].

### 6.5 Encoder and codec choice: one source of truth

Static rows plus a per-host overlay. Nothing else in the tree names a codec-backend pair.

```rust
pub struct CellSpec {
    pub id: CellId,                       // stable wire name, e.g. hevc_qsv:yuv420
    pub codec: Codec,
    pub backend: Backend,
    pub ffmpeg_name: Option<&'static str>,
    pub chroma: Chroma,
    pub input_forms: &'static [InputForm], // Cpu, D3d11Shared, IoSurface
    pub paths: &'static [MediaPath],       // Dc, Rtp, Recording
    pub rate_move: RateMove,               // InPlace | Rebuild { cost_ms, idr }
    pub describes: ColourDescribes,        // Full | Partial | None
    pub max_tier: TierLimit,               // highest proven, from §5.6; an FR-119 trial may raise it, within fps_deny
    pub factors: &'static [Factor],        // OS, feature, driver floor, needs a drop-in
    pub hw: HwTruth,                       // Hardware | Software | ByProbe
}

pub struct CellProof {                     // from the child probe, per (arm, cell)
    pub opened: bool,
    pub encoded: u32,
    pub decoded: Option<bool>,
    pub gpu: Option<GpuProof>,
    pub gpu_shared: Option<GpuProof>,      // R5's child: two devices, one keyed-mutex pool
    pub vui_reorder_zero: Option<bool>,
    pub last_fault: Option<Fault>,
    pub build: BuildId,
}

/// Runs after the transport is known. A session cannot bind what it cannot open.
/// `capture` is the prediction of §5.4, because no capture is open at session create.
pub fn pick(path: MediaPath, browser: &BrowserCaps, pref: EncoderPreference,
            capture: &CaptureFacts, table: &CellTable) -> Result<Binding, NoCell>;
```

| Reader today | After |
|---|---|
| Probe (`encode/caps.rs`) | Walks rows; writes `CellProof`; a dead child costs one cell (#3271) |
| Hello: `hw_encoders`, `codecs`, `transports`, `video_cells`, chroma | **Generated** from rows, wire unchanged. R9's gate is byte-identical against recorded hellos, the composition-baseline pattern. `data-channel-vp9-444` stays on the wire forever, and legacy labels render as a generated column |
| Pick (`signaling.rs:3492`) | `pick(path, …)`, after transport. W-1 PR 2 starts this |
| RTP bind (`peer.rs:13344`) | Derives from the row; a DC row gets its placeholder by rule, no row in common is the refusal |
| RTP open, DC dispatcher, DC open | One `open(binding, dims, fps, bps, input)` walking the rows `pick` chose, reporting each attempt |
| GPU plan (`gpu_input.rs:130`) | `input_forms` + `CellProof.gpu`, keyed by arm |
| Bench mirror (`encode/bench.rs:906`) | Calls the same `open`, so the "needs the same change" warning in `docs/testing.md` retires |
| Viewer (`videoCells.ts`, the rank) | Reads cells only; one rank (R13) |
| Denylists: `encoder_cells_deny`, `zero_copy_deny`, `fps_deny` | One predicate over `(name, chroma, input, fps)` every open calls. The keys and wire stay |

**A session proves a cell.** N16's summary names the `CellId`, the arm and the input form, with frames encoded and frames painted, into `remote_sessions`. So §5's statuses become one bounded query, `S` means a painted count above zero on a named build, and a cell going unproven is visible instead of waiting for someone to read logs. The private read that fed §2.1 is what this replaces.

The table also records what S7 found. H.264 `max_num_reorder_frames=0` is present on the four cells measured (`h264_nvenc`, `h264_amf`, OpenH264, MF), so prior art's 200 ms decoder hold does not bind them; the probe's proof adds one SPS parse, so the fleet table shows the rest.

**Probe bounds will move.** W-3's retry for slow hosts and #3271 change `caps.rs`'s probe bounds, so this design depends on the child's output and not on its bounds. The first R9 PR rebases on whatever they land.

### 6.6 Rate control

This FR does not redesign the law. FR-63's controller publishes the `Plan` once its flip criterion is fixed. FR-79's gate, FR-71's classifier and FR-62's per-backend `RateReconfig` stand. What this adds, each small:

- `rate_move` per cell. QSV's rationing survives, as a cost the controller reads.
- **The ladder extends above 25 M** (32, 40, 50, 65, 80, 100, 130, 160 M) and a replacement honours the `Plan`'s ceiling (`encode/aimd.rs:299`, `encode/ffmpeg/encoder.rs:2583`). This is cheap, and high value for the 28 % of sessions asking above 60, 2.8 moving hours. FR-63's B3 deletes that ladder, so the rungs land on the `Plan`'s ceiling if B3 has landed; otherwise on one table in `aimd.rs`, and FR-63's law carries the same ceiling.
- Maxrate in the heartbeat, and a cause-tagged IDR counter (R0).
- `keepalive`, `chroma` and a monotonic `idr_epoch` join FR-70's `Plan` (`encode/plan.rs:105`), so a keyframe ask cannot be lost in a republish. The plan stays `Copy`, with an epoch.
- `PlanKnobs` takes the `rate_plan` inputs it omits, so the frame path reads no knob at all.
- **The idle cut stays FR-38's (D14).** FR-98's decision 5 sets the order: keepalive bytes per window first (N3), then an A/B on cadence (`docs/fr/FR-98-input-to-photon-budget.md:199-201`). A design for the cadence [reasoned]: keep 60 ms until the frame is drained and polished, about 1-2 s after the last real frame, then back off toward RTP's 1 s, bounded by the viewer's 10 s watchdog. FR-38's "time to crisp not worse" guards it. It changes agent behaviour, so it lands after §7.1's "Not before" gate.

**The order, and a tension nobody had written down.** FR-70 says M3 → M4 → M5. FR-63's plan flips B2 inside `pre_encode_tick` with no M3b dependency. And R7 changes what B1 reads, because `send_wait` and age finally contain the DC wait. So if B2 flips first, its signal moves under it a month later. **Recommendation (D4): M3b after AC10, then R7, then one clean shadow week, then B2.** What it costs: B2 slips by about three weeks from the earliest date it could otherwise go. M3b's byte-identical acceptance still re-proves a law that B2 then replaces; that cost is accepted, because M3b is also what takes the frame path off the AIMD. If the 2026-11-06 read shows the controller is fine and the operator wants B2 first, R7 becomes a re-validation of B2 instead, with `dc_sink` as its switch. W-4 owns what that report can see.

**Relays carry 21 % of session-hours, about 4 moving hours, and are refused 60 fps by path class, not by measurement** (`peer.rs:10069-10074`). The controller should grant by measured capacity when one exists. D12 asks whether to plan that after B2.

### 6.7 Transport

```rust
pub trait PacketSink: Send + Sync {
    /// Non-blocking, from the encode stage between frames.
    fn state(&self) -> SinkState;                 // Ready | Full { since } | Closed(why)
    /// Takes the wire stamp. Never waits on the wire.
    fn submit(&self, au: AccessUnit, stamped_at: Instant) -> Result<(), Rejected>;
    fn wake_when_ready(&self, stage: std::thread::Thread);
}
```

**Choice, the one rule.** DC by default. RTP `<video>` only when the browser cannot WebCodecs the codec. H.264 first on RTP, and other RTP rows only where proven (W-1). Above 60 fps, DC only. A DC session keeps its silent video m-section, for a second reason now: Chrome gives a DC-only peer connection a 64 KB UDP receive socket, and only a video receive channel raises it (prior art finding 2; S6 confirms every DC session already has it, `useRemoteControl.ts:9938`, `peer.rs:572-575`, so there is no gain to chase, and the invariant goes in writing).

**`DcSink` removes the mutex.** The sink owns the channel, and the encode stage never locks it. It keeps today's effective depth, one on the wire and one queued, so lag does not change. Two things move: the gate moves before encode (take no frame while the sink is full; capture stays latest-wins, so the frame encoded next is the freshest), and the wire stamp moves to encode end, so `send_wait` and age contain the wait.

- **Thresholds tuned on hidden numbers need re-reading.** Kill switch `dc_sink`, compared over a week.
- **FR-79's `AgentStalled` needs a real discriminator in the same phase**, T2's "next window still blocked", or the 12:15 cut comes back.
- FR-65's one-line narrowing is superseded by this.

**`RtpSink`** holds what the RTP pump does inline (`write_sample_after_gap`, extensions, playout delay) on its own task, and REMB feeds the controller. RTP's value in this plan is deletion, 1,178 lines. It carries 55 of 711 sessions and 0.7 of 73.1 session-hours.

**`rc:media-plan`.** The missing message (§2.7). On the p2p control channel, so the server gains nothing and needs no change. Sent at start and on every change. It is additive, and old viewers ignore it. It sits behind a new `RpcCap` verb, matched by equality as every verb is:

```json
{ "type": "rc:media-plan", "epoch": 7,
  "transport": "data-channel-hevc", "codec": "hevc", "chroma": "yuv444", "cell": "hevc_nvenc:yuv444",
  "hw": true, "input": { "form": "cpu", "reason": "no_gpu_cell" },
  "fps": { "asked": 144, "granted": 120, "reason": "refresh" },
  "capture": { "arm": "dxgi", "form": "gpu" },
  "ladder": [ { "from": "dxgi", "to": "gdi", "why": "access_lost", "at_ms": 1234 } ] }
```

So a black canvas never again means "unknown": the viewer knows what it was promised, and can say so. The viewer replies with `viewer_hz` from a worker's `requestAnimationFrame`, so fps stops exceeding the panel.

As built by R2 (`docs/remote-control.md` §5.1h): the key is `t`, like every control message, not `type`; the plan adds `stopped: { why, detail }`, which §6.9's `Z` node needs and the sketch leaves out; and `viewer_hz` goes as its own message, `rc:viewer-hz`.

### 6.8 Recovery

| Event | Today | After | Bound |
|---|---|---|---|
| Decode error after the first frame | Worker stopped, 10 s watchdog [M 9.4-10.2 s] | A new decoder, because the error closed the old one and `reset` would throw; wait for a key, `rc:keyframe`, in place | ≤ 500 ms |
| Chunk gap | Gate not re-armed (`rc-vp9-444-worker.ts:465-474`) | Re-arms the gate, asks once | ≤ 150 ms LAN |
| Lost frame on ordered SCTP | Retransmit at RTO, floor 1 s; head-of-line stall | RTO floor lowered per association for RC only, because the vendored crate is shared with tunnels, and only where its arm reads clean: on a TCP-carried relay loss is queueing, and a lower floor would fire spuriously (R14) | measured first, on UDP and TCP-carried arms |
| Repeated keyframe asks | 9 rationers | Throttle with backoff, in one place, cause-tagged | ≤ one per 2 RTT |
| Capture lost | Five reopen sites, build-before-release | Stage: release, open, one notice; a ladder step | ≤ 1 s, or a named rung |
| Encoder fault | Ladder on FFmpeg, return on others | Next cell by the table; one notice | ≤ 1 s |
| Stage exits | Silent | `StageEvent`, `rc:media-plan`, session-level reconnect | at once |
| Stage stuck in a driver | Pump stall line | `stage_stuck`, session ends with a reason, thread counted. Three leaked and no live session: the supervised exit (§6.1) | ≤ 5 s |
| RTP with no pixels | `<video>` holds | `getStats` counters reach `rc:session.stats` (R11) | as DC |

RustDesk patches SCTP's RTO floor and drops cwnd, a trade-off (prior art §D). `mlweb` runs ordered + `maxPacketLifeTime` 500 ms, ≤ 16 KB chunks (prior art §D, one author's numbers). FR-17's stage C (unordered + a reorder buffer) stays default OFF: it needs lost-frame detection, gate re-arm and keyframe reliability, and IDR survival at 1 % loss is 0.5 % at 625 KB [reasoned, FR-17]. Lifetime-limited ordered DC is the cheaper cousin and stays a spike (S5).

**A candidate after §7.1's gates, not R1's work (2026-11-02).** Let a recovery's ask past the agent's `MIN_KF_GAP`. R1's production read met ≤ 500 ms in 18 of 22 Chromium rounds, and three of the four over it waited out that gap after a key frame had just gone out (§13). The first row's bar stays as written, and AC3 stays partly met until a read on a real GPU. The gap was set in rc.217 because bursts of IDRs fed the backlog they were meant to clear, so a bypass has to bound the asks it lets through. The row above on repeated asks is where it belongs.

### 6.9 A fallback ladder that is seen

```mermaid
flowchart TD
  A["GPU form"] -->|"reason: rotation, fp16, cpu_frames, adapter_mismatch, open_failed, denied, cross_adapter:step"| B["CPU form"]
  B --> C["hardware cell"]
  C -->|"open failed, fault"| D["next hardware cell for the path"]
  D -->|"none left"| E["software cell: libvpx on DC, OpenH264 on RTP"]
  E -->|"nothing opens"| Z["Stopped: session says why, and ends"]
  F["DXGI GPU"] --> G["DXGI CPU"] --> H["DXGI scrap"] --> I["GDI"] -->|"nothing"| Z
  X["DXGI cross-adapter, R17"] -->|"a refused step, a fence not in time, the pair changed"| G
  J["WGC"] -->|"error or 2 s timeout"| H
  K["asked fps"] -->|"refresh, unproven, constrained, cell max_tier"| L["granted fps"]
```

Every arrow writes one entry in `rc:media-plan.ladder` and one counter in `MediaWindowStats`. Nothing logs "hardware" for a software MFT. A session that climbs back says so too (DXGI after a lock edge, or R17's route a few seconds into a session, once its proof passes: D19).

### 6.10 Observability

Fleet reads stop scraping logs. One struct is the source; the heartbeat line and the session summary are generated from it, so a field cannot mean two things.

```rust
pub struct MediaWindowStats {
    pub window_ms: u32,
    pub cell: CellId,
    pub capture: CaptureBackend,
    pub input: (InputForm, Option<InputReason>),
    pub fps: FpsWindow,            // target, granted, reason, encoded, keepalive, superseded
    pub stage_ms: StageHistos,     // wake, capture, handoff, convert, encode, enc_latency, sink_wait: log buckets, not means
    pub bytes: ByteWindow,         // written, keepalive, keyframe, maxrate, target
    pub idr: IdrCounts,            // by cause
    pub rate_moves: RateMoves,     // in place, rebuild, cost
    pub drops: DropCounts,         // backpressure, gate, superseded
    pub ladder_steps: u32,
    pub viewer: Option<ViewerWindow>, // age, arrival histogram, decode, paint, freezes, recovery
}
```

Histograms rather than means, because a p99 over 1 s at 120 fps is about one sample (N10) and N16 needs folds. Each field is additive on the wire, absent meaning not counted, never zero (FR-132's pattern). It has to be, since today a bad read rarely reaches anyone: viewer-side freezes are not in the database at all (§2.1).

### 6.11 High-refresh pacing, up to 144

| What must hold at 120 and 144 | Today | Who delivers it |
|---|---|---|
| Serial work gone from the period: each stage alone ≤ 7.5, 6.25 ms at p90 | Sum must fit; readback in series on pull arms | R4b |
| Wake ≪ a period | 2 ms poll on `Ok(None)` (`peer.rs:8132`), 29 % of a 144 period | R5 (DXGI), R12 (macOS wake) |
| Slot-first gate everywhere | Built for WGC above 60 (`capture/gate.rs:65-71`), legacy below, none on DXGI | R4b's cadence; `CAPTURE_GATE` retires in R12 |
| High-resolution timer on the capture stage | `timeBeginPeriod(1)` process-wide | R12 |
| Thread priorities | None on any OS [R] | **Measure first** (S4); `SetGPUThreadPriority` and D3DKMT realtime classes excluded on a fleet (D7) |
| Encode fits the cell | NVENC split + pin stay (FR-119 §4.12, §4.16). QSV has no measurement above 60, and at 12.3 ms it cannot do 120 at 1080p | `max_tier`, the highest tier proven: that session's SLO is 60, honestly. An FR-119 trial on a faster host (`encode/frame_rate.rs:326-328`) may raise it, within `fps_deny`, so "unknown" and "cannot" stay different things |
| Coalescer under a period | 8 ms is one period at 120, over a period at 144 | Time-based gap per tier (R12), read by N4 |
| Send queue bounded in time, not frames | depth 6 = 50 ms at 120; `direct_queue_ms` 150 = 18 frames | R7 + the `Plan`'s lag bound |
| Rate ceiling above 25 M | 25 M ladder top | R12 |
| Keyframes absorbed | ~625 KB blocks 72 ms: 8.6 periods at 120 | Measure in N12; intra-refresh is FR-17's. Not committed |
| Viewer cap by panel | A 60 Hz viewer can ask 144 | `viewer_hz` (R2) |
| Main thread out of the path | 690 `postMessage`/s at 90 Mbit/s | R3 |
| Decode thresholds in time | `STRAGGLER_WINDOW` 64, `MAX_PARTIAL_FRAMES` 3, 240 pending, MC 60 fps | R3 |
| Paint paced by the display | Paints in the output callback, no rAF; `desynchronized` never verified; `fps` is decode rate | R3: read `getContextAttributes`, N13 counts overwritten paints |
| VideoToolbox's real cost on a timer | 0.12 ms is not the encode; `LOW_DELAY` unset [reasoned] | R0 N8; R12 sets the flag behind a switch |
| The host panel ≥ the tier | Only neo16 (240 Hz) and the MacBook (120 Hz) | `refresh` refuses otherwise; correct |

The default dial and tier work stay FR-119's. Default-on above 60 follows its criteria, proven under R12.

### 6.12 The viewer

- **One DC worker.** `rc-hevc-worker.ts` and `rc-vp9-444-worker.ts` share 573 code lines (89-95 %). Merge them and keep `classifyCrop` for all codecs.
- **The DC moves into the worker** where it is transferable. The viewer creates the channel (`useRemoteControl.ts:8307`, `:8576`), so it can transfer in the same task. Main-thread relay stays as the fallback, and a stored switch turns it off. That removes the hop and one of three copies per frame. Not measured here; R3's RED reads `fwd` p95 and long tasks.
- **Measure at arrival, beside the old reading.** `queueMs` stays as it is, because the live law and FR-63's shadow read it on every DC session and the viewer rolls with no agent release (§4.2). A new field carries the arrival reading, and FR-63's B2 chooses. Thresholds become time-based, and `decoder_hw` is reported.
- **One rank** reading cells only, one `decodes(codec, chroma, profile)` shared with the picker, and the `<video>` path's stats reach the agent.
- **Retire `rc-webcodecs-worker.ts`** when its reach reads zero; it is gated off on Chromium ≥ 148 anyway.

### 6.13 Invariants that bind every phase

- A WebRTC peer MUST be `close()`d. Dropping it frees nothing. A stage that ends a session calls it through the controller.
- A probe runs in a child, and a form no child has opened never opens in the daemon. Two devices is a form of its own (`gpu-shared`, §6.3).
- A gate applies at every entry point, or it is a courtesy. A probe proves an open; only a session proves a cell.
- `data-channel-vp9-444` stays on the wire forever. Hello fields are generated, never renamed. Unknown cells and verbs are ignored, and `RpcCap` matching stays equality.
- VP9 has no 4:2:0 fallback on a rejected 4:4:4 open: the viewer configured profile 1, and a mismatch is a blank canvas. HEVC and H.264 fall back and report the truth.
- Never flush an FFmpeg encoder that took no frame. MF candidates end when the cascade ends, never between adapters. A VAAPI device opens once per process.
- The encoder's thread is the thread: MF COM affinity and QSV sessions stay on the encode stage, never `spawn_blocking` per frame.
- The server coordinates and never carries plaintext. Nothing here adds a data path through it: `rc:media-plan` is p2p, and the session summary carries counters only.
- A corporate laptop or an office desktop gets no `roomler exec`. Every proof on those classes reads `agent_logs` or asks a person.

### 6.14 Alternatives considered

| Alternative | Why it lost |
|---|---|
| Big-bang rewrite | The daemon updates itself across a fleet as SYSTEM or root; no intermediate state would be shippable, and cells have to be re-proven in the field one at a time (§7.1's delete gate) |
| Three pumps with shared helpers | Keeps three answers and serial throughput. FR-65 and later fixes prove that a helper reaches one copy at a time |
| One media thread for capture and encode (FR-70's words) | No pipelining: stays at 1 / (capture + encode). Refined into two stages |
| libwebrtc on the agent | Has a pacer, GCC and dcSCTP, and would answer §6.8 by construction. Binary size and a fleet-wide risk across every OS, cost above L. Revisit if SCTP tuning fails (R14) |
| RTP-first | 64 Hz metronome on the transform, no path above 60, and 99 % of session-hours are already on DC |
| WebTransport | No NAT story, and a relay would see plaintext, which violates the invariant [prior art §H4] |
| RTP + script transform + WebCodecs | 64 Hz hold, and gated off on current Chrome |
| Video in fake-Opus RTP | A hack; no gain over DC |
| One device + floor (W-1's) | Kept as the fallback. Costs 1-2 ms mean and lock tails |
| `WaitForVBlank` or `DwmFlush` paced polls | Unmeasured under SYSTEM, a phase race against the desktop's present |
| DXGI GPU-preference hook (Sunshine's MinHook) | EDR risk on corporate laptops, and it does not give the dGPU anyway |
| Cross-adapter copy now (`CrossGpuBridge`, D3D12 COPY queue) | 7 sessions. S2b then measured it on neo16 at 120 (2026-12-02): 5.55 ms p50 from the acquire to a texture NVENC can take at 119.9/s, 2.55 at the 5090's Gen4 link, 0.38 ms of CPU a frame and none of the Radeon's 3D engine. That is about 5 ms a frame better than today's CPU path at today's load and about 10 in #4769's field [M #4784]. **No longer lost:** D5's answer is B, to build it (the operator, 2026-12-02), and R17 builds it (§6.3) |
| User-token WGC helper for attended hybrids under SYSTEM | Cost L, and today's arm already works for the class; deferred. S2b costed it at about five PRs and an EDR canary, against about three for the cross-adapter copy, and it never covers the lock screen, a secure desktop or a machine nobody is signed in to. WGC with its pool on the 5090 delivered 118.5-119.7/s at 120: about even with that copy at the 5090's Gen4 link under full-window motion, 3-4 ms ahead on a small change, and DWM's CPU 19.6-33.7 points of a core higher [M #4784, 2026-12-02; the comparisons are estimates on one clock]. D5's answer (B, 2026-12-02) keeps it deferred: an FR of its own later, only if a session read shows that the small-change latency matters (§11) |
| A ring of staging textures for R17's CPU path (S2b part 2a's pick) | It delivers the previous frame, one period late, because its wait moves into the next acquire. At 120 under the heavier desktop load it held 99-103/s, where the COPY-queue readback held 119.9/s on the frame just acquired [M #4784, part 2b]. R17's `copy_readback` takes its place |
| Other ways into D3D12 for the duplicated frame | None delivers a frame. D3D11On12 over a DIRECT queue gets `DXGI_ERROR_ACCESS_LOST` on every acquire, and over a COPY queue does not open. DXGI refuses D3D12 objects for a duplication (`E_NOINTERFACE`) or faults inside. `MapDesktopSurface` is unsupported while the image is not in system memory, and the legacy shared handle is refused [M #4784, part 2b]. The surface's NT-handle shared open is the one that works (§6.3) |
| Media worker process per session | Would isolate a hung driver and is the only real answer to `stage_stuck`. Cost L, out of scope; its own FR if `stage_stuck` reads non-zero |
| NVENC async pipelining | Encoder queues could beat 1 / max(stage), but latency grows with queue depth. Spike S12 |
| Keep MF on RTP for hardware | No MF hardware winner in 7 days [M]. Keeping it keeps async-MFT, COM and colour defects for one cell |

### 6.15 Prior art, from source

Cloned and read at the SHAs below. Numbers from `mlweb` are one author's and used for ranking only.

| Source | What this design takes | What it does not take |
|---|---|---|
| `LizardByte/Sunshine@c31fa9a` | Capture-owned pacing, a capture, encode and send thread split, single-slot latest-wins (`safe::event_t`), two D3D11 devices with keyed mutex NT handles, encoder on the panel's adapter, one encoder struct with proof by encoding (`display_vram.cpp`, `display_base.cpp:320-337`) | No child probe (Roomler's is better). No congestion control or in-place rate: built for LANs. No CPU-to-hardware path on Windows, which Roomler needs. A MinHook on DXGI |
| `linckosz/moonlight-web@bf59540` | The closest shipped architecture: capture, zero-copy encode, SCTP DC, WebCodecs, canvas. `FrameCadence`: first present at or after each tick, holding costs 5.4 ms mean and 17 ms p99 [its numbers]. Silent video m-section. `<video>` through a track generator costs 35-45 ms | Its specific tuning is unverified here, and some line ranges were not checked |
| `moonlight-stream/moonlight-qt@1ced9dd`, `moonlight-common-c@f050b13` | Pacing lessons: freshest frame first; judge the decode queue as time; IDR throttle; RFI on Windows decoders, not Apple | Raw UDP, FEC and installed clients do not fit a viewer with nothing installed |
| `rustdesk/rustdesk@23e5bb4` | RTO floor patches as an option | cwnd removal: a trade-off this plan does not take without a netem read |
| `selkies-project/selkies@9e0d8e7`, `m1k1o/neko@22e35dd`, `MrCreativ3001/moonlight-web-stream@7b98214` | Comparison for the viewer paths | |
| chromium, webrtc source (commits cited in prior-art notes on the private issue) | 64 KB UDP socket on DC-only, the 64 Hz transform metronome | |

Licence: Sunshine and Moonlight are GPL-3.0. This spec takes ideas and cites lines, and no code is copied.

## 7. Migration

Phase ids are stable names, because the ledger's `phase` column uses them. Their numbers are not the order: §7.3 is. Weight is in hours and moving hours of interactive use (§2.1). The population is small, so a different mix would change the order, and N16's cell summary is what will show it.

### 7.1 Rules every phase obeys

**Shape.** One or two PRs, each shippable alone, plus at most a one-line default flip. A phase that needs more splits. Each PR burns its ledger rows in the same commit (§4).

**RED first, in the field.** The phase's field proof runs on the release then current and reads red before the PR merges, and both runs go on the FR issue. CI green is not a result.

**Three steps for anything that changes what an agent does.** (a) Merge with the new path off by default and on for canary hosts. (b) A one-line flip once the canary reads clean, on the arms the phase has read (§7.5): an arm nobody has read stays on the old path by a per-arm default, or names an owner. (c) A delete PR, on the gate below. Step (c) is part of the phase, because that is where the lines go. The old path stays until then. So every step can be undone except the last, and the last runs only on a zero.

**The delete gate.** "One release with no use" would be about 6 hours here: 30 agent releases in 8 days is a mean of 6.4 h [M tags]. So a delete needs all of these.

- **Time.** 14 days since the flip.
- **Traffic.** At least 20 moving hours on the new path since the flip [reasoned: about a week of today's moving hours], or, on a path that never gets there, the forced sessions below.
- **No use.** No switch use, and the phase's counter reads zero.
- **Proof, for R8 and R11.** Each cell that read `S` in §5 is named with a session on the new path (N16's painted count, on a named build), or is downgraded on a list the operator signs. After R8's delete every FFmpeg and libvpx cell runs a new loop, and the updater cannot go back.
- **Forced sessions.** RTP H.264 on `<video>` on each OS. VP9 on the two VP9-only Linux hosts. R17's route on neo16 under SYSTEM, in each state of its table (§6.3). RTP is 0.7 h a week and VP9 0.9 h, so without these a zero means nothing.

**Two temporary configuration keys.**

- **`rc_media_legacy`, pushable.** A list in `DesiredConfig`, the shape of `fps_deny` (`crates/remote_control/src/models.rs:2967-2981`, `agents/roomlerd/src/remote_config.rs:308-332`): a blank push clears it, and entries match by equality, never by prefix. It can only send a session back to the old path, which is why `MANAGE_AGENTS` is enough (FR-132 decision 1).
- **`rc_media_canary`, local only.** The same list shape, not in `DesiredConfig`. Turning a new path on stays a decision made on the device or by a release, as FR-132 decided for `zero_copy`.
- **Precedence.** `rc_media_legacy` beats `rc_media_canary`, which beats the built-in default.
- **Live, no restart.** One read site, at session open, which is the reason `exec_enabled` is live (`agents/roomlerd/src/remote_config.rs:11-19`, `:246`). A session never changes path mid-flight. So a push reaches a connected device through FR-132 P1b's nudge (#3242) and applies from its next session. Without that nudge a deny sat undelivered on an online laptop for 71 minutes [M FR-132 §8], so #3242 is a precondition of Wave B. Every precedent media key is `needs_restart` (`agents/roomlerd/src/remote_config.rs:308-369`), so this is new plumbing: a holder like `exec_enabled`'s, carried through `adopt_local` (`.claude/rules/networking.md:168`), about 1 day in R0. These keys never go through config fallbacks, because `encode/caps_cache.rs:196-210` hashes those and a push would re-probe at the next start.
- **Which row on a Mac.** The pump runs in the worker, with a file of its own (`docs/remote-config.md:498-501`, `agents/roomlerd/src/delegate.rs:5-8`), so a push goes to the worker's row. Most Mac hours are there.
- **Reach limit, measured.** A device that has not opted in with `remote_config_enabled` refuses every push (`docs/remote-config.md:41-51`), the default is off (`crates/agent-core/src/config.rs:2867`) and the server can never set it. Of the 37 agents seen in the 7 days to 2026-11-02, **4 have ever been sent a push, all `noop`.** `noop` is sent only past both gates (`signaling.rs:5046-5053`, `:5065-5075`, `:5088`), so those 4 are primary and opted in [M, R]. **The other 33 were never asked:** an empty row gets no frame (`crates/modules/fleet/src/socket.rs:392-393`, `:415-421`), and 16 of them carry the default `revision: 0`, so a `rev` existing is not a push. Silence says nothing, and the prior is "refuses". **Of the 7 online QSV hosts 1 is proven, the corporate laptop of FR-132's AC2, which has no `hevc_qsv`. Of the 5 `hevc_qsv` hosts, none.** The MacBook is opted out on purpose by its owner. On a device that refuses, the switch is a person at the device or a forward release. How corporate and office hosts opt in is D17. **The push drill, 2026-11-08 (§13):** of 10 devices asked, 3 took the push end to end: the dev box, the opted-in corporate laptop and one office desktop on `hevc_qsv`. The other 7 refused, the MacBook among them.
- **The push drill, in R0.** R0's field step proves the push end to end on one host per class and records who answered. The operator pushes, since it edits production config. Its traps are measured. Never drill with a blank `zero_copy_deny`: blank clears a device's own local deny at its next restart. Use R0's new key, on R0's build only, since an agent without the key would ignore it and still report `noop`. Compare `rrev` with `rev`, because a report is last-write-wins, and read `applied` only after P1c. A cleared form is never delivered (rows at rev 3 / rrev 2 and rev 6 / rrev 5), so "blank" must be sent as `Some("")`.

| `rc_media_legacy` entry | Sends a session back to | Phase | Retires when |
|---|---|---|---|
| `stats` | today's heartbeat, no window struct | R0 | the delete gate |
| `media_plan` | no `rc:media-plan` sent | R2 | the delete gate |
| `capture_wait` | the DC pumps' own sleeps | R4a | #3275's delete |
| `capture_stage` | the raw capturer on the pump's clock | R4b | R8's delete PR |
| `zero_copy_shared` | one device and W-1's floor | R5 | one clean fleet week per cell |
| `dc_sink` | the mutex and the old wire stamp | R7 | R8's delete PR |
| `sctp_rto` | today's RTO floor | R14 | the delete gate |
| `encode_stage` | the old pump for that transport | R8 | R8's delete PR |
| `cell_table` | the old readers | R10 | R10's delete PR |
| `rtp_sink` | `media_pump` | R11 | R11's delete PR |
| `recording_door` | a recording opens through the old doors | R11b | the delete gate; the doors go with it, in R15 |
| `high_refresh` | today's ladder and gate | R12 | FR-119's default-on criteria hold, then the delete gate |
| `cross_adapter` | today's path on the AMD panel + NVIDIA class under SYSTEM: GPU frames on the panel's adapter, which NVENC refuses (`adapter_mismatch`), and the CPU path | R17 | the delete gate, on forced sessions on neo16 if the class's moving hours stay short of 20; the delete takes the class's GPU frames on the panel's adapter with it |
| `copy_readback` | D3D11's `CopyResource` and `Map` on the SYSTEM-context DXGI arm | R17 | one clean fleet week per panel-adapter vendor; `Map` stays as the fallback for a refused proof, an FP16 desktop and the scaled readback |

**Entries depend on each other.** R8's loop needs a capture stage and a `PacketSink`, so not every combination has a path. An old-path entry forces the others that need it.

| Entry | Also forces |
|---|---|
| `capture_wait` | `capture_stage`, `encode_stage`, `high_refresh` |
| `capture_stage` | `encode_stage`, `high_refresh` |
| `dc_sink` | `encode_stage`, `high_refresh` |
| `encode_stage` | `rtp_sink` |
| any other | nothing |

An implied entry appears in `rc:media-plan`. A canary entry whose requirement is on the old path is refused and logged. A unit test walks every combination.

Viewer switches are stored per browser, following `roomler-rc-*`: `roomler-rc-decode-recover`, `roomler-rc-dc-worker`, `roomler-rc-rank-legacy`.

**Rollback, plainly.** The updater moves forward only: an older signed artifact is refused by design [R `docs/code-signing.md:329-339`]. So an agent phase rolls back by the switch at once where it reaches, then a forward release with the default flipped back. **On the classes holding most hours the real switch is a forward release,** since no `hevc_qsv` host has been shown to take a push (above). That release is quick: thirty agent releases went out in the eight days to 2026-11-01 [M tags], and 25 of 31 agents were on 0.4.195 about 4.3 hours after it was published [M]. The other 6 are older builds, so a phase cannot count on a release reaching every host. A viewer phase rolls back by promoting the previous image, or per browser by its stored switch.

**Version skew.** The viewer rolls in seconds and agents over days. Every viewer phase works against every agent in the field, every agent phase against a viewer that ignores unknown messages, and every wire change is additive (§6.13). Heartbeat fields are appended and never renamed, because `scripts/rc-shadow-report.cjs` and FR-70's reads parse those lines.

**A ratchet, so the debt stops growing while it is paid.** `encode/**` grew ×2.7 in 8.5 weeks (§2.8), and a migration loses to that. R0 adds one CI check, `scripts/rc-media-ratchet.sh`, with a baseline file. The number of knob reads in the media path and the lines in each pump may only fall, unless the PR raises that count's line in the baseline file (`scripts/rc-media-ratchet.baseline`) and names on that line the ledger row it adds and when that row retires. A fix that must touch a pump before R8 goes through this check.

**Not before.** No agent-behaviour phase lands before FR-70 AC10's read (no earlier than 2026-11-04 17:04Z) and the start of the operator's FR-63 read (it must start before 2026-11-06 14:21Z). R0 and the viewer phases may land sooner, since they change neither read's numbers. R0's fields only add to the lines those reads parse. For R3 that holds because its arrival reading is a new field and `queueMs` stays, and R3's proof reads rate to show it. R2's message may land sooner too, while its grant cap, the one agent-behaviour change in Wave A, rides after the gate.

### 7.2 In-flight work: what this plan does with each

| Item | Treatment | What that means here |
|---|---|---|
| FR-70 | **Build on** | The planes stand. M3b stays FR-70's phase and is listed as R6 for order only. "Media thread" is refined into two stages (§6.1) |
| FR-98 | **Build on** | L4 is the end-to-end instrument. C7 is issue #3275 and is R4a here, with its own acceptance criteria unchanged. Its open decision 5, what the keepalive costs (`docs/fr/FR-98-input-to-photon-budget.md:127`, `:199-201`), goes with FR-38 (D14) |
| FR-38 | **Build on, resumes now (D14)** | Its goal, ≤ 0.2 Mbit/s on a still screen, is met on `av1_nvenc` and missed by ×34-45 on QSV. P0's bisect and P0b's QP telemetry are open. R8 keeps what it lands and must not lose the drain |
| FR-63 | **Build on, order stated (D4)** | [FR-148](FR-148-path-measured-plan-follows.md) (#3953) superseded FR-63 on 2026-11-16: B1b's read is FR-148's AC5, in its P0, and B2 and B3 are its P5. Where this plan names FR-63's read, B2 or B3, it means those. This plan asks that R7 land before B2, and R8 does not wait for B2 past D4's date |
| FR-62 | **Build on** | A4 stays FR-62's, after B2 plus one release's soak, as its sequencing already says |
| FR-118 | **Amend §4.3** | "One device, shared" becomes two devices per cell, by proof (R5, D2). Its `FrameData`, proof child and deny stay, and R5 adds a `gpu-shared` child beside its `gpu` one |
| FR-119 | **Build on** | The grant, split and clock pin stay. Its dial and default-on stay its own, and R12 delivers what its criteria need |
| FR-132 | **Build on, order changed for one class (D2)** | Its decisions 5-8 stand. P1b (#3242) is a precondition of Wave B, P1c (#3283) makes a push's report true, and P1d (#3284, held to 2026-11-04 17:04Z) puts `encoder`, `capture` and the input form on `rc:session.stats`. N16 extends that struct and does not build a second, so R0 rebases on #3284. Decision 6's QSV canaries are CORPLAP-1 and CORPLAP-3, each with a CPU week first, so field time is up to 21 days, and CORPLAP-3 has no `hevc_qsv`. So the one `hevc_qsv` canary, with about 5 % of the cell's hours and its GPU unread, does not represent the class holding the rest. Decision 9 is decided: hold, as D16 recommends (FR-132 §6, recorded 2026-11-02, open to being overturned). Its other flips do not wait for R5 |
| FR-130 | **Leave alone** | The table records colour facts and changes none |
| FR-77, FR-78 | **Build on** | `CellTable` absorbs the matrix. The denylist's keys and wire stay |
| #3272 (W-1: #3274, #3278, #3279) | **Build on, lands first** | Treated as released before any agent phase here. Its `next_frame` contract and `capture/pace.rs` are R4a's and R4b's base. #3278's RTP read is D3's input |
| #3245, #3256 | **W-1 fixes, the table generalises** | #3279 stops RTP binding a codec it cannot open. R10 makes that class impossible by construction |
| #3257 | **Answered by retirement** | MF leaves in R10, if D3 says so |
| #3267 | **Done, rebased over** | #3271 merged as `0e3186e40`. W-3's PR #3277 and its retry for slow hosts change `encode/caps.rs`, so R9's first PR rebases on them. The design depends on the child's output and not on its bounds |
| FR-65's one-line narrowing | **Supersede** | R7 replaces it with a discriminator and an honest wait |
| FR-17 | **Leave alone** | Stage C stays default off. S5 asks about its cheaper cousin |
| FR-74 P5 | **Moves with the controller** | No separate work here |
| FR-16, `roomler-rc-bench` | **Build on** | Levels and the bench stay. N0 brings the outside scripts into the repo |
| FR-22 | **Leave alone, it owns a row** | §3.5's first-frame row is FR-22's. Its part 5, killing a half-open control socket in seconds, is proposed and not built. N16 reports `ttff` by cell |
| FR-28 | **Build on, a new FR beside it (D15)** | Its lever table already names "an RC session survives a control-WS loss" as a new FR (`docs/fr/FR-28-derp-drain-on-pod-roll.md:116`), and S19 reads that lever at 10 sessions a week. Its other levers, a flat redial on a 502 and a pre-pull, put a reattach near 3 s and do not save the session |
| FR-112, FR-121, FR-128, FR-134 | **Leave alone** | Carriers and host health under or beside this path. R14's setting is per association and does not touch them |

### 7.3 The sequence

```mermaid
flowchart TD
  subgraph A["Wave A: reads and the viewer. R2's grant cap is its one agent change, and it rides after the gates"]
    R0["R0 instruments, keys, ratchet, push drill"]
    WK["R0's first week: decides B and C together (D13)"]
    R1["R1 viewer recovery"]
    R2["R2 rc:media-plan, viewer_hz"]
    R3["R3 one DC worker"]
    R9["R9 CellTable, derive only"]
    Q["FR-132 P1b, P1c, P1d, P2; flips by cell: hevc_videotoolbox, av1_nvenc on WGC, av1_qsv"]
    S13["S13 two devices on Intel"]
  end
  subgraph O["Beside Wave A: other FRs' work"]
    F38["FR-38, the idle cut (D14)"]
    FE["A new FR: a session survives a control-socket loss (D15)"]
  end
  subgraph G["Gates"]
    W1["W-1's PRs released, read clean"]
    AC10["FR-70 AC10 read"]
    B1b["FR-63 read started"]
  end
  subgraph B["Wave B: capture, the sink, relays"]
    R4a["R4a FR-98 C7"]
    R4b["R4b StagedCapture, CPU form"]
    R5["R5 gpu-shared child, two devices"]
    HQ["hevc_qsv, h264_qsv flip: FR-132 decision 9, then R5 or a read of the floor (D2)"]
    M3b["R6 FR-70 M3b"]
    R7["R7 DcSink, mutex out"]
    SW["one clean shadow week"]
    B2["FR-63 B2, then B3"]
    R14["R14 SCTP for frames, only if its RED reads"]
    R17["R17 cross-adapter copy and COPY-queue readback (D5 = B)"]
  end
  subgraph C["Wave C: one loop, one table, the deletions"]
    R8["R8 EncodeStage, VP9 pump gone"]
    R10["R10 readers flip, MF gone (D3)"]
    R11["R11 RtpSink, media_pump gone"]
    R11b["R11b recording moves, the two doors gone"]
    A4["FR-62 A4"]
  end
  subgraph D["Wave D: above 60, the viewer's rank, the rest"]
    R12["R12 high refresh"]
    R13["R13 one rank, transform worker gone"]
    R15["R15 remaining deletions"]
    R16["R16 docs, close"]
  end
  R0 --> WK & R3 & Q & R4a
  W1 & AC10 & B1b --> R4a
  AC10 --> M3b
  WK & R4a --> R4b
  WK & S13 --> R5 --> HQ
  WK & M3b --> R7 --> SW --> B2 --> A4
  R7 --> R14
  R4b & R7 --> R8
  B2 -.->|"preferred, with a date"| R8
  R9 & R8 --> R10
  R8 & W1 --> R11 --> R11b
  R4b & R7 --> R12
  R5 -.->|"hosts on the GPU form"| R12
  R4a --> R17
  R4b -->|"PR 3: its stage takes landed frames"| R17
  R2 & R3 --> R13
  R10 & R11b & R13 & R12 --> R15 --> R16
```

**Why this order, and where it departs from the numbers.**

1. **R0 leads, and its first week is the gate (D13).** Every later RED reads it, and N0 to N3 give the first input-to-paint above 60 for about 1.5 days of code plus field time. That week also replaces the weights this order rests on with N16's, and the push drill says who can be rolled back.
2. **`hevc_qsv`'s proof runs, its flip waits (D2).** The cell holds 46.9 h, and 43.9 of them are sparse. On a keystroke's frame FR-132's flip saves about 2-3 ms there [reasoned]. It also puts that population back on the poll floor, away from R4a's real wait, with a 0.6-0.9 s reopen at a lock edge. An earlier draft had all FR-132's flips wait for R5. The next, reading session-hours alone, sent `hevc_qsv` first. Moving hours reverse that for this cell and `h264_qsv` only: `hevc_videotoolbox`, `av1_nvenc` on WGC and `av1_qsv` hold most of the motion and go as FR-132 decided.
3. **R4a leads Wave B, for that same population.** About 1.9 ms off every real frame in both modes [reasoned, #3275], fewer polls, and no person needed: 54.1 h and 9.3 moving hours off macOS.
4. **R4b is justified by what it does, not by hours.** By the rate rule it reaches about 1 moving hour (§2.3). It earns its place by the reopen fix (15 of 16 reopens fell to GDI), the contract, and being what R8 and R12 stand on. R5 needs S13 and the `gpu-shared` child, and its reach today is 2.1 moving hours. It does not need R4b in code, since the DXGI arm already has a private thread, so if S13 reads yes while R4b is in review, R5 starts then.
5. **M3b, then R7, then a shadow week, then B2 (D4).** R7 moves what B1 reads.
6. **R8 follows R4b and R7, prefers to follow B2, and does not wait past a date.** Following B2 lets a regression be attributed to one of them, and it buys nothing else. B2 has an open design question (`docs/fr/FR-63-one-delay-based-rate-controller.md:324-335`: every direct session would open near 2.5 Mbit/s), and neither M3b nor B2 has an estimate. So if B2 is not live four weeks after R7's shadow week ends, R8 proceeds on the governor and B2 lands on the new loop. Otherwise the program could sit at its peak, three pumps with new stages beside them, for as long as FR-63 takes.
7. **R14 is conditional.** Relays are 14.9 h, about 4 of them moving. Its RED is read on UDP and on a TCP-carried bufferbloat arm before it is committed (§6.8).
8. **R12 runs in the second lane during B.** It reaches only 3.3 h, 2.8 of them moving, but the request names those tiers, and the people asking are the people using it. Nearly all of it sits in the capture stage and the ladder, so R8 does not fight it.
9. **R11 last among the deletions, R11b with it.** RTP is 0.7 h, so it earns its place by deleting 1,178 lines and nothing else. It must still happen, or the third pump stays and the contract has an exception.
10. **R17 rides beside Wave B.** It needs no code of R5's, and its PR 1 and PR 2 need none of R4b's, so they can go now. PR 3 lands after R4b, because it opens R4b's stage to landed frames, and that stage is what carries 120 at the 5090's Gen2 link (§6.3). It reaches 7 of 711 sessions, the dev box among them, for about three PRs (S2b part 2c). `copy_readback` reaches the SystemContext arm, 319 of 711 sessions by arm (§2.1), wherever its proof passes.

### 7.4 Phases: what each ships, whom it reaches, what it costs

Sizes are changed lines in a PR, S ≤ 300, M 300-1,000, L 1,000-2,500 (§7.6). Days are one engineer who knows this repo, red-first check included, field runs excluded. Field is calendar time for reads and soak.

| Phase | PRs, size | Days | Field | Reach: hours, moving hours | Expected gain | Ledger rows it burns |
|---|---|---|---|---|---|---|
| **R0** Instruments, `MediaWindowStats`, N0, N2, N3, N7-N12, N16 on P1d's struct, `dc_lock_ms`, maxrate, cause-tagged IDR, both keys behind a live holder, the push drill, ratchet | 2, M + M | 15 | 1 week | all, 23.3 | None directly. Turns most of §3.4's unknowns into numbers, says who a push reaches, and ends log scraping | 66 |
| **R1** Decode error recovers in place, gap re-arms | 1, S | 1.5 | 2 days | DC 71.2, 23.3 | Recovery 9.4-10.2 s → ≤ 500 ms. It may rarely fire: the counter read 2 of the 107 sessions carrying it, 2.7 h, in a window where FR-132's AC3 forced errors, so the natural count may be zero [reasoned]. R0's first week reads it. It stays, at 1.5 days | 2 |
| FR-148 P4b-6 (#4626): R1's gap rule moves into the viewer's frame order | FR-148's own | FR-148's | FR-148's | DC framed sessions; its rule 3 under `video_deadline = on` alone, a lab lever | The gap rule, and its exception for `video-deadline`, now live in the frame order between the per-channel assemblers and the gate (`ui/src/workers/rc-frame-order.ts`, [remote-control.md §11.20.1](../remote-control.md#11201-the-viewers-half-an-assembler-per-channel-and-the-frame-order-fr-148-p4b-6-step-6a)): a referenced frame lost closes the gate on either channel, a discardable one on neither, and `roomler-rc-decode-recover=0` leaves it open, as before R1. `gapClosesGate` is gone. `decode-recovered` still counts R1's in-budget recoveries alone | none |
| FR-148 P4b-6 step 6b (#4644): past R1's budget a data-channel session restarts its decode path in place | FR-148's own | FR-148's | FR-148's | DC sessions with `roomler-rc-decode-recover` on, the channel relayed or moved | Past R1's budget the path no longer stops for a `<video>` nothing feeds: the page restarts the worker's decode path in place, with the peer, the consent and every channel kept, on a ladder of 2, 4 and 8 s ([remote-control.md §11.20.2](../remote-control.md#11202-a-decode-stall-restarts-the-decode-path-in-place-fr-148-p4b-6-step-6b)). The watchdog's re-create is now for a dead transport: a stall with bytes still moving over a connected peer and `control` open is a decode stall, and restarts in place the same way. Three restarts each fed a whole key frame with no frame out are the codec verdict, a ban as a failure before the first frame is; any other end is the re-create, so every stall ends, about 24 s from its first stalled tick. R1's rebuild and its budget come first and are unchanged: a restart uses none of the budget, and `decode-recovered` still counts R1's in-budget recoveries alone | none |
| **R2** `rc:media-plan`, `viewer_hz` | 1, S | 2.5 | 2 days | all, 23.3 | A black page names its reason. A 60 Hz viewer stops asking for 144, once the grant cap rides after the gates | 2 |
| **R3** One DC worker, DC in the worker, the arrival reading as a new field | 2, M + S | 4 | 1 week per browser class | DC 71.2, 23.3; gain mostly moving at high rates | Main thread out of the path, one of three copies gone, −760 lines. S11 read no `fwd` gain on a fast viewer, so the transfer stays off (§8.1, D18) | 49 |
| **R9** `CellTable`, derive only | 1, M | 5 | none: a byte-identical gate | none, by design | Dv1-Dv20 become visible and testable | 9 |
| **FR-132 flips, by cell (D2)** | FR-132's own | FR-132's | up to 21 days a cell: a CPU week, a 7-day canary, a 7-day fleet | `hevc_videotoolbox` 11.2, 11.0 · `av1_nvenc` 5.3, 5.1 · `av1_qsv` 4.4, 3.3 · `hevc_qsv` 46.9, 3.0, after D16 | In motion about 2.4-4.5 ms a frame and about a third less CPU [reasoned: `av1_qsv` under a moving test pattern measured 14.70 → 12.30 ms and 15.9 → 10.6 ms at 1920×1200, FR-132 §2.1; `hevc_qsv`'s own stage lines in §3.2 give the upper figure]. On `hevc_qsv`, per mode: a keystroke's frame about 2-3 ms net of the floor's 1 ms wake; a keepalive about 0.8 ms of conversion plus whatever of its 5.31 ms submit is surface upload, unmeasured [reasoned] | none |
| **R4a** FR-98 C7, #3275 | 1, M | 3 | 1 week A/B | CPU off macOS 54.1, 9.3 | About 1.9 ms mean, 3.8 ms maximum off a DC frame [reasoned, #3275], in both modes, and calls ≤ 2,000 per 30 s. Reaches `hevc_qsv` while it stays on the CPU path | none by rule; a PR may take some of R4b's |
| **R4b** `StagedCapture` on the FFmpeg DC path, CPU form only, CPU pool, `FrameCadence` for DXGI, damage judged on the stage | 1, M | 6 | 2 weeks, canary then fleet | rate gain about 1 h moving; reopen fix on DXGI hours | 37.6-38.6 → ≥ 50 fps at 2880×1800 CPU. A reopen stays on DXGI. The stage R8 and R12 stand on. No rate gain on `hevc_qsv` 1080p, jitter read. A GPU-form session stays on the pump's clock until R5 or a read here | 145 |
| **R5** `gpu-shared` child, then two devices | 2, S + M | 9 + S13 | 1-week canary | DXGI GPU today 2.8, 2.1; `hevc_qsv` would add 46.9, 3.0 | About 1.5 ms mean net wake [reasoned: #3275's 1.9 ms less the hand-off's +0.3-0.5], no 0.6-0.9 s reopen at a lock edge, no lock tails, 15,500 → 2,000 calls per 30 s | 1; most of it is new code |
| **R17** The cross-adapter copy and the COPY-queue readback (D5 = B, §6.3): the `gpu-cross` child phase, then `copy_readback`, then `cross_adapter` | 3, L + M + M | 14 | 2 weeks on neo16, then the class's other hosts by a fleet read; a week a panel-adapter vendor for `copy_readback` | The class: 7 of 711 sessions, those with GPU frames on; hours not split. `copy_readback`: the SystemContext arm, 319 of 711 sessions by arm (§2.1) | On neo16 at 120, a texture NVENC can take 5.55 ms p50 after the acquire at 119.9/s, 2.55 at the 5090's Gen4 link, where the CPU path takes 10.3-10.9 at 111/s (sums of p50s). The CPU path's own readback 2.59 against D3D11's 5.81 ms p50. Neither takes the Radeon's 3D engine [M #4784] | none; adds 2 (§6.3) |
| **R6** FR-70 M3b | FR-70's own | FR-70's | FR-70's | FFmpeg DC | Frame path off the AIMD | 3 |
| **R7** `DcSink`, the mutex out, `AgentStalled` discriminator, `media_share`'s followers on the sink | 1, M | 6.5 | 1-week compare, then FR-63's shadow week | DC 71.2, 23.3 | Numbers that controller and thresholds can trust. Lag does not change, so it is not counted toward the L4 target | 11 |
| **R14** SCTP RTO floor per association, cursor class, only if its RED reads | 1, M | 6 incl. S5 | 1 week | relay 14.9, about 4 | Fewer and shorter freezes on a lossy relay, where its arm reads clean. Baseline 2 in 181 s and 8 in 247 s; gain unmeasured | none: new work |
| **FR-63 B2, B3; FR-62 A4** | their own | their own | their own | FFmpeg DC | One controller, eight estimators and about 1,500 lines gone | 52 |
| **R8** `EncodeStage`: FFmpeg + libvpx, one loop, `media_share` as a fan-out sink | 2 + a flip, L + L | 15 | 3 weeks, then the delete gate | every DC hour structurally; VP9 0.9 as behaviour | −4,040 lines net. VP9's inline rebuild stall gone. A stage exit reaches the viewer | 164 |
| **R10** Eight readers flip to the table; the hybrid pick rule; MF out if D3 | 2, L + M | 10 | 1 week | all, 23.3 | The #3245 class is unreachable. −2,618 lines with D3, −500 without | 190 |
| **R11** `RtpSink`, REMB into the controller, `media_pump` deleted | 2, L + S | 8 | 1 week, forced sessions, then the delete gate | RTP 0.7 | −978 lines net. The contract has no exception left | 32 |
| **R11b** `recording/`, `app.rs:6353`, `:6474` and `encode/bench.rs:923` move to `EncoderBackend`; on the delete gate the two front doors go, in R15 | 1, M | 4 | FR-85's recording read | recordings: no live-session hours | §4.2's "two front doors" row closes. Without this phase it stays | 2 |
| **R12** High refresh | 2, M + M | 24 incl. N4, N5, N14, N15, N17, N18 | 2 weeks | above 60: 3.3, 2.8 | §3.5's delivered-rate SLO at 120 and 144 on the cells that fit. Today 0.9-42.1 % of windows reach 90 % of target, idle windows mixed in. Its ladder rungs land on the `Plan`'s ceiling if B3 has landed; otherwise on one table in `aimd.rs`, and FR-63's law carries the same ceiling | 12 |
| **R13** One rank, transform worker retired | 2, each above L's 2,500 changed lines: the first with its RED, tests and an anchor shift, the second mostly deletions | 4.5 | 1 week, every browser class, between the two | all, 23.3 | −1,559 lines (about −1,610 once the rank's own code is counted). Picker and decoder cannot disagree | 93, of which the first PR re-files 19 to R10, R11, R12 and R15 |
| **R15** Remaining deletions, on counters | S each | 3 | per release | none | −500 lines, and the knobs at §4.3's end state | 63 |
| **R16** Docs and close | 1, S | 2 | none | none | §9's docs criterion. Each PR also carries its own docs | none |

**Total [reasoned].** About 46 PRs: the 27 above, R15's, about 11 flips and about 7 deletes, with a soak behind each flip and delete. About 144 engineer-days of judgement, ±50 %, excluding FR-70's, FR-63's, FR-62's and FR-132's own phases. **Calendar:** at least 16-20 weeks on two lanes, over 30 on one. Soak fills most of it, since 13 of these phases carry at least one full week and §7.1's delete gate adds 14 days to each delete. That calendar excludes M3b, B2, B3 and A4, which sit on the path through R8 with no estimate, and the one comparable program, FR-70's M0 to M3a, took seven weeks. A phase's real price is field calendar and the operator's attention.

### 7.5 Proofs: kill switch, RED, GREEN, rollback

Rollback for an agent row is the switch, then a forward release with the default flipped back (§7.1). Rollback for a viewer row is the stored switch, or the previous image promoted.

| Phase | Kill switch | RED on the current release | GREEN |
|---|---|---|---|
| R0 | `stats` | A bounded query for a cell id on `remote_sessions` and for `capture_backend`, `frames_keepalive`, maxrate in `agent_logs` returns nothing. §3.4 has 2 of 27 I2P baselines. 33 of 37 agents have never been asked to take a push | ≥ 95 % of DC sessions from the release carry the summary with a cell id. `rc.l4` carries the join fields. N1 has reads at 120 and 144 and one on `hevc_qsv` direct (D8). The push drill has run on one host per class, with who answered recorded. Encode p90 within its spread on one pair |
| R1 | `roomler-rc-decode-recover=0` | A decode error forced by FR-132 AC3's method: 9.4-10.2 s to the next paint | ≤ 500 ms to the next paint. A chunk gap re-arms the gate |
| FR-148 P4b-6 step 6b (#4644) | `roomler-rc-decode-recover=0`, R1's switch, which turns the restart in place off with R1: the watchdog re-creates at its tenth frameless tick whatever moves, and an error after the first frame stops the path, as before | FR-148's: past R1's budget a data-channel path stops for a `<video>` nothing feeds, and a stall with bytes still moving is re-created at the tenth tick | FR-148's: the restart in place keeps the peer and every channel, and every stall ends. R1's GREEN above is read again once it rolls: one forced error still paints in 500 ms or less, through R1's rebuild in budget |
| R2 | `media_plan` | On a guest, cells denied until nothing opens: the page says nothing and no reason exists. A 60 Hz viewer is granted above 60 | Each arrow that exists at R2 on the FFmpeg DC pump, forced, appears in `ladder` and on the page: GPU form to CPU form with its reason, the next hardware cell, asked to granted fps. Nothing is instrumented on the two pumps the ratchet stops growing. Once the grant cap rides after the gates, a 60 Hz viewer is granted ≤ 60. The capture rungs move to R4b, VP9's and RTP's fault ladders to R8 and R11, and Noop to R11; AC4 closes them all |
| R3 | `roomler-rc-dc-worker=0` | N9's `fwd_ms` p95 and long tasks at ≥ 60 Mbit/s | `fwd_ms` p95 better by more than run-to-run spread, or the transfer stays off by default (S11). L4 no worse on FR-98 cell 3. Both codecs, crop included. `queueMs` and the granted rate within spread with the switch on and off, since the live law reads the first |
| R9 | None, on purpose: it drives nothing (FR-70 M3a's pattern) | The gate fails on one deliberately changed row, and today's Dv1-Dv20 read as divergences | Generated hellos byte-identical to recorded ones across every platform fixture |
| FR-132 flips | `zero_copy_deny` | P0's `switch_off` sessions per cell; on `hevc_qsv` 36, 46.9 h on the CPU path, 3.0 moving | FR-132's AC5, AC6 per cell, as FR-132 decided. `hevc_qsv` and `h264_qsv`: decision 9's answer first, then R5 or a read that the floor costs that class nothing, plus L4 on the pair if D8 allows |
| R4a | `capture_wait` | #3275's own: L4 on FR-98 cells 3, 4 at 2 or more runs an arm | #3275's own, calls ≤ 2,000 per 30 s with zero-copy off |
| R4b | `capture_stage` | SYSTEM DXGI on neo16 at target 120 on the CPU form: about 55 fps [reasoned from 18.26 ms, read it first]. The 2880×1800 laptop, in a window its owner agrees to: 37.6-38.6 fps, 0 of 564 windows ≥ 50 [M FR-118 §9.10]. N3 reads GDI after a mode change | ≥ 75 fps on neo16. ≥ 50 fps in ≥ 95 % of moving windows on the laptop; 58 is an upper bound, because readback and encode may slow each other on a shared-memory iGPU. L4 within ±10 % on cells 3, 4. `hevc_qsv` 1080p at 60: N10 and L4 within spread. GPU-form sessions read unchanged, on the pump's clock. A reopen stays on DXGI, and the capture rungs of §6.9, forced, appear in `ladder`. With a slow encoder `idle_refine` reads the same motion as the capture stage's count |
| R5 | `zero_copy_shared` | A zero-copy host reads about 15,500 calls per 30 s on the floor; W-1's lock test reads held on one device; 0.6-0.9 s reopen at a lock edge on Iris Xe [M]. No child proves the two-device form | First PR: the `gpu-shared` proof appears per cell, and a planted fault costs that form and not the daemon. Second PR: ≤ 2,000 calls per 30 s. Encode p90 within ±0.5 ms on the same pair. No reopen across a lock edge. S13 and `gpu-shared` passed for that cell on that host, or that cell stays on one device |
| R17 | `cross_adapter`, `copy_readback` | neo16 under SYSTEM at 120, `zero_copy` on, a viewer on neo16 itself (the operator's ruling of 3 December): `adapter_mismatch` in every window, 38.9 encoded a second at p50 in FR-119's trial and 36.9 after its `Failed` verdict, and the SYSTEM worker at 14.6 % and 11.3 % of the Radeon's 3D engine [M #4812]. S2b part 2a's self-session read 58.9-75.8 frames captured and 45.3-75.8 encoded a second, a readback of 7.75-11.46 ms p50, and the service's copies at 13.5-16.7 % of the Radeon's 3D engine [M #4784]. No child copies a duplicated frame with D3D12, or carries one across adapters | PR 1: `gpu-cross`'s verdict per pair and cell, and a planted fault costs that form and not the daemon. PR 2: AC24. PR 3: AC23 and AC25. GPU form to CPU form with `cross_adapter:step`, forced, appears in `ladder`, and so does the move onto the route. Before the flip: the VP9 and 4:4:4 read (AC25), and the class's other hosts read or named |
| R7 | `dc_sink` | `dc_lock_ms` from R0 shows the wait `send_wait` misses on a relay session, with `frames_dropped_backpressure` at 0. FR-79's 12:15 cut, replayed in the simulator | `send_wait` and age contain the wait. The encode stage takes no lock. The replay stays up. A week's compare by switch: no rise in freezes or IDRs, L4 within spread. A two-viewer read: a follower, spill and a joiner behave as today |
| R14 | `sctp_rto` | Read before the phase is committed, on S5's rig, a netem guest at 1 % loss and RTT 80 ms, on UDP and on a TCP-carried bufferbloat arm: how long a lost chunk stalls (`crates/vendored/webrtc-sctp/src/timer/rtx_timer.rs:9-11`). The crate has fast recovery (`crates/vendored/webrtc-sctp/src/association/association_internal.rs:484`, `:1203`), so a mid-flow loss may not stall at all. N11's relay freezes on the fleet. If this does not read red, R14 is dropped, and §8.2 records why | Freeze SLO on the same rig and on the fleet read, or a move the operator signed. A lower floor applies only on an arm that reads clean: relays here are often TCP-carried (`peer.rs:3933-3935`), and there T3 would drop cwnd to one MTU on queueing that is not loss. Tunnel throughput unchanged |
| R8 | `encode_stage` | A dims change on a VP9-only Linux host: inline rebuild stall (225 rebuild lines a week [M]). A forced encoder exit: silent | Rebuild off the stage, no stall beyond make-before-break's. A forced exit reaches the viewer with a reason, and VP9's fault ladder appears in `ladder`. N16's summary within spread on an FFmpeg pair. VP9 text SLO unchanged. A two-viewer read: a follower, spill and a joiner behave as today. Before the delete: §7.1's gate, each `S` cell named on the new loop or on the signed list, and every `⚠️` line (7) and FR or rc reference (276) in the pump carried into the stage, a test or `docs/remote-control.md`, or named obsolete in the PR. The pump's per-pass stall verdict is carried into the stage too, or the PR names what replaces it, because the governor's evidence gate rejects a window in which the agent itself stalled (`Reason::AgentStalled`, `agents/roomlerd/src/encode/evidence.rs:195-196`). `PassWatch` keeps the stall total (`agents/roomlerd/src/encode/stall.rs:405`), the pump turns it into each window's `stalled_passes` (`agents/roomlerd/src/peer.rs:9286`), and the governor reads that as `agent_stalled` (`agents/roomlerd/src/encode/governor.rs:1417`). These four anchors are at master `ed043641f`, not at the header's pin. FR-65's clause, taken 2026-11-20 |
| R10 | `cell_table` | A session that advertises what it cannot open, from #3256's class on a guest; `pick_best_codec` rungs that can never fire (`encode/caps.rs:2949`). The hybrid rule, by `agent_logs`: `hevc_nvenc` at 21.7 ms on the CORPLAP-2 class | Probe, advertise, pick and open read one row. On the CORPLAP-2 class the panel adapter's cell, where it fits the tier, by `agent_logs`, behind the same switch. A mismatch between predicted and opened facts is reported. A table-level test covers every row. A fleet week: no session opens a cell the table refuses. MF's reach reads zero before its delete, if D3 |
| R11 | `rtp_sink` | REMB does not reach the controller. RTP has no `rc:decodestat`, and its counters reach no store. W-1's AC3 bars as baseline | RTP counters in `rc:session.stats`. W-1's bars hold. L4 within spread on the RTP cell. RTP's fault ladder appears in `ladder`, and an open that fails is a typed answer with no Noop. `media_pump` deleted on §7.1's gate, with H.264 `<video>` forced on each OS |
| R12 | `high_refresh` | Windows reaching 90 % of target at 120, 144, per cell: 0.9-42.1 % [M §3.5, idle windows mixed in]. N1's L4 at those tiers. R0's maxrate shows the 25 M cap | §3.5's delivered rate on cells whose `max_tier` covers the tier. L4 at 25 / 35 and 23 / 32 on neo16 and the MacBook, or a move the operator signed. FR-119's default-on criteria |
| R13 | `roomler-rc-rank-legacy` | A truth-table test of `decodes(codec, chroma, profile)` against today's rank fails on at least one row. If none fails, the phase's value is deletion only, and the PR says so. Read 2026-12-06: 19 of 70 cells fail, in 9 of 10 rows (§13) | Two PRs. The first: one rank behind the switch, and the same table agrees on all 70 cells with it unset and fails on exactly the 19 with it set. Between them: one field session per browser class in §12 with the switch unset, phones and Firefox included, and `rc-webcodecs-worker.ts`'s reach (`rc.connect` v3's `painted_by`) reads zero for 7 days. The second deletes the legacy rank, the switch and the transform worker. **Status, 2026-12-11:** the first merged as #4901. The second is drafted as #4943 and waits on both gates: no browser-class session has been read with the switch unset yet, and the 7-day `painted_by` read is due no earlier than 2026-12-16 11:38Z. §14's delete gate holds it too, until R13's row there has its pair |
| R15 | None: runs only on a zero | Each deletion cites a counter reading zero across a release | The ledger's `delete outright` rows closed. Both keys empty and removed |
| R11b | `recording_door` | `recording/` opens encoders through both retired doors (`recording/recorder.rs:37-38`, `:369`, `:512`, `recording/child.rs:330`, `recording/fit.rs:45`, `recording/export.rs:245`), and so do `app.rs:6353`, `:6474` and `encode/bench.rs:923` | One door in use. FR-85's recording read within its spread: an HQ recording and an export on each OS. `encode/mod.rs:1279` and `encode/thread.rs:58` go on the gate |


R6, B2, B3 and A4 carry the switch and proof their own specs give them: FR-70's byte-identical acceptance and `plan_divergences` at fleet zero, FR-63's `ratectl`, FR-62's per-row preconditions. R16 changes only docs.

**What each agent phase must read before its flip, and who can read it.** §12 is the program's route, and this binds it to phases. An arm nobody has read stays on the old path by a per-arm default, or the row names its owner (§7.1). On the last two columns' classes the off-switch today is a forward release, plus a push on the one opted-in laptop, in every row, until D17 widens it.

| Phase | Arms and sessions read before the flip | A worker's canary: guests, neo16 in an agreed window | macOS: the operator or an OK | QSV corporate laptop: a person; `agent_logs`, no exec | Office desktops: a person with the owner's agreement, else by release, last |
|---|---|---|---|---|---|
| R4a | DXGI CPU under SYSTEM, GDI at a lock edge, WGC, scrap, X11, DRM, portal, mutter. Attended, locked, SYSTEM, nobody signed in | every arm off macOS, a Linux Wayland host only on 0.4.241 or later ([#4570](https://github.com/gjovanov/roomler-ai/issues/4570)) | untouched: its wake is R12's | a person | by release, last |
| R4b | As R4a, CPU form only | every arm off macOS | needed for the stage on Quartz | a person | by release, last |
| R5 | DXGI GPU per cell, Intel by S13, an NVIDIA-driven panel. Attended, locked, SYSTEM | none today: no worker holds an Intel host or an NVIDIA-driven panel | untouched | a person, after `gpu-shared` | only after D16 |
| R17 | The route under SYSTEM on the class: unlocked, locked, Ctrl+Alt+Del, UAC, nobody signed in. `copy_readback` per panel-adapter vendor | neo16 under SYSTEM, in every state | untouched | `copy_readback` only: a person, `agent_logs`; `cross_adapter` does not reach it | `copy_readback` only, by release, last; `cross_adapter` does not reach them |
| R7 | Direct, TURN UDP, TURN TCP, DERP, overlay direct, two viewers | all, by forced path | needed | `agent_logs` | by release, last |
| R8 | Each `S` cell by OS, two viewers | the cells guests and neo16 have | needed for VideoToolbox | a person for its QSV cells | by release, last |
| R10 | The pick on each OS. The hybrid rule on the CORPLAP-2 class, RED and GREEN by `agent_logs` | guests, neo16 | needed | `agent_logs` | by release, last |
| R11 | H.264 `<video>` on three OSes, forced | Windows and Linux guests | needed | not used | not used |
| R11b | An HQ recording and an export on each OS | Windows and Linux guests | needed | not used | not used |
| R12 | NVENC WGC on neo16, VideoToolbox on the MacBook | neo16 | needed | untouched: QSV stays at its proven tier | untouched |
| R14 | UDP-carried and TCP-carried relays | netem guests | by release | by release | by release |

### 7.6 How the cost was estimated, and what it does not know

**The size classes** come from PRs in this path, measured with `gh`: FR-70 M1a 758+/22−, FR-118 P2-1 781+/78−, FR-119 P2b-2 1,228+/206−, FR-132 P1b 753+/108−, W-1 PR 1 1,192+/79−, W-1 PR 2 321+/20−, W-3's #3277 869+/138−. A phase got its class from the surfaces §6 says it touches, compared with those. **The days** are my judgement. I have no velocity data for this kind of work beyond those PRs, and agents have changed what a day means here, so read them as relative weights. **The calendar** counts each phase's field column against two lanes. FR-70 is the one comparable program: M0 to M3a took about seven weeks [M its spec's dates].

**The migration grows the code before it shrinks it.** From §4.4's rows, assigned to phases [reasoned, ±30 %]:

| Stop after | Lines against today | What exists | What does not |
|---|---|---|---|
| Wave A | +190 | Numbers for most unknowns, recovery ≤ 500 ms, a page that says why, the main thread out of the path, FR-132's first flips | Any change in capture or pacing |
| Wave B | **+1,635, the peak** | A capture stage on the FFmpeg path, real waits, an honest DC wait, FR-63 live if B2 has landed, relay freezes read | Three pumps still, each with its answers, with new stages beside them |
| Wave C | −7,500 | One loop, one table, RTP as a sink, MF gone | The tiers above 60 proven, one rank in the viewer |
| Wave D | **−9,560** | All of §6 | |

**Stopping at the end of Wave B is the one state I would argue against.** It is the patch-work this FR exists to remove, with more code, and D4's date is what stops FR-63's pace from parking the program there. Stopping after A is fine, and stopping after C is fine. If C looks unaffordable when B ends, the right cut is to drop R11 and leave RTP as a documented exception, which costs 978 lines and the contract's completeness.

## 8. Spikes

Each answers one question with a yes or a no.

### 8.1 Ran

| # | Question | Answer | What it unlocked |
|---|---|---|---|
| S1 | Does a waiting `AcquireNextFrame` hold the D3D11 multithread lock? | **Yes** on two drivers. Lock p50 1 µs → 22 ms; p99 2 µs → 996 ms on a still desktop [M #3272] | The floor stays on zero-copy hosts until two devices exist |
| S2 | Can Desktop Duplication run on the dGPU for a panel on another adapter? | **No.** `0x887A0004` first hand [M] | The adapter table in §6.3 |
| S3 | Is the script-transform path usable above 60 fps? | **No.** 64 Hz hold in Chromium's source, and gated off on Chromium ≥ 148 [R] | DC only above 60; transform worker retired |
| S6 | Does every DC session already have the silent video m-section? | **Yes** (`useRemoteControl.ts:9938`, `peer.rs:572-575`) [R] | No gain to chase. The invariant goes in writing |
| S7 | Do the H.264 cells set `max_num_reorder_frames=0`? | **Yes** on the four measured [M] | Prior art's 200 ms decoder hold does not bind them |
| S8 | Do two devices free the wait, and at what cost? | **Yes** on one machine: +0.28 and +0.49 ms p50 a frame [M] | R5 exists |
| S9 | Is `after_drop`'s 4.06 per hour about media? | **Mostly no.** 246 of 297 stalled at `session_created` against an offline agent: 0.71 per session-hour reached a session [M] | Reconnect baseline corrected |
| S15 | Is VP9's 129 sessions real use? | **Mostly no.** Most are automated test sessions; interactive VP9 is 0.3 h [M] | The earlier VP9 decision is gone; R8's reason is deletion plus two Linux hosts |
| S19 | Why did 32 sessions end `agent_disconnect`? | **A healthy host losing its control socket, or a restart.** The table below [M] | §3.5's row, D15. First frame's owner is FR-22 |
| S11 | Does a transferred DC beat the main-thread relay on `fwd_ms` p95 by more than spread at ≥ 60 Mbit/s? | **No**, on a fast viewer with a quiet page. AV1 at 68-74 Mbit/s, three runs per arm: every number was within run-to-run spread, the relay's hop was under 1 ms for 98.4-99.7 % of chunks, and the main thread had no long task in eight minutes at 68-103 Mbit/s [M, 2026-11-08] | R3's transfer stays off by default (§7.5). Whether it goes now or after R13's browser-class reads is D18 |
| S2b | Does a cross-adapter copy beat the 18.26 ms CPU path by ≥ 5 ms on an AMD panel + NVIDIA host? | **Yes**, at 120 on neo16 with the field's desktop load: the frame is a texture NVENC can take 5.55 ms p50 after the acquire, at 119.9/s, against 10.3-10.9 at 111/s on the CPU path measured there, and 6.09 against 11.6-12.3 at 93/s under a heavier load (the CPU path's figures are sums of p50s). That is about 5 ms at today's load and about 10 in #4769's field, and the copy reads 2.55 at the 5090's Gen4 link. The SYSTEM install's extra readback is `Map`'s wait in the Radeon's busy 3D queue; a D3D12 COPY-queue readback avoids it and held 119.9/s at both loads. WGC on the person's token delivered 118.5-119.7/s, about even with the copy at Gen4 under full-window motion [M #4784, 2026-12-02] | D5's answer: **B**, the operator's, 2026-12-02. R17 builds it (§6.3) |
| Ledger | Do the ledger's anchors point at what they say? | 627 of 698 within ±3 lines. 23 of the 71 misses opened, no wrong anchor [M] | The ledger is usable. 48 misses are unopened |

**S19, the 32 endings** [M `agent_logs` and `remote_sessions`, three bounded reads; promotes from the promote lane's run list]. Their hours are the length of the sessions that ended that way, not hours lost.

| Class | Sessions | Hours | Reading |
|---|---|---|---|
| Control socket closed, host healthy | 10 | 9.24 | No restart. The agent logs `torn down peers + hid indicator overlays on ws disconnect` at +0.1-0.3 s, then connect fails 2-3 times (`/derp` 502 Bad Gateway), and hello comes at +3.6-9.6 s. **9 of the 10 fall inside one of the window's 20 promote runs.** Two pairs ended in the same millisecond. Most are on the office-desktop class |
| Process restart | 12 | 5.30 | `agent starting` at +0.9-8.9 s. 2 are auto-updates, since the next build is newer. 3 on the MacBook at +0.9 s, about 22 min apart, cause unread. 5 on one corporate laptop on 10-28 and 10-31, field runs by date [reasoned] |
| Host went away | 5 | 0.74 | No reconnect for minutes to days |
| Never started | 5 | 0 | `started_at` is null |

The agent tears a session down on purpose: `close_all_peers` (`signaling.rs:6800`, a comment from rc.24 names a stuck frame and "agent capacity exceeded" after a web deploy). The server does its half in `end_agent_sessions` and the zombie reap (`crates/modules/fleet/src/hub.rs:1199`, `:1112`). FR-28 already found this: its registry row reads "a roll ends every RC session on the control WS, on any carrier (9 of 9)". The next session after a flap took about 5 s to first encode in one read, plus first frame, so it costs a person 6-24 s each time.

### 8.2 Remaining

I ran each spike that was cheap and could change the design, with one miss: the sparse and moving split was already on disk, and the plan's review ran it first (§13). None of these is both. Each one here either needs a machine or a person I cannot reach, or changes one phase's default and not the shape.

| # | Yes or no | Cost | Where, who | Decision it unlocks |
|---|---|---|---|---|
| **S13** | On an Intel iGPU, does a two-device shared pool cost ≤ 1 ms p50 a frame, with encode p90 within ±0.5 ms? | 0.5 d | An Iris Xe class host or the 2880×1800 laptop: **a person or an OK needed** (D8). On the office-desktop class (UHD Graphics 730, HD Graphics 530) only if FR-132's decision 9 canary happens. **Tried 2026-12-02 (#4807): not measured on Intel.** The laptop runs Smart App Control, so no unsigned bench runs there. R5's canary on an Intel host answers it: R5's two-device path in the signed daemon, off by default, with the bench's per-frame counters, read before any QSV cell moves to two devices. The Intel canary's bar: hand-off ≤ 1 ms p50 a frame, and encode p90 within ±0.5 ms of one device, judged only where each arm's own run-to-run spread is under 0.5 ms | R5's default on QSV: 2.8 h, 2.1 moving today, plus `hevc_qsv`'s 46.9 h, 3.0 moving, if that class flips. A no keeps QSV on one device by cell, and §4.4 loses little |
| S4 | Does `SetThreadPriority` or MMCSS on the stages cut wake p99 by ≥ 20 % under load? | 1 d | A vmtest guest, then one real host with an OK; no stress on the dev box | D7 |
| S5 | On a 1 % loss, RTT 80 ms path, does lifetime-limited ordered DC beat reliable with a lowered RTO floor on freezes? And on a TCP-carried bufferbloat arm, does a lower floor fire spuriously? | 1-2 d | netem on a vmtest guest | Whether R14 happens, and its shape. Read before R14 is committed |
| S10 | Do the AV1 cells set `seq_choose_screen_content_tools`? | 1 h a backend | `encoder-smoke --dump` where each backend exists | A table fact and AV1's text SLO |
| S12 | Does NVENC async pipelining beat 1 / max(stage) at 144 with ≤ 1 frame added? | 1 d | neo16, offline | R12 |
| S14 | Does a worker's rAF report the panel's real cadence under `desynchronized`? | 0.5 d | Any Chrome, no RC | N13's method, `viewer_hz` |
| S16 | Does a recycled CPU buffer save ≥ 0.5 ms readback at 2880×1800? | 0.5 d | Any host, offline | Whether R4b's pool is worth its lines |
| S17 | Is the UDP receive buffer in fact raised on DC sessions? | 0.5 d | Chrome net-export | S6's invariant, DC's real ceiling |
| S18 | Does Chrome's `<video>` accept High on the `42e01f` track? | W-1's | W-1's rig | W-1 PR 2 |

## 9. Acceptance criteria

- [x] **AC1 (instruments):** R0's GREEN in §7.5, on a named release. §3.4 updated with what it read. **Met on 0.4.205 to 0.4.220 (§13, 2026-11-14):** the week's read finds a cell id on all 684 sessions that carry the summary, and on at least 684 of 693 DC sessions (98.7 %), and encode p90 on the pair stays within its spread over 27 sessions. Earlier, on 0.4.205 and 0.4.206 (§13): `rc.l4` carries all 8 join fields on the FFmpeg DC pump, with `fps-high` on and off. N1 has its reads at 120 and 144, and §3.4 carries them. Encode p90 on one pair, an office desktop on `hevc_qsv`, stays within its spread across the update. The push drill ran on one host per class with who answered recorded, and the sparse-update L4 on `hevc_qsv` direct is read (§13, 2026-11-08), and so is N1's moving arm on it (§13, 2026-11-09).
- [ ] **AC2 (`hevc_qsv` proven):** FR-132's decision 9 is answered. If yes, FR-132's AC5 and AC6 on that class. Either way the cell's direct L4 in sparse-update mode reads 37 / 50 or a signed move (§3), or a named person owes it (§12). Whatever it shows, §2.1's line on that class reads as measured. **Read 2026-11-08, not met (§13):** on a corporate laptop's CPU form, direct, p50 45.6 / raw p95 103.5 ms. Decision 9 and the office-desktop class itself are unread.
- [~] **AC3 (recovery):** a forced decode error recovers in ≤ 500 ms, shown RED first at 9.4-10.2 s. **Partly met, on production 2026-11-02:** Firefox 62-116 ms in all 12 rounds; Chromium median 188 ms, 18 of 22 rounds met it, and the worst read 1264 ms. See §13's R1 GREEN row for why it is the typical read and not a bound. **HEVC on a real GPU, 2026-11-07:** Chrome's hardware decoder in the one DC worker, median 149.5 ms, 10 of 12 rounds met it, and the two over waited behind a page stall of about 1 s (§13). Safari is unread.
- [ ] **AC4 (nothing silent):** every arrow in §6.9, forced, reaches the page with its reason. A stage's exit reaches the viewer. Nothing logs "hardware" for a software MFT.
- [ ] **AC5 (the viewer's path):** one DC worker for every codec, the main thread out of the DC path where the browser allows it, measured and not assumed.
- [ ] **AC6 (capture owns pacing):** no stage sleeps to pace, on any transport, with two named exceptions: GDI's timer at the cadence, and the floor on a cell S13 keeps on one device. `next_frame`'s six meanings of `Ok(None)` are gone. R4b's GREEN.
- [ ] **AC7 (zero-copy):** on each OS and backend in §6.3 the form is used where proven, and the reason is reported where it is not. R5's GREEN, or a per-cell record of why a cell stays on one device.
- [ ] **AC8 (the sink):** R7's GREEN. `send_wait` and age contain the wait, and FR-79's replay holds.
- [ ] **AC9 (one loop):** one encode loop serves every transport. `media_pump`, `media_pump_vp9_444_dc` and `media_pump_ffmpeg_dc` no longer exist, each deleted on §7.1's gate, and the two encoder front doors are one. Each `S` cell is named on the new path or on the list the operator signed. Each `⚠️` and each FR or rc reference in those pumps is carried or named obsolete.
- [ ] **AC10 (one table):** probe, hello, pick and open derive from `CellTable`. Dv1-Dv20 each closed or named. A generated hello is byte-identical except where a PR names the change.
- [ ] **AC11 (a session proves a cell):** §5's statuses come from one bounded query over N16. No cell reads `S` without a painted count on a named build on the loop then shipping.
- [ ] **AC12 (the SLOs):** each row of §3.4 and §3.5 on a reachable cell reads within its target, or a move the operator signed, with its measurement and never below today's baseline. A miss with no signed move stays open. Rows owned elsewhere close with their owner: FR-22, FR-38, the endings FR. Unreachable cells name who owes them (§12).
- [~] **AC13 (above 60):** R12's GREEN on neo16 and the MacBook, and the first L4 at 120 and at 144. **The first L4 at 120 and at 144, read 2026-11-08** (§13, N1): on the dev box at 1080p in motion, 120 at p50 21.3 / p95 29.6 ms and 144 at 21.5 / 38.1 ms, in a session to the same host. At 2560×1600 its CPU form cannot run 120 (58.1 fps). On the MacBook 120 holds in motion: 46 of 46 windows on `hevc_videotoolbox` at 3024×1964, read 2026-11-08 (§13); its L4 at 120 waits for `probe-target` on macOS. R12's GREEN on neo16 and the MacBook is not read.
- [ ] **AC14 (relays):** R14's GREEN or S5's recorded reason. D12 answered.
- [ ] **AC15 (the code shrinks):** the media path, counted by §4.4's method, is at most 68,220 non-test lines (today's 74,163 less the weakest reading, −5,940), and `peer.rs` at most 7,500. Measured in the closing PR.
- [ ] **AC16 (the debt):** every ledger row is retired by a named PR or marked `stays` with its reason. §4.3's end state holds: ≤ 40 env knobs, 0 read per frame, 1 table, 1 message.
- [ ] **AC17 (the switches go):** `rc_media_legacy` and `rc_media_canary` are empty and removed. The ratchet stays.
- [ ] **AC18 (the field route):** each cell of §12 and each row of §7.5's reach table is read, or names who owes it and why not.
- [ ] **AC19 (docs):** `docs/remote-control.md` (the graph, stages, ladder, `rc:media-plan`), `docs/encoders.md` (`CellTable` and proof), `docs/rate-control.md` (the order and the ceiling), `docs/testing.md` (the instruments), and a new `docs/rc-media-pipeline.md` in house style, with mermaid and `file:line` anchors, with a row in `docs/README.md`'s index.
- [ ] **AC20 (idle spend):** §3.5's idle row reads within its target on every session-proven cell, or D14's answer names who owes it and until when. Time to crisp no worse.
- [x] **AC21 (a roll):** §3.5's row for a session ended with the host healthy reads within its target, or D15's answer names who owes it. **Met (§3.5, §13 2026-11-14):** D15's answer, C, named [FR-138](FR-138-the-session-outlives-its-control-socket.md) (#3604), closed on 2026-11-13, and the row now reads within its target: a roll keeps an in-scope session on its row.
- [ ] **AC22 (FR-77's P3, moved here from #1470):** the FR-74 Notepad++ scroll on each cell FR-77 added, operator-judged, with the cell's ceiling factor recorded. HEVC 4:4:4 on QSV leaves the denylist only on a pass of §5.8's field test on an Iris Xe class host; on a fail it stays denied, and the result is recorded in §5.8 and §13. Carried from FR-77's field log: no cell's scroll is judged. One cell ran and has its factor: H.264 4:4:4 on `h264_nvenc`, a session end to end on 2026-09-08 with software decode, its ceiling at the direct ceiling × 150 % (H.264) × 150 % (the chroma column's built-in value). Owed: the scroll on that cell; HEVC 4:4:4 on QSV and on VAAPI and VP9 4:4:4 on QSV and on VAAPI, all four denied by default and none opened in a session. VP9 4:4:4 on QSV faulted in the probe's child at its first open on 2026-09-08, and §5.8 retires VP9 profile 1 hardware, so a VP9 cell owes its scroll only if it is kept.
- [ ] **AC23 (R17, the class at 120):** on neo16 under SYSTEM with `zero_copy` on, at 120 with the field's motion window and a viewer on neo16 itself (a self-session, the operator's ruling of 3 December), and `capture_wait`, `capture_stage` and `cross_adapter` on, with FR-119's trial at 120 concluded `Proven` and 120 granted through the session: §3.5's delivered rate, ≥ 95 % of the granted fps at p50 of moving windows and ≥ 90 % at p5, over all windows and again outside viewer-rate cap episodes. The capture rung `dxgi-direct-cross` in `rc:media-plan`, and the SYSTEM worker's 30 s `backend=` line reading `dxgi-direct-cross` (the heartbeat's `capture_backend` names the arm `system-context`). `input_path=gpu` and no `input_reason`, where the RED reads `adapter_mismatch`. Encode p90 at or below the same day's session with `cross_adapter` off. roomlerd's own share of the Radeon's 3D engine, read per process (the service host and its SYSTEM worker), under 1 %, against 13.5-16.7 % in S2b part 2a and 11.3-14.6 % in the release's RED [M #4812]. The 5090's P-state and link read beside the rate. AC23's read is the build's first 120 session on neo16, or one that comes more than an hour after a `Failed` verdict on that build (`encode/fps_class_cache.rs:35-40` at agent-v0.4.243). A failed trial is a RED read, never a skip. Shown RED first on the release then current.
- [ ] **AC24 (R17, the CPU path's readback):** on neo16 under SYSTEM at 120 with `copy_readback` on, the readback's p50 and p90 below D3D11's on the same day and the rate at or above it, with R4b's stage on and off, and the service's copies off the Radeon's 3D engine. Each other panel-adapter vendor stays on `Map` until a read on it, or names who owes it.
- [ ] **AC25 (R17, the proof, the states and the switch):** `gpu-cross`'s verdict per pair and cell, under stable ids: a planted fault in the child costs that form and not the daemon, a reboot keeps the verdict, and a driver change asks again. On neo16 under SYSTEM, the first session after a build change moves to the route within N seconds, N being the child's p90 run time measured in PR 1 plus the encoder's reopen, with one encoder reopen, one key frame, and no freeze longer than the reopen. A lock, Ctrl+Alt+Del and a UAC prompt in a session cost no encoder reopen, and the route comes back after the unlock; the `Winlogon` desktop runs on the route, or on the CPU path with its reason. One VP9 and one 4:4:4 session with R17 on and off: fps and encode p90 no worse with it on beyond run-to-run spread, or the pump tells the capture its encoder's form, in its own PR, before the flip. No other host class changes, and no User worker's session, cell by cell: the cross step runs only where the panel's adapter has no GPU-input cell and NVENC's adapter is another, with a unit test per class. A pushed `rc_media_legacy=cross_adapter` puts neo16's next session back on today's path (`dxgi-direct-gpu`, `adapter_mismatch`).
- [ ] **AC26 (R17's docs):** `docs/encoders.md` (`gpu-cross` and its key), `docs/remote-control.md` (the SYSTEM arm's route, its switches, its states and what a session says), and FR-135's field log for every read above.
- [ ] **AC27 (the measured gain):** at the close, §14 states each phase's measured gain beside §7.4's expected one: the instrument, a before and an after read on the same host, load and method in one window, and the change in absolute and relative terms. Beside them, the end-to-end headline before and after the whole FR: §3.4's input to paint per reachable cell and tier, and §3.5's delivered rate against the granted. A before is read while its old code still exists, by the path's `rc_media_legacy` entry, or a viewer phase's stored switch, on the same build, so no `delete` PR merges before its path's pair is in §14. A phase with no pair says why.

## 10. Decisions for the operator

D11 was answered by S15 and removed, so the numbers have a gap.

| # | Question | Options | Recommend | Why, and what it costs |
|---|---|---|---|---|
| **D1** | The request's sentence stops at "chromas and ." What was the rest? | A: every backend, transport and OS. B: something narrower or wider | **A** | §5 and §6 are built on A. A narrower reading mostly drops rows from §5 and R11 |
| **D2** | Two devices amends FR-118 §4.3. Do FR-132's flips wait for it? | A: by cell. `hevc_videotoolbox`, `av1_nvenc` on WGC and `av1_qsv` go as FR-132 decided, on one device. `hevc_qsv` and `h264_qsv` wait for FR-132's decision 9 (D16), and then for R5 or a read that the floor costs that class nothing. B: all go, `hevc_qsv` first, as this plan's last draft said. C: all wait for R5 | **A** | On the office-desktop class the flip gains about 2-3 ms on a keystroke's frame [reasoned] and moves it from R4a's real wait back to the poll floor (≤ 2,000 → about 15,500 calls per 30 s), with a 0.6-0.9 s reopen at a lock edge. A gives up those milliseconds and FR-132's largest population for now, and reverses the last draft for this cell. FR-132's decision 4 orders flips by hosts covered. Moving hours suggest VideoToolbox, `av1_nvenc`, `av1_qsv`, and this plan leaves the order to FR-132 |
| **D3** | Retire Media Foundation? | A: yes after #3278's reach read. B: keep H.264 MF on RTP | **A** | No MF hardware winner in 7 days [M], colour worst channel 20, async-MFT and COM defects for one cell, −2,118 lines. OpenH264 is proven with L4 37 ms against about 850. Gives up hardware H.264 on hosts with no FFmpeg hardware cell, on RTP only. W-1's #3278 reads that reach |
| **D4** | The order of M3b, R7, FR-63's B2 | A: M3b after AC10, then R7, one clean shadow week, then B2. B: B2 first, R7 re-validates | **A** | Otherwise B2's signal moves under it a month later. Costs B2 about three weeks. If the 2026-11-06 read shows the controller is fine and the operator wants it live sooner, B is workable, with `dc_sink` as its switch. Either way R8 prefers to follow B2 and does not wait for it: **if B2 is not live four weeks after R7's shadow week ends, R8 proceeds on the governor** (§7.3) |
| **D5** | The AMD panel + NVIDIA class under SYSTEM | A: stays on the CPU path, visibly. B: build a cross-adapter copy | **B** | 7 of 711 sessions, the dev box among them. R4b lifts it to about 82 fps with no zero-copy. Gives up 18.26 → 5.14 ms there. **Reopened 2026-12-02**, when the operator asked for 120 on neo16, and S2b measured both roads there (§8.1, §13). **The CPU path's ceiling:** the SYSTEM install's extra readback is `Map`'s wait in the Radeon's busy 3D queue. To a texture NVENC can take, production's shape takes 10.3-10.9 ms p50 at 111/s, and 11.6-12.3 at 93/s under a heavier desktop load; the best CPU shape, a D3D12 COPY-queue readback, 6.9-7.7 and 8.1-8.9 at 119.9/s (sums of p50s). **B's figures:** a cross-adapter copy, 5.55 and 6.09 at 119.9/s with the 5090's link mostly at Gen2, 2.55 and 3.2-3.9 at Gen4, 0.38 ms of CPU a frame and none of the Radeon's 3D engine [M #4784]. **WGC under SYSTEM:** refused (`0x80070424`, master's record), a per-user capture service the likely cause (an inference). It needs a helper on the person's token: about five PRs and an EDR canary against B's three, and it never covers the lock screen, a secure desktop or nobody signed in. WGC on that token, in a bench, delivered 118.5-119.7/s and reads about even with B at Gen4 under full-window motion (an estimate) [M #4784]. **S2b recommends B** for this class, with the COPY-queue readback for the CPU path, and a WGC helper as a later FR of its own. The operator answered "go with B as recommended". **B** is the operator's answer, 2026-12-02 |
| **D6** | 4K above 60 | A: not committed. B: commit | **A** | No panel in the fleet reads it (§3.3), and no hardware encoder has a 4K row |
| **D7** | Thread priorities | A: measure first (S4), no realtime GPU class or D3DKMT on a fleet. B: raise now | **A** | None is raised on any OS today. Prior art uses realtime classes on machines it owns, and a SYSTEM daemon on a corporate laptop is not one |
| **D8** | How L4, S13 and the canaries reach hosts where `roomler exec` is barred | A: a person starts `probe-target` and S13's test on a corporate laptop, in a window the operator picks; on the office-desktop class only if FR-132's decision 9 canary happens. B: a device-owner key, 2 days of work. C: `agent_logs` only, no L4 there | **A, then B if this recurs** | Without A or B, the cell holding most hours gets stage numbers and no input-to-paint reading, on any release. C gives up the sparse-update L4, the SLO for 66 % of hours |
| **D9** | Who runs the 240 fps camera for display delay (N14) | A: the operator, once per panel class, during R12. B: skip, and leave photon as paint + an estimate | **A, low priority** | About 0.5 day a cell. Nothing in the plan depends on it |
| **D10** | 10-bit and HDR | A: out, an FR of its own with the wave 3 HDR work. B: in | **A** | Capture is 8-bit BGRA and each converter is 8-bit BT.601 limited. A 10-bit SDR cell buys only banding |
| **D12** | Relays carry 21 % of hours, about 4 moving hours, and are refused 60 fps by path class, not by measurement. Plan grant by measured capacity? | A: yes, after B2. B: leave it refused | **A** | B2 gives a controller that can read capacity. Without A, a hardware session on a relay stays at 30 whatever the path can carry. **Amended 2026-12-04:** A no longer waits for B2. FR-148's D94 (#4852) has the frame-rate grant read the bracket of FR-148's path model in place of the path class, and not a controller, so the measured capacity comes from FR-148's P3, whose step P3-5 builds the grant under `path_probe=follow` (D94's E4, `docs/fr/FR-148-path-measured-plan-follows.md:761` at master `727a52b16`). D94 rules P3's design before any of it is built |
| **D13** | How far to commit now | A: approve Waves A and B now, and decide C when B's numbers exist, knowing B is the peak. B: approve all four. C: Wave A only; R0's first week decides B and C together | **C** | I held B in the draft the review attacked, and I no longer do. R0's first week replaces the weights that set the order, the push drill says who can be rolled back, and Wave B cannot start before the W-1, AC10 and FR-63 gates anyway, so C costs about 1.5 weeks of commitment and no work. It gives up a planning horizon. **R4a is not held:** it is FR-98's filed cut with its own ACs, and the fix most worth having on the hours. Stopping at Wave B's peak stays the one bad state (§7.6), and D4's date on R8 is what keeps it from becoming a trap. R0's first week was read on 2026-11-14 (§13). **Answered 2026-11-14: Waves B and C approved together**, with N11's freeze gap qualified by capture time first in B (§3.5) |
| **D14** | Who owns the idle cut? A still screen on QSV costs 6.9-8.9 Mbit/s and 16 encodes a second | A: FR-38 resumes now, in FR-98 decision 5's order, and R8 keeps what it lands and must not lose the drain. B: this FR takes it after R8. C: leave it | **A** | It is the largest measured cost on the hours: about 3.6 GB an hour on a screen doing nothing, which matters behind a metered link or a full-tunnel VPN and on a laptop's battery, and up to 6.9-10.8 ms on a keystroke [reasoned]. FR-38 already holds the goal and the open bisect. B waits for Wave C. A costs FR-38's own work, and N3 reads the bytes first |
| **D15** | A server roll ends RC sessions on healthy hosts: 10 in the window, 9 of them inside a promote run (S19, FR-28). Should a session survive a control-socket loss? | A: a new FR. B: FR-28's flat redial and pre-pull only, and the session still ends. C: B now, A next | **C** | It costs a person 6-24 s each time, and nothing else in this plan reaches it. A costs a design of its own, by FR-28's three constraints: the Hub is pod-local, `close_all_peers` is what stops a peer leaking its sockets, and consent and kick must still reach the session. The number is claimed on a yes. Promoting less often is free, and the operator's call. Claimed as [FR-138](FR-138-the-session-outlives-its-control-socket.md) (#3604) on 2026-11-09 |
| **D16** | Do the office desktops holding about 95 % of `hevc_qsv`'s hours flip to the GPU form, and how? | This is FR-132's open decision 9 (spec §6, §8 on #3242's branch), not a second question: `hevc_qsv` and `h264_qsv`, the two GPU-input cells those PCs advertise, stay off the default list until one has run a canary week, opted in, in a window its owner agrees to. `av1_qsv`, NVENC and VideoToolbox do not wait | **Hold, as decision 9 proposes.** The first answer settles both | FR-132's one `hevc_qsv` canary does not represent this class, so otherwise its first GPU-form frames arrive by auto-update on working PCs with no reachable switch (§7.1). Holding `hevc_qsv` alone is not enough, since under FR-132's 3c a listed `h264_qsv` could still put GPU frames there. Costs FR-132's largest population until a person runs that week |
| **D17** | How corporate and office hosts opt in to a push, which today reaches none of the `hevc_qsv` hosts (§7.1) | A: a person sets `remote_config_enabled` locally, host by host, where the owner agrees. B: an installer option for new enrolments. C: none; a release is the switch, and those classes flip last | **A where the owner agrees, else C** | A host that opts in has delegated gate 4 (`docs/remote-config.md` §2), so that stays the owner's choice. C's cost: a forward release takes hours, and on those classes a bad flip stays until then |
| **D18** | S11 read no gain from moving the channel into the worker (§8.1). AC5 still asks for the main thread out of the DC path where the browser allows it, and ledger row `r3:VIEW-1` deletes the transfer if S11 does not flip it. Delete it now, or keep it off until R13? | A: keep the transfer off, and in the code, until R13's per-browser-class reads (phones included) re-read the relay's tail. Delete it in R15 if no class gains. B: amend AC5 to "decided by measurement" and delete the transfer and its switch now | **A** | S11's viewer was fast and its page quiet. The case for the move is a slow or busy main thread, and no read has had one yet. A costs one viewer knob and the two switch-on edges `r3:VIEW-1` names, until R15. B saves both now and gives up the read on a weak viewer. **A** is the operator's answer, 2026-11-08 |
| **D19** | R17's proof has to duplicate the real output once: only the surface the duplication hands out shows whether its shared open works in D3D12. When does that one capture run? | A: at the probe, when the worker starts. B: a stand-in texture with the same sharing in the child, and the real surface's open first in the daemon. C: the `gpu-cross` child at the first consented session after the key changes (the pair's ids, both drivers, the build, the OS build), and C1 inside it: that session moves to the route a few seconds in, once the child passes. C2, keying on a constant of the route's own instead of the build, was weighed and rejected | **C, with C1** | A captures one frame outside any session and before any consent, the sign-in screen at boot, on every SYSTEM-context host through `copy_readback`'s proof: new behaviour for a SYSTEM service, and a shape an EDR or a DLP agent may flag. B leaves one call the daemon makes unproven by any child, against the rule that a form no child opened never opens in the daemon. C keeps every capture inside a consented session and every fault in a child. Its cost: the build is in the key, as in every probe phase, and §7.1 counts 30 agent releases in 8 days, so the first session after each update starts on the CPU path and moves to the route a few seconds in, with one encoder reopen and one key frame (§6.3). The move reads as a climb back on the ladder (§6.9), and the session's stats name it. `cross_adapter` off means no move, whatever the child says, and a session that ends first ends the child, with nothing cached. C2 would let a build that changes the route, FFmpeg or NVENC's open without bumping that constant open an unproven form in the daemon, the trap the build in the key exists for. In every option the frame stays in memory, is compared there, and is never stored or sent. **The operator's answer: C, with C1** (2026-12-02) |

## 11. Out of scope

- **Conferencing and the overlay,** except where the RC media path rides them. Mediasoup and the WireGuard path are untouched.
- **Splitting the rest of `peer.rs`.** About 6,900 lines remain, with `AgentPeer::new` at 1,314 and `attach_control_handler` at 598. That is worth doing, and it is another FR.
- **A rate-control law.** [FR-148](FR-148-path-measured-plan-follows.md) owns it. FR-63 did until FR-148 superseded it on 2026-11-16.
- **Alternatives already weighed:** a media worker process per session, libwebrtc on the agent, WebTransport, VVC, HEVC SCC, 10-bit and HDR (§5.8, §6.14). Each has a reason recorded, and a trigger where one exists.
- **WGC on the person's token for a SYSTEM install** (S2b's Q4, part 2c). A later FR of its own, opened only if a session read after R17 shows that the small-change latency matters (typing, a cursor, a small video), and only after an EDR canary of the helper's launch and its handle sharing. It would end §6.3's "No handle leaves the process", and R17's route stays its fallback on the lock screen, a secure desktop and a machine nobody is signed in to.
- **Native viewers.** The viewer stays a browser page with nothing installed.
- **Host-side consent, the macOS native panel and input injection,** beyond what `rc:media-plan` says about them.
- **Writing the product code in this PR.** This is a plan, and nothing here has shipped.

## 12. Field route

A cell the plan cannot reach is listed here, with who can. This follows `CLAUDE.md` §2's axes. §7.5's table binds it to phases: each agent phase names the arms it must read before its flip.

| Axis | Cell | How it is read | Who can reach it |
|---|---|---|---|
| Host | Unmanaged laptop | Sessions, L4, N-instruments on neo16 and the MacBook | A worker on neo16 under the live-system rails. The MacBook needs the operator or an OK |
| Host | GPO-locked corporate desktop (no admin, EDR, TLS inspection) | `agent_logs`, N16. **No `roomler exec`, ever** | L4 and S13 need a person (D8). The 2880×1800 laptop only in a window its owner agrees to |
| Host | Intel office desktop, the class holding about 95 % of `hevc_qsv`'s hours | `agent_logs`, N16. **No `roomler exec`** | A person, with its owner's agreement (D8, D16). Otherwise by release, and last |
| Host | Bare server | Linux agents, by read | A worker by read; no capture without a session |
| Host | VM | vmtest guests, software cells, Basic Render Driver | A worker |
| Network | Home NAT | neo16 and guests | A worker |
| Network | CGNAT | Not on any machine a worker holds. Fleet N16 by carrier | The operator, from a phone's mobile link. **Not reachable by a worker** |
| Network | Symmetric-NAT corporate LAN | Corporate laptops' `agent_logs` and N16 | Read only. L4: a person |
| Network | Consumer VPN | Not read today. A guest could carry one | A worker on a guest that carries one. Real fleet: the operator |
| Network | Enterprise full-tunnel VPN | Corporate laptops' `agent_logs` | Read only. **No worker can reproduce it** |
| Network | Forced relay, TURN and DERP | FR-98 cell 4's method, S5's rig | A worker |
| Platform | Windows | neo16, guests, corporate reads | A worker for all but corporate |
| Platform | Linux X11 | Guests, Linux hosts | A worker |
| Platform | Linux Wayland | A KDE guest; L4 cannot place its window there (N17) | A worker for stage numbers. L4: nobody yet. KDE asks twice, so a person accepts |
| Platform | macOS | The MacBook | The operator or an OK |
| Platform | Headless, containers, WSL, k8s nodes | Noop with no session: the proof is that it says so and does not spin | A worker, with a guest and by fleet read |
| Session | Attended desktop | neo16, MacBook | As above |
| Session | Locked screen | Guests; N18 (reads less than `probe-target`, and says so) | A worker |
| Session | SYSTEM or root service | neo16 under SYSTEM; guests; Linux root daemons by `pgrep`, not `systemctl` | A worker |
| Session | Nobody logged in | Guests | A worker |
| Viewer | Chrome and Edge on Windows, Chrome on Linux | A driven browser, after a candidate probe: one with no host candidates relays every session and reads the wrong path | A worker |
| Viewer | Firefox on Windows or Linux, with and without OpenH264 | A driven Firefox, one profile with the plugin and one without: R13's R-A and R-E (§13, 2026-12-06), and whether Firefox with H.264 should leave the RTP track for VP9 4:2:0 over the data channel (first frame, freezes, L4). No release Firefox is recorded yet (§5.5) | A worker |
| Viewer | Chrome and Safari on macOS | The MacBook | The operator or an OK |
| Viewer | Chrome on Android, Safari on iOS | 74 sessions in the week, with no decode read in any spec | **The operator only** |
| Measure | Display delay, D | A 240 fps camera (N14, D9) | The operator |

**Three cells only the operator can reach carry real weight.** The office-desktop class's L4 and canary, phones, and the enterprise VPN. AC12 records them as owed, by name. After each roll, the verification in `CLAUDE.md` runs: pods on the new image, online-agent count from the server as denominator, an RC session, an overlay pair, a tunnel forward.

## 13. Field log

A row that names a phase is that phase's read. Every other row is a read the plan rests on, and none of those is a phase's proof.

| Date (UTC) | Read | Result | Source |
|---|---|---|---|
| 2026-11-01 | A week of `agent_logs`, `remote_sessions`, `ws_sessions`, bounded server-side `$group`, window from 10-26 01:30Z to 11-01 22:30Z | §2.1's counts. `RESTARTS` on the database pod unchanged at 1. One pass, no second check | Private notes on the worker's issue |
| 2026-11-01 | S1, the lock test on the AMD panel adapter, then a guest's Basic Render Driver | A waiting acquire holds the lock | #3272 |
| 2026-11-01 | S2, Desktop Duplication on the dGPU | `0x887A0004` | §6.3 |
| 2026-11-01 | S3 from source, Chromium and WebRTC | 64 Hz metronome, gate at ≥ 148 | §6.14, §6.15 |
| 2026-11-01 | S6, S7 | The m-section exists on every DC session; reorder 0 on four H.264 cells | §6.5, §6.7 |
| 2026-11-01 | S8, two devices on RTX 5090 and Radeon 610M | +0.28 and +0.49 ms p50 at 2560×1600; lock p50 1 µs | §6.3 |
| 2026-11-02 | S9, S15 and the session-hours split, offline over the same raw reads, no new production read | 71.9 h of interactive use. `hevc_qsv` 47.6 h. VP9 mostly automated test sessions. Reconnects 0.71 per session-hour | §2.1, §3.5 |
| 2026-11-02 | One bounded `$group` over `agents`, for the reach of a pushed switch | 31 seen in 7 days: 4 report `noop`, 27 have no report, 0 `not_opted_in`. Versions: 0.4.195 on 25, older on 6. `RESTARTS` still 1 | §7.1 |
| 2026-11-02 | The same read again at 02:17Z, and the agent's order of checks | 37 seen in 7 days: 4 ever pushed, all `noop`, which needs both gates; 33 never asked, because an empty row gets no frame; 16 of them carry the default `revision: 0`. Of 7 online QSV hosts 1 is proven, of 5 `hevc_qsv` hosts none. `RESTARTS` still 1 | §7.1 |
| 2026-11-02 | Sparse and moving hours, offline over the same raw reads, and the plan's independent review | 69.2 h of windows: 45.9 sparse, 23.3 moving. `hevc_qsv` 3.0 moving of 46.9 | §2.1 |
| 2026-11-02 | S19, the 32 `agent_disconnect` endings, bounded reads of `agent_logs` | 10 control-socket closes with the host healthy, 9 inside a promote run; 12 process restarts; 5 hosts gone; 5 never started. `RESTARTS` still 1 | §8.1 |
| 2026-11-02 | Ledger content check | 627 of 698 within ±3 lines; 23 misses opened; no wrong anchor; 48 unopened. Review: 32 more rows opened, all right; 131 env names checked, one real miss, added | §4 |
| 2026-11-02 | This spec's own anchors, by script at `de6571f1a` | 295 of 295 in range; the 2 it could not resolve are Sunshine's, in another repository. That script checks range, not content. §4.2's 43 rows: 16 pass by identifier, 27 cite future names or none, and I opened their lines by hand. The plan's review opened 77 anchors and found 1 wrong, now fixed. The anchors added after the review were opened at the pin | this log |
| 2026-11-02 | **Two dead ends worth keeping.** The first draft ordered by sessions. The second ordered by session-hours and led with "two-thirds of real use is `hevc_qsv`" | Sessions put VP9 at 18 % and R4 at "93 % of hours"; by hours VP9 is 0.3 h of interactive use. Hours put `hevc_qsv` first, yet 94 % of its hours are sparse, it holds 13 % of the moving hours, and R4b's rate gain reaches about 1 moving hour, not 15 h. The plan's own review caught the second from data already on disk. The order in §7.3 is the corrected one | §2.1, §2.3, §7.3 |
| 2026-11-02 | **R1 RED**, production's viewer, the released 0.4.196 agent, a Windows 11 guest, VP9 4:4:4 over the data channel, a decode error forced by FR-132 AC3's method | Error to next paint: Chromium 10217, 9106, 10405 ms, Firefox 11198, 11472 ms, a new session for each. A gap: 1 delta reached the decoder, in 2 sessions. Playwright WebKit paints nothing on this rig, so Safari is unreached | #3293 |
| 2026-11-02 | **R1 before the merge**, the branch's viewer at production's API, the same agent and guest | Chromium 41-81 ms, 61-99 ms on a still screen, Firefox 45-104 ms, no new session. A gap: 0 deltas, key frame painted at 72-112 ms. Switch off: 10234, 10469 ms. A 4th error inside 10 s hands over to the watchdog, 9967 ms and one new session. The HEVC worker has Vitest only | #3293 |
| 2026-11-02 | **R1 GREEN**, production on `hosted-20261102-b8c6d1b`, the released 0.4.196 agent, the same guest with no GPU, VP9 4:4:4, read after the draw returns | Error to painted, the worker's own number: Chromium median 188 ms over 22 rounds, 64-1264 ms, 18 at or under 500 ms, one session a cell. Firefox 62-116 ms over 12. A gap: 0 deltas, key frame at 39-328 ms. The switch: 15204, 10690 ms, a new session each. `stats.decode_errors` 6, 6, 4 on the recovering cells. **Over the bar:** 527, 717 and 886 ms waited for a key frame that an ask inside `MIN_KF_GAP` could not get yet, each 36-137 ms after the last one, and every round with a key frame at most 233 ms before its error landed 542-869 ms after that key. That timing and the code point at the gap; no agent counter confirms it. 1264 ms was a single `drawImage` of about 930 ms with the viewer host at load 14, cause not established. **Open:** Chromium's session saw 65 key frames in about 100 s and Firefox's 8 in about 50 s, unexplained; R0's cause-tagged IDR is the instrument. A backlog drop right after a recovery: 0 of 38. **Unread:** the HEVC worker, Safari, a real GPU | #3293 |
| 2026-11-02 | **R2 RED**, the released 0.4.196 agent, production's viewer, a Windows 11 guest with its cells seeded until nothing opens | `paints=0 sessions=3 plans=0 overlay=""`: a black page, and no reason anywhere on it | #3293 |
| 2026-11-02 | **R2 before the merge**, the branch's agent and viewer at production's API, the same guest, 100 s past the first two backoffs | Chromium and Firefox: "This device could not start its video. It tried h264_nvenc, h264_qsv, h264_amf, h264_d3d12va and h264_vulkan, and none of them opened", `no_encoder`, through 5 sessions. The reason left the page 0 times by a mutation observer, against 4 on the viewer before the redial stage, and the backoff's banner stopped blaming the network. With real caps: VP9 over the channel painted, `rc:viewer-hz hz=60` in the agent's log on both browsers, and RTP's plan read `webrtc`/`h264`. Both skews paint with no page error. `ROOMLERD_MEDIA_PLAN=0`: no plan, no verb. **Unread until a release on a real GPU:** GPU to CPU form, the next cell landing on a real encoder, asked to granted. **`rc-media-silent` after #3279:** that seed now reads `webrtc`/`h264` and paints, so the silent page was read with the worker's decoder swallowed on a real session | #3298 |
| 2026-11-02 | **R2, the independent review's fixes**, the same candidate and guest, this head's viewer. A stop said 8 times over the control channel of a session that keeps painting, under motion, to time the sentence against the frames behind it; the decoder swallowed; the seeded stop past two backoffs | The viewer before the fix kept the injected stop 33-805 ms, all 8 under the 1 s settle. This head kept it 2304-2816 ms on Chromium and 2338-3360 ms on Firefox, then a later frame ended it. That proves the wiring and the wait, not a rate: on a real fault the frames end, and how often the old viewer lost the sentence there was not measured. Swallowed, Chromium and Firefox: "Data has arrived, and no picture has decoded from it", the reason left the page 0 times. Seeded, Chromium: "This device could not open a video encoder. It tried h264_nvenc, h264_qsv, h264_amf, h264_d3d12va and h264_vulkan.", 5 sessions, left the page 0 times, no network line past two backoffs | #3298 |
| 2026-11-07 | **R0 RED**, bounded reads on production at 13:27Z, agent 0.4.204, image `hosted-20261106-a5cb4d4` | `remote_sessions`, 7 days: 974 sessions, 0 with `video`, a chroma or a moving-seconds count. `agent_logs`, 6 h: 3,616 FFmpeg DC heartbeats from 3 agents, 0 with `capture_backend`, `frames_keepalive` or `maxrate_bps`. `RESTARTS` 1 before and after | #3293 |
| 2026-11-07 | **R3**, promoted as `hosted-20261107-00d2a3d`, Chrome on the dev box to a Linux lab desktop over a direct path | Default arm: HEVC (`hevc_vaapi`) and VP9 4:4:4 (`libvpx`) paint, 13 of 13 `rc:decodestat` carry `queue_arr_ms`, no console errors. Switch on: both codecs move the channel into the worker and paint. S11 unread: a still lab desktop runs far below 60 Mbit/s | #3293 |
| 2026-11-07 | **R0 GREEN, first read**, the sessions since 0.4.205's publish on agents now running it | All 8 ended DC sessions carry the summary with a cell id: `hevc_qsv` 3, `vp9_libvpx` 2, `hevc_vaapi` 2, `av1_nvenc` 1; 4 are lab sessions. `frames_painted` on 5 of 8. A small sample: the week's read decides Waves B and C | #3293 |
| 2026-11-07 | **R0 (N2), the `rc.l4` join**: one L4 bench in `target` mode, production's viewer, a Windows 11 lab guest with no GPU on the released 0.4.196 agent, VP9 4:4:4 over the data channel | 8 records, each with 7 of the 8 join fields; `target_fps` on none. The viewer's two sources for it, `rc:video-info`'s `fps` and the plan's `fps.granted`, are written only with `fps-high` on, which is off by default, so no default host could send it on any release. The PR that adds this row fixes it for the FFmpeg DC pump; its read is owed on a release that carries the fix | #3293 |
| 2026-11-07 | **R1 on a real GPU**: production's viewer (`hosted-20261107-00d2a3d`, default arm) in Chrome on the Windows dev box, HEVC on the hardware decoder, a Linux lab desktop on 0.4.205 (`hevc_vaapi`), direct. The failure was forced by a shim the page put in front of the served worker | FR-132 AC3's random 2 KB key chunk: 0 errors in 10, dropped silently (no Annex B start code). An SPS and an IDR NAL with random bodies: an error in 12 of 12, each replaced in place. Error to painted 77.9-207.6 ms in 10 rounds, 1592 and 2145 ms in 2, median 149.5 ms. The two over waited for the key frame behind a page main-thread stall of about 1 s: in one, the viewer's report reached the agent 1057 ms late, against -11 to +27 ms in the rest | #3293 |
| 2026-11-07 | **R2 on a real GPU**: production's viewer (`hosted-20261107-00d2a3d`) in Chrome on the Windows dev box, in a session to that same host. The Radeon 610M drives its 2560×1600 panel, and the RTX 5090 encodes. Agent 0.4.205 under the SYSTEM service, AV1 (`av1_nvenc`) over the data channel, direct | GPU form to CPU form: `gpu → cpu: adapter_mismatch` in `ladder` and on the stats pill, on every session, because capture runs on the panel's adapter and the encoder on the other. Asked to granted, forced with `fps_deny = av1_nvenc:120`: `120 fps → 60 fps: denied` in `ladder`, and the pill's title lists both arrows. The next-cell arrows were read on a Linux lab desktop the same day, so each kind of arrow R2 ships has now been seen on a real GPU | #3293 |
| 2026-11-07 | **R0 (N2) RED on the FFmpeg DC pump**: the same session, an L4 bench in `target` mode (`roomlerd probe-target` on the host). `fps_high` was switched off for the read and back on after | With `fps_high` on: 31 of 31 `rc.l4` records carry all 8 join fields (`target_fps` 120 on the grant, 60 under the deny). With it off: 3 of 3 lack `target_fps`, and the other 7 are present. The GREEN is owed on a release that carries #3554 | #3293 |
| 2026-11-07 | A rate granted above the panel's own: the same host, its panel at 60 Hz (it supports 240) | The viewer asked for 120, and the agent granted it as a trial: `frame rate decided … asked=Some(120) … refused=None … backend="system-context"`. The SYSTEM-context capture arm never read the display's rate, so FR-119's `refresh` refusal could not fire there. A 120 trial on a 60 Hz panel never concludes: frames 16.7 ms apart count as motion at 120 and reach half the rate, so it is not proven, and the encoder keeps up, so it does not fail either. Input to paint, direct, pooled: granted 120, p50 45.9 ms and p95 61.8 ms (960 round trips); granted 60, p50 43.7 ms and p95 61.3 ms (207). N1 at 120 and 144 cannot be read on this host until its panel runs above 60. The PR that adds this row has the arm read its refresh rate | #3293 |
| 2026-11-08 | **N1**, input to paint in motion: the Windows dev box as its own target again. Its panel ran at 240 Hz for the read, the operator agreeing; the RTX 5090 encoded. Agent 0.4.205 under the SYSTEM service, AV1 (`av1_nvenc`, CPU form) over the data channel, direct. An L4 bench in `target` mode, beside a topmost window repainting at 240 Hz | At 1080p, 120 was proven (118.3 fps, p90 encode 10.1 ms) and read p50 21.3 ms, p95 29.6 ms over 400 round trips. 144 was proven (148.3 fps, 7.4 ms) and read p50 21.5 ms, p95 38.1 ms over 360. 60 on the same pair read p50 24.2 ms, p95 33.8 ms, though it encoded a median 124 fps, because an unpaced SYSTEM-context capture delivers at the rate the desktop changes. At 2560×1600 the 120 trial failed with the host as the limit (58.1 fps, p90 encode 17.6 ms), which reads R4b's RED, and 60 read p50 33.9 ms, p95 47.4 ms. One machine is both ends, so no network is in the path | #3293 |
| 2026-11-08 | **SPC-46 GREEN and R0 (N2) GREEN** on agent-v0.4.206, the same host with its panel back at 60 Hz | With `fps_high` on and the viewer asking 120: `refresh_hz=Some(60)`, then `refused=Some((120, Refresh))`, and the page shows `120 fps → 60 fps: refresh`. With `fps_high` off: 8 of 8 `rc.l4` records carry `target_fps` (60), against 0 of 3 on 0.4.205 | #3293 |
| 2026-11-08 | **S11**: Chrome on the Windows dev box, in a session to the same host, direct, with agent 0.4.206 and production's viewer. To reach 60 Mbit/s, the read put a 2100×1250 window of 60 fps noise on the host's screen and set `rate_factor_av1` and `rate_factor_hevc` to 250. Each run reloaded the page with `roomler-rc-dc-worker` set and connected within half a second of the load. The arms alternated | AV1, three runs per arm at 68-74 Mbit/s and 51-55 fps. Arrival, relay against moved: 7.0 ms against 7.0 (mean p50) and 36.6 against 34.1 (max p95, spread 15.8). Event-loop lag p95: 1.4 against 1.6 ms. No long task in either arm. The relay's hop was under 1 ms for 98.4-99.7 % of chunks. One HEVC pair at 88-103 Mbit/s is confounded: in the moved run the host ran slower (fps p10 29, against 45). The transfer stays off by default. D18 | #3293 |
| 2026-11-08 | A page's epoch against its decode worker's: a blob worker created 162 s after its page, 15 round trips at 0.1-0.2 ms | The worker read 7.25 ms behind the page, about 45 ppm of wall-clock slew. The page read 7.3 ms ahead of `Date.now()`. A session whose worker started 47 s after its page timed 1 relay hop in a window of about 40 frames. `fwd_ms` drops any sample that reads negative, and every worker-side age, arrival and L4 is off by the same offset. S11 avoided it: offset −0.2 to +0.15 ms | #3566 |
| 2026-11-08 | The same bench, `hevc_nvenc` with its ceiling at 119.025 M | Encode pressure's 0.4× cut (`set_bitrate (AIMD)`, target 47.61 M) coarsened to the same 25 M rung as the ceiling. `maxrate_bps` stayed at 119.025 M and `rate_moves` at 0 for 19 heartbeats, at 99-116 Mbit/s on the wire. At the default factors, the first three AIMD cuts of any session whose ceiling is above 25 M land nowhere | #3050 |
| 2026-11-08 | **R0, early on 0.4.206**: bounded reads at about 09:50Z | 20 agents on 0.4.206, and 1 session since 03:00Z, with a cell. Every QSV session since 2026-11-07 (7 rows, three hosts) lacks `frames_painted` and `freezes`, though it carries R0b's summary and the viewer's `decode_errors`. Its heartbeats carry no viewer window and no age. These are viewers older than R0c, reconnected without a reload. The week's read re-checks. `RESTARTS` 1 before and after | #3293 |
| 2026-11-08 | **R0 N9 clock (#3566) GREEN** on production's `hosted-20261108-4297002`: Chrome on the Windows dev box, three connects from one page to a Linux lab desktop, HEVC over the data channel at 15 fps, direct | Workers made 225 s and 532 s after their page measured themselves 4.20 and 9.75 ms behind it, within 0.1 ms of an independent probe, and `fwd_ms` timed 790 of 831 relayed chunks (95 %) and 500 of 621 (81 %). With `roomler-rc-clock-cal=0`, a worker 7.5 ms behind timed 1 of 591. The misses are hops shorter than the measurement's error, about 0.1 ms on an idle page: each 1 s window timed 10 to 15 of its 15, and `HopStats` drops a sample that reads below zero. So N9's `fwd` undercounts the fastest hops, and its low end reads a fraction of a millisecond high. Age and arrival were not read separately | #3566 |
| 2026-11-08 | **R0, encode p90 on one pair**: production's `agent_logs`, the FFmpeg DC heartbeat's `avg_encode_ms` (the mean encode time per frame over a ~2 s window), split by the `agent_version` of the batch that carried it. The pair is an Intel office desktop on `hevc_qsv` and its usual controller, 1920×1080 at 60 fps, direct, CPU form: the most session time in the logs' 7 days, 18 sessions and 34.7 h. Up to 30 evenly spaced 60 s slices a session, the same rule on both sides | Before R0 (0.4.194 to 0.4.204): 12 sessions, 10,122 windows, p50 7.31, p90 7.79, p99 8.01 ms, per-session p90 4.63-7.91 (IQR 7.39-7.81). On R0 (0.4.205, 0.4.206): 6 sessions, 5,478 windows, p50 7.48, p90 7.83, p99 8.10 ms, per-session p90 7.45-8.04. A bootstrap over sessions puts p90 at +0.03 ms (95 % CI −0.17 to +0.20) and p50 at +0.17 ms (−0.07 to +0.64). The pump times the encode call alone, so this reads contention and the two releases' other changes on this cell, not R0's own cost per frame. The before side exists only in `agent_logs` and leaves production by about 2026-11-14; its per-window values are kept for the week's read. `RESTARTS` 1 before and after | #3293 |
| 2026-11-08 | **R0, the QSV `painted` gap narrowed**: bounded reads of `remote_sessions` since 2026-11-07 19:00Z, by controller | One controller's tab ran 8 sessions to two `hevc_qsv` office desktops, from 2026-11-07 19:07Z through three promotes, and none carries `frames_painted` or `freezes`. Another controller's two sessions to a third, on 0.4.206, carry both: 9,121 painted of 9,120 encoded and 22,728 of 22,754. The encoder is not the cause: the first tab runs a viewer older than R0c and reconnects in place at each roll (#3582). R0's ≥ 95 % read counts the agent's summary, which those 8 sessions carry. `RESTARTS` 1 before and after | #3293 |
| 2026-11-08 | **R0, the push drill**, on the operator's instruction: `rc_media_legacy = "stats"` pushed through the desired-config API under the operator's account, each row's other managed keys resent unchanged, to 10 grox devices on 0.4.206 | Every device answered within the same second. Applied: the Windows dev box, the opted-in corporate laptop, one office desktop on `hevc_qsv`. `not_opted_in`: two corporate laptops, the other online office desktop, a Linux lab desktop, a Linux lab server whose config now sets `remote_config_enabled = false` (it answered `noop` on 2026-10-30), the MacBook's daemon row and a Windows home PC. End to end on the two Windows hosts: 12 of 12 heartbeats ran without R0's window and their rows lacked the fold; after a pushed `""` the next sessions carried both again (painted 127 and 429). Every row is back on its original document | #3293 |
| 2026-11-08 | **R0 (D8), input to paint on `hevc_qsv` direct**: a corporate laptop with an Intel GPU and no AV1 encoder, `hevc_qsv` 4:2:0 on the CPU form, 1920×1200 at a target of 60, overlay round trip 4.0 ms. `probe-target` started from the laptop's Run dialog through the RC session on the operator's OK; the L4 bench in `target` mode on a still screen | 13 records, 520 round trips, 1 lost: p50 45.6, p95 103.5, p99 168.9, max 275.8 ms. **Corrected 2026-11-09:** first published as 14 records, 555 round trips and p95 97.1 ms, a read that pooled another viewer's `rc.l4` record in the same tenant (per-record p50 41.7 to 62.7 ms is over those 14). The session painted 2,470 of 2,468 encoded with 3 freezes. Over §3.4's 37 / 50; the one baseline there, `av1_qsv` on the GPU form, reads 40.0 / 90.1 raw. No ping monitor ran, so no outside-bursts figure. The moving arm is not read | #3293 |
| 2026-11-08 | **The MacBook at 120 in motion**, R12's baseline: `hevc_videotoolbox` 4:2:0 on the CPU form (Quartz through `scrap`), 3024×1964, direct over the overlay, a viewer on a 60 Hz panel. A local full-window canvas in a throwaway Chrome instance on the Mac drew at 120 (its own rAF counter) | 46 heartbeat windows at 119.9 / 120 / 120.1 fps (p10/p50/p90), none keepalive, 46 of 46 at or above 0.9 × 120. Encode p50/p90 3.6 / 3.7 ms, capture p50 4.7 ms, maxrate at the 25 M cap. The row: 11,284 encoded, 11,307 painted, 0 freezes, first frame 172 ms. §3.5's 40.8 % for this cell mixed idle windows in. The viewer painted all 120 into a 60 Hz panel, which R2's cap would refuse once on. L4 at 120 on macOS needs `probe-target` there | #3293 |
| 2026-11-09 | **N1 in motion on `hevc_qsv` direct**, AC1's moving arm: the same laptop, agent 0.4.206 and cell as the 2026-11-08 still read. Edge on TestUFO's "Multiple Framerates" page (strips at 60, 30 and 15 fps over a scrolling star field) beside `probe-target`, both started from the Run dialog through the RC session on the operator's OK; the L4 bench in `target` mode for 5 minutes | 28 records, 1,120 round trips, 2 lost, all `h265`/`yuv420`, `direct`, `target_fps` 60, 1920×1200: p50 54.8, p95 139.6, p99 238.8, max 632.8 ms. Against the still arm's 13 records: +9.2 ms at p50, +36.1 ms at p95. Both miss §3.4's 37 / 50. ⚠️ A viewer uploads `rc.l4` with no document agent id: the target is the line's own `agent_id` field, and a read must filter on it, since another viewer benched a second laptop in the same minutes | #3293 |
| 2026-11-09 | **N9's `fwd` inside the clock's error** (#3596, fixed by #3598): a tab to the Linux lab desktop, HEVC over the data channel at 15 fps, relayed through the page; #3566's rig plus the `clock-cal` message's new `rttMs` | After the roll the page posts `rttMs` beside the skew, and the worker read with a band of 0.2 ms: all 59 one-second windows timed every frame (885 chunks relayed, 882 timed, the rest in the open window). Today's two workers on the old build also missed only 1 or 2 chunks each, as their skews were measured within a few hundredths of a millisecond; the RED is #3566's read of 2026-11-08, 95 % and 81 %. The band's limit: Chrome's jittered rounding can push a real hop past it, about 1 reading in 10⁴, dropped as before | #3596 |
| 2026-11-14 | **R0 GREEN, the week's read**: bounded reads of production's `remote_sessions` and `agent_logs` from 2026-11-07 19:07Z to 2026-11-14 14:00Z, agents 0.4.205 to 0.4.220, the database client outside the database container | 774 sessions, 742 started. All 684 that carry R0b's summary carry a cell id, across 11 encoders: `vp9_libvpx` 429, `hevc_qsv` 79, `av1_nvenc` 54, `hevc_nvenc` 41, `hevc_vaapi` 23, `hevc_videotoolbox` 19, `av1_qsv` 18, `hevc_amf` 10, `h264_nvenc` 5, `h264_vaapi` 5, `vp9_qsv` 1. Of the 58 that started without one, 47 delivered no frame, 2 ran on 0.4.196, and 9 ran a DC pump on an R0 release: at least 684 of 693 DC sessions, 98.7 %. Since 0.4.220's push, 35 of 35, each with `frames_painted`. Encode p90 on the 2026-11-08 pair: 27 sessions and 19,821 windows on R0, p50 / p90 / p99 7.32 / 7.76 / 8.04 ms against 7.31 / 7.79 / 8.01 before; a bootstrap over sessions gives Δp90 −0.03 ms (95 % CI −0.14 to +0.10), z = −0.29. The QSV `painted` gap ended with the stale tab, last on 2026-11-10 19:58Z. N16's weights from the 684 summaries: 65.1 h of video, 16.4 of them moving (`hevc_nvenc` 8.6, `av1_nvenc` 2.5, `hevc_qsv` 2.5, `hevc_videotoolbox` 0.9, `av1_qsv` 0.9, `vp9_libvpx` 0.7, `hevc_amf` 0.4); `hevc_qsv` holds 35.4 of the 48.7 sparse hours. `RESTARTS` 1 before and after | #3293 |
| 2026-11-14 | **§3.5's freezes, the first fleet read**: the 60 most recent FFmpeg DC sessions with at least 60 s moving, up to 20 one-minute slices each. For each ~2 s heartbeat window, the rise in `viewer_freezes`, the window moving at 5 or more real frames a second (§2.1), beside the viewer's arrival gaps of 256 ms or more (`viewer_arr_gap_ms`) | The counter, moving windows: direct 1,098 in 15,964 s, 41.3 per 10 min; relay 485 in 9,416 s, 15.5 per 5 min. Arrival gaps ≥ 256 ms in the same windows: 15.4 per 10 min direct, 7.2 per 5 min relay. Direct by cell, counter / arrival per 10 min: `av1_qsv` 15.7 / 3.3, `hevc_nvenc` 19.8 / 9.0, `hevc_qsv` 57.5 / 12.1, `hevc_videotoolbox` 67.4 / 10.7, `hevc_amf` 198.8 / 103.2 (7 sessions). Not a read of the SLO: the worker counts every paint gap over 200 ms outside a media hold, so a window that moves and then stops counts its stop. N11 owes a gap qualified by capture time. VP9's and RTP's heartbeats carry no viewer fields | #3293 |
| 2026-11-15 | **§3.5's freezes, the first qualified read** (#3875's GREEN, part 1): every heartbeat of every session since the roll to `hosted-20261114-a89adc2` whose browser's `rc.connect` names the fixed build `6fa3d6cbf945a10a`, and of the same host's sessions on the build served before it, read through abutting one-minute windows, a window paired only with the heartbeat before it | One host and path has sessions on both builds: a Windows host on `hevc_nvenc`, direct, agent 0.4.221. Moving windows: 22 freezes in 6,714 s, 1.97 per 10 min, beside 23 arrival gaps of 256 ms or more; on the build before, 148 in 13,931 s, 6.37, beside 30. Windows with a freeze and no such gap: 2 of 24 (both hold one of 128-256 ms), against 163 of 200. Motion stops with a freeze: 1 of 154, against 25 of 847, as this host frames a keepalive about every 62 ms. No relay session and no host that frames few keepalives has run the fixed build yet | #3875 |
| 2026-11-27 | **R4a before the merge, a model and not a host**: a unit model of a DataChannel pump's empty arm (`capture::pace::tests`), on a test clock and once on a real one, red at the branch's first commit and green with both pumps behind `capture_wait`. A source test holds the two pumps to the model | Red: both arms read 1.0 ms on average and 2.0 ms at most for a frame that lands in the FFmpeg DC pump's 2 ms sleep, and 15,000 asks in 30 s on a still screen. Green, switch off against `rc_media_canary=capture_wait`: 1.0 / 2.0 ms → 0 on the FFmpeg DC pump, 4.2 / 8.2 ms → 0 on the VP9 DC pump at 60 fps, asks 15,000 → 1,875. On a real clock, mean and max: 1.7 and 3.4 ms → 0.15 and 0.26 ms, and 4.7 and 10.5 ms → 0.17 and 0.50 ms. That is the pump's share and the floor of the cut. The read on a host is owed: [FR-98](FR-98-input-to-photon-budget.md) §9 has both rows | #3275 |
| 2026-12-01 | **R4b before the merge, a model and not a host**: unit models of the capture stage (`capture::stage::tests`) on a test clock, red at the branch's seam commit (the stage's types and the FFmpeg DC pump's branches, every body that decides something stubbed) and green with that pump behind `capture_stage`. Two source tests hold the pump: off, it runs its own clock as before; on, its heartbeat appends `capture_stage` | Red: 23 of the 26 cells fail on the seam. The off-path source test passes there by design, and R4a's and #3918's source tests stay green. Green: 26 of 26. Throughput on the test clock with §2.3's c = 8.16 ms and e = 17.23 ms: 39.4 fps on the pump's clock, 58.0 on a stage (1/e). With a capture slower than its encode, 25 and 10 ms: 28.6 → 40.0 (1/c). `idle_refine` reads the same motion with a slow encode as with a fast one. A reopen lets go before it opens, a reopen onto `Noop` stops with its reason, and the stage's thread ends and lets go of its capture at a session's end, a stop and an aborted pump, within one bounded wait. A session on GPU frames never enters the stage, and a canary entry for it without `capture_wait` is refused. The read on a host is owed | #4769 |
| 2026-12-01 | **S16, a recycled readback buffer against a fresh one** (§8.2), before the merge: 2880×1800 BGRA with the SYSTEM-context DXGI path's copy (a zeroed buffer of stride × height, one copy per row from a pitched source), 600 frames an arm after 20 to warm, interleaved on one thread, two runs on a development machine with other builds running. Not measured: `CopyResource` and `Map`, the same on both arms | At p50, runs 1 and 2: a fresh buffer and its copy 3.33 and 3.72 ms, a recycled one 1.91 and 1.98 ms, a fresh buffer's free 0.73 and 0.77 ms. Saved a frame on the capture's thread: 1.42 and 1.74 ms at p50, and on average 2.41 and 2.63 ms with the free. Over the 0.5 ms bar, but R4b adds no pool: the buffer is allocated inside the backend's readback, which R4b leaves as it is, and the slot hands back only the frames the pump never took. The pool goes with the phase that moves the readback onto the stage | #4769 |
| 2026-12-02 | **S2b part 1**, the DXGI CPU path step by step on neo16, whose Radeon 610M drives the 2560×1600 panel at 240 Hz while the RTX 5090 encodes. A bench outside the daemon on production's own DXGI backend, in the signed-in session, elevated, on a quiet host, beside a 300×300 window repainting at 240/s. Nothing a device runs changed | Production's readback 5.62-5.79 ms p50 / 6.19-6.30 p90: `Map`'s wait 3.09-3.38 (the GPU copy itself 2.34-2.35) and the copy out 2.40-2.43, of which 1.32-1.38 is the first touch of a fresh 16 MB buffer. The cycle is 8.27-8.31 / 9.15-9.16 at 119.6-120.6 fps: the acquire waits another 2.5-2.7, because production holds the frame through the readback. The mapped memory is cached write-back, so streaming loads save only about 0.1. Early release with a reused buffer: cycle 4.20-4.26 / 5.40-5.41 at 222.3-223.2 fps. A ring of two staging textures with a reused buffer: readback 1.24-1.28, one frame later. The SYSTEM worker's hand-off copies no pixels (at most 0.2). Drivers: AMD 32.0.21045.29003, NVIDIA 621.01 | [#4784, part 1](https://github.com/gjovanov/roomler-ai/issues/4784#issuecomment-7338696329) |
| 2026-12-02 | **S2b part 2a**, where the SYSTEM service's extra readback goes: part 1's bench as a second duplication of the same output, beside two live 120-asked self-sessions on neo16 under the SYSTEM service, with #4769's 2304×1360 motion window. One condition taken away at a time, with the service's heartbeats, the Radeon's engine use per process and the 5090's P-state read beside each arm | The extra is `Map`'s wait: the GPU copy, still 2.15-2.33 ms on the GPU's clock, queues behind other work on a Radeon 3D engine 93-98 % busy. Beside the first session the service's own shape read back 11.72 mean / 9.23 p50 / 21.43 p90, `Map`'s wait 8.59 / 6.12 / 17.48 of it. The SYSTEM context adds nothing measurable: the bench in the signed-in session read within ±1 of the service's own 2 s means. Most of the extra is the host's desktop load, with no session open: 8.68 p50 / 10.11 mean. D3D11's copy runs on that 3D engine while the copy engine sat at about 3 %. A ring of two staging textures removes `Map`'s wait: 1.53-1.82 p50 at 30/s. A self-viewer draws on the captured Radeon, which a remote viewer never does, and brought viewer-rate cap episodes that held the encodes to 6-26 fps for 5-9 s. The 5090 held P4 under the HighRate pin, encode 4.61-4.97 | [#4784, part 2a](https://github.com/gjovanov/roomler-ai/issues/4784#issuecomment-7340726459) |
| 2026-12-02 | **S2b part 2b, Q3**, the copy engine and the cross-adapter route: a standalone bench on neo16 with no session, part 2a's motion window and the host's own load, at a lighter load (the Radeon's 3D engine 62-81 % busy) and a heavier one (92-97 %, part 2a's level). Every route checked byte for byte | **A D3D12 COPY queue reads the frame back:** the acquired surface, shared to D3D12, copies in 0.63-0.73 ms on the Radeon's copy engine against 2.2-2.3 on its 3D engine, and puts nothing on the 3D engine. D3D11On12 never delivers a frame (`DXGI_ERROR_ACCESS_LOST` on every acquire). At 120/s under the heavier load the copy-queue readback held 119.9/s at 3.5-4.0 p50 / 6.1-7.0 p90, where the ring of two delivered 99-103/s and production's shape 93-101/s. **The cross-adapter route** (the COPY queue into a buffer in a shared cross-adapter heap, then the 5090's copy queue into a D3D11 BGRA texture) held 119.9/s at both loads: acquire to the 5090's fence 5.55 / 7.02 p50 / p90 at the lighter load and 6.09 / 8.98 at the heavier, 0.38 of CPU a frame. Its time is the 5090's link, which follows the P-state: 16.4 MB takes 1.14 at Gen4 x8, 4.47 at Gen2 and 8.94 at Gen1, so the route reads 2.55 / 4.54 at Gen4, and Gen1 cannot carry 120. NV12 cannot cross as a row-major texture, so the hop carries BGRA. Against production's shape, about 5 better at today's load and about 10 in #4769's field. S2b recommends B | [#4784, part 2b](https://github.com/gjovanov/roomler-ai/issues/4784#issuecomment-7342841968) |
| 2026-12-02 | **S2b part 2c, Q4 and D5**, WGC on the person's token: a bench mirroring master's WGC backend with GPU frames on, its frame pool on the 5090, in the signed-in session, against Q3's route and the copy-queue readback, with full-window motion and with a small moving window; WGC and a duplication of the same output ran at once, to put both on one clock. And a design note from master's code: a SYSTEM install capturing through a helper on the person's token | At production's interval WGC delivered 118.5-119.7/s with full-window motion and 119.6-119.7/s with the small window, each frame already a texture on the 5090: ready 0.27-0.30 ms p50 / 0.33-0.37 p90 after it arrives, 0.14-0.17 of CPU a frame. With full-window motion Windows does the crossing, on the Radeon's copy engine (System, 4.9-5.9 %) and the 5090's 3D engine (DWM, 21.3-23.5 %), and DWM's CPU rises 28.3-33.7 points of a core (19.6-23.6 with the small window). WGC's stamp comes 1.68 p50 after duplication's. On one clock, composition to a ready texture, p50 / p90: WGC about 4.93 / 7.99 against Q3's route's 7.52 / 9.53, and about 1.63 / 3.79 against 6.69 / 9.33 with the small window; at the 5090's Gen4 link, about even under full-window motion (estimates). The helper can be built, at about five PRs and an EDR canary against about three for Q3's route, and never covers the lock screen, a secure desktop or nobody signed in. S2b's D5 recommendation stays B; a WGC helper would be a later FR of its own | [#4784, part 2c](https://github.com/gjovanov/roomler-ai/issues/4784#issuecomment-7345040669) |
| 2026-12-02 | S13: two D3D11 devices with a keyed-mutex pool into QSV, against one device. A standalone bench on production's capture-to-encode path, checked on neo16 first | Not measured on Intel. The 2880x1800 laptop (Intel 8086:B090) has Smart App Control on, so nothing was placed. The neo16 control reproduces S8: hand-off p50 0.20-0.26 ms; frame p50, two devices minus one, +0.30 ms on the 5090 and +0.27 ms on the Radeon with duplication (S8: +0.28 and +0.49). QSV stays on one device, by cell. windows-rs 0.58 reads a timed-out `AcquireSync` as `Ok`, so R5 calls it through the vtable | §6.3, #4807 |
| 2026-12-02 | R17's class read (§6.3's field plan, step 5), counts only: every Windows agent row's proven encoders and install scope, and the remote sessions started in the 7 days to 21:00Z. One bounded read, its client outside the database's pod; the pod's memory 70.9 % before and after, restarts 0 | The hello cannot find the class. It names encoders and cells, never their adapter, and no Windows row proves both an AMF and an NVENC encoder, though neo16 has an AMD panel and an NVIDIA GPU. No session read `adapter_mismatch`: FR-132's gate ships off. Upper bound this week: 2 SYSTEM installs whose only proven hardware encoder is NVENC (30 sessions, 9.3 h), and 1 that also proved QSV (11 sessions, 1.3 h). Step 5 stands: each host is read, or named with its owner, before `cross_adapter` flips | #4812 |
| 2026-12-03 | **R17 PR 3's RED on the release**, AC23's cell on agent 0.4.243: neo16 under the SYSTEM service with `zero_copy` and `fps_high` on (no restart), 120 asked, #4769's 2304×1360 motion window, and a viewer on neo16 itself by the operator's ruling. It is a self-session, so roomlerd's own share of the Radeon's 3D engine was read per process and the viewer-rate cap episodes were counted apart. 10 min 25 s, every heartbeat window kept | FR-119's first 120 trial on 0.4.243 failed after 20 s: 449 frames in 10.0 s of active time, p99 interval 24.8 ms, encode p90 30.9 ms per frame. The target became 60, cached for an hour or until an update. The HighRate pin went with the 120 target, and the 5090 dropped from P0/P4 on PCIe Gen4 to P8 on Gen1. Every window read `capture_backend=system-context` (the worker's lines `dxgi-direct-gpu`), `input_path=cpu` and `input_reason=adapter_mismatch`: the encoder reads each GPU frame back in its convert, ahead of the submit. The service encoded 38.9 frames a second at p50 in the trial (32 % of 120) and 36.9 after it (61 % of 60), against part 2a's 45.3-75.8, with encode p90 24.51. The SYSTEM worker held 14.6 % and 11.3 % of the Radeon's 3D engine (part 2a: 13.5-16.7 %): 0.38 and 0.31 points per frame captured a second, against about 0.20-0.24. The service host held none. No cap episode occurred, so every figure is the same outside episodes. Another session's build from 16:44:59 left the p50 unchanged | [#4812](https://github.com/gjovanov/roomler-ai/issues/4812#issuecomment-7385948258) |
| 2026-12-04 | **R17 PR 1's import-table read on the release**, agent 0.4.244: the published `agent-v0.4.244` per-Machine MSI, matched to its published `.sha256` sidecar and unpacked by an administrative install, whose admin sequence holds only the standard file actions, so nothing was installed and no custom action ran | `dumpbin /dependents` on `roomlerd.exe` lists `d3d11.dll` and `dxgi.dll`, and not `d3d12.dll`. In `dumpbin /imports` the only line that names d3d is `D3D11CreateDevice` from `d3d11.dll`, and `LoadLibraryExW` comes from `KERNEL32.dll`. The unpacked `roomlerd.exe` has a valid Authenticode signature with a timestamp. So the release binary does not import `d3d12.dll`: the import-table half of R17's "D3D12 is resolved at run time" is measured on the shipped build. The read does not show whether a session with both switches off ever loads `d3d12.dll`, which happens at run time. PR 2 owes the same read on the release that carries it | [#4812](https://github.com/gjovanov/roomler-ai/issues/4812#issuecomment-7396551745) |
| 2026-12-04 | **R17 PR 1's field step 2, case A**, on agent 0.4.244: neo16 under the SYSTEM service with `rc_media_canary = "cross_adapter"` in its config, put in by one restart and taken out by another (each cut the device's own tunnel routes for about 4 s, with no session live). One consented session from a browser on neo16 itself at the unlocked console: AV1 over a relay, 60 asked, 3 min 16 s | `gpu-cross` proved every form for the pair in one child run of 962 ms on a duplicated frame: `copy_readback`, and `cross_adapter` for `hevc_nvenc`, `av1_nvenc` and `h264_nvenc`. The verdict file's key is the pair's PCI ids and driver versions, the build and the OS build, with no LUID. Every `rc:media-plan` the page received read `gpu_cross: "proven"`, and the viewer's plan parser drops the field. The log has the child's start and its end with `child_ms`, and no line or time per form. The session stayed on today's path (`input_path=cpu`, `adapter_mismatch`): 30.7 fps at p50 against a 30 target (60 refused as `Constrained`), encode p90 21.5, no reconnect. Its encoder open overlapped the child's last 180 ms or so and took 204.5, inside this host's earlier 99-215. Owed from step 2: B, the locked case (the device's lock-on-end policy is `never`, so a session's end leaves the console unlocked, and the console is not locked for a test; B is read in a window where neo16 is locked by its user), the planted fault (only `gpu-cross-smoke --fault` plants it, and this read ran no roomlerd command), and the verdict across a reboot | #4812 |
| 2026-12-04 | **R17 PR 3's hardware rows, outside a session**: neo16 (a Radeon panel beside an RTX 5090) at an unlocked console, the 5090 holding only a browser. The PR's `#[ignore]` tests, run by hand in five rounds on its branch, the last on its final code: the pair's test in all five rounds, the other two in four. Not through the service: no session, no restart | The route lands a 2560×1600 frame on NVENC's device byte for byte from a stand-in source, and a 1280×800 box scales on NVENC's adapter. On the real desktop the landed frame equals `Map`'s, and frames land natively and in a box, the arm reading `dxgi-direct-cross`. 120 frames in a row, in four runs: the cross 0.79-1.08 ms p50 and 1.55-2.31 ms p90, the landing 1.29-1.34 ms p50 and 1.39-1.44 ms p90. The first frame makes the buffer and the landing pool: 9-10 ms and 13-15 ms in four of five runs, 116 and 273 ms in the other. On the desktop the first frame also makes both halves, and it crossed in 207-240 ms in four runs: once a session, at its first landed frame. With the switch on and no verdict, a class host's first 20 desktop frames were all CPU frames. PR 2's three hardware tests passed beside them in the four rounds that ran all six. None of this is a session: AC23 is the route's first read in the SYSTEM worker | #4851 |
| 2026-12-04 | **R17 PR 1's field step 2, the rest**, on agent 0.4.244: neo16 under the SYSTEM service, with case A's verdict on disk. Part 1: the installed daemon's `gpu-cross-smoke` run by hand at the unlocked console with no session live, two reference runs and one `--fault <step>` run at each of the child's seven steps, with `ROOMLERD_ZERO_COPY=1` in the diagnostic's own process from the second reference on. Part 2: two sessions from a browser tab on neo16 itself with `rc_media_canary = "cross_adapter"` in the config between two service restarts: S1 at the unlocked console with case A's file on disk, the device's `lock_on_end` at `always` for S1's start only, so its end locked the console; then S2 (case B) on the locked console with the file moved away | The planted fault: at each step the child ended there with `0xc0000409`, the fold kept the forms it had printed before it and refused every other form naming the step (`carry` kept `copy_readback`; `encode:h264_nvenc` kept `copy_readback` and `av1_nvenc`), the diagnostic exited 0, and the daemon was untouched (no restart, the verdict file unchanged, no log line). Windows Error Reporting logged each fault (events 1000 and 1001) and wrote a dump, with no dialog. The key equals the stored one in all ten fields in all nine runs. Without the variable, the first reference refused every `cross_adapter` form as `default_off`: the diagnostic hands its child none of the device's config switches, though `docs/encoders.md` said the child reads `zero_copy` as a session's does. S1: every plan `gpu_cross: cached:proven`, the key read once, no child, the file unchanged; its end logged `lock_on_end: the last session ended; the computer is locked`. Case B: every plan `gpu_cross: waiting:desktop:the console is locked`, no key read, no child, nothing stored or counted, and the session unharmed (3 min 22 s, no reconnect). Each restart cut the device's own tunnel routes for 4-6 s with no session live; the config ended as before restart 1 but for the daemon's run mark, `lock_on_end` at `never`, the console left locked. Owed from step 2: the verdict across a reboot, at the device's next reboot (staged) | #4812 |
| 2026-12-06 | **R13's RED on master** (`88640525a`), a unit test, not a field read: the viewer's rank as it shipped, against `decodes()` read from a browser's answers alone, in a truth table of 10 rows (H.264 and HEVC over the data channel at each chroma, AV1 at 4:2:0, VP9 4:2:0 from libvpx and from `vp9_qsv`, VP9 4:4:4 against an agent whose default is either, and H.264 on the RTP track) by 7 answer sets (Chrome or Edge with hardware HEVC and AV1, with no HEVC, with HEVC that is not hardware-smooth, Edge's `hev1` refusal, Firefox with OpenH264, Firefox with no H.264, and a hypothetical set where MediaCapabilities says yes and WebCodecs no). Each cell ran the real composable on three picks (the row's cell, its codec on chroma Auto, codec Auto) against five checks: the picker's verdict is `decodes()`; an offered pick runs; what runs is offered; what runs decodes; the decoder's profile is the requested chroma | **19 of 70 cells disagree, in 9 of the 10 rows** (H.264 4:4:4's agrees). Six causes: **R-A** the picker asked VP9 4:2:0 the profile 1 question, so Firefox lost VP9 in the picker while connect ran it (8 cells); **R-B** HEVC offered on WebCodecs alone where connect demanded hardware-smooth (2); **R-C** a rank rung took AV1 or VP9 on MediaCapabilities alone (2, hypothetical set only); **R-D** VP9 asked for 4:4:4 and configured profile 0 against an agent whose default is 4:2:0 (4, every Chromium set); **R-E** H.264 offered to a Firefox with no H.264 (2); **R-F** the last resort skipped AV1 that decodes in software, so that Firefox ended in `no_common_codec` (1). The fix, its GREEN (all 70 agree) and the field sessions it owes: [remote-control.md §11.23](../remote-control.md#1123-one-codec-rank-over-the-devices-cells-fr-135-r13) | #4897, the RED's commit `8c525add7` on #4901's branch |
| 2026-12-09 | **R17 PR 3's AC23 cell on agent 0.4.246, unread.** neo16 under the SYSTEM service with `zero_copy` on and `rc_media_canary = "capture_wait,capture_stage,cross_adapter"`, put in by one restart. The viewer was a browser on neo16 itself, asking 120 at the original resolution, and every session ran AV1 4:2:0 (`av1_nvenc`), the page's own pick. Four sessions: Z1, Z1b, Z2 and Z3 | Each self-session paired over TURN on that day's network (`relay=true`, carrier `turn`). neo16's own browser never paired host to host over IPv4 there; its 120 sessions of 12-02 and 12-03 had paired over IPv6. FR-119 refused 120 before any trial in every session (`refused=Some((120, Constrained))`, base 30), so they ran at 30. AC23 is **unread**, neither RED nor a skip: no trial ran, and the frame-rate class cache holds no verdict under 0.4.246's key. AC24 (Block C) did not run. One later pairing (16:17Z) was direct, the agent's `srflx` with the browser's `prflx`: FR-119 went for 120 (`want=120 refused=None`), and that session was ended before any trial | #4812 comment (12-09) |
| 2026-12-09 | **R17 PR 1's proof states on agent 0.4.246**: the child's tries under one key, and the cap, in the same AV1 (`av1_nvenc`) sessions. Z1 had a still desktop. Z1b and Z2 had a 240 Hz motion window presenting for 20 s before the connect. Z3 came after the cache | Tries 1-3 all read `could_not_try:reference:a uniform frame proves nothing` (`child_ms` 260-263). After the third, `gpu-cross.json` reads `could_not_try=3`, cached. Z3 ran no child (the key read and no `the proof ran` line), and its `rc:media-plan` read `gpu_cross = cached:could_not_try:...`. The session's claim stayed `form="map"`, with `why` naming the cached state. The route did not prove on this build, so AC25's move is unread. The child takes the duplication's first frame and reads no `LastPresentTime` (`system_context/gpu_cross.rs:490-543`), one candidate for the uniform frame. Its fix is #4921 | #4812 comment (12-09), #4921 |
| 2026-12-09 | **R17's push path on agent 0.4.246**: the Device configuration dialog's push of `rc_media_legacy = "cross_adapter"` to neo16 | `rc:agent.config ignored — this device has not opted in ... revision=1`. The row read `refused` / `not_opted_in` and was then withdrawn with Stop managing, so nothing was applied. AC25's push, AC27's on/off pairs, and the VP9 and 4:4:4 sessions with R17 on and off are **unread** | #4812 comment (12-09) |

## 14. Results: the measured gain

The operator asked on 2026-12-03 for measurable results at the end of this program, enough to say by how much each step improved remote desktop. §7.4's expected gains are reasoned, or a spike's, and most of §9 says a step passed, not by how much. Each phase also ends by deleting its old path (§7.1). After that the old path cannot be read on the same build, so a before that was never read is lost for good. This section holds each phase's before and after as they are read, and the headline for the whole FR. AC27 closes on it.

**How a pair is read.**

- **Conditions.** One host, build, load and instrument, in one window. A phase's own RED and GREEN in §7.5 give the method where they name one. Otherwise a path with a switch is read off and on, alternating, at least two rounds of each: off by its `rc_media_legacy` entry, on by `rc_media_canary`, and a viewer phase by its stored switch. N0's colour, motion and text pages are the load where they apply. They are not in `scripts/rc-bench/` yet, so until N0 lands a row names the page it ran.
- **The statistic.** Each metric's own, named in its row: p50 and p90 for a time, or every reading when a run has fewer than ten; the mean for a rate; freezes in §3.5's units, per 10 min of moving windows direct and per 5 min relayed; reconnects per session-hour.
- **The change.** After minus before, and that difference divided by before, in %. A time, a count of freezes and a share of an engine's use are better when the change is negative. A rate, and a share of sessions or windows that reach a target, are better when it is positive. Each row says which. A before of zero has no ratio, and its row says so.
- **Attribution.** Release-to-release readings are confounded: FR-148, FR-132's flips and FR-70's phases change the same sessions. So a phase's gain is its own switch A/B. An instrument has no before on its own build, so R0's pairs are its own RED and GREEN, release to release, and its row says so. The headline is the whole FR's total, read on §3.4's baseline cells at R0 and again at the close, and every other FR's change to those sessions is inside it. A metric whose meaning changed between its two reads is no pair. Since #3875 `freezes` counts only what the host's own framing does not explain (§3.5), so the first qualified read, 1.97 per 10 min moving against 6.37 on the build before on one host [M §13 2026-11-15], measures the new rule, not fewer freezes.
- **The delete gate.** No `delete` PR merges before its path's pair is in the table below. It is one more condition of §7.1's gate: once a path is deleted, its before cannot be read on the same build.

| Phase | Expected gain (§7.4) | Metric, instrument | Before | After | Change | Host, load, window | Evidence |
|---|---|---|---|---|---|---|---|
| **R0** | None directly: most of §3.4's unknowns become numbers, a push's reach is known, log scraping ends | Coverage: DC sessions whose row carries the summary with a cell id, by bounded reads of `remote_sessions`. Cost: encode p90 on one pair, from the FFmpeg DC heartbeat's `avg_encode_ms` | Coverage: 0 of 974 sessions of any transport [M §13 2026-11-07]. Cost: p90 7.79 ms, 12 sessions, 10,122 windows [M §13 2026-11-08, 2026-11-14] | Coverage: at least 684 of 693, 98.7 % [M §13 2026-11-14]. Cost: p90 7.76 ms, 27 sessions, 19,821 windows [M §13 2026-11-14] | Coverage: +98.7 points, from 0, so no ratio; higher is better. Cost: −0.03 ms, −0.4 %, 95 % CI −0.14 to +0.10, inside spread; lower is better | Coverage: the fleet, the 7 days to 2026-11-07 13:27Z, before any R0 release, against 2026-11-07 19:07Z to 11-14 14:00Z on 0.4.205 to 0.4.220. Cost: an office desktop on `hevc_qsv`, 1920×1080 at 60, direct, CPU form, and its usual controller, 0.4.194 to 0.4.204 against 0.4.205 to 0.4.220 | R0's own RED and GREEN (§7.5), release to release by design, so the cost side also reads the releases' other changes on that cell. §3.4's input-to-paint cells with any reading went from 2 to 5 of 27, the 3 new ones partial. #3293's comments of 2026-11-07 and 2026-11-14 |
| **R1** | Recovery 9.4-10.2 s → ≤ 500 ms | A forced decode error to the next paint, by FR-132 AC3's method: the worker's own `decode recovered`, read after the draw returns | Chromium 9,106, 10,217 and 10,405 ms, p50 10,217; Firefox 11,198 and 11,472 ms; a new session each [M §13 2026-11-02, R1 RED]. The switch off on the after's build: 15,204 and 10,690 ms, a new session each [M §13 2026-11-02, R1 GREEN] | Chromium p50 188 ms and p90 717 over 22 rounds, 64-1,264, 18 at or under 500; Firefox 62-116 ms over 12, the range alone on record; no new session [M §13 2026-11-02, R1 GREEN] | Chromium p50 −10,029 ms, −98.2 %. Firefox, worst against worst: −11,356 ms, −99.0 %. Lower is better | A Windows 11 guest with no GPU, the released 0.4.196 agent, VP9 4:4:4 over the data channel, screen noise, 2026-11-02: the RED on production's viewer before R1, the after on `hosted-20261102-b8c6d1b`. The agent and the guest are the same on both sides | #3294. The switch-off arm reads the old path on the after's build. p90 is the 20th of 22 rounds by nearest rank: the four over 500 read 527, 717, 886 and 1,264 ms. On a real GPU, HEVC on Chrome's hardware decoder read p50 149.5 ms, 10 of 12 at or under 500 [M §13 2026-11-07], with no before on that host. AC3 stays partly met, on the tails |
| FR-148 P4b-6 (#4626) | None claimed: R1's gap rule moves into the viewer's frame order | — | no pair: FR-148's phase, which moves R1's rule and claims no gain of its own | — | — | — | FR-148 (#3953) |
| FR-148 P4b-6 step 6b (#4644) | Past R1's budget the decode path restarts in place, and every stall ends | R1's GREEN, read again once it rolls (§7.5) | no pair here: the restart's own gain is FR-148's | owed: one forced error still paints in 500 ms or less, on a build that carries #4644 | — | R1's rig | FR-148 (#3953) |
| **R2** | A black page names its reason. A 60 Hz viewer stops asking for 144, once the grant cap rides after the gates | Sessions whose page says why it is black, on a guest whose cells are seeded until nothing opens (R2's RED and GREEN). The grant cap: what a 60 Hz viewer is granted | Reason: 0 of 3 sessions name one, `paints=0 sessions=3 plans=0`, a black page with no words [M §13 2026-11-02, R2 RED]. Grant cap: owed | Reason: 5 of 5, in Chromium and Firefox, held through every redial and two backoffs, and gone from the page 0 times [M §13 2026-11-02, R2 before the merge, and the review's fixes]. With `ROOMLERD_MEDIA_PLAN=0` on that build, no plan [M §13 2026-11-02]. Grant cap: owed, as it ships off | Reason: +100 points, from 0, so no ratio; higher is better | One Windows 11 guest, 2026-11-02: the RED on the released 0.4.196 agent and production's viewer, the after on #3298's agent and viewer at production's API | #3298, agent 0.4.198. Each kind of arrow R2 ships was read on a real GPU on 0.4.205 [M §13 2026-11-07], with no before there. The cap's pair is read when it is turned on |
| **R3** | Main thread out of the path, one of three copies gone, −760 lines. S11 read no `fwd` gain, so the transfer stays off | S11, by `roomler-rc-dc-worker`: a frame's age when its last chunk reaches the worker, as the p50 of each 1 s window's mean and the p95 of its max, and the page's event-loop lag p95 | The relay, switch off: arrival 7.0 / 36.6 ms, lag 1.4 ms [M §13 2026-11-08] | Moved into the worker, switch on: arrival 7.0 / 34.1 ms, lag 1.6 ms [M §13 2026-11-08] | Arrival p50 0.0 ms, 0 %; max p95 −2.5 ms, −6.8 %, inside a run-to-run spread of 15.8; lag +0.2 ms, +14.3 %, the arms' ranges overlapping. Lower is better. No gain outside spread, so the transfer stays off (D18) | Chrome on the Windows dev box, a session to the same host, direct, agent 0.4.206 and production's viewer, AV1 at 68-74 Mbit/s and 51-55 fps, three runs an arm, alternating, 2026-11-08 | #3552; #3293's comment of 2026-11-08. A fast viewer with a quiet page had no long task for the move to take off its main thread, and R13's browser-class reads read the relay's tail again. The lines are counted at the close (AC15) |
| **R9** | Dv1-Dv20 become visible and testable | — | no pair: derive only, so nothing a session sends changed; its proof is a byte-identical gate (§7.5) | — | — | — | #3545, agent 0.4.206 |
| FR-132 flips, by cell (D2) | In motion about 2.4-4.5 ms a frame and about a third less CPU; on `hevc_qsv` a keystroke's frame about 2-3 ms [reasoned] | FR-132's AC5 and AC6, per cell | no pair here: FR-132's phase, read per cell by FR-132 (#3141). Its effect is inside the headline | — | — | — | D2, D16 |
| **R4a** | About 1.9 ms mean and 3.8 ms maximum off a DC frame, in both modes, and calls ≤ 2,000 per 30 s [reasoned, #3275] | #3275's own, by `capture_wait`: L4 p50 / p95 on FR-98 cells 3 and 4 at two or more runs an arm, and calls per 30 s | owed: #3275's A/B, after #3275's first box (#3293's step log of 2026-11-28) | owed: the same A/B | — | FR-98 cells 3 and 4 | #4545, built and off by default from 0.4.240. §13's row of 2026-11-27 is a unit model, not a host, and no session's pair |
| **R4b** | 37.6-38.6 → ≥ 50 fps at 2880×1800 on the CPU form. A reopen stays on DXGI. The stage R8 and R12 stand on. No rate gain on `hevc_qsv` 1080p | R4b's RED and GREEN, by `capture_stage`: fps in moving windows on the CPU form, L4 on cells 3 and 4, N10 and L4 on `hevc_qsv` 1080p at 60 | owed: `capture_stage` off on R4b's build. The RED on 0.4.205, 58.1 fps on neo16 at 2560×1600 asked 120 [M §13 2026-11-08], is a release-old reading, not this pair's before | owed: `capture_stage` on | — | neo16 under SYSTEM at 120; the 2880×1800 laptop in a window its owner agrees to (§7.5) | Draft PR #4782 |
| **R5** | About 1.5 ms mean net wake [reasoned], no 0.6-0.9 s reopen at a lock edge, no lock tails, 15,500 → 2,000 calls per 30 s | R5's RED and GREEN, by `zero_copy_shared`: calls per 30 s, encode p90 on the same pair, a reopen across a lock edge | owed: `zero_copy_shared` off on R5's build. On Intel, S13 is not measured [M §13 2026-12-02], and R5's canary reads it | owed | — | A zero-copy host per cell; an Intel host by R5's canary (§8.2) | — |
| **R17** PR 1, `gpu-cross` | None of its own: the proof R17's two forms run on | — | no pair: a proof, and no frame a session sends changes | — | — | — | #4824, in 0.4.244. Field step 2 read on 0.4.244 but for the reboot, which is owed (AC25) [M §13 2026-12-04] |
| **R17** PR 2, `copy_readback` | The CPU path's readback 2.59 against D3D11's 5.81 ms p50, off the Radeon's 3D engine [M #4784, a bench outside the daemon] | AC24, by `copy_readback`: the readback's p50 and p90, the rate at 120, the Radeon's 3D engine by process, with R4b's stage on and off | owed: `copy_readback` off, D3D11's `Map`, in the after's window. AC24's read on neo16 comes once a release carries R17's PR 2, and it is this FR's owner's | owed: the same read, `copy_readback` on | — | neo16 under SYSTEM at 120 (§6.3's field plan, step 3) | S2b's figures are a spike's, not the shipped path's |
| **R17** PR 3, `cross_adapter` | On neo16 at 120 a texture NVENC can take 5.55 ms p50 after the acquire at 119.9/s, where the CPU path takes 10.3-10.9 at 111/s, sums of p50s [M #4784, a bench outside the daemon] | AC23, by `cross_adapter`: §3.5's delivered rate at p50 and p5 of moving windows, encode p90, the service's share of the Radeon's 3D engine | owed: `cross_adapter` off on PR 3's build, the same day (AC23). S2b part 2a's self-session read is a spike's, not this pair's before | owed: AC23 | — | neo16 under SYSTEM at 120, the field's motion window, a viewer on neo16 itself (a self-session: roomlerd's own share of the Radeon's 3D engine read per process, viewer-rate cap episodes reported apart) | §6.3's field plan, steps 1 and 4: its RED runs on the release before PR 3 |
| **R6** FR-70 M3b | Frame path off the AIMD | — | no pair here: FR-70's phase, proved byte-identical (§7.5), so no gain is claimed | — | — | — | FR-70 |
| **R7** | Numbers that controller and thresholds can trust. Lag does not change | R7's RED and GREEN, by `dc_sink`: `dc_lock_ms` against `send_wait` and age on a relay session; freezes, IDRs and L4 in a week's compare | owed: `dc_sink` off in the week's compare | owed | — | A relay session; the fleet for the week | Its gain is in what the numbers contain, so its pair shows the wait moving into `send_wait`, not a change in lag |
| **R14** | Fewer and shorter freezes on a lossy relay, where its arm reads clean; gain unmeasured | R14's RED and GREEN, by `sctp_rto`: freezes per 5 min relayed (§3.5), on S5's rig and the fleet | owed, only if its RED reads (S5). §3.5's relay counts are another rig's, counted before #3875's rule, so not this pair's before | owed | — | S5's rig: a netem guest at 1 % loss and RTT 80 ms, carried on UDP and on TCP | Conditional (§7.3) |
| FR-63 B2, B3; FR-62 A4 | One controller, eight estimators and about 1,500 lines gone | — | no pair here: FR-148 P5's and FR-62's phases, read there. FR-148 owns the rate-control law (§11) | — | — | — | FR-148 (#3953), FR-62 |
| **R8** | −4,040 lines net. VP9's inline rebuild stall gone. A stage exit reaches the viewer | R8's RED and GREEN, by `encode_stage`: the stall at a dims change on a VP9-only Linux host; N16's summary on an FFmpeg pair | owed: `encode_stage` off on R8's build | owed | — | A VP9-only Linux host; an FFmpeg pair | The lines are counted at the close (AC15) |
| **R10** | The #3245 class is unreachable. −2,618 lines with D3, −500 without | R10's RED and GREEN, by `cell_table`: sessions that advertise what they cannot open; the hybrid rule's cell and encode time on the laptop class §7.5 names, by `agent_logs` | owed: `cell_table` off on R10's build | owed | — | A guest seeded with #3256's class; that laptop class by `agent_logs` | The lines are counted at the close (AC15) |
| **R11** | −978 lines net. The contract has no exception left | R11's GREEN, by `rtp_sink`: L4 on the RTP cell, a pair that should read no worse | owed: `rtp_sink` off on R11's build | owed | — | The RTP cell, H.264 on `<video>` | The gain is the lines, counted at the close (AC15) |
| **R11b** | §4.2's "two front doors" row closes | R11b's GREEN, by `recording_door`: FR-85's recording read, a pair that should read no worse | owed: `recording_door` off | owed | — | An HQ recording and an export on each OS | The gain is structural |
| **R12** | §3.5's delivered rate at 120 and 144 on the cells that fit; today 0.9-42.1 % of windows reach 90 % of target, idle windows mixed in | R12's GREEN, by `high_refresh`: §3.5's delivered rate at p50 and p5 of moving windows, and L4 at 120 and 144 | owed: `high_refresh` off on R12's build. §3.5's fleet figures and the MacBook's 46 of 46 [M §13 2026-11-08] are the headline's before, not this pair's | owed | — | NVENC on WGC on neo16, VideoToolbox on the MacBook | — |
| **R13** | −1,559 lines. Picker and decoder cannot disagree | R13's RED and GREEN, by `roomler-rc-rank-legacy`: the truth-table rows where `decodes(codec, chroma, profile)` and today's rank disagree; one field session per browser class | owed. If no row disagrees, the phase's value is deletion only, and this row says so (§7.5) | owed | — | Each browser class in §12, phones included | — |
| **R15** | −500 lines, and the knobs at §4.3's end state | — | no pair: deletions on counters that read zero. The lines and knobs are AC15's and AC16's, at the close | — | — | — | — |
| **R16** | §9's docs criterion | — | no pair: docs only | — | — | — | — |

**The headline: the whole FR, before and after.** Before is the baseline R0 started from: §3.4's B cells, with the partial readings named as partial, and §3.5's delivered rate as the plan read it. After is read at the close on the same host, cell, tier and method. A cell nobody can reach then names who owes it (§12).

Input to paint, L4 in `target` mode, p50 / p95 in ms, to paint, hardware decode:

| Tier | Resolution | Path | Mode, cell, host | Before | Kind | After |
|---|---|---|---|---|---|---|
| 30 | 1080p | Relay at RTT 80 | FR-98 cell 4, `hevc_qsv` 1920×1200 on the CPU form, a corporate laptop, a forced relay | **131 / 206** raw; 130 / 144-149 outside bursts [M FR-98 §9 cell 4] | B | owed, at the close |
| 60 | 1080p | LAN | Sparse, near-static: FR-98 cell 3, `av1_qsv` 1920×1200 on the GPU form, over Wi-Fi | **40.1 / 49.1** outside bursts; 40.0 / 90.1 raw [M FR-98 §9 cell 3] | B | owed, at the close |
| 60 | 1080p | LAN, direct | Sparse: `hevc_qsv` 1920×1200 on the CPU form, a corporate laptop | 45.6 / 103.5 raw; no ping monitor ran [M §13 2026-11-08] | The B cell on `hevc_qsv`, one run | owed: a person (D8) |
| 60 | 1080p | LAN, direct | Moving: the same laptop and cell | 54.8 / 139.6 raw [M §13 2026-11-09] | The B cell on `hevc_qsv`, one run | owed: a person (D8) |
| 60 | 1080p | A session to the same host | Moving: `av1_nvenc` on the CPU form, neo16, the dev box, as both ends | 24.2 / 33.8 [M §13 2026-11-08] | Partial: no network in the path | owed, on neo16 as read then |
| 60 | 1440p, 1600p | A session to the same host | Moving: the same, at 2560×1600 | 33.9 / 47.4 [M §13 2026-11-08] | Partial: no network in the path | owed, on neo16 as read then |
| 120 | 1080p | A session to the same host | Moving: the same | 21.3 / 29.6 [M §13 2026-11-08] | Partial: no network in the path | owed, on neo16 as read then |
| 144 | 1080p | A session to the same host | Moving: the same | 21.5 / 38.1 [M §13 2026-11-08] | Partial: no network in the path | owed, on neo16 as read then |

Delivered rate against the granted (§3.5). Its SLO is ≥ 95 % of the granted fps at p50 of moving windows and ≥ 90 % at p5. The plan's fleet read counted the share of windows at or above 0.9 × the target with idle windows mixed in, so the close reads that share the same way, and beside it the moving windows alone (§2.1's rule).

| Cell, form, tier | Before | After |
|---|---|---|
| `av1_qsv` 2880×1800 at 60, GPU form | 78.6 % of windows at ≥ 0.9 × the target [M fleet, §3.5] | owed, at the close |
| `av1_qsv` 2880×1800 at 60, CPU form | 0 % [M fleet, §3.5] | owed, at the close |
| `hevc_videotoolbox` 2880 at 120, CPU form | 40.8 % [M fleet, §3.5] | owed, at the close |
| `hevc_videotoolbox` 2880 at 120, GPU form | 0.9 % [M fleet, §3.5] | owed, at the close |
| `av1_nvenc` 2560 at 144 | 42.1 % [M fleet, §3.5] | owed, at the close |
| `hevc_nvenc` 2560 at 144 | 3.1 % [M fleet, §3.5] | owed, at the close |
| `hevc_videotoolbox` 3024×1964 at 120, CPU form, in motion | 46 of 46 windows; fps p10 / p50 / p90 119.9 / 120 / 120.1 [M §13 2026-11-08] | owed: the operator, or with an OK (§12) |
