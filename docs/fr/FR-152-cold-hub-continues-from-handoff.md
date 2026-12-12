# FR-152: A cold hub continues from its handoff — a prompt nobody typed starts a fresh context, not a full re-read

**Issue:** [#4290](https://github.com/gjovanov/roomler-ai/issues/4290) · **Status:** closed 2026-11-30, with every
criterion verified. P3's lab covered AC1 to AC7. AC8 held over seven days on the live hubs, from 2026-11-23 18:17:35Z
to 11-30 18:17:35Z: every prompt nobody typed that met a cold cache with a re-read of 150k or more has its
`events.log` line. Claimed 2026-11-22; D1 decided the same day (allow); P0 done the same day; P1, P2, P3's lab and P4
(the docs) done 2026-11-23. Builds on [FR-131](FR-131-hub-coordinator.md)
(the hub) and [FR-136](FR-136-hub-process-hygiene.md) (hub-guard, the idle handoff and its gate). The engineering
reference is [`agent-hub.md` §12.5](../agent-hub.md#125-the-cold-rotation), beside §12.4, the idle handoff. Like
FR-136, it changes the operator's tooling under `~/.claude/` and no product code, so the design names files and
functions there rather than repository lines.

**Anchors:** master `d885918c3` (closed 2026-11-30): this spec is the record of the work, and its links read at that
commit.

## Goal

A hub coordinator (FR-131) is one long Claude Code session per hub. Few of its prompts are typed by a person. The rest
arrive on their own:

- the cron tick `/hub tick <id>`, every 20 minutes unless the hub sets another schedule;
- workers' messages (`STARTED`, `HANDOFF READY`, questions);
- background-task notifications.

Its context grows to several hundred thousand tokens. The prompt cache keeps that context for an hour, counted from the
start of the last request that read or wrote it. A prompt that arrives later re-reads the whole context at the
cache-write price. On Opus 5.5 that is $8 per million tokens, 40 times the $0.20 a read from the cache costs.

Nothing stops that re-read today. Cache Keeper holds a cold prompt only when a person typed it. hub-guard 0.5.0 writes
the idle handoff while the cache is still warm, but the next prompt still goes to the old context.

**Goal.** When a prompt that nobody typed reaches a hub coordinator whose cache is cold and whose re-read would be
large, the old context is not re-read. The hub continues in a fresh context, from its handoff and its state on disk,
through `/hub resume <id>`. A worker's message or a task notification that arrived is kept on disk, and the fresh
context reads it. A person's prompt is never touched.

## Evidence

### Every measured cold re-read was started by a prompt nobody typed

The bl1 hub's coordinator transcript of 2026-11-04 → 11-19 (1,308 API responses) holds 90 cold re-reads. A cold re-read
here is a response that came more than an hour after the previous one, with a prompt of at least 150k tokens, less than
a fifth of it read from the cache.

| What started it | Cold re-reads | Tokens written to the cache |
|---|---:|---:|
| the cron tick | 79 | 37.2M |
| a worker's message | 11 | 6.3M |
| a person's prompt | 0 | — |
| a task notification | 0 | — |
| **all** | **90** | **43.5M**, about $348 at $8 per million |

The median re-read was 454k tokens and the largest 857k. 87 of the 90 had exactly one prompt in the gap before them, the
one that started them, so no tick in between had been refused. The gaps came from the tick's schedule: from 11-08 the
hub mostly ticked on `37 */3 * * *`, once every three hours. A tick that far apart always finds the cache cold, so from
11-09 to 11-18 the hub re-read its whole context about eight times a day.

### The case that opened it: bl1 on 2026-11-22

Today's coordinator keeps no transcript. This is read from Cache Keeper's snapshot, hub-guard's record and the hub's
`events.log`.

| Time (UTC) | What happened |
|---|---|
| 09:11:59 | The last model request. From 09:12 a usage limit refused the requests that followed. |
| 09:31:43 | A cron tick's turn ended after 0 s without a model request. |
| 10:11:59 | The cache went cold. |
| 10:16:43 | The third-party idle-handoff plugin came due on the cold cache. hub-guard's gate skipped it, at no cost. |
| 10:53 | The first tick that went through again re-read about 325k tokens cold. Cache Keeper priced it at $2.60; from a warm cache it would have cost about 7 cents. |

hub-guard 0.5.0, which replaced the plugin the same day (#4284), times the idle handoff from the last request. Here its
handoff would have been refused too, and the next tick would still have re-read everything.

### What a fresh context costs

A session that starts with `/hub resume` reads far less. In the 28 sessions of 2026-11-04 → 11-19 that did:

| API response | Prompt size |
|---|---:|
| 1st | 70k–87k, median 74k |
| 5th | median 107k |
| 20th, a median 6.8 minutes in (22 sessions) | median 149k |

So a rotation writes about 150k tokens over the resume's first twenty requests, a third of the median cold re-read, and
each later tick reads a context about a third the size.

### The paths, before and after

| Prompt on a cold cache | Today | With FR-152 |
|---|---|---|
| a person's | Cache Keeper holds it and offers a handoff, a pack and clear, or sending it anyway | unchanged |
| a cron tick | re-reads the whole context | dropped; the hub resumes in a fresh context, and the resume ends with a tick |
| a worker's message | re-reads the whole context | kept in the hub's cold inbox, dropped, and read by the fresh context |
| a task notification | re-reads the whole context | as a worker's message |

## Key design

### The rotation

hub-guard gets a sixth part, `cold`. It acts at one moment: a prompt is about to start a turn in a hub coordinator. It
does what the operator does by hand after a hub's soft handoff, `/clear` and then `/hub resume <id>`, and adds two
things: the prompt that arrived is kept, and the fresh context is told why it started.

```mermaid
flowchart TD
  P["A prompt is about to start a turn"] --> K{"Typed by a person? (condition 1)"}
  K -->|yes| T["Sent as today, and Cache Keeper's hold applies"]
  K -->|no| H{"This session is hub X's coordinator? (2)"}
  H -->|no| T2["Sent as today"]
  H -->|yes| C{"Snapshot current, cache cold, re-read at least 150k? (3 to 5)"}
  C -->|no| T2
  C -->|yes| F{"Handoff current, box empty, no rotation for 30 min? (6 to 8)"}
  F -->|no| L["Sent as today, and the condition that failed goes to events.log"]
  F -->|yes| D["A message or notification is written to X's cold inbox, and the prompt is dropped with no model request"]
  D --> CL["/clear, a local command with no request"]
  CL --> R["/hub resume X cold"]
  R --> RR["Reads the newest handoff block, the events since it and the cold inbox, then ticks"]
```

### When it runs

Every condition must hold. A condition that fails, or that cannot be read, sends the prompt as today: a wrong "no"
costs what today costs, and a wrong "yes" clears someone's session.

| # | Condition | Read from | Why |
|---|---|---|---|
| 1 | The prompt starts a turn and nobody typed it: a cron tick, a worker's message or a task notification | the prompt's origin: `scheduled-trigger`, `peer` or `task-notification` (P0). A typed prompt's is `composer`, and hub-guard's own command runs are `plugin` | A person's prompt is Cache Keeper's to hold. Any other origin counts as a person. |
| 2 | The session is hub X's coordinator and not a hub worker: it has run X's tick or resume, and X's `state.json` names it (`hub.sessionId` or `hub.name`, the keys `hub.mjs` already matches a coordinator by) | hub-guard's record of the session's prompts; `~/.claude/hub/<X>/state.json`; `HUB_WORKER` | Two independent signals, because a wrong yes clears a session. Workers rotate on their own at about 250k. |
| 3 | Cache Keeper's snapshot is current: written after the session's last turn ended, or less than a minute before | the snapshot's `at` | The rule hub-guard 0.5.0 already applies. |
| 4 | The cache is cold: now ≥ `cache.lastAt` + `cache.ttl` | the snapshot | `lastAt` is the start of the last request, where the hour counts from (the comment on `lastAt` in Cache Keeper's `core.mjs`). |
| 5 | The re-read would write at least 150k tokens | `cache.recacheTokens`, the number Cache Keeper's own hold uses | Below that a fresh resume costs about as much (D2). |
| 6 | `hub-handoff.md` was written after the last turn a person started had ended; an unknown time counts as just now | the file's mtime; hub-guard's record of person turns | Ticks and workers leave `events.log` and `state.json` behind; what a person said may be on no other disk (D3). |
| 7 | The prompt box is empty | `$.prompt.read` | A draft, or a prompt Cache Keeper held and put back, means a person is deciding. P0: a `/clear` leaves the box as it was, so a draft would survive a rotation; the condition stays because a person is there. |
| 8 | No rotation of this hub in the last 30 minutes, and the part is on | hub-guard's state; the kill switches | No loops. |

### What is kept

Before a prompt is dropped, hub-guard writes it to `~/.claude/hub/<X>/cold-inbox/`, one file per prompt, atomically:

- `<UTC time>-peer.md` or `<UTC time>-notification.md`: the prompt's text, verbatim, with its origin;
- `tasks.md`: the background tasks that hub-guard's registry (FR-136) still knows as running in the old session. Their
  notifications reach the fresh context, which did not start them.

These files are the only copy: P0 found that the transcript keeps no text of a dropped worker message, and nothing at
all of one consumed at `session.receive`.

A cron tick is not kept, because the resume ends with a tick. The resume moves each file it has read to
`cold-inbox/read/`, and a later tick reads any file the resume missed.

From the drop until hub-guard submits `/hub resume`, every further prompt nobody typed is kept and dropped the same
way, so a queued worker message cannot reach the fresh context before the resume does. The window is not keyed to a
`turn.complete`: P0 saw a tick that fired during a turn reach `prompt.submit` after that turn's last step and before
its `turn.complete`. hub-guard's own mail, which it delivers through `$.prompt.submit` with origin `plugin`, waits in
the window too.

### What the fresh context reads

`/hub resume <id> cold` runs the skill's resume as today (orient, `CronList`, `hub.mjs status`) and adds three reads
before its tick:

1. the newest block of `hub-handoff.md` only. The file is a running log today (bl1's is 2,837 lines, 467 KB), so the
   resume finds its last block by heading, and blocks older than the newest three move to `hub-handoff.archive.md`;
2. the `events.log` lines written since that block, or its last 200 if there are more;
3. the cold inbox.

A tick in a context that has not run a resume yet runs one first. That covers a resume refused at a usage limit: the
first tick to go through afterwards does the resume.

### The hub's protocol (P1)

- A turn a person started ends with a dated line added to the newest block of `hub-handoff.md`: what was asked, and any
  hold or promise that follows from it. A turn that leaves nothing lasting says so in that line. Condition 6 rests on
  it.
- The schedule: a tick cadence longer than the cache's hour makes every tick cold. With FR-152 such a tick rotates
  instead of re-reading; without it, it is the most expensive schedule a hub can choose. The skill says so (D4).

### hub-guard (P2)

Pure functions in `hub-guard/hooks/core.ts`, beside 0.5.0's `idleDue()`:

- `promptKind(event)`: `person`, `tick`, `peer`, `notification` or `other`. `other` counts as a person.
- `coldDue(input)`: `{ due, why }` for conditions 3 to 8, each `why` naming the condition that failed, as `idleDue()`
  does.
- `hubOf(session)`: condition 2.

`register.ts`:

- the `prompt.submit` hook, keyed on `e.origin.kind`. P0 found that it sees all three kinds and that answering without
  `next` stops the request for each. `session.receive` answered with `{ consumed }` also stops a worker's message, but
  is not needed;
- the keep, drop, clear and resume steps on timers, because `$.command.run` rejects inside a hook that a turn waits on.
  Each step awaits the one before it, never a fixed delay: a `/clear` resolves only once the new session has started
  (5.7 to 18.9 s in P0, paced by crestore's `SessionEnd` hook), and the new context settles 6 to 17 s later;
- the new session id read by polling `$.session.id()`, because `session.start` does not fire after `/clear` (P0: one
  `session.start` in three clears). hub-guard already re-keys on a new session id this way;
- no message to itself: a plugin's `$.session.send` to its own session is refused (P0), so the fresh context learns
  why it started from `/hub resume <id> cold` and the cold inbox;
- a toast, and an `events.log` line for each rotation and for each cold prompt it let through, with the condition that
  failed.

Its seams follow 0.5.0's: `HUB_GUARD_COLD_MIN_K` (the threshold in thousands of tokens; 0 turns the part off) and
`HUB_GUARD_CACHE_LIVE`. As built, the inbox has no seam of its own: `HUB_GUARD_HUBS` moves the hubs' folder for a lab,
`HUB_GUARD_STATE` gives one session its own off file and records, and `HUB_GUARD_COLD_CMD` and
`HUB_GUARD_COLD_GAP_MIN` set the skill's command and the gap between rotations.

### What the engine must allow: P0's questions

From the engine's type definitions (Claude Code 2.1.322) and the plugins that already use them:

| Question | What is known | What P0 proves | P0's answer (2026-11-22, Claude Code 2.1.322) |
|---|---|---|---|
| Does a `prompt.submit` hook see a cron tick, a worker's message and a task notification, and with which origin? | The types list `scheduled-trigger`, `peer` and `task-notification`. In transcripts a cron tick is a meta prompt with `turnOrigin: scheduled` and no `origin` object. | the live event of each kind | **Yes, all three.** A tick has origin `scheduled-trigger` and `isMeta: true`; a worker's message has `peer` and `isMeta: true`, and `session.receive` sees it first; a task notification has `task-notification`. `peer-send-message` never appeared. |
| Does answering without `next` stop the model request for each kind? | "Answering without `next` enters nothing." What becomes of a dropped cron tick or worker message is not documented, and a rewrite is ignored for a meta prompt that starts a turn. | no request; the cron's next fire still comes; a dropped prompt is not sent again. If not, whether aborting at `turn.start` stops the request first. | **Yes, for each kind.** No assistant record followed any dropped prompt, and Cache Keeper's `lastAt` did not move. The cron's next fire came every minute, and a later request carried none of the dropped prompts. The `turn.start` fallback was not needed. |
| Can a timer run `/clear` and then `/hub resume <id> cold`? | Cache Keeper and the auto-handoff plugin clear and then submit this way, and hub-guard 0.5.0 runs `/hub-handoff` through `$.command.run`. | the same with a skill and its arguments | **Yes.** A timer awaited `/clear` through `$.command.run`, then ran a probe skill with three arguments, which it received exactly. The skill's run reaches `prompt.submit` with origin `plugin`. |
| Does the cron survive `/clear`, and does the session keep its name? | `CronList` right after a `/clear` still listed the hub's tick in three sessions. A `/clear` can change the session's name, which workers address. | the next fire reaches the fresh context; how long a worker's message can miss the hub | **Yes to both.** 39 ticks in 39 minutes across three clears, none missed. The name, the pid and the messaging socket stayed the same; only the session id changed. A message that arrived during a clear reached the fresh context 17.3 s later, and none was lost. |
| Does Cache Keeper leave a clear it did not start alone? | Its `cleared()` pastes only after a clear it started itself. | no paste and no hold after ours | **Yes.** No paste, no hold and no held file after any of the three clears. |
| Does `/clear` empty the prompt box? | not known | what condition 7 can rely on | **No.** A draft typed before the clear stayed in the box after each clear and after the skill's turn. |
| Does handoff-guard hold a `/clear` that a plugin runs? | It holds a typed `/exit`, `/clear` or `/resume` until the session's handoff is current. | that our clear goes through | **No.** It holds only the origins `composer` and `bridge`. Two clears went through while its record said the handoff was not current. |

If no hook could stop a cron tick before its request, the fallback would rotate as soon as the cache goes cold while the
hub is idle, before any prompt arrives (D5). P0 found that a drop stops the request for every kind, so D5 is not
needed. P0 ran in a throwaway session in the pty harness, with its probe plugin loaded for that session alone; the
field log has its numbers.

### Kill switches

The word `cold` in `~/.claude/hub-guard/off` turns this part off, as `idle` does for the idle handoff. An empty `off`
file, or `HUB_GUARD=off`, turns off the whole guard. `HUB_GUARD_COLD_MIN_K=0` also turns the part off, and the flag
`cold_rotate=off` in a hub's `state.json` turns it off for that hub alone.

## Phases

| Phase | Scope | Status | Kill switch |
|---|---|---|---|
| P0 | Prove the engine points (P0's questions) on throwaway sessions in the pty harness, at no model cost where a question allows | **done 2026-11-22**: every answer allows the design (P0's answers above, and the field log) | — (nothing changes) |
| P1 | The hub skill: the person-turn line, the handoff's newest block and its archive, `/hub resume <id> cold` with its three reads, a tick that resumes first, the note on schedules | **done 2026-11-23**, in the skill's own repository outside roomler, and installed live: it is backward compatible (field log) | the skill's previous commit |
| P2 | hub-guard 0.6.0, the `cold` part: the pure functions with their unit tests, the hook, the steps, the inbox, the toast and the `events.log` lines. **D1 decided 2026-11-22: allow.** | **done 2026-11-23**: 113 tests and a smoke pass. Installed dark at 13:17Z, the part off in every session by the word `cold` in hub-guard's off file (field log) | the part `cold`; `HUB_GUARD_COLD_MIN_K=0`; the hub flag |
| P3 | Field: a lab hub through each condition, with a seam that judges the cache cold sooner so that no cell waits an hour; then a live hub's next real cold prompt, and seven days of its `events.log` | **done**: the lab on 2026-11-23, GREEN on every cell of AC1 to AC7. **Live on every hub since 2026-11-23 18:17:35Z**, and AC8 held over the seven days to 2026-11-30 18:17:35Z (field log) | as P2 |
| P4 | Docs: a §12 section of `agent-hub.md` with the flowchart, the conditions, the inbox and the kill switches; the FR-131 and FR-136 cross-links | **done 2026-11-23** in #4360: [`agent-hub.md` §12.5](../agent-hub.md#125-the-cold-rotation), these rows, and the FR-131 and FR-136 cross-links. At the close, §12.5 gained the seven days' result and the login change as a known limit | — |

## Acceptance criteria

- [x] **AC1** A cron tick that reaches a hub coordinator whose cache is cold, whose re-read is at least 150k and whose
  handoff is current makes no model request in the old context. The hub continues through `/hub resume <id> cold`, and
  the fresh context's first request is under 120k tokens. Evidence: the old session's snapshot (`lastAt` unchanged after
  the tick), the new session's first request, and the `events.log` line.
  - *The lab, 2026-11-23: a tick with a 212k re-read was dropped at 14:54:34Z.*
    - *The old context made no model request: no assistant record followed the drop, and its Cache Keeper snapshot
      was not rewritten.*
    - *`/clear` followed 9 s later, and `/hub resume <id> cold` ran.*
    - *The fresh context's first request was 73,176 tokens.*
  - *The field, 2026-11-23 to 11-30: eight cold ticks were rotated on the live hubs, with re-reads of 171k to 338k.*
    - *For the six that a coordinator transcript covers, the old session made 0 model requests after the drop.*
    - *The two of 11-24 came before those transcripts began. For them, handoff-guard's records show that the old
      session's last turn ended 20 minutes before the drop, and that the session ended at the clear.*
    - *Each fresh context's first answered request was under 120k: 95k to 113k for the five that a transcript covers
      and that had one by the close.*
- [x] **AC2** A worker's message that arrives on a cold cache reaches the fresh context word for word, and the hub
  answers it there.
  - *The lab, 2026-11-23: a worker's message on a cold cache was kept word for word in the cold inbox at 15:28:01Z and
    dropped. The fresh context read it with `hub.mjs cold` and answered through the hub's mail, and the worker had the
    answer at 15:33:15Z.*
  - *The field: in the seven days no worker's message met a cold hub cache with a re-read of 150k or more. Every
    rotation was a tick's, with 0 files in the cold inbox.*
- [x] **AC3** A task notification that arrives on a cold cache reaches the fresh context, and a task started before the
  rotation that reports after it is named in `tasks.md`.
  - *The lab, 2026-11-23:*
    - *A tick rotated at 16:57:49Z while two of the old context's background tasks ran, and `tasks.md` named both. One
      reported into the fresh context during its resume.*
    - *The other one's notification met a cold cache at 17:12:12Z. It was kept and started the fourth rotation, and a
      fresh context's `hub.mjs cold` printed it at 17:19:36Z.*
  - *The field: three live rotations named the old context's running tasks in `tasks.md`: bb's of 11-24 (1 task) and
    11-26 (2), and bl1's of 11-26 (3).*
- [x] **AC4** The cron, the hub's background tasks and its workers carry on: `CronList` shows the tick once, and
  `hub.mjs status` shows the same workers.
  - *The lab, 2026-11-23: after each rotation the resume's `CronList` showed exactly one heartbeat, and no resume made
    a second. `hub.mjs status` showed the same worker row across the rotations.*
  - *The field: the cron ticked on in the fresh contexts.*
    - *After the three rotations of 11-26, each fresh context took the same cron's next ticks on schedule, refused at
      the usage limit, until the host went down.*
    - *After bb's rotation of 11-29, the ticks of 15:02Z and 15:22Z were refused, and the one of 15:42Z resumed the
      hub. That context then took 45 ticks of the same cron, up to its own rotation on 11-30.*
- [x] **AC5** Each condition failing on its own sends the prompt as today and clears nothing: a session that is not a
  hub's coordinator, a hub worker, a stale snapshot, a warm cache, a re-read under 150k, a handoff older than the last
  person turn, a draft in the box, a rotation ten minutes earlier, the part off. One lab cell each.
  - *The lab, 2026-11-23: twelve cells, one for each condition or switch failing alone. Each prompt went in with no
    `/clear`, and each logged let-through named its condition.*
  - *The field: hub-guard logged seven let-throughs on the live hubs, each with no `/clear`:*
    - *condition 5 (a re-read under 150k) five times, at 107k four times and at 144k once;*
    - *condition 3 (the cache snapshot older than the last turn) once;*
    - *condition 6 (the handoff older than the last person turn) once.*
- [x] **AC6** hub-guard never drops, holds or rotates a person's prompt, on a cold cache or a warm one.
  - *The lab, 2026-11-23: a typed prompt went straight in on a cold cache (16:14:41Z) and on a warm one (16:52:13Z).*
  - *The field: every drop in `cold.log` was a tick's. The 24 prompts a person typed into the three coordinators in
    the covered time all went straight in.*
- [x] **AC7** No loop: a fresh context under the threshold is never rotated, and a resume refused at a usage limit leads
  to one resume when requests go through again, not to another rotation.
  - *The lab, 2026-11-23:*
    - *A fresh context at 92k was let through by condition 5 and not rotated.*
    - *A resume cut short by Esc was followed by exactly one resume at the next tick, and the tick after that was a
      plain tick.*
  - *The field:*
    - *Five resumes were refused at the usage limit: bb's, orph's and bl1's on 11-26, and bb's on 11-29 and 11-30.
      None led to another rotation.*
    - *bb's of 11-29 resumed once, at the 15:42Z tick, when requests went through again.*
    - *No context under 150k was rotated. bl1's four ticks at 107k on 11-29, and orph's at 144k on 11-28, were let
      through on condition 5.*
- [x] **AC8** Over seven days on a live hub, every prompt nobody typed that met a cold cache with a re-read of 150k or
  more has an `events.log` line: a rotation, or the condition that let it through. The baseline is the 90 cold
  re-reads of bl1's 11-04 → 11-19 transcript, none of them stopped.
  - *2026-11-30, the final read, over the 168 hours from 2026-11-23 18:17:35Z to 11-30 18:17:35Z.*
    - *An audit script, read only and with 50 tests, read the 490 transcripts. It matched each prompt nobody typed
      that met a cold cache with a re-read of 150k or more to `cold.log` and to the hub's `events.log`.*
    - *The result: "8 in scope, 0 gaps, 1 to rule". Seven have their line: six rotations and one let-through on
      condition 6.*
    - *The eighth is bl1's tick of 11-28 09:49:56Z. It was warm by the clock, 57 min 54 s after the last request, but
      it re-read 249k because the login had changed 6 minutes earlier. It was ruled not a gap, because AC8's cold is
      the clock's. It is a known limit in §12.5.*
  - *Coverage of the 168 hours by a coordinator transcript: bb 115.0 h, bl1 126.7 h, orph 117.0 h.*
    - *The rest is first the window's start, before FR-154's transcripts began (to 11-25 08:26–11:11Z). That stretch
      rests on hub-guard's own three lines there: the 11-24 rotations of bl1 and bb, and orph's let-through of 11-25.*
    - *For bb and orph it is also the window's last 12 hours, from 11-30 06:02Z and 05:28Z, in which no prompt reached
      their coordinators and hub-guard wrote no line.*
  - *Against the baseline: the request side finds 2 cold re-reads of 150k or more in all three coordinators'
    transcripts over the covered time.*
    - *One is orph's condition-6 let-through.*
    - *The other is hub-guard's own idle handoff on 11-30, which ran 13 hours after the hub's last request. It is a
      plugin's prompt, not one of AC8's three kinds, and FR-154 follows it up.*
    - *The baseline was 90 in bl1's transcript alone, over 11-04 → 11-19.*
- [x] **AC9** Docs: the `agent-hub.md` section with its flowchart, written before the close.
  - *#4360, merged 2026-11-23 22:34:55Z: `agent-hub.md` §12.5, with its flowchart, the eight conditions, the cold
    inbox, the toasts, the kill switches and the lab's known limits.*
  - *At the close, §12.5 gained the seven days' result and the login change as a known limit.*

## Open decisions

| # | Decision | Recommendation |
|---|---|---|
| **D1** | hub-guard would `/clear` a hub coordinator by itself. Today `/clear` is the operator's own action, and the hub skill says the hub never clears itself. | **Allow. Decided 2026-11-22 by the operator, as recommended:** in this one case only, with every condition above, a toast, an `events.log` line and the kill switches. The other way was hold only: drop a cold tick, keep a message in the inbox, tell the operator, and wait for the operator's `/clear` and `/hub resume`. It would cost nothing, but the hub would stop until the operator acted. |
| D2 | The threshold for the re-read. | 150k, the same as Cache Keeper's hold. A fresh resume reaches about 150k after twenty requests. |
| D3 | When is the handoff current enough? | When it was written after the last turn a person started had ended (condition 6). |
| D4 | A tick schedule longer than an hour. | Keep it allowed, and say what it costs: with FR-152 each slow tick is a fresh resume; without it, each one re-reads the whole context. |
| D5 | Only if P0 finds that no hook can stop a cron tick before its request: rotate as soon as the cache goes cold while the hub is idle. | **Not needed (P0, 2026-11-22): a drop stops the request for every kind.** It would have needed the operator's word, because it also decides for a person who comes back to a cold hub, whom Cache Keeper would otherwise ask. |

## Out of scope

- A person's own prompt on a cold cache: Cache Keeper's hold covers it.
- Hub workers, which rotate on their own at about 250k.
- Sessions that are not hubs.
- Rotating a warm hub at its soft limit (200k). A large warm context costs too, but that is another trade and another
  decision, for a later FR if wanted.
- `/compact` in place of `/clear`: compacting reads the whole cold context, the cost this FR avoids.
- Keeping the cache warm through a usage limit or while the host sleeps: no request can run then.
- Product code: nothing in roomler changes.

## Docs

P4 writes the `agent-hub.md` section before the close: the flowchart, the conditions, the inbox and the kill switches,
with links to FR-131 and FR-136. `agent-hub.md` already has its `docs/README.md` row.

## Field log

| Date | Read | Result |
|---|---|---|
| 2026-11-22 | bl1's coordinator transcript, 2026-11-04 → 11-19 (1,308 responses) | 90 cold re-reads, all started by prompts nobody typed: 79 ticks and 11 worker messages, 43.5M tokens written. The three-hour tick schedule caused them. |
| 2026-11-22 | the 28 sessions of the same weeks that began with `/hub resume` | first request median 74k; the 20th about 150k, about 7 minutes in |
| 2026-11-22 | bl1's cold tick at 10:53 | about 325k re-read after a usage limit; $2.60 at $8 per million |
| 2026-11-22 | P0: a throwaway Haiku session in the pty harness, 22:50–23:46Z, its probe plugin loaded for that session alone: a cron every minute, a background task, four worker messages, and three `/clear`s run by the probe | 39 ticks, 1 task notification and 4 worker messages arrived. 42 were dropped at `prompt.submit` and 1 was consumed at `session.receive`, all with no model request; 1 tick was let through on purpose as a control. `turn.start` fired only for the 3 turns started on purpose. Every answer allows the design (P0's questions). |
| 2026-11-22 | P0: the time a `/clear` takes on the operator's machine | 5.7, 14.8 and 18.9 s until the new session had started (crestore's `SessionEnd` hook sets the pace), then 6 to 17 s until the context settled; plugin timers stall meanwhile |
| 2026-11-22 | P0: the throwaway's environment | It inherited `CRESTORE_WAKE` from the session that started it, so crestore recorded it as carrying on that session's predecessor (harmless here: that one already had a successor). The pty harness now leaves `CRESTORE_*` out, as it does `CLAUDE*` and `HUB_*`; P3's lab sessions must start without them too. |
| 2026-11-22 | P0: the cost | 3 throwaway turns on Haiku 5.5, about $0.02 |
| 2026-11-23 | P1: the hub skill, in its own repository outside roomler | `/hub resume <id> cold` continues from three reads: the handoff's newest block, the `events.log` lines since it and the cold inbox. The handoff is dated blocks, and a cold resume moves all but the newest three to the archive. Each turn a person started ends with the person-turn line (`hub.mjs turn`). A tick reads the cold inbox first (`hub.mjs inbox`) and, in a context that has not resumed yet, resumes first. `hub.mjs set <dir> hub cold_rotate=off\|on` is the hub's own switch. P1b: `--sid "$CLAUDE_CODE_SESSION_ID"` at every Resume and Tick keeps `state.json`'s `hub.sessionId` on the coordinator's current session, which is how hub-guard recognises it; a re-bind by name had found nothing in a process that lost its session file at a `/clear`. 40 tests pass, and all 8 mutations of the bind were caught. Installed live and backward compatible: a status read of three live hubs before and after the install differed only in live readings. |
| 2026-11-23 | P2: hub-guard 0.6.0's smoke, in one throwaway Haiku session in the pty harness, with a lab hub, fake cache snapshots and a stand-in for the hub skill. The candidate was loaded for that session alone; the engine gave it the name and did not load the installed copy. | 113 tests and `claude plugin validate` pass. A worker's message was kept word for word in the cold inbox and dropped with no model request; `/clear` was awaited, then exactly one resume with `cold` ran in the fresh context. A cron tick was dropped and rotated the same way. A message that arrived over a draft in the prompt box was let through, and `events.log` named condition 7. No defect, so no new commit; about $0.03. |
| 2026-11-23 | P2: the install, 13:17Z | Installed dark: the word `cold` in hub-guard's off file kept the part off in every session, while a lab session could turn it on for itself alone (`HUB_GUARD_STATE`). |
| 2026-11-23 | P3, the lab, 14:21–18:02Z: the installed hub-guard 0.6.0 and hub skill, unchanged, in throwaway Haiku sessions in the pty harness. A lab coordinator ran a lab hub with no repository and no issue, and a second throwaway was its worker. The part was on for the lab's sessions alone, and fake cache snapshots stood in for an hour's wait. From 15:45Z the gap between two rotations of the hub was 12 minutes instead of 30 (`HUB_GUARD_COLD_GAP_MIN`), so that a cell could keep condition 8 without a 30-minute wait. | **GREEN on every cell of AC1 to AC7**, with no defect in hub-guard or the hub skill, and neither changed. 4 rotations, 13 logged let-throughs and 37 throwaway turns; each resume took 7 to 8.5 minutes on the lab's machine. The rows below are its cells. Its five findings, none a defect, are the known limits in [`agent-hub.md` §12.5](../agent-hub.md#125-the-cold-rotation). |
| 2026-11-23 | P3, AC1: a cron tick on a cold cache, with a 212k re-read and a current handoff | Dropped at 14:54:34Z with no model request in the old context: no assistant record after the drop, no `turn.start`, and the session's real Cache Keeper snapshot not rewritten. `/clear` followed 9 s later, and `/hub resume <id> cold` ran in the fresh context; `events.log` read `cold: rotated (tick; re-read 212k; inbox 0 files)`. The fresh context's first request was 73,176 tokens (AC1 asks under 120k), and its resume bound `state.json` to the new session. |
| 2026-11-23 | P3, AC2: a worker's message on a cold cache | Kept word for word in the cold inbox at 15:28:01Z and dropped. The fresh context read it with `hub.mjs cold`, which moved it to `read/`, and answered through the hub's mail; the worker had the answer at 15:33:15Z. `events.log`: `cold: rotated (peer; re-read 212k; inbox 1 file)`. First request 73,179 tokens. |
| 2026-11-23 | P3, AC3: background tasks across a rotation | A tick rotated at 16:57:49Z while two of the old context's background tasks ran, and `tasks.md` named both (`cold: rotated (tick; re-read 212k; inbox 0 files; 2 tasks in tasks.md)`); one reported into the fresh context during its resume. The other's notification met a cold cache at 17:12:12Z, was kept and started the fourth rotation, and a fresh context's `hub.mjs cold` printed it at 17:19:36Z. First request 73,178 tokens. |
| 2026-11-23 | P3, AC4: the cron and the workers carry on | After each rotation the resume's `CronList` showed exactly one heartbeat, and no resume made a second. `hub.mjs status` showed the same worker row across the rotations. A process restart once lost the heartbeat, a known limit in `agent-hub.md` §12.5; the coordinator made it again at 16:52Z, and every later resume listed only that one. |
| 2026-11-23 | P3, AC5: each condition failing alone | Twelve cells: a rotation 10 minutes earlier, a warm cache, a 100k re-read, a stale snapshot, a handoff older than the last person turn, the off file, the hub's `cold_rotate=off`, a draft in the box, a session the hub's `state.json` does not name, a hub worker, `HUB_GUARD=off:cold` and `HUB_GUARD_COLD_MIN_K=0`. Just before each trigger, the cell's real inputs were run through hub-guard's own condition code, which showed every other condition holding. Each prompt went in with no `/clear`. The logged ones named their condition, such as `cold: let through (condition 6: the handoff is older than the last person turn)`, and the quiet ones wrote nothing, as designed. As a control, the same relaunched process with only the gap changed had rotated twice, so the passes of the last three cells are the switches' alone. |
| 2026-11-23 | P3, AC6: a prompt a person typed | Typed on a cold cache with every other condition holding (16:14:41Z), and on a warm one (16:52:13Z): each went straight in, with no drop, hold, `/clear` or log line. |
| 2026-11-23 | P3, AC7: no loop | A fresh context at its real 92k was let through at the next tick by condition 5 (the gap held it too) and not rotated. A resume cut short by Esc, standing in for one refused at a usage limit, was followed at the next tick by exactly one resume in that tick's own turn (17:17:49Z), and the tick after it was a plain tick: no second rotation. |
| 2026-11-23 | The flip, 18:17:35Z: the off file under `~/.claude/hub-guard/` was deleted; it held only the word `cold` | **The part is live on every hub.** AC8's seven days on the live hubs run from here. |
| 2026-11-24 | The first live rotations: bl1's tick at 07:11:43Z and bb's at 07:15:57Z | Both caches were cold, with re-reads of 338k and 336k. Each tick was dropped, `/clear` followed within 2 s, and `/hub resume <id> cold` ran. `cold.log` has the drop, clear, cleared and resumed lines, and `events.log` has `cold: rotated (tick; re-read 338k; inbox 0 files)` and `cold: rotated (tick; re-read 336k; inbox 0 files; 1 task in tasks.md)`. No coordinator transcript existed yet. handoff-guard's records show that each old session's last turn had ended 20 minutes before the drop, and that the session ended at the clear. |
| 2026-11-25 | orph's tick at 07:50:46Z | Let through on condition 3 (the cache snapshot predates the last turn), and logged. |
| 2026-11-26 | Three cold ticks: bb's at 07:35:57Z (171k), orph's at 07:39:14Z (271k) and bl1's at 07:51:43Z (226k) | All three rotated. Each fresh context's resume was refused at the usage limit. The cron's next ticks arrived on schedule and were refused too, and no second rotation followed. The host was then reset, and no prompt reached a coordinator until 11-27 08:17Z, after crestore had restarted the hubs' processes at about 07:25Z. Their first answered requests were 111k to 113k. |
| 2026-11-27 | The interim AC8 read, 11-23 18:17:35Z → 11-27 20:02:07Z. It used an audit script, read only and with 50 tests, that starts from the coordinators' own transcripts rather than from hub-guard's lines | "3 in scope, 0 gaps, 0 to rule": the three rotations of 11-26. Two rows were re-derived by hand from the raw transcript lines. |
| 2026-11-28 | bb's tick at 09:44:50Z, and bl1's at 09:49:56Z | bb's rotated (246k), and its fresh context's first request was 95,559 tokens. bl1's tick came 57 min 54 s after its last request, so the clock read warm and hub-guard let it in with no line, as designed. It re-read 249k at 11 % from the cache: the login had changed at 09:44Z, and the prompt cache belongs to the login. It was ruled not an AC8 gap and is stated as a known limit in §12.5; FR-161 gives the warmth rule the login. orph's tick at 09:47:27Z was let through on condition 5 (144k). |
| 2026-11-29 | bb's tick at 14:42:20Z, bl1's ticks from 14:31Z to 15:31Z, and orph's at 18:23:50Z | bb's rotated (296k). Its resume and the next two ticks were refused at the usage limit. The third tick, at 15:42Z, went through at 95,244 tokens and resumed the hub once. bl1's four ticks re-read 107k each and were let through on condition 5. orph's tick met a cache that had been cold for 18 h 50 min. It was let through on condition 6 (the handoff is older than the last person turn) and re-read 258k: condition 6 accepts that cost rather than lose a person's turn that the handoff does not hold. |
| 2026-11-30 | bb's tick at 06:02:20Z | It rotated (301k), and the resume was refused at the usage limit: the session's status line read the 7-day usage at 100 %. For the rest of the window no prompt reached bb's coordinator after 06:02Z, nor orph's after 05:28Z, and none reached bl1's from 05:29Z until 17:54Z. The silence came from the limit, not the rotation: the two coordinators that were not rotated went quiet too. |
| 2026-11-30 | The final AC8 read, 2026-11-23 18:17:35Z → 11-30 18:17:35Z (490 transcripts, 3.6 GB, 14 s) | "8 in scope, 0 gaps, 1 to rule". Six rotations and one let-through matched their lines. The eighth is bl1's login-change tick of 11-28, ruled not a gap. The 50 tests pass, and two new rows were re-derived by hand. Every drop in the covered time has 0 model requests after it in the old session. FR-161's ledger, which takes each request's start by one rule, gives the same rows. AC8 holds, and FR-152 closes. |

## Related

FR-131 (#3127, the hub) · FR-136 (#3457, hub-guard; #4284 moved the idle handoff into hub-guard 0.5.0) · FR-161
(#4573: the same gate for every other kind of session, and the login in condition 4, in
[`agent-hub.md` §12.6](../agent-hub.md#126-the-session-tools-no-re-read-a-pack-would-replace)) · FR-154 (#4443: the
session tools' journal, on the model of this FR's `events.log`, in
[`agent-hub.md` §12.7](../agent-hub.md#127-the-session-tools-journal)) · Cache Keeper, the hold for a person's cold
prompt.
