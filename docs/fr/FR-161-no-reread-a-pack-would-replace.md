# FR-161: A cold resume or a login change never re-reads a context that a pack would replace

**Issue:** [#4573](https://github.com/gjovanov/roomler-ai/issues/4573) · **Status:** claimed 2026-11-28 on the
operator's word of that morning, which also decided D1. D2 and D3 are taken as recommended. Installed on 2026-11-28:
P1 and P2 (Cache Keeper 0.5.0, then 0.5.1), P7, P8's parts in acct-sync and hub-handoff, and P10's waits rule.
Installed on 2026-11-30 at 18:40Z, after FR-152 closed: hub-guard 0.7.0 (P3, P4) and the hub skill (the hub's halves
of P8 and P10). Installed since: Cache Keeper 0.5.3 (2026-12-02), 0.5.4 (12-03, for FR-154) and 0.5.5 (12-05).
AC2, AC4 and AC5 are field-verified, and P6's docs are written (AC9). AC4 was reopened on 2026-12-02, after one clear of
a warm context on Cache Keeper 0.5.2, verified again on 0.5.3 on 12-03, and still held on 12-08 (field log). AC11 is
not met as written (read on 2026-12-07), and the operator rules on its wording. The other criteria wait for their field
cases and for the ledger's weeks.

Builds on:
- [FR-152](FR-152-cold-hub-continues-from-handoff.md): the cold rotation of a hub, the one path covered today;
- [FR-154](FR-154-session-tools-journal.md): the journal, and its fix list, whose rows on cold re-reads this FR takes
  over;
- [FR-8](FR-8-claude-session-restore.md): crestore;
- [FR-136](FR-136-hub-process-hygiene.md): hub-guard.

Like those FRs, it changes the operator's tooling under `~/.claude/` and no product code, so the design names files and
functions there rather than repository lines.

## Goal

Cost. A Claude Code session that goes cold re-sends its whole context at the cache-write price on its next request,
40 times the price of a warm read. A session goes cold when its prompt cache expires or when the login changes. The
operator's word of 2026-11-28: prevent every unnecessary cold re-read while sessions resume cold or move across
accounts, in hubs, workers, agents, subagents and normal sessions, with an architecture built to last.

A re-read is unnecessary when a pack would do instead. acct-sync builds a pack from the transcript without a model call,
and a fresh context continues from it at about 75k-95k tokens instead of re-reading 150k-350k.

## Evidence

### Outside FR-152's path (read-only, 2026-11-24 to 11-27)

FR-152's AC8 audit reads every transcript, and its buckets outside FR-152's scope show where cold re-reads of 150k or
more still happen:

- hub mail woke 11 cold workers, at 165k-247k each;
- prompts nobody typed made normal sessions re-read cold contexts 23 times: 6 cron ticks and 17 task notifications;
- hub-guard's idle handoff, meant to run while the cache is still warm, ran on a cold cache 3 times, 2.7 to 9.3 h late.

### A login change (2026-11-28)

The prompt cache belongs to the login. A login change therefore voids every cache, but every cache clock kept counting
the old login's hour:

- A hub tick came 58 min after its last request and re-read 249k, with 11 % from the cache (about the shared tools
  prefix).
- Cache Keeper's warning still gave the old hour, and hub-guard's condition 4 (`hooks/core.ts`, `coldDue`) said warm.
  So did its quiet path for a person's prompt under 60 s old (`hooks/register.ts`, `coldGate`). The tick went through
  with no line.

The Pack & Clear sweep after the change raced the queued prompts:
- one clear was armed 44 ms before a queued tick started its turn; it waited for idle, gave up after a minute, and the
  tick paid the re-read the clear was meant to save;
- another cleared a fresh resume, already warm under the new login, 14 s after hub-guard had made it.

### The baseline by cause (P0's ledger, 2026-11-21 to 11-28)

Re-reads of 150k or more, the week before the installs. Each cell: re-reads · tokens re-read · input cost.

| Cause | Coordinator | Worker | Agent | Normal | All |
|---|---|---|---|---|---|
| the clock | | 10 · 2223k · $16.00 | 57 · 16635k · $79.05 | 10 · 2675k · $19.55 | 77 · 21533k · $114.60 |
| tools (a first browser-tools load) | 1 · 244k · $1.72 | 3 · 683k · $4.63 | 7 · 1349k · $6.06 | 13 · 2884k · $19.89 | 24 · 5161k · $32.30 |
| rebuilt (a compaction) | | | 7 · 1080k · $4.71 | 12 · 1913k · $12.41 | 19 · 2993k · $17.13 |
| the clock and a login change | | 4 · 813k · $5.74 | | 3 · 668k · $4.86 | 7 · 1481k · $10.60 |
| a login change | | 3 · 904k · $6.54 | | 1 · 301k · $2.16 | 4 · 1205k · $8.71 |
| unknown | | | | 1 · 238k · $1.65 | 1 · 238k · $1.65 |
| **all** | 1 | 20 | 71 | 40 | **132 · 32610k · $184.99** |

None was a person's prompt. The cold set (the clock or the login) is 88 re-reads, $133.90, of which $74.06 is above
what continuing from a pack would have cost. The agents' clock row is P10's bucket; the tools row is P8's; the rebuilt
row is P9's.

## Key design

One warmth rule, one gate for each prompt, acting lazily in each session, and no sweeps.

```mermaid
flowchart TD
  P["A prompt is about to start a turn"] --> T{"Typed by a person?"}
  T -- yes --> H{"Cold by the clock or the login, and 150k or more?"}
  H -- no --> S["Send"]
  H -- yes --> HK["Cache Keeper's hold: Pack & Clear, a handoff, or send anyway"]
  T -- no --> A{"Pack & Clear armed or running?"}
  A -- yes --> K["Keep it, and replay it after the clear"]
  A -- no --> C{"Cold by the clock or the login, and 150k or more?"}
  C -- no --> S
  C -- yes --> G{"Every other condition holds?"}
  G -- no --> SL["Send, and log the condition that let it through"]
  G -- yes --> W{"Which kind of session?"}
  W -- "hub coordinator" --> R["hub-guard rotates it from its handoff (FR-152)"]
  W -- "hub worker" --> WR["The mail waits; the hub rotates the worker"]
  W -- "normal" --> PC["Keep it, Pack & Clear, replay it in the fresh context"]
```

### P1: warmth knows the login

Cache Keeper's per-session snapshot, which hub-guard already reads for `cache.lastAt`, `cache.ttl` and
`cache.recacheTokens`, gains the login that the session's last successful request ran under. The login is the same
owner fingerprint that acct-sync's journal `login` lines carry, and a token refresh does not change it.

A context is cold when `now ≥ lastAt + ttl`, or when the current login differs from the snapshot's. An unknown login
counts as the same, so a wrong answer can only cost a re-read and never a wrong clear. `lastAt` keeps its meaning, so
hub-guard 0.6.0 behaves as today until it is replaced. One rule feeds Cache Keeper's strip, its five-minute warning,
its hold for a person's cold prompt, and Pack & Clear.

### P2: the gate for normal sessions, and Pack & Clear's queue

In Cache Keeper's `prompt.submit`, a prompt nobody typed meets a cold context of 150k or more in a session that is
neither a hub's coordinator nor a hub worker. The origins are FR-152's: `scheduled-trigger`, `task-notification`,
`peer`, and a plugin's prompt that is not some tool's own run. The prompt is kept and dropped from the turn, the session
is packed and cleared, and the kept prompt is replayed into the fresh context.

The conditions are FR-152's:
- an empty prompt box;
- no person's prompt in the last 60 s;
- a re-read of 150k or more;
- no Pack & Clear of the session in the last 30 min;
- the part on.

A kept prompt is never lost. If the clear fails, the kept prompts go back in their order.

While a Pack & Clear is armed or running, in any session, prompts nobody typed are kept and replayed after it. A Pack &
Clear, typed or the gate's own, refuses a context that is warm under the current login and was made in the last hour,
unless a person forces it.

crestore starts a restored session of 150k or more whose cache is cold, by the clock or by the login, fresh from a pack
by default, never by a full resume.

### P3: hub-guard 0.7.0

0.7.0 is 0.6.1 plus FR-161:
- condition 4 is cold by the clock or by the login;
- the idle handoff checks warmth again at the moment its own prompt would start, and cancels on a cold cache;
- the quiet path for a person's recent prompt logs a let-through line when the cache is cold at 150k or more;
- mail to a worker that is cold at 150k or more waits in its inbox, and the hub rotates that worker from its handoff
  before the mail reaches the new generation.

### P4: a cold subagent or agent

A PreToolUse hook on SendMessage refuses a message that would wake an Agent-tool agent whose cache is cold and whose
context is 150k or more, with the advice to start a fresh agent from its notes. A message to a warm agent goes through.

### P7: the main thread's cache lives an hour, in overage too

Claude Code 2.1.332 gives a subscriber's main conversation a 1-hour cache within the usage limits and a 5-minute one
in overage, and the change of TTL breaks the cache at both ends. The user setting `promptCacheTtl: "1h"` keeps the main
thread at an hour in overage too. Within the limits it changes nothing.

The ledger's what-if over the baseline week:

| Scenario | Cost against the week as it was |
|---|---|
| main threads at 5 minutes (overage) | +$1,378.85 (+25.9 %); one TTL flip about +$13 going in, +$22 coming out |
| every subagent at an hour | +$473.56 (+12.3 %) |
| an hour for the 55 agents that waited over 5 minutes | +$53.30 |
| each agent at its cheaper TTL, in hindsight | −$30.95, the best any agent policy could do |

So the main thread's hour is pinned and subagents stay at 5 minutes. A kit writes the one key, keeps every other byte
of the settings file, and its rollback removes it. In overage, `-p` and SDK one-shot runs also keep the hour's write
price.

### P8: a fresh context loads the browser tools in its first call

The first ToolSearch load of the claude-in-chrome tools in a context writes the whole context to the cache again: 44 of
44 first loads in the baseline week, $37.42 (main threads $28.66, agents $8.77). A later load in the same context never
did (0 of 15), and no other family's load did (0 of 921: the built-in deferred tools and every other MCP server). The
cause is inside Claude Code. Pinning the tools would cost more than it saves: $173 a week for the browser tools alone.

So a context that continues a session is told which of those tools the session had loaded, with the one ToolSearch
query that loads them all, to run in its first call while the context is small, and only if its next steps need them.
It carries:

- acct-sync's pack, and through it Pack & Clear and crestore's restores;
- the hub's prompt to a rotated worker's next generation;
- the hub-handoff skill's document.

A brief for browser work says the same. Expected saving: about $5.88 a week, at most $11.69.

### P9: compaction

The 19 compaction re-reads of 150k or more in the baseline week all ran on a warm cache: a compaction rewrites the
context by design. Their $18.45 a week stays. No change.

### P10: resumes, and the agents' long waits

**Resumes.** A resume in a new process sends the previous request's prefix byte for byte: 93 of 94 resumes on disk
(2026-10-30 to 11-28). Of 32 resumes of 150k or more inside the TTL on the same login, 31 read 94-99.8 % from the cache.
All 54 past the TTL missed. The warmth rule predicts both, and acct-sync and crestore already route by it, so nothing
changes there. The exception is a login that cannot be compared: acct-sync's warm test now counts it as the same login,
as the rule says.

**The agents' long waits.** An Agent-tool agent's cache lives 5 minutes. In the baseline week, 56 cold re-reads of 150k
or more ($73.17 a week) came from agents whose cache expired between two of their own requests. The ledger (1.2.0)
splits each gap where the first request's response ends:

| Where the time went | Re-reads | A week |
|---|---|---|
| the response itself: max-effort thinking of 5.2 to 14.9 minutes | 16 | $19.88 |
| after the response: one foreground call longer than 5 minutes | 7 | $9.31 |
| after the response: the agent had ended its turn, and its own background task woke it | 30 | $40.19 |
| neither part alone, only the two together | 3 | $3.81 |

Claude Code delivers a task's notification to the agent that started it, never to its parent.

The first row is out of reach. No TTL pays for it (P7: an hour for every subagent costs $473.56 a week more, and the
best choice per agent, made in hindsight, saves $30.95). Nothing asks an agent to think less. The ledger logs it, by
design, like P9's compaction.

The other rows are the waits. A TTL change cannot pay for them either. Rotating the agent before the wait (its notes,
then a fresh agent) saves at most $32.19 a week on them. Polling the wait saves about $37.07 a week and keeps the
agent's context: one poll at 300k is a cache read of about $0.06.

So every brief for a background agent carries the rule:

1. Run a long wait in the background, with an end marker in its log.
2. Wait for it in bounded foreground calls (the `waitfor` helper, at most 140 s each since 1.1, under the Bash tool's
   180 s), one call per response.
3. Never end the turn while waiting.
4. Stop your own background tasks before the final turn end.
5. Hand a wait longer than 90 minutes to the parent with a `WAIT:` line.

#### waitfor 1.1: a wait sent twice (2026-11-30)

Sometimes the model puts the same `waitfor` call twice in one response, and the Bash tool runs the two in turn. At
1.0's 170 s, the agent's next request came 342 s after the first call, past its 5-minute cache. That was all 6 of the
agents' own cold waits from 11-28 16:09Z to 11-30 19:35Z, at 200k to 350k each.

1.1 makes two changes. The default wait is 140 s, so two calls back to back end within 280 s. And a duplicate does not
wait: it answers `RUNNING 0s` at once, with exit 3, when it is the same call (the same target and the same `--max`),
starts less than 1.5 s after that call ended `RUNNING`, and comes from another Bash tool call. At most 3 such answers
come in a row.

"Another Bash tool call" is read from stdout. The Bash tool writes each call's output to a file of its own, while a
script that calls `waitfor` in a loop shares one file, a pipe or `/dev/null`, so its waits are never skipped. The
1.5 s window is measured: duplicates started 333 to 737 ms after the earlier call ended (8 of 8), and real next calls
came at least 1,556 ms after the result (848 of 848). Any error in the guard's state means the call waits, as in 1.0.
[`agent-hub.md` §12.6](../agent-hub.md#126-the-session-tools-no-re-read-a-pack-would-replace) has the rest, with
the kill switch.

### P0: the ledger

A read-only scan of every transcript, subagents' included, lists each cold re-read of 150k or more, and the
100k-150k band beside it. Each is classified by:
- session kind;
- origin;
- cause: the clock, a login change, or unknown (warm by both but cold in fact);
- what it wrote, and what a pack would have cost.

Since 1.2.0 it also splits each gap where the earlier response ends. Either that response's own generation outlived
the cache, or the time after it did (P10). Since 1.2.1 every reader takes a request's start by one rule (below).

It is the baseline and the acceptance measure.

#### Ledger 1.2.1: one start rule (2026-11-29)

Up to 1.2.0 the ledger had two rules for when a request with no api-request record started. The cold rule's gap took
the trigger, which is the answer's parent entry. The P10 split took the fallback, the latest input written since the
last answer block. Measured against the records on 588 starts, the trigger was off by more than 1 s at 253 starts and
by more than a minute at 21. The fallback was off by more than 1 s at 9, and never by a minute.

1.2.1 keeps one rule in one function, `requestStart` in the ledger's `lib/start.mjs`:

| Order | Start | Refused when |
|---|---|---|
| 1 | the api-request record's time | it is after the request's own answer ended |
| 2 | the fallback: the latest input since the last answer block, passing over `thinking_drop`, `deferred_tools_record`, `queue-operation` and `pr-link` | the same guard |
| 3 | none: the request is ordered by its first block's time, and the split finds no start (nodata, no-start) | - |

Once a file has been read, every request's start is set by this rule, and every reader takes it: the cold rule's gap,
the split, the what-if's chain, the AC8 copy, the ordering and the window. The trigger remains a measurement only.

The guard matters where a transcript writes history out of time order: a session's earlier history after its live
entries, or a compaction stamped now before the history it keeps. There the fallback lands after the request's own
answer. That happened to 23 of the 2,072 record-less answers of 2026-11-21 to 11-28 (2,071 once per message id, since
one id was written twice), by 1.6 min to 58 h, and to none in 2026-10-01 to 10-30. The kill switch is the ledger's
`main` back at 1.2.0; the change keeps no state outside the ledger.

| Window | Record-less requests | Rows that change | Sections that change |
|---|---|---|---|
| Baseline week, 2026-11-21 to 11-28T13:10:41Z | 2,071 of 132,731, once per message id | 3 of 305 | by origin, the P10 split, the split check, the what-if; not the headline, the causes, the cold set or AC12 |
| Since D, 2026-11-28T16:09:36Z to 11-29T00:22:37Z | 0 of 20,889 | 0 of 21 | none |
| Before records, 2026-10-01 to 10-30 | 22,064 of 22,064 | 72 of 312, start times only (14 s or less) | none |

The October set shrank while it was measured, from about 24,100 requests to 22,064, because transcripts left the
projects folder for a reason not yet known. October numbers read on another day may differ.

### Kill switches

Each part has a word in its tool's off file, as FR-152's `cold` does, and each install keeps the previous commit or a
dated backup for a rollback.

### As built: where the code differs from this design (2026-11-30, with 12-01 to 12-05)

The tools follow the design above except in twelve places: eight found while P6 was written, one that Cache Keeper
0.5.2 added, one from hub-guard 0.7.2, and two from Cache Keeper 0.5.3 and 0.5.5.
[`agent-hub.md` §12.6](../agent-hub.md#126-the-session-tools-no-re-read-a-pack-would-replace) describes the code.

1. The gate checks the kind of session first (a hub worker, then a hub coordinator), and each kind has its own
   conditions. The flowchart above checks every other condition first.
2. Cache Keeper and hub-guard take the login from the organization's id alone. A config that names no organization is
   an unknown login, which counts as the same one.
3. Cache Keeper's loop guard counts from any `/clear`, not only from a Pack & Clear. The gate also lets a prompt in for
   reasons this design does not list: `first-message`, `box-unreadable`, `no-acct-sync`, `already-running`,
   `no-session` and `queue-unwritable`.
4. The refusal of a warm context is checked when the clear is asked for. A clear queued behind a running turn is not
   checked again when it starts.
5. Only idle hub mail is held for a cold worker, and for 60 minutes at most. The hub rotates the worker with
   `--rotate`, or with `--from-status` when the worker left no handoff.
6. P4 stops only an agent that has ended or idles until a message. A message that starts with `[wake-cold]` goes
   anyway, an unknown tier counts as an hour, and anything that cannot be read lets the message through.
7. An unknown login also covers a request that the status line first saw more than 30 minutes after it ran.
8. The idle handoff's re-check cancels it when 2 minutes or less of the cache are left, not only once the cache is
   cold.
9. When a prompt nobody typed meets the guard's held text in the box, it is kept (`held-in-box`). This check comes
   ahead of the draft, person-pending, loop and first-message rules.
10. hub-guard tells a coordinator by the hubs its context has run a tick or resume of. Up to 0.7.1, a context that
    crestore or a Pack & Clear had started from a pack was not judged until its first tick had run. 0.7.2 also counts
    the hub of the prompt itself, so a context's first tick is judged too. A worker's message or a notification that
    comes before that first tick still goes in with no line.
11. Since Cache Keeper 0.5.3 (2026-12-02), the cache's clock is the later of the snapshot's `lastAt` and the
    transcript's last request the API served, so a status line that stopped cannot make a warm context look cold. A
    snapshot older than the session's last turn, whose transcript gives no clock, counts as warm.
12. Since Cache Keeper 0.5.5 (2026-12-05), a way that a person asks for, pressed or typed, while an agent's transcript
    is on screen stops before anything is done, and a pointer to be filled into the prompt box waits for the main
    conversation. Filled there, it would have gone to the agent (#4877).

## Phases

| Phase | Scope | Status | Kill switch |
|---|---|---|---|
| P0 | The ledger, and its baseline from 2026-11-21 | built: ledger 1.1.0 (2026-11-28), with a TTL what-if; 1.2.0 splits an agent's gap at the end of its response (P10); 1.2.1 (2026-11-29) takes each request's start by one rule | it only reads |
| P1 | Warmth knows the login: Cache Keeper's snapshot, strip, warning and hold | installed 2026-11-28 13:17Z (Cache Keeper 0.5.0) | Cache Keeper's off file |
| P2 | The gate for normal sessions and its replay, Pack & Clear's queue, crestore's cold restores | installed 2026-11-28 13:17Z (Cache Keeper 0.5.0, acct-sync, crestore). 0.5.1, installed 17:25Z with the fixes of its review, fails open when the queue cannot be written, counts a replay the engine refuses as a failure, backs a failing replay off and then hands the prompt to the person (a parked prompt never stops the session), holds only origins nobody types, and names itself in the replay. First field run 21:28Z (AC2). 0.5.2, installed 2026-11-30 20:16Z: a cleared context's first message ends once any message has gone in, whatever its origin, or once Claude has answered in it, so the gate and the guard work again in a session the gate cleared; and the guard's held text back in the prompt box is no draft: a prompt nobody typed waits for the person's choice on it (sent, carried, changed; an hour at most). 0.5.3, installed 2026-12-02 11:21Z: the clock is the later of the snapshot's and the transcript's last served request (AC4 verified again). 0.5.4, installed 12-03 19:38Z for FR-154: a status line that stops is told, and every clear and warning line names the context it saw. 0.5.5, installed 12-05 12:27Z: a way a person asks for over an agent's transcript stops, and a pointer to be filled waits for the main conversation (#4877) | Cache Keeper's off file; `held` for the held text; `clock`, `stale` and `view` for 0.5.3 to 0.5.5 |
| P3 | hub-guard 0.7.0, on top of 0.6.1: the rotation aware of the login, no idle handoff on a cold cache, the logged quiet path, a cold worker's mail through the hub | installed 2026-11-30 18:40Z, after FR-152 closed. hub-guard 0.7.2, installed 2026-12-01 21:59Z, judges a coordinator context's first tick too, and a let-through whose input it cannot read, or that an error caused, writes its line and a `cold-gate` journal line. Its first week, 2026-12-02 to 12-08: 19 cold coordinator prompts of 150k or more, each with its line (field log) | hub-guard's off file |
| P4 | A message that would wake a cold subagent or agent is refused | installed with P3, 2026-11-30 18:40Z. hub-guard 0.7.1, installed 2026-12-01 20:58Z, reads an agent by the last request the API served, so a run that ended on an API error is judged by the cache it really left | hub-guard's off file |
| P5 | Field: a real login change, the cold prompts of each kind of session, and seven days of the ledger | started 2026-11-28; a normal session's cold prompt verified (AC2), and Pack & Clear's queue (AC4, again on 0.5.3 on 2026-12-03); eight login changes since the installs, read to 12-08 (AC1 open); AC11 read on 12-07; AC12 at D+7 | - |
| P6 | Docs: the session-tools section of `agent-hub.md` §12, and links from FR-152 and FR-154 | written 2026-11-30: [§12.6](../agent-hub.md#126-the-session-tools-no-re-read-a-pack-would-replace), with §12.3 to §12.5 brought up to hub-guard 0.7.0 | - |
| P7 | The main thread's cache at an hour in overage too: the user setting `promptCacheTtl` | installed 2026-11-28 13:41Z | the kit's rollback removes the key |
| P8 | A fresh context loads the browser tools in its first call: acct-sync's pack, the hub-handoff document, the hub's rotation | acct-sync and hub-handoff installed 2026-11-28 16:04Z; the hub's part installed with P3, 2026-11-30 18:40Z | each kit's rollback |
| P9 | Compaction re-reads | measured 2026-11-28: by design, no change | - |
| P10 | Resumes: no change but the unknown login (installed with P8). The agents' long waits: polled with the `waitfor` helper and a rule in every brief | `waitfor` installed 2026-11-28 16:09Z; the rule in the briefs from 2026-11-28; the hub's copy installed with P3, 2026-11-30 18:40Z. An agent's response that thinks past its cache is logged, by design (ledger 1.2.0). `waitfor` 1.1, installed 2026-11-30 19:38Z: 140 s by default, and a second copy of the same call returns at once | the brief lines' removal; `waitfor`'s `dup-guard.off` |

## Acceptance criteria

- [ ] **AC1** After a real login change with hubs, workers and normal sessions open, no session's next prompt re-reads
  150k or more, unless a person chose to send it. *Open. Seven more login changes were read from 2026-12-02 to 12-08,
  and none caused a re-read. Each came after the old account had hit its weekly limit, so the contexts were already
  cold by the clock, or got no prompt before they went cold. The cold prompts after the changes were the gate's to
  judge (AC2, AC8), and three kinds of 150k or more got past it: a hub's tick that hub-guard let in at its condition 6
  (12-03, 197k; #4830), Cache Keeper's pointer sent into an agent's transcript view (12-04 and 12-05; #4877, fixed in
  0.5.5), and a plugin's command replayed 19 hours late (12-07, 333k). This criterion needs a change made while
  contexts are warm.*
- [x] **AC2** A prompt nobody typed that meets a cold context of 150k or more in a normal session continues from a pack,
  and the prompt reaches the fresh context. **Verified** on Cache Keeper 0.5.1, 2026-11-28 21:28Z, read from the
  journal and both transcripts. Another session's message reached a normal session whose 156k context had been cold
  by the clock for 14.6 h. The gate held it, and its Pack & Clear ended ok 2.1 s later with one prompt kept. The
  message was replayed into the fresh context 59 s after it arrived, and the fresh context acted on it. Its first
  request wrote 59k, beside the shared prefix read from the cache. The old session made no request after the clear.
- [ ] **AC3** The same in a hub worker: the hub rotates it, and the mail reaches the new generation.
- [x] **AC4** A Pack & Clear armed while a prompt nobody typed waits never loses to it, and a context that is warm
  under the current login is never cleared without a person's word. **Verified** on Cache Keeper 0.5.1, read from its
  journal for 2026-11-28 13:17Z to 11-30 18:58Z.
  - *All 24 prompts the gate held or kept were replayed into the fresh context, in order. None was lost.*
  - *The first half, on 11-30:*
    - *A person's Pack & Clear was armed at 17:54:10Z in a hub coordinator, and a tick that came 36 s later was
      kept.*
    - *The clear ended with that tick kept. The fresh context kept two more ticks while it was still busy, then
      replayed all three in order, at 18:45 to 18:48Z.*
    - *On 11-29 the gate's own clear in a normal session kept six prompts, five of which arrived while it was armed.
      All six were replayed.*
  - *The second half:*
    - *the 13 clears the gate started were all on contexts cold by the clock;*
    - *the other 38 were a person's: 28 by the button and 10 by a typed command;*
    - *one typed Pack & Clear on a context warm and under an hour old was called off (M3).*
  - **Reopened on 2026-12-02.** *On Cache Keeper 0.5.2, at 2026-12-01 21:41Z, the gate held a task notification,
    then packed and cleared a 320k context that was warm: its last request, 8.6 minutes earlier, had read 99.8 % from
    the 1-hour cache. The gate took the clock from a status-line snapshot that had stopped at 20:53Z (#4794). It is 1
    of the gate's 30 clears from 2026-11-28 to 12-02 06:37Z. The fix: when the snapshot is older than the session's
    last turn, the gate takes the clock from the transcript's last served request.*
  - **Verified again** on Cache Keeper 0.5.3 on 2026-12-03, and it still held on 0.5.4 and 0.5.5 on 12-08. *Each of
    the 115 cold calls from 0.5.3's install (12-02 11:21Z) to 12-08 10:33Z was read against its own transcript's last
    served request: 96 gate holds, 9 typed holds and 10 cold notices. All 96 of the gate's clears met contexts of 151k
    to 362k, 60 minutes to 121 hours after their last served request. One cold notice, which clears nothing, came 12 s
    early: it timed the cache from the request before the turn's last.*
- [x] **AC5** The idle handoff never starts on a cold cache. **Verified** on hub-guard 0.7.0, read from its journal and
  the transcripts for 2026-11-30 18:40Z to 12-01 20:33Z.
  - *All 39 idle handoffs that ran started on the 1-hour tier, 45 minutes after their session's last request. Of the
    37 whose first request the transcripts show, 35 read 80 % or more of their context from the cache. The other two
    read 59.9 % and 79.5 %: a warm prefix with a large write after it, never a cold start. No idle handoff is in the
    ledger's cold set.*
  - *Every check that met a cold cache skipped the handoff: one after a login change (128k, `other-login`), and five
    whose timers fired 240 to 245 minutes after the last request, at the wake from a four-hour sleep (183k to 270k,
    `late`).*
- [ ] **AC6** A message that would wake a cold subagent or agent of 150k or more is refused with advice, and one to a
  warm agent goes through.
- [ ] **AC7** None of this ever drops a person's prompt, holds it without offering a choice, or clears it.
- [ ] **AC8** Seven days on the live machine: every cold re-read of 150k or more in the ledger is either a person's
  choice or carries its logged reason. None is unexplained.
- [x] **AC9** Docs: the session-tools section, with the warmth rule, the gate for each kind of session and a flowchart,
  written before the close. *Written on 2026-11-30 in
  [`agent-hub.md` §12.6](../agent-hub.md#126-the-session-tools-no-re-read-a-pack-would-replace):
  the warmth rule, the gate for each kind of session with its flowchart and table, Pack & Clear's queue, P7, P8 and
  P10, the ledger, the kill switches and the known limits.*
- [ ] **AC10** (P7) In the first week with overage, the ledger shows no main-thread request written at 5 minutes and
  no TTL flip.
- [ ] **AC11** (P8) Seven days after the installs, the first browser-tools load of a session started from a pack, a
  rotation or a handoff document happens at about 95k or less. *Not met as written, read on 2026-12-07: of the 40 such
  contexts that loaded the browser tools, 5 did so at 95k or less and 12 at 107k or less. P8's own part works: its line
  was due in 19 of them, whose source had loaded the tools, and it arrived in all 19, and the 12 of those that loaded
  in their first calls did so at 75k to 107k (median 96.5k). The other 21 came from a source that never used the
  browser, so there was nothing to carry. The operator rules on the wording.*
- [ ] **AC12** (P10) Seven and fourteen days after the waits rule is in the briefs, the agents' cold re-reads of 150k
  or more from their own waits cost $33 a week or less, against $53.31. A wait is the time after a response (the
  ledger's `wait` and `both`); a response that thinks past the cache is not a wait. This was restated on 2026-11-28 from
  "$50, against $73.17": that figure also counted 16 responses that thought for over 5 minutes, which the rule cannot
  change. The bar keeps its rule: at least $20 and 25 % lower. *D+7, 2026-12-05: $22.79 a week, under the bar. It is
  ticked only if D+14 holds.*

## Open decisions

| # | Decision | Recommendation |
|---|---|---|
| D1 | The tools clear a normal session by themselves when a prompt nobody typed meets a cold context of 150k or more | **Decided 2026-11-28** by the operator's word "do whatever it takes to prevent unnecessary cold rereads in hubs, workers, agents, subagents and normal sessions". Allowed under FR-152's conditions: an empty prompt box, no person's prompt pending, a current pack, and the kill switches |
| D2 | The threshold | **Taken as recommended:** 150k, the same as Cache Keeper's hold and FR-152. A fresh context costs about 75k-95k |
| D3 | A cold worker's mail | **Taken as recommended:** hold the mail, and rotate the worker when the hub next needs it |

## Out of scope

- Claude Code itself. Its 5-minute TTL in overage stays; P7 only sets the user setting that keeps the main thread at an
  hour.
- A person who chooses to send on a cold cache: Cache Keeper's hold offers that choice.
- roomler's product code.

## Docs

P6 wrote
[`agent-hub.md` §12.6](../agent-hub.md#126-the-session-tools-no-re-read-a-pack-would-replace) on 2026-11-30.
It covers the warmth rule, the gate for each kind of session with a flowchart and a table, Pack & Clear's queue, P7, P8
and P10, the ledger, the kill switches and the known limits. §12.3 to §12.5 describe hub-guard 0.7.0, and FR-152,
FR-154 and `docs/README.md`'s row for `agent-hub.md` link the section. On 2026-12-08 the section was brought up to
Cache Keeper 0.5.5: the transcript's clock, the stop over an agent's transcript and their off words, what the ledger's
20 % rule misses, and three more known limits.

## Field log

| Date | Read | Result |
|---|---|---|
| 2026-11-24 to 11-27 | FR-152's AC8 audit, read-only, and its buckets outside FR-152's scope | Outside FR-152's path: 11 cold workers woken by mail (165k-247k each); 6 ticks and 17 task notifications that re-read cold contexts in normal sessions; 3 idle handoffs on a cold cache. |
| 2026-11-28 | A login change at about 09:44Z, read from the journals and the transcripts | A hub tick 58 min after its last request re-read 249k at 11 % from the cache, while Cache Keeper's warning and hub-guard's condition 4 both said warm. The sweep after the change lost one clear to a queued tick, and cleared a fresh, warm resume 14 s after it was made. |
| 2026-11-28 | The issue; work started on P0 to P4 | - |
| 2026-11-28 | P1 and P2 installed: Cache Keeper 0.5.0, with acct-sync's cold restore and crestore's `auto` (13:17Z) | 28 of 30 running sessions loaded 0.5.0 within 33 min; the other two were in a turn that had begun before the install. In the first 65 min the gate had nothing to hold (0.08 holds expected at the baseline's rate). |
| 2026-11-28 | P7 installed (13:41Z) | No cache break without a cause (the clock, a login change, tools, a compaction or the model) in the next 41 min. |
| 2026-11-28 | P10 measured: 94 resumes on disk, and the agents' 56 cold waits of the baseline week | Warm resumes hit (31 of 32 at 150k or more); the rule for the agents' waits decided. |
| 2026-11-28 | P8 (acct-sync, hub-handoff) and the `waitfor` helper installed (16:04Z, 16:09Z) | Each kit's checks passed in place. |
| 2026-11-28 | Cache Keeper 0.5.1 installed (17:25Z), with the fixes of its review; 285 tests passed in the installed copy | 28 of 30 running sessions loaded it within 11 min, and all 31 running at 22:11Z had it. |
| 2026-11-28 | The gate's first field run (21:28Z): the journal and both transcripts | AC2 verified: a message from another session met a normal session's 156k context, cold for 14.6 h. It was held, the session was packed and cleared, and the message was replayed into the fresh context, which acted on it. |
| 2026-11-28 | The ledger from Cache Keeper 0.5.0's install to 22:13Z | No cold re-read of 150k or more in a normal session, a hub worker or a coordinator. Agents: 9 ($15.06). One was a coordinator's message to a cold agent (P4, which installs with P3). Of the agents' own 8, 6 were a response thinking for over 5 minutes (5.6 to 14.8 min), and the 2 waits came before the rule. |
| 2026-11-28 | P10's bucket split where each gap's first response ends (ledger 1.2.0) | The baseline's 56: 16 responses that thought past the cache, 40 waits. Since the rule (16:09Z to 22:47Z): no wait, and 4 responses that thought past the cache ($5.47). AC12 restated to the waits. |
| 2026-11-29 | Ledger 1.2.1: one start rule; the cold rule takes a record-less request's start from the split's fallback | Baseline week: 3 rows change and $3.91 moves from the P10 split's normal mid-turn nodata into wait; the cold set and AC12 are unchanged |
| 2026-11-28 to 11-30 | The ledger from Cache Keeper 0.5.0's install (11-28 13:17Z) to 11-30 18:25Z (ledger 1.2.1) | 28 cold re-reads of 150k or more ($42.35), none of them a person's prompt. Normal sessions, 6: each has Cache Keeper's gate line, a first message five times and a draft in the box once, which the person then packed. Coordinators, 2: one let-through on FR-152's condition 6, and hub-guard's own idle handoff of 11-30, which 0.7.0's warmth re-check now stops. Agents, 20: 16 from their own gaps (8 thinking, 8 waits) and 4 from messages to a cold agent, which P4 refuses since 11-30. Main threads (AC10 so far): 43 re-reads of 100k or more, each with a cause, and every write at 1 h (corrected on 12-04: in this window 239 main-thread requests of 100k or more read 35k or less from the cache, about the shared prefix alone. The ledger's 20 % rule counted 43 of them, and the other 196, all under 150k, are re-reads it missed) |
| 2026-11-28 to 11-30 | Cache Keeper 0.5.1's journal to 11-30 18:58Z: the gate, the replays and every clear | AC4 verified. 24 prompts held or kept, 24 replayed in order. 51 clears: 13 by the gate, all on contexts cold by the clock; 38 by a person, 28 by the button and 10 by a typed command. One typed Pack & Clear on a context warm and under an hour old was called off (M3) |
| 2026-11-30 | FR-152 closed (#4730): its AC8 held over the seven days | Its one row to rule was a tick warm by the clock that re-read 249k after a login change. That is the case this FR's warmth rule takes (AC1) |
| 2026-11-30 | P3, P4 and the hub's halves of P8 and P10 installed at 18:40Z: hub-guard 0.7.0 and the hub skill | At +10 min, 28 of the 32 running sessions had reloaded hub-guard, with 0 failures; the other 4 were inside a long turn. No 0.7.0 event by 18:56Z: AC3, AC5 and AC6 wait for their first cases |
| 2026-11-30 | P6: the docs | [`agent-hub.md` §12.6](../agent-hub.md#126-the-session-tools-no-re-read-a-pack-would-replace) written, and §12.3 to §12.5 brought up to hub-guard 0.7.0 (AC9). Eight places where the code differs from the design are listed under Key design |
| 2026-11-30 | The gate's let-throughs since 0.5.0, read with the code | Two ways a cold prompt nobody typed still gets in, now known limits in §12.6. A context made by a clear counts as new until a person writes in it, so the gate lets its cold prompts in as `first-message`: 5 times, at 169k to 211k. The guard's own held answer in the prompt box reads as a person's draft: 3 times, at 213k to 362k (corrected on 12-01: 3 holds, after which 5 prompts went in, 4 notifications after 2 holds in normal sessions and a tick in a hub coordinator). Cache Keeper 0.5.2 is being built for both |
| 2026-11-30 | The agents' waits since the rule (11-28 16:09Z), read in the transcripts | All 6 of the agents' own cold waits were one `waitfor` call sent twice in one response. The Bash tool runs the two in turn, so the next request came 342 s later, past the 5-minute cache. `waitfor` 1.1 is being built: a 140 s default, and a guard that returns at once from the duplicate |
| 2026-11-30 | P10: `waitfor` 1.1 built and installed (19:38:51Z) | Baseline from 11-28 16:09Z to 11-30 19:35Z: 2,623 calls, 8 responses that sent one twice (one sent it three times), 6 of them cold (the pair spanned 342 s, and the next request came at 344 to 346 s). 1.1 passes 28 tests and caught 8 of 8 broken copies. In the real harness a pair answered `RUNNING 5s` then `RUNNING 0s`, and three loop styles waited every time. Installed: the same pair, then a full wait in the next response |
| 2026-11-30 | P2: Cache Keeper 0.5.2 built and installed (20:16Z) | 302 tests (285 + 17; 13 of the new fail on 0.5.1). Its check on 0.5.1's journal since 11-28 fails: 5 `first-message` let-throughs at 169,849 to 211,527 tokens, and 4 `draft` let-throughs 214 to 334 ms after 2 holds (212,595 and 361,802 tokens). 28 of 31 running sessions loaded 0.5.2 within 2 min; the other 3 were inside a turn that had begun before the install |
| 2026-12-01 | The held text's first field case (Cache Keeper 0.5.2) | A person's answer was held on a 311k context, cold for 8.8 h. Another session's message came 0.33 s later and was kept (`held-in-box`), not let in as a draft. The person pressed Pack & Clear 2 s later, the clear carried the answer, and the message was replayed into the fresh context |
| 2026-12-01 | A real login change at 07:45:19Z, read in every transcript with a request in the 2 h before it, and in the journals (AC1, in part) | 6 sessions had requests in those 2 h. A hub's tick, cold by the login, met hub-guard, which rotated the coordinator instead of re-reading 256k. An idle handoff on another login was skipped (128k). A normal session inside a turn at the change re-read 170k at its next request, 1 s later: no tool can hold a request inside a turn (a known limit now). No other session of 150k or more had a next prompt after the change, so the workers' and normal sessions' parts of AC1 still wait for a planned change |
| 2026-12-01 | The dev box restarted at 15:09Z, and crestore brought the sessions back | The ledger from 15:09Z to 15:25Z: no re-read of 100k or more in 76 sessions and 95 agents (corrected on 12-04: two main-thread requests, of 109k and 113k, read only the shared prefix from the cache, 30k and 32k, and the ledger's 20 % rule did not count them; none was of 150k or more) |
| 2026-12-01 | The day-after reads of `waitfor` 1.1 and Cache Keeper 0.5.2 | `waitfor` 1.1 since 11-30 19:38:51Z: 973 calls, one response that sent a call twice (a test pair, which the guard skipped), no next request past 300 s, and no false skip. Cache Keeper 0.5.2 since 11-30 20:16Z: no `first-message` let-through, no `draft` let-through after a hold, and one prompt kept behind held text, then replayed into the fresh context. All 26 running sessions were on 0.5.2 |
| 2026-12-01 | hub-guard 0.7.0 after 26 hours (AC3, AC5, AC6), with the ledger from its install | AC5 is verified (above). AC3 has no case: no cold hub worker received mail, and the ledger has no worker row. AC6 failed in the field on 11-30 at 22:48Z: a normal session resumed two of its agents after a short DNS outage, and each re-read its whole context (239k and 233k, 7.5 min after its last served request). The agent check's reader took the outage's synthetic error answer, which counts no tokens, and the failed retries for the agents' last use, so it read them as small and warm. In the ledger from the install to 12-01 20:33Z, FR-161's cold set is 5 re-reads of 150k or more, $6.30, all from prompts nobody typed: these two, two agents' own waits (one a wait sent three times, 3 minutes before `waitfor` 1.1 went live, and one a run of API retries in the same outage), and the turn across the login change |
| 2026-12-01 | The dev box slept from 16:13Z to 20:11Z, so every open context was cold at the wake | In normal sessions Cache Keeper's gate held a prompt nobody typed in each of three sessions (183k to 217k), packed each, and replayed all 5 prompts it kept into the fresh contexts. Five idle checks skipped their handoffs (AC5). A hub worker's task notification went in at 196k, as the known limit for a worker's other prompts says. A hub's tick went into its coordinator's 270k context, cold for 3 hours, and hub-guard wrote no line for it: neither a rotation nor the let-through line that AC8 asks for. The network was still down after the wake, so both prompts' requests failed and nothing was re-read: the ledger has no cold re-read of 150k or more after the wake. The silent tick's cause and its fix are in the last row of the day |
| 2026-12-01 | P4: hub-guard 0.7.1 installed at 20:58Z, the fix for AC6's field failure | Its reader counts only answers the API served. Tests: 233, where 0.7.0 had 232, and 15 reader checks, where it had 8; 5 of the new checks fail on 0.7.0. On copies of the two agents' transcripts cut at each message, 0.7.0 reads 0 tokens and a last use 4 minutes old, the last failed retry, so the message goes. 0.7.1 reads 226,209 and 221,645 tokens and a last use 7.5 minutes old, the last served request, on the 5-minute tier, so both messages are refused. The installed copy gives the same answers. At +10 minutes, 22 of the 25 running sessions had reloaded it, with no failure: of the other 3, two were inside a turn and one had been cleared into a fresh context |
| 2026-12-01 | P3: the silent tick's cause, and hub-guard 0.7.2 installed at 21:59Z | The gate knew a coordinator only by the hubs its context had run a tick or resume of, and with none it returned before any read or line. This coordinator's context was a new process that crestore had started from a pack at 15:44Z. Its first tick was due at 16:16Z, after the sleep began, so the tick at the wake was its first. Every context continued from a pack was blind the same way until its first tick. 0.7.2 also counts the hub that the prompt itself ticks or resumes. A let-through whose input it cannot read, or that an error caused, writes its `cold: let through (…)` line and a `cold-gate` journal line. Tests: 242, where 0.7.1 had 233; 7 of the new ones fail on 0.7.1, the field case among them. The install writes `plugin.json` last, as 0.7.1's did: every reload notice in the transcripts since 11-20 names `plugin.json` or `hooks.json`, never a module file. At +10 minutes, 16 of the 28 running sessions had reloaded it, both hubs' coordinators among them, with no failure. 7 of the other 12 had reloaded 0.7.1 at 20:58 and been idle since: the second change of `plugin.json` had not reached them. Four were inside a turn, and one had been cleared. Since 0.7.0's install, Cache Keeper let 2 cold prompts of 150k or more through to a coordinator: hub-guard rotated one (07:51Z) and wrote nothing for the other (this one) |
| 2026-12-02 | FR-154's day-7 read, then the gate's 30 clears from 2026-11-28 to 12-02 06:37Z, each read against its transcript's last served request (AC4) | 29 met contexts cold by the clock, 64 minutes to 31 hours after their last request. One did not: on 12-01 at 21:41Z the gate (Cache Keeper 0.5.2) held a task notification, then packed and cleared a 320k context whose last request, 8.6 minutes earlier, had read 99.8 % from the 1-hour cache. Its clock came from a status-line snapshot that had stopped at 20:53Z (#4794), so the gate judged the context cold by the clock. The notification was replayed into the fresh context at 21:50Z. AC4 is reopened. The fix, being built: when the snapshot is older than the session's last turn, the gate takes the clock from the transcript |
| 2026-12-02 | P2: Cache Keeper 0.5.3 installed at 11:21Z, the fix for AC4's reopening | The cache's clock is the later of the status-line snapshot's and the transcript's last served request, and a snapshot older than the session's last turn, whose transcript gives no clock, counts as warm. 326 tests and 8 transcript checks pass in the installed copy. On the 12-01 case it lets the notification in with nothing cleared, and its line says warm by the transcript. The first read, at 14:04Z, found one gate clear, on a 166k context cold by its own transcript |
| 2026-12-03 | AC4 read again, from 0.5.3's install to 12-03 10:17Z, each cold call against its own transcript | AC4 verified again, and ticked. 17 cold calls: 14 gate holds, a typed hold and 2 cold notices, each cold by its transcript. The 14 clears came 72 minutes to 14.5 hours after their last request, and the transcript's clock let no prompt in |
| 2026-12-04 | The ledger's 20 % rule, read against every answered request of 100k or more from 2026-11-28 13:17Z to 12-04 16:27Z | A request counts as a re-read only when it read under 20 % of itself from the cache, and the shared system prompt and tools, about 31k to 33k in a main thread and 20k in an agent, stay in the cache across sessions. So a cold context whose only read from the cache is that prefix goes uncounted up to about five times the prefix. 358 requests were missed, all but one under 150k, and that one (157k) was a tools break mid-turn, outside the cold set. Every reading of 150k or more in this log stands; the band figures above are corrected in place. A fix that also counts a request whose read is no more than the prefix is not built |
| 2026-12-04 to 12-05 | Cache Keeper's pointer in an agent's transcript view (#4877), read in every agent transcript since 11-25 | 4 cases, all in one terminal. After a person's clear, Cache Keeper fills its pointer into the prompt box, and with an agent's transcript on screen that box is the agent's. The person's Enter sent the pointer to the agent, which re-read its context cold (325k and 156k in two of them), and the fresh main conversation got nothing. A fifth was filled and never sent. A sent prompt, such as the gate's own pointer, always goes to the main conversation, so the gate was never misrouted |
| 2026-12-05 | P2: Cache Keeper 0.5.5 installed at 12:27Z (#4877) | A way a person asks for while an agent's transcript is on screen stops before anything is done, and a pointer to be filled waits for the main conversation. 354 tests and 9 transcript checks pass in the installed copy. Its first field stop came at 20:45Z, a typed Pack & Clear over an agent's transcript: nothing was cleared and the agent got no pointer, so #4877 closed on 12-06 |
| 2026-12-05 | AC12 at D+7, the ledger over 2026-11-28 16:09Z to 12-05 16:09Z | $22.79 a week from the agents' own waits (15 re-reads), under the $33 bar; the baseline was $53.31. Beside it, not counted: responses that thought past the cache, $30.29 a week (the baseline's $19.88). Agent requests 2.75 to 3.5 minutes after the same agent's previous one rose from 2,079 to 2,324 a week while agent requests more than doubled, and agents handed 44 waits to their parents with a `WAIT:` line. AC12 waits for D+14 |
| 2026-12-05 | The dev box slept from 15:26Z to 20:13Z, so every open context was cold at the wake | Cache Keeper 0.5.5's gate held and packed the four normal sessions whose prompts met cold contexts (214k to 353k), and replayed every prompt it kept. hub-guard rotated both hubs' coordinators (253k, 269k) and dropped a tick that came during a rotation. The only re-reads of 150k or more were three agents whose tool waits spanned the sleep ($4.44 together), and one request that was in flight when the box slept, which the engine retried at the wake (261k) |
| 2026-12-06 | The first cold row whose origin is a plugin | A person's answer was held on a 268k context, cold for 2.4 hours, and two messages from other sessions were kept behind it. When the text in the box changed, Cache Keeper released them, as designed (`changed`), and the first went into the cold context. The person sent their answer on the same context 19 s later, so the re-read was theirs to pay. Not a gate miss |
| 2026-12-05 to 12-07 | P4's refusals in the field (AC6) | Three refusals of a message to an agent past its cache: at 12-05 20:18:40Z, at the wake, to an agent of 317k 292 minutes after its last request, which its sender then sent anyway 15 s later; and at 12-07 08:55:57Z, twice, a coordinator's relay of a person's answers to its agent of 279k, 541 minutes after its last request. The coordinator wrote the answers to a file instead, and none was lost |
| 2026-12-05 to 12-07 | Cache Keeper 0.5.5's stops in a terminal whose person works inside an agent's transcript view | 11 stops, the first one included (8 pressed, 3 typed). Twice the person then typed the built-in `/clear`, which cleared the main conversation (121k, 157k) with no pack. A stop leaves the view where the person put it; returning it to the main conversation on a stopped press would let the next press pack it (not built). In the same terminal an idle handoff waited 26.6 minutes in the main conversation's queue and was then skipped as cold; whether that queue waits while an agent's view is on screen is not established |
| 2026-12-07 | AC11, 2026-11-30 18:41Z to 12-07 20:33Z: each context's first load of the browser tools, how the context started, and whether P8's line was due and arrived | Not met as written (AC11 above). 98 contexts made a first load, and 95 of them rewrote the context: $65.86 a week, against the baseline's 44 of 44 and $37.42. Browser use more than doubled, and a first load cost $0.68 where it had cost $0.85. Of the 40 that started from a pack, a rotation or a handoff document, 19 had the line due and got it: 12 loaded in their first calls at 75k to 107k, 4 needed the browser only 64 to 149 calls later, and 3 loaded after 14 to 16 calls at 123k to 174k. The other 21 came from a source that never used the browser: $30.24 of the 40's $40.93 |
| 2026-12-07 | A kept plugin command replayed into a cold context 19 hours late | handoff-guard's handoff for a usage limit, a plugin's command, was kept at 00:30Z behind a replay. The account hit its weekly limit at about 00:55Z, and handoff-guard gave the handoff up at 00:57Z, but the command stayed in Cache Keeper's queue. At 19:44Z five messages from other sessions came; with a replay pending they were kept behind it, and the gate never judged them. At 19:45Z the replay ran the command into the cold 329k context: a 333k re-read, $1.77 more than a pack. The replay does not check warmth (a known limit now). A fix that packs first and drops a command its plugin gave up on is not built |
| 2026-12-02 to 12-08 | Seven real login changes (12-02 07:17Z, 12-03 09:32Z, 12-04 09:17Z, 12-05 10:59Z, 12-06 12:10Z, 12-07 07:52Z and 12-08 06:36Z), each read in the ledger for hours after it (AC1) | None caused a re-read. Each came after the old account had hit its weekly limit, so the contexts were already cold by the clock, or got no prompt before they went cold. After them the gate packed normal sessions whose prompts met cold contexts, and hub-guard rotated the coordinators. Three kinds of prompt of 150k or more got past the tools: a hub's tick at condition 6 (12-03, 197k; #4830: the hub's handoff was older than the last person turn, which a pack built from the transcript would carry), Cache Keeper's pointer in an agent's view (12-04, 12-05; #4877), and the 19-hour replay (12-07). AC1 stays open |
| 2026-12-02 to 12-08 | P3: hub-guard 0.7.2's first week, read each day: every cold coordinator prompt of 150k or more that Cache Keeper left to it, paired with the hubs' `events.log` and hub-guard's journal | 19 prompts, each with its line: 17 rotations (156k to 360k), a tick dropped during a rotation, and one let-through at condition 6 (12-03, 197k, #4830). No `cold-gate` line carried an error. Twice a hub's line came too late for the check's 10 s window: on 12-04 by 20 s, in a burst at a wake, and on 12-07 by 221 s, when a person pressed Pack & Clear 1.4 s after hub-guard had dropped the tick. Both clears then ran, the pack's pointer resumed the hub in the newest context (79k, no re-read), and hub-guard's resume went in after that turn as a second, warm one. Pairing each case with its own hub's line is the check's follow-up |
| 2026-12-08 | AC4's check over Cache Keeper 0.5.3 to 0.5.5, 2026-12-02 11:21Z to 12-08 10:33Z, each cold call against its own transcript | AC4 still holds. 115 cold calls: 96 gate holds, 9 typed holds and 10 cold notices. All 96 of the gate's clears met contexts of 151k to 362k, 60 minutes to 121 hours after their last served request, and the transcript's clock let no prompt in. One cold notice, which clears nothing, came 12 s early: it timed the cache from the request before the turn's last |

## Related

FR-8 (#780, crestore) · FR-131 (#3127, the hub) · FR-136 (#3457, hub-guard) · FR-152 (#4290, the cold rotation) ·
FR-154 (#4443, the journal and its fix list) · Cache Keeper, the hold for a person's cold prompt.
