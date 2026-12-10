# The agent hub — one coordinator session, many worker sessions

The hub is how the FR backlog is worked in parallel. One Claude Code session, the **hub**,
hands each piece of work (an FR phase, a bug, a spec, a piece of research) to a **worker**: a
background Claude Code session (`claude --bg`) in a git worktree of its own. The hub measures
every worker on each tick, answers or routes its questions, rotates its context before it
degrades, and checks each claim it makes on GitHub, CI or the fleet before that claim counts.
The operator watches one board and can enter any worker and leave it again. Since
2026-10-30 the hub merges and deploys a PR as soon as it is ready, and closes an FR once every
criterion is ticked with its evidence (§11). The operator keeps every decision that is theirs.

This page is the engineering reference. The decisions and their evidence are in the spec,
[FR-131](fr/FR-131-hub-coordinator.md) (#3127), and for process hygiene, the host budget, the
mailbox and the idle handoff (§12) in [FR-136](fr/FR-136-hub-process-hygiene.md) (#3457), for
the cold rotation (§12.5) in [FR-152](fr/FR-152-cold-hub-continues-from-handoff.md) (#4290), and for
the session tools (§12.6) in [FR-161](fr/FR-161-no-reread-a-pack-would-replace.md) (#4573). The FR
rules that every FR worker follows are in
[`fr/README.md`](fr/README.md) and [`.claude/agents/fr-worker.md`](../.claude/agents/fr-worker.md).
The tooling is **not in this repo**: on 2026-10-30 the operator decided it stays local for now, in
the user's Claude skills folder, with a source history of its own. Its files are cited below by
section name (`SKILL.md §Signals`), never by line.
*As of Claude Code 2.1.322, the hub skill of 2026-11-23, `hub-view` 0.4.1 and `hub-guard` 0.6.0;
§12.3 to §12.6 as of Claude Code 2.1.332, the hub skill of 2026-11-28, `hub-guard` 0.7.2 and
Cache Keeper 0.5.5.*

## 1. What it is, and why sessions

```mermaid
flowchart LR
    OP([operator]) -- "/hub · answers · Pause, Drain, Queue" --> HUB["hub session<br/>the /hub skill"]
    HUB -- "claude --bg in a hub worktree<br/>brief · model · effort · the hub's permission mode" --> W1["worker W-1"]
    HUB --> W2["worker W-2"]
    W1 -- "STARTED · QUESTION · PARKED" --> HUB
    HUB -- "ANSWER · PUSH · HANDOFF · PAUSE" --> W1
    W2 -. "sub-hub, one level" .-> W21["worker W-2.1"]
    HUB -- "board.md every tick" --> HI[("hub issue<br/>private docs repo")]
    W1 -- "progress comment · Step log · PR" --> FR[("FR issue and PR<br/>this repo")]
    TEL["claude agents · transcripts ·<br/>Cache Keeper snapshots · status.json"] --> HUB
```

Before the hub, the backlog was worked one card at a time by the `autopilot` skill
([`.claude/skills/autopilot/SKILL.md`](../.claude/skills/autopilot/SKILL.md)), with two or three
workers sent out by hand as in-process subagents. Three failures were measured, each a cost of
running workers that way: a worker silently continued on a weaker model, two workers halted on a
usage limit, and a worker improvised live network manipulation on the dev box because "prove it in
the field" was left open. The hub answers each one: the model and effort of every turn are read
from the transcript, the account's usage windows gate every dispatch, and every brief carries an
explicit live-systems line.

A worker is a session, not something lighter:

| Option | Why it was not used for workers |
|---|---|
| In-process subagents (the `Agent` tool) | The operator can't enter one. It dies with its parent's `/clear`. It reports only when it finishes, and nobody sees its context fill or its prompt cache expire. |
| Agent teams | They can't nest, and they don't survive `/resume`. |
| **`claude --bg` sessions** (chosen) | Each is a job with its own transcript. The operator can attach to it and leave it running. It outlives the hub's `/clear`. It messages the hub as it goes, and its context, cache, model and effort can be read from outside. |

The hub works alongside `autopilot`, not instead of it. Its Dispatch step ranks FRs with
`autopilot.mjs next`. An FR worker follows the `fr-worker` contract: one phase per PR, docs in the
same PR, a field test shown RED on the current deploy before GREEN, and an AC ticked only with
evidence. An FR worker's branch starts with `fr<N>-`, because autopilot treats a card as in flight
only when a local branch matches `^fr-?<N>`.

## 2. The pieces

| Piece | Where | What it does |
|---|---|---|
| **Skill** `SKILL.md` | `~/.claude/skills/hub/` | The coordinator's prompt: Start, Tick, the signal table, the tiers, briefs, dispatch, rotation, verification, operator escalation, pause and resume, FR claims, nesting, the rails and the measured mechanics. It is invoked only by hand (`disable-model-invocation`). |
| **Worker protocol** `worker.md` | same | What a worker does: Start (orient on the surface, plan, report), the loop, the message verbs both ways (their single definition), questions, handoff, park, sub-hub, and the `status.json` schema. |
| **Templates** `templates.md` | same | The hub issue, the brief, the worker's progress comment, and the FR, task and sub-issue shapes. |
| **Helper** `hub.mjs` | same | A Node script with no dependencies, the mechanical half: `init`, `add`, `spawn` (with `--rotate [--from-status]`), `stop`, `respawn`, `msg`, `status` (with a read-only `--peek`), `sync`, `set`, `attach`, `convo`, `self`, and since FR-136 `procs`, `reap`, `post`, `mail` and `role`. `node ~/.claude/skills/hub/hub.mjs help` lists them. The judgement stays with the hub. |
| **Screen replay** `vt.mjs` | same | Replays a `claude logs` capture on a small VT grid and prints the last screen (`--all` prints every distinct one). §9 says why that is needed. |
| **Build slots** `cargo-slot.sh` | same | One host-wide FIFO pool of build slots that every hub shares (§12.2). |
| **Navigator** `hubs.mjs` | same, run as `hubs` | A terminal program with no dependencies: every hub, then one hub's workers grouped by what they need, then one worker, in one window, with a filter across every hub. It answers, cleans up, opens and attaches in the same window (§8.1). |
| **Hub view** `hub-view` | `~/.claude/skills/hub-view/` | A function-hooks plugin. `/hub` with no arguments opens a pane with the host strip and one question list across hubs. A question enters its worker, which the operator can answer through its mailbox, activate, deactivate, attach to, or clean up after (§8.2). |
| **Guard** `hub-guard` | `~/.claude/skills/hub-guard/` | A function-hooks plugin in every session. It ends what a stopped, interrupted or timed-out call started, refuses a bare build in a worker, delivers a worker's mail, runs and gates the idle handoff (§12.4), and rotates a hub coordinator whose cache went cold: it drops a tick, a worker's message or a task notification, keeping a message or a notification in the hub's cold inbox, then runs `/clear` and `/hub resume <id> cold` (§12.5). |
| **Idle handoff** `hub-handoff` | `~/.claude/skills/hub-handoff/` | The skill hub-guard runs 45 minutes after a session's last model request, while its prompt cache is still warm; what it writes depends on whether the session is a worker, a hub or neither (§12.4). |

Each tool folder is a git work tree whose repository sits outside it, so git's own writes never
land in a folder Claude Code watches.

**State lives on disk and on GitHub, never only in a context.** Any session can resume a hub from
its folder:

| Path under `~/.claude/hub/<id>/` | Written by | Holds |
|---|---|---|
| `state.json` | `hub.mjs` only, run by the hub or by the view | The registry: the hub's session name and permission mode, the config (tiers, effort, thresholds, slots), the flags, the queue, and each worker with its tier, worktree, branch, PR, state and every generation's session. |
| `status.json` | `hub.mjs status` | The last measurement: totals, account windows, free disk, every recommendation and every worker's view. |
| `board.md` · `board.txt` | `hub.mjs status` | The board, as the hub issue's body and as text for the terminal. |
| `events.log` | `hub.mjs`, and hub-guard's `cold` part | One tab-separated line per action: init, add, spawn, stop, respawn, set, and each cold rotation or let-through (§12.5). |
| `issue-body.md` | the hub, each tick | The hub issue's body as last read, the input to `sync`. |
| `hub-handoff.md` | the hub | Only what the hub was in the middle of, when its own context is rotated: dated blocks, of which a cold resume reads the newest alone, and `hub.mjs cold` moves all but the newest three to `hub-handoff.archive.md`. Each turn the operator started adds a person-turn line to the newest block (§12.5). |
| `cold-inbox/` | hub-guard; a resume or a tick moves each file it read to `read/` | Each worker's message or task notification that hub-guard kept while it rotated a cold coordinator, verbatim, and `tasks.md` (§12.5). |
| `workers/<W>/brief.md` | the hub | The worker's whole world (§3). |
| `workers/<W>/status.json` | the worker only | Its plan, heartbeat, state, phase, `next`, what it is blocked on, its open question, its claims, and what the operator owes. |
| `workers/<W>/handoff-g<N>.md` | the worker, or `spawn --from-status` | Generation N's handoff to N+1. |
| `workers/<W>/mailbox/` | `hub.mjs post` writes `new/`; hub-guard moves a message to `claimed/`, then `delivered/` | The worker's mail (§12.3). |
| `workers/<W>/sub/` | a sub-hub | The same layout, one level down. |

Two files sit one level up and are shared by every hub: `~/.claude/hub/host.json`, the host
budget (§12.2), and the CPU sample ring `status` reads it with.

The **hub issue** lives in the private docs repository (`roomler-ai-docs`), because the board
carries session telemetry and local paths. The operator edits only its ⚙ Controls (⏸ Pause,
🚰 Drain, the `hub-config` block) and its 📥 Queue, often from a phone, and `sync` reads them back
every tick. The public FR issue gets the worker's progress comment and a `## Step log` comment.

Worktrees are `<worktrees>/hub-<id>-<w>-<slug>`. The `hub-` prefix together with the path recorded
in `state.json` is the proof that the hub made one. Each worker gets a `CARGO_TARGET_DIR` of its own,
`<targets>/<worktree name>`, outside the worktree.

How the operator drives it:

| The operator types | The hub does |
|---|---|
| `/hub <spec, issue list, or "the open FRs">` | Start |
| `/hub tick <id>` (the heartbeat cron sends it too) | Tick |
| `/hub resume <id>` | Resume after a `/clear`, a crash or a reboot, then Tick |
| `/hub` with no arguments | Opens the hub view (§8.2) |
| `hubs`, in a terminal | Nothing: the navigator only reads, until a key attaches, answers, cleans up or opens (§8.1) |
| `W-3: <answer>` | Relays it as `ANSWER q<id>: <answer>` |
| `taking W-3` · `W-3 back` | Holds the worker while the operator is inside it, then releases it |
| `pause` · `status` | Pauses every worker · prints the board |

## 3. The loop

```mermaid
flowchart TB
    subgraph start["Start, once"]
        S1["Orient<br/>clock · master · holds · own session name"] --> S2["Create the hub<br/>hub issue · hub.mjs init"]
        S2 --> S3["Intake<br/>each item: hub.mjs add, with a tier and an effort"]
        S3 --> S4["Heartbeat<br/>exactly one cron, every 20 min"]
    end
    subgraph tick["Tick"]
        T1["1 · Clock and controls<br/>date -u · hub.mjs sync of the issue body"] --> T2["2 · Measure<br/>hub.mjs status"]
        T2 --> T3["3 · Act<br/>every you, act and warn signal"]
        T3 --> T4["4 · Verify<br/>every claim, on the surface"]
        T4 --> T5["5 · Dispatch<br/>worktree · brief · hub.mjs spawn"]
        T5 --> T6["6 · Publish<br/>board.md to the hub issue · board.txt to the operator"]
    end
    S4 --> T1
    T6 -- "the next cron fire, or a worker's message" --> T1
```

| Tick step | What it reads or runs | Done when |
|---|---|---|
| 1 · Clock and controls | `date -u` (the host sleeps, so elapsed time is never assumed), then the hub issue's body through `hub.mjs sync` | every line `sync` printed is acted on, including queue lines it could not parse |
| 2 · Measure | `hub.mjs status`: `claude agents --json --all` for liveness, each transcript for model, effort, usage and limit hits, Cache Keeper's live snapshots for context and the cache countdown, its `limits.json` for the account's windows, each worker's `status.json`, and free disk | every recommendation is tagged `you` (needs the operator), `act` (the hub, now), `warn` (the hub, this tick) or `info` |
| 3 · Act | §5 | every `you`, `act` and `warn` item is handled, or carries a note (`hub.mjs set <dir> W-n note=…`) |
| 4 · Verify | the PR at its stated head, `gh pr checks`, `Refs #n` in its body and commits with no closing keyword, the comment, the evidence behind each ticked AC, a RED run before the GREEN one, no model drift in the turns that did the work | `hub.mjs set <dir> W-n verified=true`, or `VERIFY-FAILED: <what was seen>` to the worker |
| 5 · Dispatch | the free slots (`max_parallel` 3 workers, `max_sessions_total` 5 sessions); `autopilot.mjs next`, then the queue's order, then size | every free slot holds a live worker on the intended model and effort, which has sent `STARTED` |
| 6 · Publish | re-read the issue, `sync`, redraw, `gh issue edit --body-file board.md`, all in one shell call so an edit the operator made during the tick survives | the operator has the board, or one line: `tick HH:MMZ · no change · R/M running · next ~HH:MMZ` |

**A brief is the worker's whole world.** It names the goal and a checkable done-criterion; the
issue, branch and worktree; each AC, marked agent or operator; the skills and memory files to read,
by absolute path; the route to field verification; what is out of scope; and the
**live-systems line**, which says which hosts the worker may touch and how. The dev box is the
operator's daily driver, so a worker there runs no tc/netem, restarts no `roomlerd`, and leaves no
remote-control page open in the shared Chrome.

A worker's life, as the board shows it. `handing_off` comes from the worker's own `status.json`; every
other state is the worker's row in the hub's `state.json`, which `hub.mjs` writes on `add`, `spawn`,
`stop`, `respawn` and `set`:

```mermaid
stateDiagram-v2
    [*] --> queued: hub.mjs add
    queued --> running: spawn g1
    running --> paused: stop (PAUSE, a limit hit, Deactivate)
    paused --> running: respawn, then RESUME (Activate)
    running --> handing_off: HANDOFF, then HANDOFF READY
    handing_off --> running: spawn --rotate starts the next generation
    running --> parked: PARKED, verified on the surface
    running --> done: DONE, verified, nothing to merge
    parked --> done: the hub merges it once ready
    running --> failed: reports failed
    failed --> running: rotate or re-tier
    failed --> cancelled: noted on its issue
    queued --> cancelled
    done --> [*]
    cancelled --> [*]
```

A **generation** is one session of a worker. The worker keeps its id, brief, worktree and issue
across generations; only the session changes, and the old one stays readable.

## 4. Messages

Every message starts with its verb, and its first line stands on its own. Since FR-136 every
message from the hub to a worker goes through the worker's **mailbox** (`hub.mjs post`, §12.3), which
needs no matching modes and never restarts a stopped worker. A worker's messages to the hub, and the
hub's to a generation spawned before the mailbox, are cross-session `SendMessage`s, which flow only
between sessions in the same permission mode (§9).

```mermaid
sequenceDiagram
    participant O as Operator
    participant H as Hub
    participant W as Worker gN
    participant N as Worker gN+1
    participant G as GitHub

    H->>W: claude --bg in its worktree, first message START
    W->>H: STARTED W-1 g1, 9 steps, the first one named
    W->>G: progress comment on the FR issue
    W->>H: QUESTION W-1 q1 for operator, with options and a recommendation
    H->>O: the question, with the exact commands, and a push notification
    O->>H: W-1 then the answer
    H->>W: ANSWER q1 with the answer
    W->>H: MILESTONE W-1, PR open and CI green
    H->>W: HANDOFF at your next phase boundary
    W->>H: HANDOFF READY W-1 g1 with the handoff path
    H->>N: spawn --rotate stops gN, starts gN+1 on brief and handoff
    N->>H: STARTED W-1 g2, the plan continues
    N->>H: PARKED W-1, the claims to verify
    H->>G: verify every claim on the surface
    H->>O: the board shows it parked and verified
```

The verbs are defined once, in `worker.md §Messages`:

| From the hub | The worker |
|---|---|
| `ANSWER q<id>: …` | applies it and sets the question's `answered: true` |
| `GRANT: <k> slots` | may run `k` sub-workers in a sub-hub |
| `PUSH: <step>` · `NUDGE` | continues, with that step if one is named |
| `HANDOFF now` · `HANDOFF at your next phase boundary` | reaches a clean point, writes `handoff-g<N>.md`, replies `HANDOFF READY` |
| `PAUSE` | finishes the current atomic step, writes `state: paused` with the exact resume point, replies `PAUSED` |
| `RESUME` | re-reads its protocol, brief, status and handoff, then the surface, and continues |
| `VERIFY-FAILED: …` | fixes the work or corrects the claim |
| `FYI: …` | folds in the new fact (a merged PR, a moved master, a freeze) |
| `STOP` | checkpoints, reports what is done and what is not, and ends its turn |

| To the hub | When |
|---|---|
| `STARTED W-n gN:` | the plan exists: the step count and the first step |
| `MILESTONE W-n:` | a step that matters is done, with its evidence link |
| `QUESTION W-n q<id> for hub\|operator:` | a decision it can't make; it keeps working on everything the question does not block |
| `BLOCKED W-n:` | it waits on CI, a build or an answer; information, not a request |
| `PAUSED W-n` · `HANDOFF READY W-n gN: <path>` | in answer to `PAUSE` or `HANDOFF` |
| `SLOTS W-n: <k> for <reason>` | its scope splits into parts that can run in parallel |
| `MEMORY W-n:` | a fact a future session needs that the repo does not record; the hub is the memory's single writer |
| `PARKED W-n:` · `DONE W-n:` | the agent part is done, with the claims to verify and what the operator owes |

**Who decides.** The hub answers what it can from the spec, the rails, master and GitHub. A
change of scope or priority, money or accounts, risk to a live host, an operator-only AC, and a
design choice the spec leaves open go to the operator. Merging, deploying, testing, ticking and
closing complete work are the hub's since 2026-10-30 (§10). The hub escalates with a first line that
stands alone and the exact commands to answer (in the hub's terminal, from the view, or by entering
the worker with `claude attach <short>`). An answer from the hub view arrives as mail headed
`[hub mail · from the operator, in the hub view]`, or, sent to an older generation, with
`(the operator, from the hub view)` on its second line, and the worker treats it as the operator's
own words. A question the worker marks `"typed": true` is the exception. It counts only when the
operator types the answer in the worker's own session, because the permission check refuses an OK
that anyone relays. So the hub gives only the ways in (`hubs`, `claude attach <short>`), and no view
sends an answer to it.

## 5. Signals

`hub.mjs status` turns each measurement into a coded recommendation, condensed here from
`SKILL.md §Signals`. The thresholds are the `hub-config` defaults.

| Code | Tag | Fires when | The hub |
|---|---|---|---|
| `WAITING` | you | the session's `status` is `waiting`: a permission prompt or other input only a person can give | escalates, with the attach command |
| `QUESTION` | act · you | `status.json` holds an unanswered question, for the hub or for the operator | answers it, or escalates it |
| `CTX_SOFT` · `CTX_HARD` | warn · act | context at 20% · 30% of the window, 200k · 300k tokens of 1M | `HANDOFF at your next phase boundary` · `HANDOFF now`, then rotates |
| `CACHE_PUSH` | act | idle, the cache cold within 10 min (2 min on a 5-minute cache), and a `next` step with nothing blocking it | `PUSH: <that step>`, which warms the cache and moves the work |
| `CACHE_HANDOFF` | act | the same window, 150k tokens or more in context, and a wait longer than the cache lives | `HANDOFF now` while the cache is warm, then stops it |
| `CACHE_COOL` | info | the same window with a small context or a short wait | lets it cool: a cold re-read of a small context costs less than a handoff |
| `IDLE` | act | idle with nothing blocking it, heartbeat 10 min old | `NUDGE`; twice in a row, it reads `claude logs` to find out why |
| `STALE` | warn | busy, but no heartbeat and no transcript activity for 45 min | reads `claude logs`: a long build is fine, a hung one is not |
| `NO_STATUS` | warn | no `status.json` 15 min after spawn | `FYI: write your status.json now` |
| `STOPPED` · `GONE` | act, or info past `respawn_per_tick` | registered but not running · not in `claude agents` at all | `respawn`, which posts the `RESUME` · rotates, with `--from-status` if it left no handoff. After a reboot only `respawn_per_tick` of them a tick are `act`, and none under a host hold (§12.2). |
| `LEFTOVER` | act | a generation that no longer runs still owns processes, on Windows or in WSL | `hub.mjs reap <dir> W-n [--gen N]`, or `reap --ended` for all (§12.1) |
| `RUNAWAY` | act | a live `yes`, or an MSYS2 shell or perl over 1 GB | a running worker is told to TaskStop the task that started it; a stopped one is reaped |
| `HOT` | warn | a worker's processes average over 4 cores for 10 min, or hold over 8 GB | reads `hub.mjs procs`, and asks the worker what runs |
| `MAIL_WAITING` | act | mail waits for a worker that is not running | `respawn` or a rotation delivers it; never a cross-session send |
| `REBORN` | act | someone `/clear`ed inside the job, so a fresh session runs under the same job id | sends it the `msg` text |
| `FAILED` | act | its `status.json` says failed | rotates, re-tiers, or cancels with a note on its issue |
| `MODEL` · `EFFORT` | act · warn | a turn on another model than the tier's, or a switch mid-run · a turn at another effort | rotates with `--from-status` and has everything after the switch re-verified · notes it, and rotates a §3 step that ran below max |
| `LIMIT` | act | a real limit hit (§9), quoting the reset | stops it until the reset, then probes the model before a respawn |
| `API_ERROR` | warn | its last turn died on an API error | `NUDGE` once the API answers |
| `VERIFY` | act | it reports parked or done, not yet verified | verifies on the surface (§3, step 4) |
| `HELD` · `OPERATOR` | info | the operator is inside it, or typed there in the last 20 min | sends it nothing until "W-n back" |
| `DISPATCH` | act | a slot is free and work is queued | dispatches |
| `HOLD` · `PAUSED` · `DRAIN` | warn · info | an account window or the disk is at its cap (§7), or the host is (`host:` live sessions, free RAM or commit, CPU, §12.2) · the issue's controls | starts nothing |
| `HUB_CTX` | act | the hub's own context at 20%, 200k tokens | finishes the tick, writes `hub-handoff.md`, and asks the operator for `/clear` and `/hub resume <id>` |

## 6. Tiers and effort

Every worker gets a tier (a model) and an effort when it is added. The defaults are
`tier.complex: opus[1m]`, `tier.simple: sonnet`, `effort.default: max` and `effort.casual: xhigh`.

| Work | Tier | Effort |
|---|---|---|
| **CLAUDE.md §3 scope**, at any size: remote desktop and control (capture, encode, input, consent, recording, the RC wire); the overlay, WireGuard, NAT traversal, relays, DERP, tunnels, roomler SSH; WebRTC conferencing, coturn included | complex | **max**. This is the floor, and nothing lowers it. |
| fleet-critical outside §3: the updater, installers and their trust (MSI, signing), the daemon's lifecycle, server security, device identity, releases and deploys | complex | xhigh |
| other code and judgement: server features, UI, flaky tests and CI, packaging bugs, removing code, merging finished work, restructuring docs, an FR spec outside the pillars | complex | high |
| non-product or fully specified: promo, blog, attribution, test-only additions, renames, link and anchor fixes, gathering data with citations | simple | high |
| casual: triage, labels, status sweeps, issue hygiene | simple | high |

Until 2026-11-04 most rows ran at max and the rest at xhigh. The 7-day window then ran fast with
every worker on Opus at max, and the operator had the tiers set by each worker's need
([FR-136](fr/FR-136-hub-process-hygiene.md), field log, 16:00). The hub judges by what a worker's
code touches, not by its title: a "flaky tests" worker whose tests are consent and recording is §3.
When unsure whether work is §3, it is.

A worker below max that runs into a §3 surface asks `QUESTION for hub: re-tier`, and the hub sets
`tier=complex effort=max` and rotates it. **A tier binds at `spawn` only**, for a new worker or at
`--rotate`: `respawn` revives the same session on the model and effort it started with. So a
re-tiered worker takes its new tier at its next rotation, never in place.

**Why the effort goes through `--settings`.** This repo's `.claude/settings.json:4` sets
`CLAUDE_CODE_EFFORT_LEVEL=max` in the project env, and that env beats the `--effort` flag: a worker
started with `--effort low` recorded `max` in its transcript. An env passed through `--settings`
outranks the project file: a worker started with
`--settings '{"env":{"CLAUDE_CODE_EFFORT_LEVEL":"high"}}'` recorded `high`. So `spawn` passes the
effort that way, and `status` reads the effort each turn actually used, which is what the `EFFORT`
signal compares. `spawn` runs, in the worker's worktree:

```bash
claude --bg -n <hub>-<W>-g<N>-<slug> --model <the tier's model> \
  --permission-mode <the hub's own mode> \
  --settings '{"env":{"CLAUDE_CODE_EFFORT_LEVEL":"<effort>","CARGO_TARGET_DIR":"<targets>/<worktree>","GH_CONFIG_DIR":"<forwarded>"}}' \
  "START — you are hub worker W-n of hub <id> … (the paths to its protocol, brief, status file and folder)"
```

`GH_CONFIG_DIR` is forwarded because it lives in the primary checkout's `settings.local.json`,
which a worktree does not have; without it the worker writes to GitHub as whichever `gh` account
is globally active.

## 7. Rotation and budget

A long context costs twice. Every turn re-reads all of it, and once the prompt cache expires on an
idle worker the next re-read is billed cold. It also degrades: early detail is followed less
reliably as the window fills. A **rotation** replaces the session before that, with a handoff the
worker writes while it still holds everything.

| Threshold | Signal | Action |
|---|---|---|
| context ≥ 20% (`handoff.soft_pct`), 200k tokens of a 1M window | `CTX_SOFT` | `HANDOFF at your next phase boundary` |
| context ≥ 30% (`handoff.hard_pct`), 300k tokens | `CTX_HARD` | `HANDOFF now` |
| idle, ≥ 150k tokens (`handoff.idle_min_tokens`), cache about to expire, a long wait ahead | `CACHE_HANDOFF` | `HANDOFF now` while the cache is warm, so the handoff is written from a cache read; stop it; rotate when the blocker clears |

The marks were 40% and 60% until 2026-11-04. Every call re-reads the whole context, and those
re-reads were most of what the hubs spent, so the operator moved them to 200k and 300k tokens, in
each hub's `hub-config` and as the helper's default.

1. The worker reaches a clean point and writes `handoff-g<N>.md`: Goal, Done with evidence,
   In flight (every changed file, what is verified and what is not), numbered Next steps, Traps
   learned, Open questions, Refs.
2. The hub reads it. It must stand on its own, or the hub asks for more before stopping anything.
3. `hub.mjs spawn <dir> W-n --rotate` refuses without a handoff, stops gN, and starts gN+1 on the
   brief plus the handoff. When gN can't write one (it is gone, drifted or out of budget),
   `--from-status` writes one from its `status.json` and marks it UNVERIFIED, so gN+1 re-checks it
   on the surface first.

**The budget hold.** The hub starts no session while an account window is at its cap: the 5-hour
window at 85% (`budget.max_5h_pct`), the 7-day window at 90%, a tier's model at 95%, or the disk
under 40 GB free. Cache Keeper's `~/.claude/cache-keeper/limits.json` holds the windows. A rotation
starts a session too, so **a worker that is close to a handoff rotates before the hold, not under
it**. A worker caught by the hold hands off, is stopped, and waits for the window to reset. A
`LIMIT` signal is a real limit hit: the hub stops the worker until the quoted reset, then sends one
probe line on the tier's model before it respawns.

The machine has a budget of its own, shared by every hub: live sessions, free memory and commit,
CPU, and the build slots (§12.2). A worker that sits idle long enough is handed off by the idle
handoff, unless the hub would not hand it off either (§12.4).

The coordinator rotates too: at `HUB_CTX` it writes its handoff and asks the operator for `/clear`
and `/hub resume <id>`. Once its cache has gone cold, hub-guard does that by itself for a tick, a
worker's message or a task notification that would re-read the whole context: it drops the prompt,
keeping a message or a notification in the hub's cold inbox, clears the session and runs
`/hub resume <id> cold`, which continues from the newest handoff block (§12.5).

## 8. The hub view

The operator sees the hubs in two places. **`hubs`**, the navigator, runs in a terminal and lists
every hub and worker. **The pane** that `/hub` opens in the chat holds what needs the operator now:
the host and the open questions. Until 2026-11-04 the pane listed every hub and worker itself. The
operator's look at it found too many at once, with no way to search them, and Attach opening another
window. So the operator chose a navigator in the style of `claude agents` instead
([FR-136](fr/FR-136-hub-process-hygiene.md) D5). The lists moved there (P9), and the pane shrank
around the questions (P10).

```mermaid
flowchart LR
    OP(["the operator"])
    subgraph T["a terminal: hubs"]
        H1["every hub<br/>two lines each"] -- Enter --> H2["one hub's workers<br/>grouped by what they need"]
        H2 -- "→, or Enter on a stopped worker" --> H3["one worker's details"]
        H3 -- "Enter on a stopped worker, or c" --> CV["its conversation<br/>read-only, newest last"]
        H2 -- "Enter on a running worker" --> AT["claude attach<br/>in the same window"]
        AT -- "Ctrl+Z" --> H2
    end
    subgraph C["the chat: /hub"]
        P1["the pane<br/>host strip · open questions"] -- "Answer, 1–9" --> P2["the worker view<br/>answer · processes · tasks · conversation"]
    end
    OP --> H1
    OP --> P1
    S[("hub.mjs status --peek<br/>per hub, writes nothing")] --> H1
    S --> P1
```

### 8.1 The navigator, `hubs`

`hubs` is `~/.claude/skills/hub/hubs.mjs`, a Node script with no dependencies, started by a launcher
on the `PATH` (`hubs.cmd` on Windows, `~/bin/hubs` in Git Bash). It reads `hub.mjs status <dir>
--json --peek` for every hub folder, `hub.mjs convo` for a worker's last lines and, a page at a time,
its whole conversation, and hub-guard's task records. It changes nothing until a key asks it to.
Drawn from a made-up fixture with `--snapshot`, the top level and one hub look like this:

```text
 Hubs
 host · CPU 20% · free 40 GB · sessions 9/15 · build slots 1/3
────────────────────────────────────────────────────────────────────────────────────────────────
> hvtest   hub-view live check (throwaway)
>          ▰▰▰▰▰▱▱▱▱▱  50%  ● 2 running  ? 1 for you  ⚠ 2 left behind  ·  1 paused · 1 queued · 1 done
  docs     Docs sweep
           ▰▰▰▰▰▰▰▰▰▰ 100%  ● 0 running  ·  1 parked · 3 done
────────────────────────────────────────────────────────────────────────────────────────────────
 ↑↓ j k move  Enter open  / filter  r refresh  q quit
```

```text
 Hubs › hvtest · hub-view live check (throwaway)
 host · CPU 20% · free 40 GB · sessions 9/15 · build slots 1/3
────────────────────────────────────────────────────────────────────────────────────────────────
 Needs you · 1
> W-2 g1     Throwaway B (asks a question)         ‖ paused    ctx 30%
 Running · 2
  W-1 g1     Throwaway A                           ● busy      ctx 30%  10m   ⚙ 0.4c 120M
? W-3 g1     Throwaway C                           ● idle      ctx 30%
 Paused or stopped · 1
  W-4 g1     Throwaway D                           ‖ paused    ctx 30%                       ⚠ 2 left
 Queued · 1
  W-5 g0     Throwaway E                           ◌ queued    ctx 30%
 Done · 1 (d shows them)
────────────────────────────────────────────────────────────────────────────────────────────────
 ↑↓ j k move  Enter attach (running)  → details  c conversation  ← back  / filter  d show done  q quit
```

A hub's workers come in six groups: **Needs you** (a question for the operator), **Running**,
**Paused or stopped**, **Parked**, **Queued**, and **Done**, which stays folded until `d`. A `?`
marks a question for the hub, `⚙ 0.4c 120M` what a worker's processes cost (from 110 columns; a
narrower window drops it, then the cache, then the context), and `⚠ N left` what an ended generation
left running. On the top level, a hub's `● N running` counts its workers with a live session, the way
their rows do, not the workers its own state says it runs.

| Key | Does |
|---|---|
| `↑` `↓` `j` `k` · PgUp PgDn Home End | moves; in a conversation they scroll it |
| **Enter** | goes in. On a running worker it attaches in this window, and Ctrl+Z comes back to the navigator where it was. On a stopped one it shows the details first, and Enter again opens its conversation. |
| `→` or `i` · `←` or Backspace | a worker's details: its question with the options, tasks, processes, background tasks, links and last lines · back, and from a conversation back to where it was opened |
| `c` | a worker's conversation, running or stopped, read-only and newest last, up to 150 entries a page through `hub.mjs convo`. ↑, PgUp or Home at its top reads the page before, `r` reloads it, and Enter in it attaches a running worker. |
| `t` | attaches in a new tab of this window |
| `R` | restarts a stopped worker and attaches; twice when its hub stopped it, and never while the host holds new sessions. Enter never restarts one. |
| `/` | filters every hub and worker by id, title, PR or issue; Esc clears it |
| `d` · `r` · `q` | shows or hides finished workers · refreshes (it also refreshes every 30 s) · quits |
| in a worker: `a` · `u` · `w` · `p` · `o` | answers its question, into its mailbox (a typed question gets nothing: `a` says Enter or `R` instead) · cleans up what earlier generations left (`hub.mjs reap`) · opens the worktree · the PR · the issue |

**Attaching in the same window.** The navigator can't hand its own console to `claude attach`, so
it writes the session to attach to into a file and exits. The launcher then runs `claude attach`,
and starts the navigator again where it was once Ctrl+Z gives the terminal back.

`node hubs.mjs --snapshot [--at hubs|hub:<id>|worker:<id>/<W-n>] [--keys '…'] [--fixture DIR]`
prints one screen as text after those keys, attaching, posting, reaping and opening nothing. The
15 cases in `node --test hubs.test.mjs` are built on it.

### 8.2 The pane

`/hub` with no arguments opens the pane, the `hub-view` plugin. `/hub-view` opens it too. The plugin
is a `command.run` hook on `/hub`: with no arguments it answers the command itself, with what the pane
draws as text, and opens the pane, so no model turn runs and it costs nothing. With arguments it
passes the command on, and `/hub tick <id>` still reaches the skill. `/hub-view status` still answers
the whole board as text, for a phone or a model.

The pane of 0.4.0, laid out with the data of the earlier live checks (the 2026-10-30 scratch hub,
the 2026-11-04 host strip):

```text
[ Refresh ] refreshed 08:40Z
host · CPU 8% · free 54 GB (RAM 54, commit 126) · sessions 7/15 · build slots 0/3

❓ Questions · 1
hvtest/W-2 q1 for operator: Draw progress as a bar or as dots?  [ Answer ]
1 hub · 2 workers, 2 running · browse them with `hubs` in a terminal
```

| Part | Shows | Comes from |
|---|---|---|
| Host strip | CPU over the last minute (n/a until two samples 45 s apart exist), free RAM and commit, live sessions out of `max_sessions`, build slots in use, and what holds the host | `status`'s `host` (§12.2) |
| Questions | every open question of every hub, the operator's first, each with **Answer**, which enters that worker; `No open questions.` when there are none | each worker's `status.json` question |
| A hub it could not read | `⚠ <hub>: <why>`, so a question missing from the list has its reason beside it | `hub.mjs status` answering an error |
| Where the workers are | how many hubs, workers and running workers, and where to browse them | the hubs' views |
| Worker view | the header, the open question with its options and recommendation, the answer field with its route and the mailbox's counts, the tasks (✔ ▶ ○), the processes with what earlier generations left, the background tasks hub-guard recorded (▶ running, ✔ ended, ⏹ stopped, ⚠ stopped with processes still alive), and the whole conversation, oldest first, with each tool call as one dim line | `hub.mjs convo`, paged back from the transcript's end by byte offset, because `$.fs.read` refuses a file over 4 MiB and worker transcripts are bigger; `~/.claude/hub-guard/tasks/<session>.json` |

| Key or button | Does |
|---|---|
| **Answer** (`1`–`9`) | opens that question's worker view |
| **← Back** (`b`) · **Esc** | back to the pane's first screen; Esc there closes the pane. An arrow key can't be a hotkey, which is why Back is `b`. |
| **⇡ Older** (`o`) | loads the page before the one shown |
| `g1 g2 …` | opens an earlier generation, read-only, with no answer field |
| **Refresh** (`r`) | refreshes now; the view also refreshes on open and every 30 s while the pane is open |
| the answer field, then Enter | sends the answer by the first route that applies (below) |
| **Activate** | `hub.mjs respawn`, which posts the RESUME into the mailbox; an older generation gets the RESUME text by the answer route, retried for 30 s while the session comes up |
| **Deactivate** | asks `Stop W-n?` first, then `hub.mjs stop`; the worker reads paused until the operator activates it or says so |
| **Attach** (`t`) | on Windows, from a terminal or desktop surface: `wt.exe -w 0 nt --title "W-n gN" claude attach <short>`, a new tab in the current Windows Terminal window. Attaching restarts a stopped worker, so a stopped one asks first and is refused under a host hold. A tab that fails to open falls back to the copy. |
| **Copy attach** (`c`) | copies `claude attach <short>` |
| **Open worktree** (`w`) · **Open PR** (`p`) · **Open issue** (`i`) | `cmd /d /c code -n <worktree>`, refused for a path holding a cmd metacharacter · `rundll32 url.dll,FileProtocolHandler <url>`, for GitHub issue and PR pages only, since `explorer.exe` exits 1 even when the page opened |
| **Clean up** (`u`) | asks first, then `hub.mjs reap <dir> W-n --gen N` for each generation that left processes; it refuses a generation that still runs |

Every button from ⇡ Older down is the worker view's; since 0.4.0 the pane has no worker rows to
carry them. Activate, Deactivate and Clean up go through `hub.mjs`, so the hub's `state.json` and
event log follow them. Each confirmation answers to `y` and `n`, so only one shows at a time. On a
phone there is no text field, and the worker view says how to answer instead.

| Route | When | What happens |
|---|---|---|
| **m** | the worker's current generation was spawned with a mailbox, running or not | `hub.mjs post --verb ANSWER --q q<id> --from operator --text <text>` (or `FYI`), one argv with no shell; it reads `✉ in its mailbox`, or `✉ waits` while the worker is stopped, then `✔ delivered <time>` once hub-guard moves it to `delivered/` |
| **a** | the worker runs, and this session's permission mode equals the worker's (or either mode is unknown) | `$.session.send` straight to the worker: `ANSWER q<id>: <text>` while a question is open, else `FYI: <text>`, with `(the operator, from the hub view)` as the second line |
| **b** | this session is the hub, and the modes differ | `W-n: <text>` goes into the hub's own prompt, and the hub relays it as `ANSWER` |
| **c** | anything else, or the worker is not running; and, since hub-view 0.4.1, any typed question, mailbox or not | nothing is sent; `claude attach <short>` is copied, and the view says why. A typed question's worker view says so under the question, and the Questions list marks it `(typed)`. |

Routes a and b serve only generations spawned before the mailbox, and c serves those and every
typed question.
**A route-a answer counts as received only once it shows in the worker's transcript.** The send's
`isDelivered` only means *queued*. A session in another permission mode holds a cross-session
message for a person there and lets it expire, while the sender still reads it as delivered. So
the view shows `⋯ queued · route a` first, and `✔ received <time>` only once the worker's
transcript holds the message. When the operator answers that way, the worker's `answered: true` is
the hub's notice, and the hub does not relay it a second time.

| Command | |
|---|---|
| `/hub` · `/hub-view` | opens the pane, and answers what it draws as text |
| `/hub-view status` | the whole board as text: every hub and worker with its counts, context, cache, question and process badge (`⚙ cores · memory · N left`). It works headless too, and on a phone it is how to see the workers. |
| `/hub-view enter <ref> [g<N>]` | opens the view on that worker, or read-only on its generation N; the way into a worker with no question |
| `/hub-view answer <ref> <text>` | answers by the routes above, then waits up to 30 s to see it arrive |
| `/hub-view activate <ref>` · `deactivate <ref>` · `attach <ref>` | the actions; a typed `deactivate` is its own confirmation, and `attach` copies the command |
| `/hub-view open <ref> worktree\|pr\|issue` · `clean <ref>` | the Open buttons, and Clean up; a typed `clean` is its own confirmation |

`<ref>` is `W-2`, or `<hub>/W-2` when two hubs have a W-2. Each verb calls the same function as the
pane's button or field, which is how a background session runs the view's own path and
`claude logs` shows the result. Inside, `hooks/core.ts` is pure (rows, counts, routes, the received
check, paging, the pane and board text, the command grammar) and the tests drive it directly;
`hooks/view.tsx` draws both screens; `hooks/register.ts` is the glue to the engine.

## 9. Mechanics and traps

Measured on Claude Code 2.1.280 and 2.1.314 on 2026-10-30. Each one reads as a harmless detail
until it breaks a run.

| Trap | What happens | What the tooling does |
|---|---|---|
| **Permission modes must match** | A session in a different permission mode holds an incoming cross-session message for its human ("permission mode class doesn't match") and lets it expire. With the modes matched, messages flow both ways. A background session in a new worktree also ignores the project's `permissions.defaultMode` (`.claude/settings.json:7`) and starts in `default`. | `init` reads the hub's mode from its transcript; `spawn` passes `--permission-mode` explicitly and refuses while the mode is unknown. |
| **`claude --bg --resume` forks a copy** | On a registered session, stopped ones included, it starts a copy under a new id that inherits the name, and then two live sessions answer to that name. | Pause is `claude stop`; resume is `claude respawn`, which brings the same job back in place, idle, with nothing replayed. |
| **`state: blocked` is not a need** | In `claude agents --json --all`, `state` is the agent view's own label, and a job idle after a normal turn reads `blocked`. A person is needed only when `status` reads `waiting` with `waitingFor`. `status` is present only while the process runs. | Liveness and `WAITING` follow `status`, never `state`. |
| **A `/clear` inside a job** | It starts a new session id under the same job id. | Liveness follows the job id; the fresh session is `REBORN` and gets the `msg` text. |
| **Not every `<synthetic>` reply is a limit hit** | A limit hit carries `error: "rate_limit"` and "You've hit your session limit · resets …". An API failure carries `server_error` or "Can't reach the API server". After a stop or respawn the session writes "No response requested.", which is no error at all. | `LIMIT` fires on real limit hits only and quotes the reset; `API_ERROR` is a separate signal; the respawn reply raises nothing. |
| **Git Bash rewrites a leading `/`** | An argument that starts with `/` becomes a Windows path before a native exe sees it: `/plugin-types` arrived as a path under the Git install folder. | Prefix such a command with `MSYS_NO_PATHCONV=1`. `hub.mjs` starts `claude` through Node, so its own arguments are safe. |
| **Trust** | 2.1.314 refuses `claude --bg` in an untrusted folder ("Workspace not trusted"). A worktree of a trusted repo, and any subfolder of a trusted folder, inherit the trust. | Every worker, research ones included, gets a worktree of this repo. |
| **What a worktree session misses** | It shares auto-memory, `CLAUDE.md`, the rules, the project env and the hooks, but not `settings.local.json`, `permissions.defaultMode` or the untracked skills. | `spawn` forwards `GH_CONFIG_DIR` and sets the mode; briefs pass untracked skills by absolute path. |
| **A cron prompt arrives as plain text** | `/hub tick <id>` from a cron reaches the model as bare text, not as a skill invocation, so it works only while the skill is already in context. A session cron survives `/clear`. Fires that queued up while the session was busy arrive as one message, or back to back, which reads like a doubled cron (§11). | The heartbeat prompt says how to load the skill if it is missing. The hub runs `CronList` before any `CronCreate`, so a second cron never doubles the tick. |
| **`claude rm` keeps the transcript** | It removes a session from the registry but keeps its transcript, so an earlier generation stays readable. It also deletes a worktree that Claude itself made for the session; a hub-made worktree stays. | The view opens earlier generations from their transcripts. |
| **Reading `claude logs`** | It is a stream of full-screen frames. Each starts with ESC[H, and its rows wrap at the terminal width with no line breaks, so stripping the ANSI garbles the layout. | `node ~/.claude/skills/hub/vt.mjs <capture> 200 60` replays it and prints the last screen; a docked pane reads as the right-hand columns. |

## 10. Rails

| Rail | Why |
|---|---|
| **The hub merges and deploys a READY PR, and closes an FR once it is complete; workers never merge or close.** The operator keeps scope, priority, money and accounts, risk to a host they use, operator-only ACs, and the design choices a spec leaves open. | A ready PR that waits goes stale as master moves (§11, lesson 2). Ready means verified on the surface, because a worker's report is a claim until someone has looked. Complete means every criterion `[x]` with its evidence and the docs merged; a `[~]`, an open AC or an operator-only AC keeps the issue open. The rest are decisions about the product. |
| **`Refs #n` only**, never `close`, `fix` or `resolve #n`, in a PR body or a commit | GitHub closes the issue the moment the PR merges. On 2026-09-25 "close #819" in a worker's PR body closed FR-22 with two criteria still open ([`.claude/agents/fr-worker.md:57-61`](../.claude/agents/fr-worker.md)). |
| **The only commit the hub pushes to master is an FR claim**: the spec and its ledger row in one commit, made back to back with the issue, and only while no release-bump PR is open | Only master arbitrates a number ([`fr/README.md`](fr/README.md)). Only the hub claims, one claim at a time, so its workers never race each other for N. |
| **Public text names no hostnames, local paths, session ids or account names** | The repo is public. A name edited out later stays in the edit history. The hub issue lives in the private docs repo for this reason. |
| **Every brief has a live-systems line** | "Prove it in the field" left open once became live network manipulation on the dev box. |
| **An AC is ticked only with evidence on the surface**, and CI green is not a field read | A ticked box is the record that the verification happened, and a field test proves something only when it was shown failing on the current deploy first (`CLAUDE.md`, the FR workflow). |
| **Gates exit**: `[ "$N" = 0 ] \|\| exit 1` in front of any `gh pr merge` or `gh workflow run` a brief allows | A check whose result is only printed stops nothing. |
| **GitHub is polled no faster than every 60 s, with one watcher per PR** | About 34 sessions share the account. |
| **A worktree is removed only** if it is a `hub-` worktree recorded in state, its issue is closed and its PR merged, with `git worktree remove` and no `--force`, together with its target folder; branches stay | A name alone is no proof of who made a worktree, and each target folder runs to several GB. |

## 11. Operating lessons from the first real run

Hub `bl1` worked the backlog on 2026-10-30 (FR-131 P3,
[field log](fr/FR-131-hub-coordinator.md#field-log)). It ran ten workers, at most three at once, and
the hub merged four PRs. Six lessons came out of it. The last column says where each rule lives now:
four are in the generic skill, and two are specific to this repo and are kept here.

| # | Lesson | What bl1 measured | The rule | Where it lives |
|---|---|---|---|---|
| 1 | **A message respawns a stopped background worker.** So does the operator typing into it, and likely a viewer opening its session. | A peer session's release broadcasts went to the workers' session names. They revived two parked workers and FR-55 P4's rotated g3, which then wrote into the live g4's handoff and status files: two generations on one worktree. The operator's `go`, typed into the retired g3, revived it again. A parked worker also came back with no turn in its transcript, likely when a viewer opened it. | Peers send a hub's notices to the hub, never to a worker. On every tick, after `hub.mjs status`, the hub runs `claude agents --json --all`. A generation that should be stopped but shows a `status` first has its transcript tail read (what woke it, and whether it touched the worktree), then gets `claude stop <short>`. `hub.mjs stop` reaches only the latest generation, so an older one is stopped by its short id. | `SKILL.md §Tick` (Measure), `§Messages` |
| 2 | **Merge and deploy as soon as a PR is ready.** This is the operator's standing rule, from 2026-10-30 16:28Z. | Verified PRs that waited for the operator's merge kept conflicting as master moved. FR-55 P4's PR ([#3148](https://github.com/gjovanov/roomler-ai/pull/3148)) needed five merge rounds in one afternoon, and each round cost its worker a rebuild. | §11.1. Ready means verified by the hub on the surface. From 19:50Z the same holds for a close: once an FR is complete, the hub ticks the issue body, posts the Result and closes it. | `SKILL.md §Rails` (Merge, Close when complete) |
| 3 | **Anchor churn.** PRs that move a heavily anchored file conflict with each other, and with master, in many docs at once. | 24 docs anchor into `agents/roomlerd/src/app.rs`. After one merge to master, FR-16 L1's PR ([#3155](https://github.com/gjovanov/roomler-ai/pull/3155)) conflicted in 16 docs. FR-55 P4's conflicted in 4 to 11 docs a round. Every hunk differed only in anchor numbers. | One of the two methods in §11.2, each with its cross-check. Merging soon after green (lesson 2) keeps the rounds few. | here (repo-specific) |
| 4 | **Disk.** Container target volumes grow fast. | One worker held about 72 GB: a 39 GB target volume, a 30 GB native target and a 3 GB image. The hub read C: falling 21 GB in 11 minutes. | Every brief tells the worker to run `df` before each build, build one feature set at a time, send `BLOCKED: disk` under 45 GB free, and tear down its containers, volumes and images at park. Under pressure, the hub may delete a parked or done worker's regenerable target cache, never a running one's. One such cache gave back 16 GB. The budget hold starts nothing under 40 GB free (§7). | `SKILL.md §Rails` |
| 5 | **Missed cron fires can arrive back to back.** | While the hub was busy, the heartbeat's missed fires came in one after another, which reads like a doubled cron. | It is not a second cron: `CronList` shows one. Never add another. | `SKILL.md §Start` (Heartbeat) |
| 6 | **Known flakes are not the worker's failure.** | The macOS lane's `thread_dump` test failed on three of the run's PRs ([#3148](https://github.com/gjovanov/roomler-ai/pull/3148), [#3151](https://github.com/gjovanov/roomler-ai/pull/3151), #3155). On the loaded dev box, `exec::tests::concurrency_cap_refuses_rather_than_queues` ([`agents/roomlerd/src/exec.rs:3460`](../agents/roomlerd/src/exec.rs#L3460)) failed a native Windows `cargo test -p roomlerd --lib` for two workers. | Re-run the macOS job (`gh run rerun <run> --failed`) until it is green, and never merge red. The exec test passes alone. It also still fails with the PR's own tests skipped, which rules the PR out, and CI's Windows lane is the gate of record. | here (repo-specific) |

### 11.1 Merge and deploy, once a PR is ready

```mermaid
flowchart TB
    P["a worker reports MILESTONE or PARKED"] --> V{"verified on the surface?<br/>the stated head · every check green · MERGEABLE<br/>Refs only · docs in the PR · no leaks"}
    V -- "only a known flake is red" --> RR["gh run rerun --failed"]
    RR --> V
    V -- "no" --> VF["VERIFY-FAILED to the worker"]
    V -- "yes" --> B{"an open bump PR?"}
    B -- "yes: a release freeze" --> WT["wait for the release to publish"]
    B -- "no" --> M["merge: squash, pinned to the verified head"]
    M --> RC["fetch master · re-check every other ready PR"]
    RC --> D{"what changed?"}
    D -- "docs only" --> NO["nothing to deploy"]
    D -- "server or UI" --> PR["promote the image built from the merge"]
    D -- "agent code" --> AR["the next agent release, agreed with its owner"]
    PR --> FV["field-verify from the fleet"]
    AR --> FV
    NO --> C{"is the FR complete?<br/>every AC [x] with its evidence · docs merged"}
    FV --> C
    C -- "yes" --> CL["tick the issue body · post the Result · close"]
    C -- "no: a [~], an open AC or an operator-only AC" --> OPEN["the issue stays open"]
```

The gate and the merge run in **one** shell call, so a freeze stops the merge itself and does not
just get printed beside it:

```bash
N=$(gh pr list -R gjovanov/roomler-ai --state open --search 'bump in:title' --json number -q length)
[ "$N" = 0 ] || exit 1
gh pr merge <n> -R gjovanov/roomler-ai --squash --match-head-commit <verified sha>
```

One merge at a time. The branch is kept (no `--delete-branch`). After each merge the hub posts the FR's
`## Step log` row, brings the issue body's ticks in line with the merged spec, and fetches master, because
every other ready PR may conflict now. If that leaves the FR complete, the hub posts its
`## Result — field-verified on <version>` and closes the issue in the same pass; it never ticks a box
in order to close. Merging and closing are the hub's alone, and a worker does neither.

### 11.2 Anchor churn: two ways through a conflict

Both methods start from a merge of master **pinned to a SHA**, not to `origin/master`, because a
parallel fetch once moved that ref in the middle of a merge. Both end the same way:

- the anchor cross-check, both ways: every shifted number lands on the same code text it named before;
- the pin scan, down to 0: a line under an anchor pin keeps its day's number;
- `bash scripts/anchor-range-audit.sh`, and the other CI docs audits.

| Method | Steps | Use it when |
|---|---|---|
| **(a) master's side, then both deltas** | 1. Show with a diff3 view that every conflicting hunk differs only in digits. 2. `git merge -X theirs <sha>`; in a merge of master into the branch, *theirs* is master. 3. Re-apply both anchor deltas: the PR's code moves onto the hunks that took master's side, and master's code moves onto the PR's own docs. | the conflicts sit in docs the PR touched only to shift anchors |
| **(b) master's text, plus the PR's delta once** | For each conflicting doc, take master's text and shift it once for the code files the PR moves. For the PR's own docs, keep its text and shift it once for master's moved files. | the PR had already shifted hunks that master also changed, where (a) would shift them twice |

FR-55 P4's worker used (a) on rounds of 4 to 11 docs. FR-16 L1's used (b) on a 16-doc round, where all 60
of its conflicting changes were digits only. Both cross-checks came back clean.

## 12. Process hygiene, the host budget, the mailbox and the idle handoff

On 2026-11-03 a worker ran a docs helper that built a shell command out of a file's text. The shell
ran a doc comment's `` `yes` ``, which held a core and 2.35 GB for 1 h 45 min. The worker's TaskStop
answered "Successfully stopped", but perl, sh and yes kept running, and nothing in the hub could see
them. The hubs together also allowed 23 sessions on a box that carries about 15, each hub kept its
own build-slot pool, and after the reboot that followed, 13 workers were marked running and would
all have restarted at once. [FR-136](fr/FR-136-hub-process-hygiene.md) (#3457) is the answer.

```mermaid
flowchart LR
    subgraph WS["a worker session"]
        B["a Bash call<br/>HUB_CALL = its tag"] --> P["its processes<br/>Windows and WSL"]
        G["hub-guard"]
    end
    G -- "tags each call · records its background task" --> B
    G -- "TaskStop · Esc · a Monitor deadline:<br/>ends what that call started" --> P
    G -- "refuses a bare cargo build in a worker" --> B
    CS["cargo-slot.sh<br/>one FIFO pool for every hub"] --> P
    HM["hub.mjs"] -- "stop · rotation · reap --ended:<br/>ends what a generation left" --> P
    HM -- "post" --> MB[("the worker's mailbox")]
    G -- "claims it · delivers it" --> MB
    HM -- "procs · host.json" --> BOARD["the board, hubs and the pane:<br/>host line · holds · LEFTOVER · RUNAWAY · HOT"]
```

### 12.1 A stopped task leaves nothing running

What was measured on the dev box, on 2026-11-03 and 2026-11-04:

| Fact | What follows |
|---|---|
| TaskStop ends only the tool's own bash. MSYS2 recreates a process at every exec, so Windows parent links point at stubs that have exited. Running elevated makes no difference. | Nothing in the engine reaches the rest of the chain. |
| A Bash call runs as claude → the native launcher bash → MSYS2's bash, whose MSYS2 parent is 1 → the command, in a process group of its own. | One `kill -TERM -- -<PGID>` ends a chain. |
| Every Bash child inherits `CLAUDE_PID` and `CLAUDE_CODE_SESSION_ID`, readable through `/proc/<pid>/environ` with no admin rights. | A process can be traced to its session, and to its call once the call carries a tag. |

**hub-guard** tags each Bash call without rewriting it: before the call runs it sets
`HUB_CALL=<8 hex>` with `$.env.set`, so the call's children inherit the tag, and WSL's do too through
`WSLENV`. It records each background task with the tag its process tree actually carries, since two
parallel calls can race on the variable. Then it ends a task's processes when the task ends badly:

| When | It ends |
|---|---|
| TaskStop on a background task (`run_in_background`, or a call that timed out into the background) | the task's tree, listed before the stop and checked again after it, plus orphans that carry its tag; nothing when the stop was denied or failed |
| a call interrupted with Esc | what carries that call's tag, swept from a timer 1.5 s later |
| a Monitor task, at TaskStop or at its deadline | the same |
| a subagent's background command, when it is stopped | what that command started |

Each process is read again by pid and start time just before it is killed, so a stored pid is never
trusted. MSYS2 processes get TERM, 5 s, then KILL; a native subtree gets `taskkill /T /F`; WSL
processes get the same through a helper that reads `/proc`. The transcript gets one line, such as
`hub-guard cleanup: ended 4 processes task … (sh, perl, sleep, bash)`, or what was left. A sweep that
no tool call is waiting on, at a Monitor deadline or after an interrupt, rides on the next tool
result instead: `hub-guard cleanup, after the interrupt: ended 5 processes …`. **Never killed:** a
`roomlerd*` (force-killing a test daemon can install the live release), a process started with
`HUB_KEEP=1`, a browser, an editor, a terminal, `claude`, and anything without a marker.

Three things the field showed, each now handled:

| What happens | So |
|---|---|
| Claude Code 2.1.314 answers Esc on a running call exactly as it answers a refused prompt: an error result, `Exit code 137` with `[Request interrupted by user for tool use]`, and never `interrupted: true`. A sweep run inside that call dies with it. | hub-guard treats a refused call as interrupted, and sweeps from a timer outside the call (0.4.2, 0.4.3). |
| A subagent's background command outlives the subagent's final answer: Claude Code waits on it. | There is no end to sweep at the answer; stopping the command ends what it started. |
| One native process's environment, seen on a PowerShell and on Blender, kills any MSYS2 reader of `/proc/<pid>/environ` with "cmalloc would have returned NULL", and a scan with bash builtins alone dies the same way. | `hg.pl` scans in child processes of 40 pids each, and names a pid it could not read `unreadable`. A reap that could not read one never says "nothing left running" (0.4.1). |

> **A running session loads a newly installed plugin on `/reload-plugins` or in a fresh process,
> never on `/clear`.** Four `/clear`s on 2026-11-04 left the calls after them untagged, while the
> first background calls after a `/reload-plugins` carried their tags. So hub-guard guards every
> session started after its install, and a hub that was already running needs `/reload-plugins`, or
> `/exit`, `claude` and `/hub resume <id>`. Check a session with `echo $HUB_CALL`, or by hub-guard's
> record of its background tasks, never by its start time.

**A generation's leftovers.** For hub workers only, `spawn` marks every session with
`HUB_WORKER=<hub>/<W-n>/g<N>`. `hub.mjs stop` and a rotation wait up to 30 s for that generation's
claude process to exit, then end every process it still owns, on Windows and in WSL, forked
databases included, and write an event line. The tick's `reap --ended` catches what a hard kill or a
reboot left. The operator's own sessions get only the per-task cleanup: a sweep at session end would
also kill the browsers, tunnels and servers they started on purpose, and the engine gives a
session's end 1.5 s, too little for a reaper.

The kill switch is `~/.claude/hub-guard/off`, or `HUB_GUARD=off`, for the whole guard or one part
(`cleanup`, `cargo`, `mail`, `gate`, and the later parts that §12.4 to §12.6 name). A failing hook is
skipped, so the guard fails open.

### 12.2 The host sets the pace

`~/.claude/hub/host.json` is read by every hub:

| Key | Default | Effect |
|---|---|---|
| `max_sessions` | 15 | live sessions (from `claude agents`) at or over it hold dispatch |
| `min_free_gb` | 15 | free RAM or Windows commit under it holds dispatch; commit, not RAM, ran out first on this box |
| `max_cpu_pct` | 85 | CPU over it for the last minute holds dispatch |
| `respawn_per_tick` | 2 | after a reboot, at most this many `STOPPED` or `GONE` workers a tick are `act`; the rest are `info` |
| `slots` | 3 | the build slots of the one host-wide pool |

CPU comes from a ring of samples, each compared with one at least 45 s older, so four hubs peeking
every 30 s don't skew it; with no such pair it reads n/a. `hub.mjs procs` reads every marked process
with one `/proc` scan and one CIM read, shared through a 20 s cache. The board's host line and the
view's strip read `host · CPU 8% · free 54 GB (RAM 54, commit 126) · sessions 7/15 · build slots 0/3`,
and a hold names its reason.

**Builds.** `cargo-slot.sh` is one FIFO pool for the whole host; it used to be two slots per hub,
six in all. A slot is reclaimed only when its owner, a pid with its start time, has gone, never by
age. A waiter in the background never gives up, one cached memory read serves every waiter, and the
build runs with `CARGO_BUILD_JOBS=2`. In a worker, hub-guard refuses a bare `cargo` build, test,
check, clippy, run, bench, nextest or doc in command position, at the top level or one level into
`wsl … bash -c '…'`, and answers with the exact `cargo-slot.sh` command. A quoted argument, as in
`git commit -m "… cargo test"`, passes.

### 12.3 The mailbox

Every message from the hub to a worker, and every answer from the view, is a file:

```mermaid
sequenceDiagram
    participant H as Hub or view
    participant M as Mailbox on disk
    participant G as hub-guard in the worker
    participant W as The worker
    H->>M: hub.mjs post W-n --verb NUDGE writes new/ID.json
    G->>M: a check every 15 s while idle, or at each tool call while busy
    alt the worker is busy
        G->>M: claim, an atomic rename into claimed/
        G->>W: the mail as context on the next tool result
    else the worker is idle, its cache warm or its context under 150k
        G->>M: claim, an atomic rename into claimed/
        G->>W: a turn that reads [hub mail · from the hub] NUDGE
    else the worker is idle, its cache cold, a re-read of 150k or more
        G->>M: the mail stays in new/, and cold.json marks the hold
        H->>W: the tick sees MAIL_COLD and rotates the worker
        Note over M,W: the next generation claims the mail, warm
    end
    G->>M: at the turn that carries it, moved to delivered/
```

| Property | Why it holds |
|---|---|
| A stopped worker keeps its mail, and nothing it receives restarts it | A stopped session runs no plugin. The board shows `MAIL_WAITING`, and a respawn or a rotation delivers it. |
| It works in any permission mode, on either side | hub-guard submits it inside the worker's own session. A cross-session send between two modes waits for a person there and expires. |
| Nothing is delivered twice | The claim is an atomic rename, so a `--bg --resume` copy can't deliver it again. A `/clear` before delivery returns it to `new/`. |
| Mail never reads as the operator typing | The turn's origin is the plugin, and `hub.mjs`'s activity scan skips plugin-origin and system prompts. |
| Nothing is submitted while a turn runs | A submit from a timer can push a running Bash call into the background, so mail that arrives during a turn rides on a tool result. |
| A cold worker is not woken into a full re-read (hub-guard 0.7.0, FR-161) | Idle mail starts a turn, and on a cold cache that turn re-reads the whole context: 15 of the 17 cold re-reads of workers in FR-161's baseline week. So while the worker's cache is cold, by the clock or by another login, with a re-read of 150k or more, the mail stays in `new/`. `mailbox/cold.json` marks the hold once per cold period, the hub's `events.log` names it, `post` says so, and the next status says `MAIL_COLD`: the tick rotates the worker, and its next generation reads the mail warm. A hold that no rotation ends in 60 minutes is let go. See §12.6. |

`hub.mjs respawn` posts the RESUME itself. A generation spawned before the mailbox (its
generation in `state.json` has no `mail: true`) still gets cross-session messages. `post` takes its
text from `--file`, or one plain line from `--text` in single quotes: a double-quoted `--text` runs
every backtick and `$(…)` inside it, the failure that started FR-136.

### 12.4 The idle handoff

hub-guard runs the `hub-handoff` skill with `idle-triggered` 45 minutes after the session's last
**model request**, while the prompt cache, which lives an hour, still has 15 minutes left. The skill
asks `hub.mjs role` what the session is:

| Role | It writes |
|---|---|
| hub worker | `handoff-g<N>.md` by `worker.md §Handoff`, `state: handing_off`, then `HANDOFF READY` |
| hub | `hub-handoff.md`, with no `/clear` |
| any other session | a handoff under the skill's eight headings (Goal, Status, Decisions, Dead ends, Files, Verification, Next steps, Open questions), in `~/.claude/handoffs/<project>/`, never inside a repository |

hub-guard's gate on `command.run` answers in the skill's place, with no model turn, when the
handoff would be wasted:

1. the cache is cold, or within 2 minutes of it, by Cache Keeper's live snapshot, or, since
   hub-guard 0.7.0, its last request ran under another login (§12.6);
2. the worker is parked, done, paused or already handing off;
3. its hub ticked within 15 minutes, and will act itself;
4. the worker has a next step with nothing blocking it, a context under 150k tokens, or a wait shorter
   than the cache's life: the cases where `CACHE_HANDOFF` would not hand off either.

**The timer (hub-guard 0.5.0, 2026-11-22).** Every 30 seconds hub-guard reads the last request's
time from Cache Keeper's live snapshot (`cache.lastAt`), the same file the gate reads:

| It runs | It does not run |
|---|---|
| 45 minutes after the last request, with more than 5 minutes of the 1h cache left | during a turn · on the 5m tier · on a cold cache or within 5 minutes of it · when no request has been seen · when the snapshot was not rewritten after the last turn's end (nothing is keeping it) · since 0.7.0, when the last request ran under another login |

```mermaid
flowchart LR
  R["last model request<br/>(cache.lastAt)"] -->|45 min| D{"more than 5 min<br/>of cache left,<br/>and the same login?"}
  D -->|yes| C["runs hub-handoff<br/>idle-triggered"]
  D -->|no| N["nothing: a handoff now<br/>pays the full re-read"]
  C --> G{"gate (above)"}
  G -->|passes| RC{"its turn's first step:<br/>still warm, same login?<br/>(0.7.0)"}
  G -->|skips| S["answered in place,<br/>no model turn"]
  RC -->|yes| H["handoff written<br/>on a warm cache"]
  RC -->|no| S2["answered in place,<br/>no model request"]
```

It runs once per idle period. The handoff's own turn keeps the period quiet. Any other turn starts a
new one: a prompt, a cron tick, mail or a background task. A skipped run spends that period's one
try, which is why the gate skips instead of waiting. The settings are `HUB_GUARD_IDLE_MIN` (`0` turns
it off), `HUB_GUARD_IDLE_CMD` and `HUB_GUARD_CACHE_LIVE`; the kill-switch part is `idle`, and since 0.7.0
`recheck` turns off the re-check below.

Until 0.5.0 the third-party auto-handoff plugin ran it, and timed the 45 minutes from a turn's
**end**. A turn that made no request restarted that clock while the cache kept ageing. In hub `bl1`
on 2026-11-22 the last request was at 09:11:59Z, a turn at 09:31:43Z made none, and the plugin came
due at 10:16:43Z, five minutes after the cache had gone cold. The gate skipped it with no model turn,
as designed, but no handoff was written while it was still cheap. The plugin is now disabled.

**The re-check (hub-guard 0.7.0, FR-161).** A run can start long after its timer decided. On
2026-11-28 bl1's run waited behind a usage limit from 09:37:18Z to 09:49:52Z and started under a new
login, and on 2026-11-24 a timer ran 3 s after the host woke, 559 minutes after the last request. So
at the first step of the run's turn, just before its first model request, hub-guard reads the
snapshot again. With 2 minutes or less of the cache left, or a last request under another login, the
step is answered in the model's place, `hub-guard: the idle handoff did not run: <why>.`, with no
request, and a toast says the same. It checks hub-guard's own run however late its turn starts,
another plugin's idle-triggered run that passed the gate, and any turn whose prompt names the command
with `idle-triggered`, never a turn that a person's prompt started. The timer, the gate and the
re-check take the later of the host's clock and a probe file's mtime, so a clock that has not counted
a sleep cannot make a cold cache look warm. The journal gets `idle-check` with `part` `recheck`, and
a run of hub-guard's own gets `idle-end` `answered`.

### 12.5 The cold rotation

A hub coordinator's prompt cache lives an hour from its last model request. A prompt that comes
later re-reads the whole context at the cache-write price, 40 times what a read from the cache
costs, and most of a coordinator's prompts are typed by nobody: the cron tick, a worker's message, a
task notification. bl1's coordinator transcript of 2026-11-04 → 11-19 holds 90 cold re-reads of
150k tokens or more, 43.5M tokens written to the cache in all (about $348), and nobody typed the
prompt that started any of them: 79 were ticks and 11 were workers' messages. From 11-08 that hub
mostly ticked every three hours, slower than the cache's hour, so each tick found the cache cold and
re-read a median 454k tokens, about eight times a day.
[FR-152](fr/FR-152-cold-hub-continues-from-handoff.md) (#4290) is the answer.

hub-guard 0.6.0's sixth part, `cold`, does what the operator does by hand after a hub's handoff,
`/clear` and then `/hub resume <id>`, and keeps the worker's message or task notification that
arrived. It acts at one moment: a prompt nobody typed is about to start a turn in a hub coordinator
whose cache is cold and whose re-read would be large. FR-152's D1, the operator's ruling, allows
hub-guard this one `/clear`, under every condition below, with a toast, an `events.log` line and the
kill switches.

```mermaid
flowchart TB
    P["a prompt is about to start a turn<br/>in hub X's coordinator"] --> K{"nobody typed it,<br/>and no turn is running?<br/>condition 1"}
    K -- "no" --> T["it goes in as today<br/>a person's cold prompt is Cache Keeper's to hold"]
    K -- "yes: a cron tick, a worker's message<br/>or a task notification" --> C{"conditions 2 to 8 all hold?<br/>X's coordinator · a current snapshot<br/>a cache cold by the clock or the login<br/>a re-read of 150k or more · the handoff current<br/>the box empty · no rotation for 30 min"}
    C -- "no" --> L["it goes in as today<br/>events.log names the condition that failed,<br/>unless the table below calls it quiet"]
    C -- "yes" --> KEEP["a message or a notification is kept<br/>in X's cold-inbox/ · a tick is not"]
    KEEP --> D["the prompt is dropped<br/>with no model request in the old context"]
    D --> CL["/clear, awaited<br/>until the new session has started"]
    CL --> R["/hub resume X cold"]
    R --> RR["the fresh context reads the newest handoff block,<br/>the events.log lines since it and the cold inbox,<br/>then ticks"]
```

**When it acts.** All eight conditions must hold. One that fails, or that cannot be read, lets the
prompt in as it would go without hub-guard: a wrong "no" costs what a re-read costs today, and a
wrong "yes" clears someone's session. A let-through that is logged reads
`cold: let through (condition N: …)`, with the reason the last column quotes. A condition that could
not be read is logged the same way, for instance `condition 6: no hub-handoff.md to continue from`.

| # | Condition | What it guards against | When it fails, `events.log` reads |
|---|---|---|---|
| 1 | Nobody typed the prompt: its origin is `scheduled-trigger` (a cron tick), `peer` (a worker's message) or `task-notification`. No turn is running or about to start, and no person's prompt came in the last 60 s. | touching a person's prompt; cutting into a running turn, a resume included; deciding for a person who has just typed | nothing (quiet). Since 0.7.0 a prompt within 60 s of a person's, on a cold cache with a re-read of 150k or more, reads `cold: let through (a person's prompt 20 s ago, under 60 s: the person decides)` |
| 2 | The session is the hub's coordinator and not a worker: this context ran the hub's tick or resume, or (since 0.7.2) the prompt is one, `state.json` names it (`hub.sessionId`, or `hub.name`), and `HUB_WORKER` is unset | clearing a session that is not this hub's coordinator | nothing (quiet): a session that is not the coordinator never writes into the hub's log, or a stale one with a cron would add a line a minute. Since 0.7.2 a `state.json` that is there but cannot be read, or this session's name that cannot be read, is no answer: on a cache not known to be warm it lets the prompt in with `cold: let through (condition 2: …)` |
| 3 | Cache Keeper's live snapshot is current: written after the context's last turn ended, or less than a minute before | judging the cache by a reading that nothing keeps | `condition 3: the cache snapshot predates the last turn`, or `condition 3: no cache snapshot for this session` |
| 4 | The cache is cold: now is at or past `cache.lastAt` plus its TTL, or, since 0.7.0, its last request ran under another login than the one in use (`cache.login`, §12.6). An unknown login counts as the same one. | rotating a context whose next request reads from the cache | nothing (quiet): a prompt on a warm cache is not a cold prompt |
| 5 | The re-read would write at least 150k tokens (`cache.recacheTokens`, else the context's size) | rotating a small context, where a fresh resume costs about as much (FR-152's D2) | `condition 5: the re-read is 92k, under 150k` |
| 6 | `hub-handoff.md` was written after the last turn a person started had ended | losing what a person said, which may be on no other disk (FR-152's D3) | `condition 6: the handoff is older than the last person turn` |
| 7 | The prompt box is empty | a person deciding: a draft, or a prompt Cache Keeper held and put back. FR-152's P0 found that a `/clear` leaves the box as it was. | `condition 7: a draft is in the prompt box` |
| 8 | No rotation of this hub in the last 30 minutes, by any session, and the part on for this hub | a loop | `condition 8: this hub rotated 10 min ago`; nothing (quiet) when the hub's flag or `HUB_GUARD_COLD_MIN_K=0` turned the part off |

**A person's prompt is never touched.** Claude Code stamps each prompt with its origin: `composer`
and `bridge` are a person typing, and an origin hub-guard does not know, another plugin's included,
counts as a person's. Such a prompt is never dropped, held or changed, and costs hub-guard not even a
file read. A person who meets a cold cache already has Cache Keeper's hold, which offers a handoff, a
pack and clear, or sending the prompt anyway; a rotation would decide for them what Cache Keeper asks
them. For the same reason a draft in the box (condition 7), or a person who comes in before the
`/clear`, stops a rotation.

**What is kept.** A tick is not kept, because the resume ends with a tick. A worker's message or a
task notification is written, before the drop, to `~/.claude/hub/<id>/cold-inbox/` as
`<UTC time>-peer.md` or `<UTC time>-notification.md`: the header lines `origin:`, `received:`,
`session:` (the old session's id) and `hub:`, a `---`, then the prompt's text verbatim. The time has
no colons (`2026-11-23T15-28-01-980Z`), so the names sort by time and are legal on Windows. These
files are the only copy, since the transcript keeps no text of a dropped prompt (P0). Each is written
under a temporary name in the same folder and then linked into place, so a reader never sees half a
file. `tasks.md` names the background tasks the old context still had running, each with its id,
command and start time, because their notifications will reach a context that did not start them. The
resume, and any later tick, reads every file oldest first and moves it to `cold-inbox/read/`, which
hub-guard never reads.

**The steps and the window.** The steps run from a timer, because `$.command.run` rejects inside a
hook that a turn waits on, and each awaits the one before: `tasks.md`, the rotation's record,
`/clear` (which resolves once the new session has started), the new session id (polled, since
`session.start` does not always fire after a `/clear`), then `/hub resume <id> cold`. The `/clear`
keeps the session's name, its process and its cron (P0), so workers still reach the hub and the
heartbeat keeps firing into the fresh context. From the drop until the resume is submitted, every
further prompt nobody typed is dropped the same way, a message or a notification kept first, so a
queued worker's message cannot reach the fresh context before the resume does; hub-guard's own mail
and the idle handoff wait too.
A person who comes in, a draft or a turn that starts before the `/clear` stops the rotation: the
kept files are taken back, and the kept prompts go in as they came. A window still open after 3
minutes, a `/clear` that never resolved, closes, and prompts pass again.

**What the operator sees.** A toast at the drop, `hub-guard: hub <id> is cold (…): /clear, then
/hub resume <id> cold`, and another once the resume is submitted, `hub-guard: hub <id> continues in
a fresh context: /hub resume <id> cold`. The hub's `events.log` gets a line for each event, in
`hub.mjs`'s format, with the writer `hub-guard`:

| Line | When |
|---|---|
| `cold: rotated (tick; re-read 212k; inbox 0 files)` | the resume was submitted. `peer` or `notification` in place of `tick` names a kept prompt, and `; 2 tasks in tasks.md` is added when tasks were running. |
| `cold: another login: the cache's last request ran under another login, so it is void; a 412k re-read: rotating` | since 0.7.0, before a rotation that the login made cold, whose own line then reads `cold: rotated (tick; cold: another login; re-read 412k; inbox 0 files)` |
| `cold: let through (condition N: …)` | a cold prompt that a condition let in (the table above); since 0.7.0 the text starts `another login; ` when the login made the cache cold |
| `cold: let through (a person's prompt 20 s ago, under 60 s: the person decides)` | since 0.7.0, a cold prompt with a re-read of 150k or more within 60 s of a person's prompt (condition 1) |
| `cold: let through (the session id could not be read)` · `cold: let through (an error: …)` | since 0.7.2: the gate could not read the session's id, or it failed, and the prompt went in as it came. A let-through whose input could not be read, or that an error caused, also writes a `cold-gate` line in the session's journal (§12.6), with a code in place of the error's text |
| `cold: kept peer during the rotation` · `cold: dropped tick during the rotation` | a prompt that arrived in the window |
| `cold: rotation stopped (a person came in); 1 kept prompt sent in as it came` | the rotation stopped before its `/clear` |
| `cold: the rotation did not finish in 3 min, so prompts pass again` | the window's ceiling |
| `cold: the resume could not be submitted (…); the inbox waits for the next tick` | the `/clear` went through and the resume did not; the next tick resumes first |

**The fresh context.** `/hub resume <id> cold` runs the skill's Resume (`SKILL.md §Pause and
resume`) and adds three reads before its closing Tick. It reads nothing else of the old context:

1. the newest block of `hub-handoff.md`. The file is a log of blocks, each under a `##` heading that
   starts with its UTC date and time, and a new block stands on its own. `hub.mjs cold` first moves
   every block older than the newest three to `hub-handoff.archive.md`;
2. the `events.log` lines written since that block, at most the last 200;
3. the cold inbox, each file handled as if it had just arrived.

Every Resume and Tick passes `--sid "$CLAUDE_CODE_SESSION_ID"`, which keeps `state.json`'s
`hub.sessionId` on the coordinator's current session: a `/clear` changes the id, and condition 2
recognises the coordinator by it. A tick in a context that has not run a resume yet runs one first,
so a resume refused at a usage limit is made up by the first tick that goes through.

**The person-turn line.** Condition 6 rests on the hub's protocol (`SKILL.md §The handoff file`).
Every turn the operator started by typing ends with one dated line added to the newest handoff
block, `hub.mjs turn <dir>` with its text in a quoted heredoc: what was asked, and any hold or
promise that follows. hub-guard counts a person's turn as ending at its last call of a tool that can
write, and the line is that call, so the handoff is newer than the turn. A tick, a worker's message,
a task notification, hub-guard's mail and the cold resume are not a person's turns.

**A slow tick schedule** (FR-152's D4). A tick less often than the cache's hour always finds the
cache cold. Such a schedule stays allowed, and the part decides what it costs:

| Tick schedule | Without the part | With the part |
|---|---|---|
| under an hour, as the skill's 20 minutes | each tick reads the context from a warm cache | the same: a warm cache is never rotated |
| over an hour, as bl1's three hours | each tick re-reads the whole context cold: a median 454k tokens in bl1, about $3.60 at $8 per million, about eight times a day | each tick that meets a re-read of 150k or more rotates instead. The fresh context's first request is about 74k tokens and grows to about 150k over its first twenty requests, a third of the median re-read, and each later tick reads a context about a third the size. |

The skill's heartbeat step says the same (`SKILL.md §Start`): keep the cadence under an hour, because
without the part a slower one is the most expensive schedule a hub can choose.

**Kill switches.**

| Switch | Turns off |
|---|---|
| the word `cold` in `~/.claude/hub-guard/off`, which is re-read every minute | the part, in every session |
| `HUB_GUARD=off:cold`, or `HUB_GUARD_COLD_MIN_K=0`, in a session's environment at its start | the part, in that session |
| `hub.mjs set <dir> hub cold_rotate=off`, which writes `flags.cold_rotate` in the hub's `state.json` | the part, for that hub alone; `cold_rotate=on` turns it back on |
| the word `login` in the `off` file (0.7.0) | the login in condition 4, and in the rest of hub-guard: the cache is cold by its clock alone, as in 0.6.1 (§12.6) |
| an empty `off` file, one that reads `all`, or `HUB_GUARD=off` | **the whole guard**: the cleanup, the cargo guard, the mail, the gate, the idle handoff, `cold`, and since 0.7.0 `login`, `recheck`, `coldmail` and `agents` |

> **An empty `off` file turns off the whole guard, not one part.** To turn `cold` off, write the word
> `cold` into `~/.claude/hub-guard/off`. To turn it back on when `cold` is the file's only word,
> delete the file: emptying it would turn everything else off as well.

A lab gives one session its own off file and records with `HUB_GUARD_STATE=<folder>`, which is how
the part ran in the lab while it was off everywhere else. `HUB_GUARD_HUBS`, `HUB_GUARD_CACHE_LIVE`,
`HUB_GUARD_COLD_CMD` and `HUB_GUARD_COLD_GAP_MIN` point that session at a lab hub, fake cache
snapshots, a stand-in skill and a shorter gap between rotations.

**The lab, and the flip.** P3 ran the installed hub-guard 0.6.0 and hub skill on a lab hub in
throwaway Haiku sessions, with the part on for those sessions alone and fake cache snapshots so that
no cell waited an hour. Every cell of AC1 to AC7 passed, with no defect and no change to either tool.
In four rotations (a tick; a worker's message, kept word for word and answered from the fresh
context; a tick with two running background tasks named in `tasks.md`; a task notification) the old
context made no model request, and each fresh context's first request was about 73k tokens against a
212k re-read. Each condition and kill switch, failing alone, let its prompt in with no `/clear`. The
part went live on every hub on 2026-11-23 at 18:17:35Z. The cells are in the spec's
[field log](fr/FR-152-cold-hub-continues-from-handoff.md#field-log).

**The seven days on the live hubs** (2026-11-23 18:17:35Z to 11-30 18:17:35Z, AC8). An audit read
the coordinators' own transcripts against `cold.log` and `events.log`. Every prompt nobody typed that
met a cold cache with a re-read of 150k or more had its line:

- eight rotations, at re-reads of 171k to 338k, each with no model request in the old context after
  the drop, and each fresh context's first request under 120k;
- seven let-throughs, each naming its condition: five at condition 5, one at condition 3 and one at
  condition 6.

Five resumes were refused at a usage limit, and none led to a second rotation. The one exception to
the rule was a tick that the clock called warm and that re-read in full after a login change. It is
the sixth known limit below. Before FR-152, bl1's coordinator alone re-read a cold context of 150k
or more 90 times in 11-04 → 11-19. In these seven days, all three coordinators together did so three
times:

- once by condition 6's design;
- once after the login change;
- once from hub-guard's own idle handoff, which FR-154 follows up.

**Known limits.** The lab found five and the live hubs one more, none of them a defect in hub-guard or
the skill:

| Limit | What happens |
|---|---|
| A restart loses the heartbeat | The rotation's `/clear` keeps the session-only cron while the process lives. But a cron stays with the session that made it, so a process restarted with `--resume` of a context that a `/clear` made comes back without it, and the coordinator has no heartbeat until `/hub resume <id>` runs, whose `CronList` step makes it again. A `/clear` by hand has the same property today. |
| Every cold resume fetches master | The skill's Orient step fetches the repository's master, even for a hub with no repository. It is a read. |
| A cut `/exit` leaves a handoff pending | handoff-guard holds the first `/exit` to write a before-exit handoff, and a second `/exit` cuts that off. A later `--resume` finishes the handoff at its next prompt and can append a second dated block to `hub-handoff.md`. Ctrl+C twice exits without that turn. |
| Condition 6 rests on the person-turn line | If the model skips the line, the turn's last other write, a Bash call for instance, becomes its end, and the handoff is older than it. A restart likewise counts the last person turn as ending at the load. Either way rotations stay off for that hub until the handoff is written again: the safe direction, a re-read as before. |
| A tick can land in a resume | A resume took 7 to 8.5 minutes in the lab. A tick that arrives while it runs meets a busy context, is let through, and runs after the resume's own closing tick: one extra turn. |
| A login change empties the cache, and the clock does not know | The prompt cache belongs to the login. After a login change, a tick that comes inside the old login's hour finds the clock warm. It is let in with no line, and it re-reads the whole context. That costs at most one re-read per hub per login change. It happened once in the seven days, to bl1 on 2026-11-28, 6 minutes after a login change, with a 249k re-read. [FR-161](fr/FR-161-no-reread-a-pack-would-replace.md) gives the warmth rule the login. Since hub-guard 0.7.0, installed on 2026-11-30, condition 4 is cold by the clock or by the login, so such a tick rotates, with `cold: another login: …` before the rotation's line, or is let in with its condition's line ([§12.6](#126-the-session-tools-no-re-read-a-pack-would-replace)). |

### 12.6 The session tools: no re-read a pack would replace

§12.5 rotates one kind of session, a hub coordinator, when a prompt nobody typed meets its cold
cache. Every other kind of session still paid that re-read. A session goes cold in two ways: its
prompt cache expires, an hour after the main thread's last model request and five minutes after an
Agent-tool agent's, or the login changes, since the cache belongs to the organization a login bills
to. The next request then writes the whole context to the cache again, at $8 per million tokens on
Claude Opus 5.5 where a read from the cache costs $0.20: 40 times the price. A fresh context that
continues from a pack, which acct-sync builds from the transcript with no model call, starts at
about 75k to 95k tokens. [FR-161](fr/FR-161-no-reread-a-pack-would-replace.md) (#4573) is the
answer: one warmth rule, and one gate for each prompt, which acts in that prompt's own session at the
moment the prompt arrives. Nothing sweeps the sessions.

**Why, in numbers.** The spec's ledger (below) read the week of 2026-11-21 to 11-28, before the
installs: 132 re-reads of 150k tokens or more, $184.99 of input, and a person's prompt started none
of them. 88 ($133.90) were cold by the clock, by a login change or by both, and $74.06 of that was
more than continuing from a pack would have cost. The other 44 were a first load of the browser
tools (P8 below), a compaction (by design: a compaction rewrites the context) and one the ledger
could not explain. FR-152's audit of 11-24 to 11-27 had shown where the cold ones came from: hub
mail woke 11 cold workers at 165k to 247k each, ticks and task notifications made normal sessions
re-read cold contexts 23 times, and the idle handoff ran on a cold cache three times, 2.7 to 9.3 h
late. Then on 2026-11-28 a login change voided every cache while every clock still said warm. A hub
tick re-read 249k six minutes later (§12.5's last known limit), and the Pack & Clear sweep that
followed lost one clear to a queued tick and cleared a fresh resume that was already warm under the
new login.

| Tool | Live since | Its part |
|---|---|---|
| Cache Keeper 0.5.5 | 2026-11-28; 0.5.2 on 11-30, 0.5.3 on 12-02, 0.5.5 on 12-05 | the login in the warmth rule (P1); the gate for normal sessions, its replay and Pack & Clear's queue, and the guard's held text that is no draft (P2); since 0.5.3 the transcript's clock beside the snapshot's, and since 0.5.5 a clear a person asks for stops while an agent's transcript is on screen, and a pointer waits for the main conversation (0.5.4, of 12-03, is FR-154's: it tells when the status line stops) |
| acct-sync | 2026-11-28 | the pack, with no model call; a cold restore routed to it (P2); the browser tools named in it (P8) |
| crestore | 2026-11-28 | `-From auto` as the default: a cold session of 150k or more comes back from its pack (P2) |
| hub-guard 0.7.2 | 2026-11-30; 0.7.1 and 0.7.2 on 12-01 | condition 4 and the idle handoff by the login, the idle handoff's re-check, a cold worker's mail, and since 0.7.2 a coordinator context's first tick and a line for every let-through it cannot read (P3); a message to a cold agent (P4), read since 0.7.1 by the last request the API served |
| the hub skill | 2026-11-30 | `MAIL_COLD` and the rotation it asks for (P3); the browser tools in a rotated worker's first prompt (P8); the waits rule in `worker.md` (P10) |
| the hub-handoff skill | 2026-11-28 | the browser tools named in a handoff (P8) |
| `waitfor.mjs` 1.1 | 2026-11-28; 1.1 on 11-30 | an agent's bounded wait, and a second copy of the same call that returns at once (P10) |
| `promptCacheTtl` in the user settings | 2026-11-28 | the main thread's hour in overage too (P7) |
| the ledger, 1.2.1 | 2026-11-28 | the baseline and the measure; it only reads (P0) |

**The warmth rule.** A context is cold when now is at or past its last request plus the cache's
TTL, or when the login in use differs from the one its last request ran under. Cache Keeper's live
snapshot of each session holds the three readings, `cache.lastAt`, `cache.ttl` and, since 0.5.0,
`cache.login`, and every tool reads them from there.

- **The login** is the first 8 hex digits of a SHA-256 of the organization's id
  (`oauthAccount.organizationUuid` in Claude Code's global config file), never a name or an
  address. A token refresh or a reset of the usage limits does not change it. hub-guard's lines never
  carry it: they say "another login".
- **An unknown login counts as the same one:** an API key, a config that names no organization, a
  snapshot from before Cache Keeper 0.5.0, or a request the status line first saw more than 30
  minutes after it ran. A wrong "warm" costs one re-read, what it cost before FR-161. A wrong "cold"
  could clear a context someone is using, or throw away a cache just paid for. So every wrong answer
  lands on the cheap side, and for the same reason hub-guard reads an unknown TTL as an hour.
- **The clock is named first** when both hold, and a context with no request yet is warm: it has no
  cache to lose.
- **The transcript's clock (Cache Keeper 0.5.3).** The status line writes the snapshot, so a status
  line that stops leaves an old `lastAt` behind. On 2026-12-01 the gate cleared a 320k context whose
  last request, 8.6 minutes before, had read 99.8 % from the cache. Since 0.5.3 Cache Keeper's clock
  is the later of the snapshot's `lastAt` and the last request the API served in the session's
  transcript. A snapshot older than the session's last turn whose transcript gives no clock counts as
  warm: the strip says `cache warm? (snapshot stale)`, and nothing is held or cleared on it.
- **The wall clock.** hub-guard takes the later of the host's clock and the mtime of a probe file it
  writes, which the file system stamps from the wall clock. A host that has just woken can read a
  clock that has not counted the sleep, and an earlier time can only make a cold cache look warm.

| Tool | Where the rule decides |
|---|---|
| Cache Keeper | the strip (`○ cache cold: another login`), the five-minute warning, the cold-send guard's hold, the gate, Pack & Clear's refusal of a warm context |
| hub-guard | the cold rotation's condition 4, the idle timer, the idle handoff's gate and its re-check, a worker's idle mail, a message to an agent |
| acct-sync, for crestore | how each closed session comes back |

For an Agent-tool agent, hub-guard reads the agent's own transcript: the last `credential_org`
record before the agent's last request, compared with the global config's organization inside the
reader, which answers same, other or unknown, never a value. Since 0.7.1 the reader counts only what
reached the cache: the last answer the API served, and the request that produced it or any later
one with no error answer after it. An answer the engine writes itself, after an API error or a
usage limit, ends a failed attempt, and that attempt's requests are skipped.

**The gate for each kind of session.** A prompt nobody typed is a cron or `/loop` tick
(`scheduled-trigger`), a background task's notification (`task-notification`), another session's
message (`peer`), or a plugin's prompt that is not one of its commands. Claude Code stamps each prompt
with its origin. A person's own origins (typed, Remote Control, Slack, voice, a suggestion taken) are
never held by the gate, and neither is an origin the tools do not know, so a person's prompt is
never dropped, cleared, or held without a choice.

```mermaid
flowchart TB
    P["a prompt is about to start a turn"] --> T{"did a person type it?"}
    T -- "yes" --> H{"cold, by the clock or the login,<br/>and a re-read of 150k or more?"}
    H -- "no" --> S["it goes in"]
    H -- "yes" --> HK["Cache Keeper holds it and offers the choice:<br/>send it anyway · Handoff & Clear · Pack & Clear"]
    T -- "no: a tick, a notification,<br/>a message or a plugin's prompt" --> A{"a clear armed or running,<br/>or kept prompts replaying?"}
    A -- "yes" --> K["kept, and replayed after them<br/>in the order it came"]
    A -- "no" --> C{"cold, by the clock or the login,<br/>and a re-read of 150k or more?"}
    C -- "no" --> S
    C -- "yes" --> W{"which kind of session?"}
    W -- "normal" --> G{"every condition holds?<br/>the box empty · no person in 60 s<br/>no clear in 30 min · not its first message"}
    G -- "no" --> SL["it goes in, and the journal's<br/>gate line names the condition"]
    G -- "yes" --> PC["kept · Pack & Clear from a pack<br/>· replayed in the fresh context"]
    W -- "hub coordinator" --> R["hub-guard's cold rotation, §12.5"]
    W -- "hub worker" --> WM{"hub mail for an idle worker?"}
    WM -- "yes" --> WR["the mail waits in the mailbox<br/>· the hub rotates the worker"]
    WM -- "no" --> S
```

| Session or moment | Who acts | What happens | Its record |
|---|---|---|---|
| a normal session: a prompt nobody typed | Cache Keeper | The prompt is kept in `~/.claude/cache-keeper/live/<session>.queue.json` and dropped from the turn. Pack & Clear runs as if pressed: acct-sync builds the pack, the session clears, and the pointer to the pack is sent into the fresh context. The kept prompt follows once the pointer's turn has ended, under one line that names the plugin, the clear and when the prompt arrived. | the journal: `gate` `held`, `clear-start` `by` `gate`, `clear-end` `ok` with `kept`, then `replay` `replayed` |
| an interactive session other than a hub worker: a person's prompt | Cache Keeper's cold-send guard | The message, or an answer to Claude's question, is held: its text goes back in the prompt box with what sending it would cost. Enter on the same text sends it, once. Handoff & Clear, Use Latest Handoff or Pack & Clear carries it to a fresh context. No tool drops it or clears the session: only the person's Enter, press or command moves it. Since 0.5.2, a prompt nobody typed that comes while the held text is back in the box waits for the person's choice. It goes in after the held text's turn, moves with the held text when a clear carries it, and goes in at once when the person changes the text, when the cache is warm again, or an hour on. | `hold` with `cold` `clock` or `login`, then `hold-end`: `sent`, `carried` or `changed`; a prompt behind it: `gate` `kept` `held-in-box` |
| a hub coordinator | hub-guard (§12.5) | The cold rotation, whose condition 4 is cold by the clock or the login since 0.7.0. Since 0.7.2 it also judges the first tick of a context continued from a pack, and a let-through whose input it cannot read says so. Cache Keeper's gate stands aside. | `events.log`: `cold: rotated (…)` or `cold: let through (…)`; the journal: `gate` `let-through` `hub-coordinator`, and hub-guard's `cold-gate` |
| a hub worker: idle hub mail | hub-guard in the worker, then the hub | The mail stays in `mailbox/new/`, `mailbox/cold.json` marks the hold, and the hub's next tick sees `MAIL_COLD` and rotates the worker (§12.3). Its next generation claims the mail with a small, warm context. A hold that no rotation ends in 60 minutes is let go, and the mail goes in as before. | `events.log`: `W-3 g1: mail held, its cache cold (…), a 412k re-read: 1 message waits for the hub to rotate it (MAIL_COLD)` |
| an Agent-tool agent: a message that would wake it | hub-guard, in every session | A SendMessage to an agent that has ended, or idles until a message, is refused when the agent's cache is cold (past its tier, or another login) and its context is 150k or more. The refusal advises a fresh agent from its brief and its NOTES.md, and says that a message starting with `[wake-cold]` goes as it is. A running agent takes its message at its next request anyway, and anything that cannot be read lets the message through. | the journal: `agent-cold`, `decision` `refused` or `override` |
| the idle handoff | hub-guard | It runs 45 minutes after the last request, never on a cold cache or another login, and its turn is checked again at its first step, just before its first request (§12.4). A person's turn is never checked. | the journal: `idle-check`, `part` `idle`, `gate` or `recheck`, `skipped` with `cold` or `other-login`; `idle-end` `answered` |
| a resume | crestore and acct-sync | `crestore -From auto`, the default since 2026-11-28, asks acct-sync how each closed session comes back. One of 150k or more whose cache is cold, by the clock or another login, starts fresh from its pack and never by a full resume. A warm one resumes, and a resume in a new process reads the old prefix from the cache: 31 of 32 such resumes of 150k or more read 94 to 99.8 % of it. `-From resume` still brings a session back whole. | acct-sync's `wake-session` line: `route` `handoff` with `why` `cold` or `other-login`, else `route` `resume` |

**The conditions in a normal session.** Cache Keeper holds a prompt only where a hold can work. It
lets the prompt in, and the journal's `gate` line says why, when the part is off (`off`), the prompt
box cannot be read (`box-unreadable`) or holds a draft (`draft`: someone is there), a person sent a
prompt in the last 60 s (`person-pending`), the session cleared in the last 30 minutes (`loop`),
the prompt is the context's first message (`first-message`: nothing to re-read), or Pack & Clear
cannot run (`no-acct-sync`, `already-running`, `no-session`). A prompt delivered into a running turn
is never gated: the cache is in use. Where the queue file cannot be written, nothing is kept and no
clear starts (`queue-unwritable`): the gate fails open.

Cache Keeper 0.5.2 (2026-11-30) changed two of these conditions:

- **The first message ends sooner.** A context's first message ends once any message has gone in,
  whatever its origin, or once Claude has answered a turn in it. A context that the gate cleared now
  gates its later cold prompts like any other.
- **The guard's held text is not a draft.** When the box holds exactly the text the guard put back,
  or is empty within 2.5 s of the hold while that text is on its way, a prompt nobody typed is kept
  for the person's choice (`kept`, `held-in-box`). This check comes before `draft`,
  `person-pending`, `loop` and `first-message`. A draft the person typed still lets the prompt in.

**Pack & Clear's queue.** A clear and a prompt nobody typed used to race. On 2026-11-28 a clear
armed 44 ms before a queued tick started its turn waited for the session to go idle, gave up after a
minute, and the tick paid the re-read the clear was meant to save. Since Cache Keeper 0.5.0 a clear
keeps the prompts that come while it is armed or running:

- **While a clear is armed or running,** whether Pack & Clear, Handoff & Clear or Use Latest Handoff,
  pressed, typed or the gate's own, a prompt nobody typed is kept, whatever its kind and whatever the
  cache, in every session, a hub's included: `gate` `kept`, `why` `clear-armed`. A prompt of unknown
  origin is kept only while the clear actually runs.
- **In the fresh context, while the kept prompts are replayed,** one of the gate's kinds or a
  plugin's command that arrives is kept after them: `kept`, `replay-pending`.
- **The replay goes in order.** The pointer to the pack goes in first, then each kept prompt once the
  turn before it has ended, under its line.
- **Not over an agent's transcript (Cache Keeper 0.5.5).** A pointer that a person's clear fills into
  the prompt box lands in the box on screen, and while an agent's transcript is on screen that box is the
  agent's. Four times on 2026-12-04 and 12-05 a person's Enter sent the pointer to an agent, which
  re-read its context cold (325k and 156k in two of them), and the fresh main conversation got nothing
  ([#4877](https://github.com/gjovanov/roomler-ai/issues/4877)). Since 0.5.5 a Pack & Clear, Handoff &
  Clear or Use Latest Handoff that a person asks for, pressed or typed, while an agent's transcript is
  on screen stops before anything is done (`clear-end` `called-off`, `why` `agent-view`), and a
  pointer still to be filled waits for the main conversation (`view-wait`). A sent prompt, the gate's
  own pointer included, always goes to the main conversation, so the gate was never misrouted.
- **A kept prompt is never lost.** If the clear does not come (acct-sync fails, or the clear is
  called off or gives up), the kept prompts go back into their own session in order (`replay`
  `returned`). A replay step that fails is tried again at the next two turn ends, then after 1, 5
  and 15 minutes, and after its sixth failure it is the person's: in the empty prompt box
  (`handed`), or left in the queue file while a draft is there (`parked`). While a replay backs off
  or waits for the person, nothing new is kept (`let-through`, `backoff` or `parked`), so a waiting
  replay never freezes a session.
- **A context warm under the current login is never cleared without a person's word.** The gate
  clears only a cold context. A Pack & Clear, typed, pressed or the gate's own, refuses a context
  that is warm under the current login and was made, by its start or its last clear, under an hour
  ago: `clear-start`, then `clear-end` `called-off` with `why` `warm`. The check runs when the clear
  is asked for, and `/pack-and-clear force` clears such a context anyway. On 2026-11-28 the sweep
  after the login change cleared one 14 s after hub-guard had made it.

The field so far is in the spec's [field log](fr/FR-161-no-reread-a-pack-would-replace.md#field-log):
on 2026-11-28 the gate held a message to a normal session whose 156k context had been cold for
14.6 h, and the message reached the fresh context (AC2). From the installs on 2026-11-28 to
2026-11-30, every prompt the gate held or kept was replayed, 24 of 24, and each of the 13 clears it
started was on a context cold by the clock (AC4). hub-guard 0.7.0's parts went live on 2026-11-30 at
18:40:37Z. In their first 26 hours, every idle handoff that ran started on a warm cache, and every
check that met a cold one skipped it. Five of those checks fired at the wake from a four-hour sleep
(AC5). The agent check let two messages to cold agents through on 11-30: after a short DNS outage,
its reader took the outage's error answer and the failed retries for the agents' last use (AC6).
hub-guard 0.7.1, live since 2026-12-01 at 20:58Z, reads such an agent by the last request the API
served, and refuses both messages when they are replayed on copies of the two transcripts. No cold
hub worker has had mail yet (AC3). At the wake from the sleep, a hub's tick went into its
coordinator's cold 270k context, and hub-guard wrote no line for it. The network was still down, so
nothing was re-read. The gate knew a coordinator only by the hub its context had run a tick or resume
of, and this context, which crestore had started from a pack, met its first tick only at the wake.
hub-guard 0.7.2, live since 2026-12-01 at 21:59Z, also counts the hub of the prompt itself, and a
let-through whose input it cannot read, or that an error caused, writes its line.

From 2026-12-02 to 12-08, the transcript's clock held AC4 again: the gate's 96 clears all met
contexts 60 minutes to 121 hours after their last served request. In hub-guard 0.7.2's first week,
19 cold coordinator prompts of 150k or more each got their line: 17 rotations, a tick dropped during
a rotation, and one let-through at condition 6. Seven login changes came, each after the old
account had hit its weekly limit, so none could show a change made while contexts were warm (AC1).
Three kinds of prompt of 150k or more got past the tools: condition 6's tick, Cache Keeper's pointer
sent into an agent's transcript (fixed in 0.5.5), and a kept command replayed 19 hours late. The
first and the last are known limits below. The agents' own waits cost $22.79 a week at D+7, under AC12's
bar. P8's line reached all 19 fresh contexts whose source had used the browser tools, though AC11's
95k reading is not met as written.

**The main thread's hour, in overage too (P7).** Claude Code 2.1.332 gives a subscriber's main
conversation a 1-hour cache within the usage limits and a 5-minute one in overage, and a change of
TTL breaks the cache at both ends. The user setting `promptCacheTtl: "1h"` keeps the main thread at
an hour in overage too; within the limits it changes nothing. The ledger's what-if over the baseline
week priced the main threads at 5 minutes at $1,378.85 more (+25.9 %), and every subagent at an hour
at $473.56 more, so subagents stay at 5 minutes. The kit wrote that one key and kept every other byte
of the settings file; its rollback removes the key.

**The browser tools in a fresh context's first call (P8).** The first ToolSearch load of the
claude-in-chrome tools in a context writes the whole context to the cache again: 44 of 44 first
loads in the baseline week. A later load in the same context never did, nor did any other family's
load, and the cause is inside Claude Code. So a context that continues a session is told which of
those tools the session had loaded, with the one ToolSearch query that loads them all, to run in its
first call while the context is small, and only if its next steps need them. acct-sync's pack
carries it, and through the pack Pack & Clear and crestore's restores; so do the hub's first prompt
to a rotated worker's next generation (`hub.mjs msg <dir> W-n --next` prints it) and the hub-handoff
skill's document. A brief for browser work says the same.

**The agents' long waits (P10).** An Agent-tool agent's cache lives 5 minutes. In the baseline week
56 of the agents' cold re-reads of 150k or more came from the gap between two of an agent's own
requests. 16 were a response that thought past the cache, which no rule reaches: the ledger logs
them, by design. The other 40 were waits: a foreground call longer than 5 minutes, or an agent that
had ended its turn and was woken by its own background task, whose notification goes to the agent
that started it, never to its parent. So every brief for a background agent, and the hub's
`worker.md`, carries the waits rule:

1. Run a wait that can take more than 3 minutes in the background, with a marker at the end of its
   log: `<command> > <log> 2>&1; echo "__END__ rc=$?" >> <log>`.
2. Wait for it in foreground calls of at most 3 minutes: `~/.claude/tools/waitfor/waitfor.mjs --log
   <log>` returns at the marker or after 140 s, under the Bash tool's 180 s. Send one such call per
   response.
3. Never end the turn while waiting.
4. Stop your own background tasks before the final end of the turn.
5. Hand a wait longer than 90 minutes to the parent, with a `WAIT:` line.

**A wait sent twice (`waitfor` 1.1, 2026-11-30).** In the rule's first two days, all 6 of the agents'
own cold waits were one `waitfor` call put twice in one response. The Bash tool runs the two in
turn, so at 1.0's 170 s the agent's next request came 342 s after the first call, past its 5-minute
cache. 1.1 makes two changes:

- **A shorter wait:** 140 s by default, so two calls back to back still end within 280 s.
- **A duplicate that does not wait:** it answers `RUNNING 0s` at once (exit 3, one line on stderr).

A duplicate is the same call (the same target and the same `--max`) that starts less than 1.5 s
after that call ended `RUNNING`, from another Bash tool call. At most 3 such answers come in a row.

| Its part | How it is decided |
|---|---|
| Another Bash tool call | Read from stdout. The Bash tool writes each call's output to a file of its own. A script that calls `waitfor` in a loop shares one file, a pipe or `/dev/null`, so its waits are never skipped |
| The 1.5 s window | Measured: duplicates started 333 to 737 ms after the earlier call ended (8 of 8), and real next calls came at least 1,556 ms after the result (848 of 848) |
| A miss | It waits its 140 s, so the pair still ends within 280 s. A false skip costs one warm round trip |
| The state | One small JSON file per target in the system's temp folder, written atomically. An error at any step means the call waits, as in 1.0, and an `ENDED` answer removes the file |

**The ledger (P0).** One read-only script, `ledger.mjs`, kept with the tools and not in this
repository, measures all of it. It streams every transcript in place, the sessions' and the
Agent-tool agents' (`<config>/projects/<project>/<session>/subagents/agent-<id>.jsonl`), reads
hub-guard's, `hub.mjs`'s, crestore's and acct-sync's records, and writes only the two files it is
given. A window from hub-guard 0.7.0's install, for instance:

```bash
node ledger.mjs --from 2026-11-30T18:40:37Z --to 2026-12-07T18:40:37Z \
  --out ledger-week.md --json ledger-week.json --whatif
```

`--to` defaults to now, and `--min-k` (150), `--band-k` (100) and `--pack-k` (85) move the
thresholds.

- **A re-read** is an answered request of 100k tokens or more that read under 20 % of it from the
  cache. The report lists those of 150k or more, with the 100k to 150k band beside them, and prices
  each against a pack: 85k written once.
- **What the 20 % rule misses.** The shared system prompt and tools, about 31k to 33k in a main
  thread and 20k in an agent, stay in the cache across sessions. A cold context whose only read from
  the cache is that prefix reads over 20 % of itself up to about five times the prefix, so the rule
  does not count it. A scan of 2026-11-28 to 12-04 found 358 such requests: all but one in the 100k
  to 150k band, and that one, of 157k, a tools break inside a turn. So every reading of 150k or more
  stands, and the band is undercounted. Counting a request whose read is no more than the prefix
  would fix it, and is not built.
- **One start rule (1.2.1).** A request starts at its `api-request` record's time. Where there is
  none, it starts at the latest input since the previous answer's last block, and a time after the
  request's own answer ended is no start. The cold rule, the split below, the what-if and FR-152's
  AC8 audit all read that one rule, so they agree on every gap.
- **Each re-read is classified** by the session's kind (coordinator, worker, agent or normal), by
  its origin (a person's prompt, a tick, a notification, a message, a resume, a compaction, an
  agent's own next step), and by its cause: the clock (the gap from the previous request's start
  outlived its TTL), a login change (the transcript's `credential_org` records, else acct-sync's
  `login` lines), both, a model change, a tool load that changed the cached prefix, a compaction, or
  unknown. **The cold set** is the clock, a login change, or both: the re-reads this section's gate
  exists for.
- **The split (1.2.0).** Each gap is cut where the earlier response ended, so that a response that
  thought past the cache (`thinking`) is told from a wait after it (`wait`, `both`).
- It prints no account value: a login is a label, A or B.

| What the report shows | Serves |
|---|---|
| the cold set by kind, origin and cause, and whether a person chose to send it | AC8: in seven days, every cold re-read of 150k or more is a person's choice or carries its logged reason |
| `--whatif`: main-thread requests written at 5 minutes in the window, and the TTL flips | AC10 |
| the agents' `wait` and `both` rows, origin `self` or `notification`, a week | AC12 |

**Kill switches and rollbacks.** Each part has its own word, so one can be turned off without the
others.

| Switch | Turns off |
|---|---|
| `login` in `~/.claude/cache-keeper/off` (words separated by spaces, commas or lines, read within 30 s), or in `CACHE_KEEPER_OFF` for one session | Cache Keeper's login: its warmth reads the clock alone, and the status line records no login |
| `gate`, in the same places | the gate for normal sessions: a prompt nobody typed goes in as before 0.5.0 |
| `queue` | keeping prompts while a clear is armed or runs, and while kept prompts are replayed |
| `warm` | Pack & Clear's refusal of a warm, young context |
| `held` (`queue` turns it off too) | the keep behind the guard's held text: a prompt nobody typed that meets it goes in as a `draft`, as in 0.5.1 |
| `clock` | the transcript's clock: the snapshot's clock alone, and a stale snapshot counts as its own clock says, as in 0.5.2 |
| `stale` | FR-154's notice that the status line stopped, and the transcript's figure on a line where it stopped (0.5.4) |
| `view` | the stop over an agent's transcript: a clear runs there, and its pointer goes in the box at once, as in 0.5.4 |
| `/cache-keeper hold off` | the cold-send guard: a person's message on a cold cache is sent as typed |
| `login` in `~/.claude/hub-guard/off` (re-read every minute), or `HUB_GUARD=off:login` for one session | hub-guard's login: condition 4, the idle handoff, the re-check, the cold mail and the agent check read the clock alone |
| `recheck` | the re-check at the idle handoff's first step, and the probe file's clock |
| `coldmail` | the hold of a cold worker's idle mail: the mail starts its turn, as in 0.6.1 |
| `agents` | the agent check: every SendMessage goes, as in 0.6.1 |
| `HUB_GUARD_COLD_MIN_K=0` in a session's environment at its start | the cold rotation, the hold of cold mail and the agent check, in that session |
| `crestore -From resume`, or `CRESTORE_FROM=resume` | the cold restore: each session comes back whole, as before FR-161 |
| the P7 kit's rollback | the main thread's hour: `promptCacheTtl` is removed from the user settings |
| a file `dup-guard.off` beside `waitfor.mjs`, or `WAITFOR_DUP_GUARD=off` | `waitfor`'s duplicate guard: every call waits, as in 1.0 |

> **The two off files differ when they are empty.** An empty `~/.claude/hub-guard/off` turns off
> the whole guard; an empty `~/.claude/cache-keeper/off` turns off nothing. In either, write the
> word of the part to turn off.

Each install kept what it replaced. Cache Keeper, hub-guard and the hub and hub-handoff skills are
git checkouts, so a rollback is the previous commit; acct-sync and crestore keep a dated backup
folder beside the live copy. A running session loads a reinstalled plugin on `/reload-plugins` or in
a fresh process, never on `/clear` (§12.1).

**Known limits.** From the code, and from the journals of 2026-11-29 to 12-08.

Cache Keeper 0.5.2 closed two limits that this table listed before:

- **A cleared context's first message.** The mark lasted until a person wrote, so the gate let the
  cold prompts of a context that only the plugin, other sessions and ticks wrote to go in as
  `first-message`: 5 times in 0.5.1, at 169k to 211k.
- **The held answer read as a draft.** On 2026-11-29, prompts nobody typed went in 0.2 to 0.35 s
  after 3 holds, at 213k to 362k: 4 notifications after 2 holds in normal sessions, and a tick in a
  hub coordinator.

| Limit | What happens |
|---|---|
| A held answer in a hub coordinator | Cache Keeper stands aside in a coordinator. hub-guard's condition 6 reads the answer the guard put back in the prompt box as a person's draft, so a tick queued behind the answer goes in. Seen once, on 2026-11-29, at 258k. |
| What goes in while the held text waits | Only the gate's kinds of prompt wait behind the held text. A plugin's command run, such as hub-guard's idle handoff, or a prompt of unknown origin goes in as before 0.5.2. |
| A hub coordinator is hub-guard's | Cache Keeper stands aside in a coordinator (`hub-coordinator`): a session that a hub's `state.json` names, or one that hub-guard's record shows has run a hub's tick or resume. hub-guard's conditions then decide. Of three such ticks on cold contexts of 258k to 301k, hub-guard rotated two and let the third in at its condition 6, the case in the first row. |
| A coordinator's context before its first tick | hub-guard knows a context is the coordinator once it has run the hub's tick or resume, or, since 0.7.2, when the prompt is one. A worker's message or a task notification that reaches a context continued from a pack before that context's first tick still goes in with no line, cold or not. The case of 2026-12-01 was a tick. |
| A turn across a login change | A login change voids every cache at once. A turn that is already running re-reads its whole context at its next request, and no tool can hold a request inside a turn. Seen once, on 2026-12-01, 1 s after the change, at 170k. |
| A worker's other prompts | In a hub worker only hub mail waits. A tick, a task notification or another session's message that meets a cold worker goes in: Cache Keeper leaves workers to their hub (`hub-worker`), and hub-guard holds only its own mail. The mail was 15 of the 17 cold re-reads of workers in the baseline week. |
| A mail hold has a ceiling | Held mail waits 60 minutes for the hub's rotation. A hub that does not tick in that time lets it go in cold: `held mail delivered cold after 60 min: no rotation came`. The mail is never lost. |
| An agent can wake itself | The agent check reads only a SendMessage. An agent's own background task or tool call that ends past its 5-minute cache wakes it with no message, and nothing refuses that: the waits rule above is the answer. A response that thinks past the cache is out of every rule's reach, and the ledger logs it. |
| An agent near the line | The agent check counts the context of the last answer the API served. A message's re-read also carries the message and what the run added after that answer, about 12k more in each of the two 2026-11-30 cases, so an agent just under 150k can re-read more than 150k. A run cut off in its retries before the engine wrote its error answer counts its last retry as the cache's last use, so a message in the 5 minutes after that retry goes. |
| A login that cannot be told | It counts as the same login, so a change it hides costs one re-read, as before FR-161: an API key, a config that names no organization, or a request the status line first saw more than 30 minutes late. |
| Origins | Only the origins that Claude Code 2.1.332 sets on prompts no person types are held. One the gate does not name, a newer Claude Code's included, goes in as before, and so does `unclassified`, which a typed prompt can carry too. |
| A replay does not check warmth | A kept prompt waits for its turn in the replay, and the replay goes on at a turn end whatever the cache. On 2026-12-07 a plugin's command, handoff-guard's handoff for a usage limit, was kept behind a replay at 00:30Z. The account hit its weekly limit, and the plugin gave the handoff up at 00:57Z, but the command stayed queued. At 19:45Z the replay ran it into the cold 329k context: a 333k re-read. Five messages that came in the minute before were kept behind it with no gate check, and went in warm after it. Handing such a queue to a gate clear, and dropping a command its plugin gave up on, would fix it, and is not built. |
| Condition 6 has no pack path | A coordinator's cold tick whose `hub-handoff.md` is older than the last person turn is let in at condition 6 (§12.5) and re-reads the whole context, though a pack built from the transcript would hold that turn. Seen once in 0.7.2's first week, on 2026-12-03, at 197k ([#4830](https://github.com/gjovanov/roomler-ai/issues/4830)). |
| A press during hub-guard's rotation | hub-guard drops a cold tick, runs `/clear`, then sends `/hub resume <hub> cold`. A Pack & Clear pressed on the same terminal in those seconds runs a second clear, and its pointer reaches the newest context first, which resumes the hub from the pack. hub-guard's resume waits behind that turn and goes in as a second, warm resume, and its `cold: rotated` line comes when it returns. Seen once, on 2026-12-07: nothing was re-read, the second resume cost one warm turn, and the line came 221 s after the tick. |
| A stop leaves the view on the agent | Over an agent's transcript, Cache Keeper 0.5.5 stops a clear and leaves the view where the person put it. A person who works in an agent's view meets a stop at every press, and the built-in `/clear` still clears the main conversation with no pack: twice on 2026-12-06 and 12-07, at 121k and 157k. Returning the view to the main conversation on a stopped press is not built. |

### 12.7 The session tools' journal

The session tools of §12.4 to §12.6 act many times a day without being asked: Cache Keeper's clears, gate and
holds, handoff-guard's handoff before `/exit`, `/clear` and `/resume`, hub-guard's idle handoff and cold rotation,
crestore's restores ([FR-8](fr/FR-8-claude-session-restore.md)), and acct-sync's packs and wakes. Until 2026-11-25
most of what they decided left no record. Only the cold rotation logged every decision, in the hub's `events.log`
([FR-152](fr/FR-152-cold-hub-continues-from-handoff.md)). An audit of 2026-11-24 found that 45 of the 75 sessions
active in six hours kept no transcript: a `claude` started inside another session inherits
`CLAUDE_CODE_CHILD_SESSION`, and Claude Code then saves none. So nobody could say how often a tool fired, what it
saved, where it failed, or what it cost. [FR-154](fr/FR-154-session-tools-journal.md) (#4443) is the answer:

- every session keeps its transcript: `CLAUDE_CODE_FORCE_SESSION_PERSISTENCE=1` in the user settings' `env`
  overrides the child rule (P0);
- every action or decision of the five tools leaves one line in one journal, on the model of `events.log` (P2 to
  P4);
- a report reads the journal beside the transcripts, and each defect its fix list finds becomes its own issue (P5,
  P6).

```mermaid
flowchart LR
    subgraph W["the writers"]
        direction TB
        SL["Cache Keeper's status line"]
        CK["Cache Keeper's module"]
        HO["handoff-guard"]
        HG["hub-guard"]
        CR["crestore"]
        AS["acct-sync"]
    end
    W -- "one JSON line for each<br/>action or decision,<br/>never a prompt's text" --> J[("journal/DAY/<br/>a file per writer<br/>and session,<br/>kept 30 days")]
    T[("the transcripts:<br/>entry types, times<br/>and usage only")] --> R
    J --> R["journal-report<br/>over a range of days"]
    R --> REP["the report and its JSON,<br/>beside the journal,<br/>never published"]
    REP --> FL["section 9, the fix list:<br/>defect · check · info"]
    FL -- "each line ruled,<br/>beside the rows<br/>found by hand" --> I["an issue for each defect,<br/>with no session id,<br/>fingerprint or account"]
    I -- "a fix ships, and<br/>the next read checks it" --> W
```

Like FR-152 and FR-161, FR-154 changes the operator's tooling and no product code. The names below are the tools'
own files, relative to each tool's folder. `journal/` is a folder of the Claude config folder: the home folder's
`.claude`, or `$CLAUDE_CONFIG_DIR` when that is set, which is how a test points the journal at a scratch folder.

**Where the lines go.** One folder per UTC day, such as `journal/2026-12-10/`, and a line goes in the folder of its
own time, so a session that runs past midnight UTC has a file in both days. A writer that runs in a session, a status
line or a plugin's module, writes its own file, named for the writer and then the first eight characters of the
session's id: `status-…`, `cache-keeper-…`, `handoff-guard-…` or `hub-guard-…`. A script appends to one file a day,
named for the tool: `crestore` or `acct-sync`. With one writer per file, no line is lost to another writer. The
contract is `journal/README.md`. Every writer follows it, and a tool adds its events there when it starts writing
them. Beside the contract, the journal's folder holds only the off switch, the day folders and the reports.

| Part of a line | Rule |
|---|---|
| Its form | One JSON object, UTF-8, at most 4 KB, ending in a newline. A reader skips a line that does not parse: a module's file can be read mid-write, and two status lines that run at the same moment can, rarely, write the same line twice. |
| Every line | `at` (when, in UTC with milliseconds), `tool`, `ver` (the tool's version), `ev` (the event) and `sid` (the full id of the session the event is about; `null` only for an event about no session, such as a script's own start or end). |
| Where they apply | `next` (the session a clear, handoff, restore or switch started), `hub`, `outcome` (one word per event, such as `ok`, `skipped`, `held` or `failed`), `why` (a short code the tool wrote, never a prompt's text) and `tokens` (the context the event saw) mean the same in every tool. Any other field belongs to its event, and a field that does not apply is left out rather than written as null. |
| Never written | An account's address or id, a token, an API key, a cookie or any other credential. The text of a prompt, reply, question, answer, handoff or pack, a file's contents, or a search pattern. A login appears only as acct-sync's 8-hex fingerprint. Paths, session ids, hub names, model ids, versions, token counts, costs and times may appear, because the journal stays on the machine. |

**The writer's rules.** A writer never throws: every journal call is wrapped, and a failed write loses the line,
never the tool's work. It never waits on the journal (no lock, no retry, no poll), never changes what its tool does
or shows, and writes only its own file. A plugin's module cannot append, because the engine's `$.fs` has no append and
refuses a write over 4 MiB. So Cache Keeper's, handoff-guard's and hub-guard's modules keep the day's lines in memory
and write their file whole, and a module loaded again (any save in the plugin's folder) reads the day's file back
before its first line. handoff-guard and hub-guard never write over a file they cannot read.

| Writer | File | Its lines | Live since |
|---|---|---|---|
| Cache Keeper's status line (`bin/statusline.mjs`) | `status-…` | `status`: a change of the session's figures. Those are the context and its window, the last request's usage, the cost so far, the cache's expiry, TTL and cold re-read, the model, and the 5-hour and 7-day readings. Two or three lines a request, and an idle session writes none | 2026-11-25 12:27Z (0.4.5) |
| Cache Keeper's module (`hooks/register.ts`, `hooks/core.mjs`) | `cache-keeper-…` | `clear-start` and `clear-end` for Handoff & Clear, Use Latest Handoff and Pack & Clear; `gate`, `replay` and `view-wait` (§12.6); `hold` and `hold-end` for the cold-send guard; `warn`, `cold-notice` and `usage`; and since 0.5.4 `status-missing`, when the status line stopped keeping the session's snapshot | 2026-11-25 14:35Z (0.4.6) |
| handoff-guard | `handoff-guard-…` | `session-start` and `session-end`; `hold`, `hold-end` and `pass` for a typed `/exit`, `/clear` or `/resume`; `handoff-start` and `handoff-end` for each handoff it asked for, for a command, a usage window or a restart; `limit`, a usage window at its mark; `request`, each answer to crestore's `-Prepare`; `idle`, its answer to hub-guard's idle run | 2026-11-25 17:31Z (0.2.4) |
| hub-guard | `hub-guard-…` | `idle-check` and `idle-end` for the idle handoff, its gate and its re-check (§12.4); since 0.7.0 `agent-cold`, and since 0.7.2 `cold-gate` (§12.6). The cold rotation keeps its own record in the hub's `events.log` (§12.5) | 2026-11-30 18:40Z (0.7.0) |
| crestore (`Restore-ClaudeSessions.ps1`, `Start-HandoffSession.ps1`, `hook.ps1`, `bring-back.mjs`, and since 2026.12.02 `vscode-ext/extension.js`) | `crestore` | `run`, then a `session` line for each session the run offered, started, queued or left out, and why; `prepare`; `handoff-start`, a start from a handoff; `session-start` and `session-end`, with the session a start carries on; `bring-back` and `bring-back-session`; `vscode-session`, what came of a request queued for a VS Code window | 2026-11-25 |
| acct-sync (`acct-sync.mjs`) | `acct-sync` | a line for each command as it ends, whichever way, after its own output: a pack's kind and what it was made from, `plan`'s counts, a look-up of an old conversation by its view, never its pattern; `wake-session` and `sync-session`, one for each session a `wake` or `sync` decided on; `login`, a change of the login in use | 2026-11-25 |

**Transcripts and fragments (P0, P1).** The flag reached running sessions within about 30 s, because Claude Code
applies the user settings' environment again when the file changes. Claude Code never backfills, so a session that had
saved nothing began its transcript at that moment: a fragment, whose first entry names a parent the file does not
hold. No tool takes a fragment for the whole conversation. acct-sync's clear refuses one, so Pack & Clear packs the
engine's export of the conversation. acct-sync's restart packs say where the saved part begins, and its `wake` routes a
fragment to a handoff, never to a resume. crestore and `bring-back.mjs` never resume one. A fragment heals at its next
compaction, when Claude Code writes the unsaved part back into the file. No transcript has begun mid-session since
2026-11-26.

**The report (P5).** `journal-report`, kept with the tools and not in this repository, reads a range of days and
writes one report, with its JSON twin, in `journal/reports/`. It writes nothing else, and its reports are not
published. The day-14 read:

```bash
node report.mjs --from 2026-11-25 --to 2026-12-08 --label day14 --full-scan-until 2026-12-01
```

`--full-scan-until` reads the whole transcript of each session with lines up to that day, where the idle runs from
before hub-guard's own lines are found. `--exclusions` names the coordinator's list of lab lines and sessions, which
the report leaves out with only their rule's count. `--no-transcripts` reads the journal and the records alone.
Besides the journal it reads the transcripts (entry types, times, command tags and usage, never a message's text),
crestore's registry, hub-guard's `cold.log` and the hubs' `events.log` (codes and ids), Claude Code's notices of a
plugin's hooks unloaded or reloaded, the VS Code extension's log, and the times and kinds of the host's boots and
shutdowns. It prints no prompt, reply, handoff or pack text, no path, title or file content, and no account value or
fingerprint. A session appears only as its first eight characters, for the coordinator.

| # | Section | What it holds |
|---|---|---|
| 1 | Coverage | per day and writer the files, lines, unparsable and excluded lines and size; day folders past 30 days (AC6); the writers' versions; the sessions that made a request, with a transcript, a fragment or status lines (AC1, AC3) |
| 2 | Outages | what explains missing lines without being a tool's defect. A plugin's install outage comes from the notices Claude Code writes into each transcript, and a host outage from the boot times and the journal's gaps, with each session it cut and how that session came back |
| 3 | Events | per tool and event, the count and the outcomes, and every failure, refusal and error with its why |
| 4 | Latency | clears, holds, handoff turns, crestore's runs and acct-sync's commands |
| 5 | Tokens | avoided against spent: a re-read a hold or a fresh start avoided, the context a pack replaced, what a resume sent |
| 6 | Session chains | each session to the one that carried it on, from every source of a link, and how each session ended |
| 7 | The idle handoff | hub-guard's runs, handoff-guard's answers to them, and FR-152's cold part |
| 8 | Day-7 checks | the falls of the 7-day figure, lines without a context size, cold re-reads with no hold by what started the turn, `continues` links over a day old, and fragments begun since 2026-11-26 |
| 9 | Fix list draft | one line each, `[defect]`, `[check]` or `[info]`, with its evidence |
| 10 | AC5 scan | every line read, the excluded ones too, checked for an e-mail or credential shape, an id outside the fields that hold one, free text, a field or event outside the contract, and an oversize line. A finding names the tool, event, field and count, never the value |

**The reads (P6).** A read is the report over the days since P0. The coordinator then rules each line of its fix
list, beside the rows found by hand in the day-to-day reads: a new defect, one an open issue already holds, one
another FR covers, one that is fixed, or no defect. Each new defect becomes its own issue, written without session
ids, fingerprints, accounts or paths, and its fix ships as the tool's next version for the next read to check.

| Read | The report | Its fix list | Issues |
|---|---|---|---|
| Day 7, 2026-12-02 | 0.2.0 over 2026-11-25 to 12-01: 201,100 lines and 4,054 MB of transcripts in 19.1 s, 452 sessions with a request | 43 lines, and 13 rows by hand | one for each of 10 defects: handoff-guard #4790 to #4793, Cache Keeper #4794 and #4797, crestore #4795 and #4796, acct-sync #4799, and the report's own miscounts #4798 |
| Day 14, 2026-12-10 | 0.2.3 over 2026-11-25 to 12-08: 339,365 lines and 7,689 MB in 29.9 s, 754 sessions | 51 lines, and 16 rows by hand | 6 new: handoff-guard #4931, Cache Keeper #4932, hub-guard #4933 and #4934, acct-sync #4935, and the report's #4936. #4791, #4792 and #4796 were closed as fixed, and #4793 was re-scoped |

Day 7's fixes were all live before day 14: handoff-guard 0.2.5 (#4790 to #4793), Cache Keeper 0.5.4 (#4794 and
#4797), crestore 2026.12.02 (#4795 and #4796), acct-sync 2026.12.02.1 (#4799), and the report's 0.2.1 to 0.2.3
(#4798, and the tools' new lines). #4797 to #4799 closed with their fixes. The other seven waited for the day-14 read
to show their fixes in the field, and three closed on it. #4790 and #4795 wait for a case their fix covers. #4794
waits for a fix that also tells a status line that stops inside a turn. #4793, re-scoped, holds two cases of the limit
handoff that day 14 found. Day 14's six are open:

| Issue | Tool | What it found |
|---|---|---|
| #4931 | handoff-guard | a limit handoff that finds the handoff current is recorded failed when its turn runs a read-only shell check outside the quiet list |
| #4932 | Cache Keeper | a clear recorded as given up still clears when its queued `/clear` runs later, and the fresh session gets no pointer |
| #4933 | hub-guard | an idle run that wrote its handoff is recorded failed, with no file, when the API's synthetic error answer ends its turn |
| #4934 | hub-guard | an idle handoff turn that auto-compacts after writing its handoff carries on with the session's earlier work, unprompted, for up to 95 minutes |
| #4935 | acct-sync | a restart pack lists a schedule its session deleted, and misses the live ones an earlier session of the same process created |
| #4936 | journal-report | three lines of the day-14 fix list count or classify wrongly |

**The off switch and the kill switches.**

| Switch | Turns off |
|---|---|
| the file `journal/off`, with any content or none, or `CLAUDE_JOURNAL=off` in a writer's environment | every writer at once, and the prune: nothing is written and nothing is deleted. Each writer checks both before each write. Deleting the file turns the journal back on |
| a writer's previous version | what that writer's last change brought, its lines included. Cache Keeper, handoff-guard and hub-guard are git checkouts, so a rollback is the previous commit. acct-sync and crestore keep a dated backup folder beside the live copy |
| removing P0's flag from the user settings' `env` | the transcripts of sessions with the child marker. Plan it, and never use it as a quick off switch: the removal reaches running sessions at once, such a session stops saving mid-conversation, and acct-sync and crestore would then take a stale transcript for the current one |
| the word `stale` in Cache Keeper's `off` file (§12.6) | the `status-missing` line, and the transcript's figure on a line where the status line stopped (0.5.4) |

> **The journal's `off` file has no words.** An empty `cache-keeper/off` turns off nothing, and an empty
> `hub-guard/off` turns off the whole guard (§12.5). A `journal/off` with any content, or none, stops every writer
> of the journal and nothing else: the tools work on as before.

**Kept 30 days** (D3: both reads, with room for a late one). On UTC day D, Cache Keeper's status line deletes every
day folder named before D minus 30 days, at most once an hour, and stamps `cache-keeper/journal-pruned` when it
looks. It deletes only real folders named as a date, never a file, a link or any other name. So a line stays 30 to 31
days, and the first folder, 2026-11-25's, goes on 2026-12-26 (AC6). The 16 folders to 2026-12-10 hold 123 MiB, 3.0 to
17.5 MiB a day, and 98 % of it is the status line's, so 30 days come to about 230 MiB. D4 kept every status line, with
no trimming before the reads.

**Known limits.**

| Limit | What happens |
|---|---|
| A read's schedule lives with its session | The day-14 read ran from a one-shot schedule in a session, and a session's schedule ends with its process. The host restart of 2026-12-08 ended it, and acct-sync's restart pack, which names the schedules a restored session may need again, missed it (#4935). The restored session waited for its first prompt by design, so the read ran on 2026-12-10, 36.5 h late. |
| The report's counts are rules | Its counts come from rules over the journal and the transcripts' structure, and a case no rule knows is counted wrong. On day 14 those were a session that never got a message, a fork's copied history, and a fall of the 7-day figure on the account's side (#4936). So each line of a fix list is ruled before anything is filed. |
| Some kinds have not fired | Cache Keeper's `view-wait`; acct-sync's `label`, `sync`, `share`, `unshare`, `shared` and `sync-session`; crestore's `bring-back` and `bring-back-session`. None was written in the first two weeks, so no read has shown their lines (AC4). |
| A tool's tests are outside the report | AC7 asks that a journal write never fail or slow a tool. Its evidence is each tool's tests and the writes the tools dropped, and the report reads neither. |

The spec's [field log](fr/FR-154-session-tools-journal.md#field-log) holds every install and both reads.

## 13. Field log

- **2026-10-30 — P3, the first real run, hub `bl1`.** Ten workers in all, at most three at once, all on
  Opus. The hub merged [#3144](https://github.com/gjovanov/roomler-ai/pull/3144) (FR-131 P4) and
  [#3145](https://github.com/gjovanov/roomler-ai/pull/3145) (the FR-47 close-out), which had parked in
  parallel, then [#3151](https://github.com/gjovanov/roomler-ai/pull/3151) (FR-18 AC4) and
  [#3158](https://github.com/gjovanov/roomler-ai/pull/3158) (FR-76 P3). There were five rotations on
  context signals, across FR-55 P4's worker (g1→g4) and FR-16 L1's (g1→g3). Each handoff stood on its
  own. The hub deferred `CTX_SOFT` three times, for workers two or three steps from parking, because a
  rotation that close to the end costs more than it saves. It gave each of them a higher mark to hand
  off at instead. Late in the day the account's 5-hour window reached 72%, and the hub moved the next
  rotation and the server promote past the window's reset: under the hold it could not have started the
  rotation, and it would not promote what it could not then field-verify. The lessons are in §11.
- **2026-10-30 — P2, the hub view, under its own first hub.** One worker built `hub-view` across
  three generations. g1 handed off to g2 at 35% context, after reading the function-hooks API
  declarations had grown it by about 80k tokens in nine minutes. g2 handed off to g3 across a
  budget hold: the account's 5-hour window went from 55 to 89% in about 50 minutes, with one
  Opus-max worker and the operator's other sessions sharing it. The hub had g2 hand off at 85%,
  stopped it, and started g3 after the window reset. That is where the rule to rotate *before*
  the hold comes from. Each handoff stood on its own. By checking claims on the surface, the hub
  caught two gaps before the park: AC7's paging had not been shown live, and the helper's `self`
  read the permission mode as null from a 2.1.280 transcript. Both were closed before the worker
  parked. The plugin ships with 35 tests on Claude Code's own engine kit, every UI test on both
  terminal and desktop, and AC6–AC9 were then shown live on 2.1.314 with two throwaway workers
  ([Step log](https://github.com/gjovanov/roomler-ai/issues/3127#issuecomment-6515103295)).
- **2026-11-04 — FR-136, built in one session while the hubs were down after the reboot.** The
  platform checks passed first: plugins and the hooks flag load in a `claude --bg` session started
  the way `spawn` starts one, `$.env.set` reaches a call's children (WSL's through `WSLENV`), and
  `$.prompt.submit` from a timer works with no client attached, its turn reading `origin.kind: plugin`.
  A TaskStop on the 2026-11-03 shape then left nothing, for a background call and for one that had
  timed out into the background: `hub-guard cleanup: ended 4 processes … (sh, perl, sleep, bash)`.
  The first live test also caught the reaper killing itself, since it inherited the latest call's
  tag; it now skips itself, its ancestors and every other run of itself. `hub.mjs stop` on a worker
  ended 5 processes, one of them in WSL, in 3.2 s. A worker's bare `cargo check` was refused with the
  slot command. After the reboot one hub showed 2 stopped workers as `act` and 5 as `info`, and the
  slot pool held 2 of 5 waiters. The gate skipped a parked worker with no assistant turn and let a
  plain session through. Mail reached an idle throwaway worker in 5 s; posted while it was stopped,
  it waited with `MAIL_WAITING` and no respawn, and a respawn delivered it with its RESUME 17 s later.
  `/hub-view status` drew the host strip and one questions line across five live hubs. Still to
  show: a real TaskStop inside a working hub, and a day with nothing left behind (AC9).
- **2026-11-04 to 2026-11-05 — FR-136 in the field.** Two hubs resumed on it at 09:01, and at 12:12 a
  real worker's TaskStop of its CI watch read `hub-guard cleanup: ended 3 processes … (bash, gh,
  timeout)`. A real worker with 383k of context, waiting on CI under a tick an hour old, wrote its
  handoff and reported HANDOFF READY, and its hub rotated it 8 s later. Four findings changed the
  design:
  - a running session loads a newly installed plugin on `/reload-plugins` or in a fresh process, but
    never on `/clear` (the callout in §12.1);
  - the operator's look at the full board failed it, so the lists moved to the navigator, and the pane
    kept the host and the questions (§8);
  - Claude Code reports Esc on a running call as a refused call, so the interrupt sweep had never run
    until hub-guard 0.4.2, and only from outside the call since 0.4.3;
  - one native process's environment crashed every `/proc` scan, so a reap could have said "nothing
    left" while processes ran (0.4.1).

  The third hub, whose process predated the install, came onto the guard at a `/reload-plugins` on
  2026-11-05 01:14, and onto a fresh process at 01:23. A day after the resume, at 11:30,
  `hub.mjs procs` found nothing left in any of the three hubs, and FR-136 closed.
- **2026-11-23 — FR-152, the cold rotation: the lab, then live.** P3 ran the installed hub-guard
  0.6.0 and hub skill in throwaway Haiku sessions in the pty harness. A lab coordinator ran a lab hub
  with no repository, a second throwaway was its worker, the part was on for those sessions alone,
  and fake cache snapshots stood in for an hour's wait. From 15:45Z the lab ran with 12 minutes
  between rotations instead of 30 (`HUB_GUARD_COLD_GAP_MIN`), so that a cell could keep condition 8
  without a half-hour wait. Every cell of AC1 to AC7 passed, with no defect and no change to either
  tool. Four rotations, on a tick, a worker's message, a tick with two running background tasks named
  in `tasks.md` and a task notification, left no model request in the old context. Each fresh
  context's first request was 73,176 to 73,180 tokens against a 212k re-read, and each resume took
  7 to 8.5 minutes on the lab's machine. The worker's message reached the fresh context word for
  word and was answered through the hub's mail. Each of the twelve conditions and kill switches,
  failing alone, let its prompt in with no `/clear`, and each of the 13 let-throughs that were logged
  named its condition. A typed prompt went straight in on a cold cache and on a warm one, and a
  resume cut short by Esc led to one resume at the next tick, not a second rotation. The lab took 37
  throwaway turns, and its five findings are the known limits in §12.5. At 18:17:35Z the off file
  under `~/.claude/hub-guard/`, which held only the word `cold`, was deleted, and the part went live
  on every hub. AC8's seven days run from there
  ([spec, field log](fr/FR-152-cold-hub-continues-from-handoff.md#field-log)).

P1 (the skill, the protocol and the helper) and P1b (the move to 2.1.314) are logged in the
[spec](fr/FR-131-hub-coordinator.md#field-log).
