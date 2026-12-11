# FR-154: The session tools keep a journal — two weeks of records show what each one does, and what to fix

**Issue:** [#4443](https://github.com/gjovanov/roomler-ai/issues/4443) · **Status:** claimed 2026-11-25. D1, D2 and D4
were decided by the operator the same day, and D3, D5 and D6 taken as recommended. P0, P1, P1b and P2 were done the
same day. Every writer of P3 and P4 has been live since 2026-11-25 except hub-guard's idle part, live since 2026-11-30
18:40Z in hub-guard 0.7.0 (0.6.1 plus FR-161). The report (P5) is built, 0.2.3 since 2026-12-03. The day-7 read ran
on 2026-12-02 and filed one issue for each of its 10 defects (#4790 to #4799). The day-14 read ran on 2026-12-10,
36.5 h late, because its one-shot schedule ended with the host restart of 2026-12-08. It filed six new issues (#4931
to #4936), and #4791, #4792 and #4796 of day 7 were closed as fixed (P6). P7's docs are
[`agent-hub.md` §12.7](../agent-hub.md#127-the-session-tools-journal). AC5, AC8, AC9 and AC10 are met, and the
acceptance criteria say what the other six wait for. Builds on [FR-8](FR-8-claude-session-restore.md) (crestore),
[FR-136](FR-136-hub-process-hygiene.md) (hub-guard) and
[FR-152](FR-152-cold-hub-continues-from-handoff.md) (the cold rotation, whose `events.log` was the one record that logged
every decision). Like FR-152, it changes the operator's tooling under `~/.claude/` and no product code, so the design
names files and functions there rather than repository lines.

## Goal

The operator's session-continuity tools act many times a day without being asked:

- Cache Keeper: Handoff & Clear, Use Latest Handoff, Pack & Clear, and the hold on a prompt sent to a cold cache;
- handoff-guard: the handoff before `/exit`, `/clear` and `/resume`;
- hub-guard: the idle handoff and the cold rotation (FR-152);
- crestore: bringing sessions back after a restart (FR-8);
- acct-sync: packs and wakes across logins.

Most of what they decide leaves no record, and most sessions kept no transcript. So nobody can say how often each one
fired, what it saved, where it failed, or what it cost.

**Goal.** Every session keeps its transcript and its cost history, and every action or decision of these tools leaves
one line in one journal. One or two weeks of that is read, and the tools are fixed and improved from what it shows.

## Evidence

### The audit of 2026-11-24 (read-only)

| Source | What it kept before FR-154 |
|---|---|
| Claude Code transcripts | 45 of the 75 sessions active in six hours had none. A `claude` started from inside a Claude session inherits `CLAUDE_CODE_CHILD_SESSION`, and Claude Code then saves no transcript. |
| Cache Keeper's status line | The newest snapshot only (context, cache, dollars, the 5-hour and 7-day readings). It was overwritten every 30 s and deleted after 3 days. |
| Cache Keeper's module | Use Latest Handoff and the hold left no record. |
| handoff-guard | One state file per session, overwritten, and deleted after 7 days. |
| hub-guard | The idle handoff wrote nothing. The cold rotation (FR-152) logs every decision to `events.log`. |
| crestore, acct-sync | No record of runs, wakes or login switches. |

### A change to the user settings' `env` reaches running sessions (2026-11-25)

A key added to `env` in `~/.claude/settings.json` reached this session's own process within about 30 s. Claude Code
(2.1.322) applies the user settings' environment again when the file changes. A change to a `--settings <file>` of a
running session is not applied, so a lab session cannot predict what a user-settings change does to the running ones.

Claude Code decides at each write whether to save, and never backfills. So every running session that had saved
nothing began its transcript at the moment the flag arrived. The result is a **fragment**: its first entry with a
`parentUuid` names a parent the file does not hold, while a whole transcript's first one is `null`. There were 8 within
11 minutes. The set only shrinks: a session started later, and the conversation a `/clear` starts, are whole from their
first entry.

## Key design

### P0: a transcript for every session

`CLAUDE_CODE_FORCE_SESSION_PERSISTENCE=1` in the user settings' `env`. It overrides the `CLAUDE_CODE_CHILD_SESSION`
rule. `--no-session-persistence` still wins over it, and so does a test environment. It was proven first in the pty
harness: a session carrying the child marker saved its transcript with the flag and none without it.

### P1: a fragment is never taken for the whole conversation

| Where | How it tells | What it does with a fragment |
|---|---|---|
| acct-sync `handoff --kind clear` (Cache Keeper's Pack & Clear) | `partialStart()` reads the first 4 MiB | Refuses: "no session matches … as a whole transcript". Cache Keeper's `packOf()` reads that as "no transcript", so `packAndClear` packs the engine's own export of the conversation (`$.session.messages()`), which is whole. |
| acct-sync `handoff --kind restart\|switch` | `fragmentStart()`: `partialStart()`, then the whole file searched for the missing parent | The pack says where the saved part begins and that nothing before it was saved, and leads to the session's newest handoff. Its resume line says what a resume would load. |
| acct-sync `wake` | `fragmentStart()` | Routes to a handoff in every mode, with a `fragment` key in its JSON. It never routes to a resume. |
| crestore, `Restore-ClaudeSessions.ps1` | `Get-TranscriptFragment` (the same rule, `Test-ParentLater` for a file over 4 MiB) | Brings the session back from its own handoff-guard handoff, else from acct-sync's pack of the saved part (D5). Never resumes it: the picker refuses `r`, and the list marks it "partial transcript". |
| crestore, `Start-HandoffSession.ps1` | the wake file's `fragment` | Offers no `claude --resume`. |
| crestore, `bring-back.mjs` | `inspect`: the whole file searched for the missing parent (P1b) | Refuses to resume it, and points to the way back: the session's handoff-guard handoff, else acct-sync's restart pack of the saved part. Its list marks it `[partial transcript, from <t>: not resumed]`. |

**A fragment heals at its next compaction.** Claude Code then writes the part it never saved back into the file, after
the saved part, so the missing parent turns up later in the file. Packs, `wake` and crestore read a healed file as whole.
The clear refusal still reads only the first 4 MiB, so it can refuse a healed file whose parent lies further in. Pack &
Clear then packs the export, which holds the same conversation (D6).

### P2: one journal

The contract is `~/.claude/journal/README.md`, and every writer follows it. `~/.claude` there means `$CLAUDE_CONFIG_DIR`
when that is set, so a test points the journal at a scratch folder.

- **Where:** `~/.claude/journal/<YYYY-MM-DD, UTC>/`. A writer that runs in a session writes `<writer>-<sid8>.jsonl`. A
  script appends to `<tool>.jsonl`.
- **A line:** one JSON object. The base fields are `at`, `tool`, `ver`, `ev` and `sid`, and where they apply `next`
  (the session a clear or handoff started), `hub`, `outcome`, `why` and `tokens`. A reader skips a line that does not
  parse.
- **Never written:** an account address or id, a token or credential, the text of a prompt, reply, handoff or pack,
  file contents, a search pattern. A login appears only as the 8-hex fingerprint the tools already show.
- **Kept 30 days** (D3). Cache Keeper's status line deletes older day folders, at most once an hour, and only folders
  named as a date.
- **Off switch:** the file `~/.claude/journal/off`, or `CLAUDE_JOURNAL=off` in a writer's environment, stops every
  writer.
- **A writer never throws and never waits.** A failed write is dropped. Cache Keeper's module cannot append, because
  the engine's `$.fs` has no append and refuses a write over 4 MiB. So it keeps the day's lines in memory and rewrites
  its file whole. After a reload (any save in the plugin folder) it reads the day's file back first.

### P3, P4: the writers

| Tool | File | One line for | Phase | State |
|---|---|---|---|---|
| Cache Keeper's status line (`bin/statusline.mjs`) | `status-<sid8>.jsonl` | each change of the session's figures: context tokens, window, use, dollars, cache expiry and TTL, cold, model, and the 5-hour and 7-day readings | P3 | live since 2026-11-25 12:27Z (0.4.5) |
| Cache Keeper's module (`hooks/register.ts`, `hooks/core.mjs`) | `cache-keeper-<sid8>.jsonl` | Handoff & Clear, Use Latest Handoff and Pack & Clear (button or command, outcome, why, the next session, the context replaced); the cold-send hold and what the person did next; the 5-minute warning and the cold notice; a usage reading that moved a whole point; a 7-day reset time that changed, which is how a login switch shows | P3 | live since 2026-11-25 14:35Z (0.4.6) |
| acct-sync (`acct-sync.mjs`) | `acct-sync.jsonl` | each pack (kind, caller, outcome, the context replaced, the pack's size, transcript, fragment or export); each `wake` and `sync` decision and why; `plan`'s counts; each look-up of an old conversation (`show`, `render`: which view, never the pattern); a change of the login in use | P4 | live since 2026-11-25 (its first real line 16:09Z); 2026.11.27.2 since 2026-11-27 09:57Z, after two fixes to its packs (field log) |
| crestore (`Restore-ClaudeSessions.ps1`, `Start-HandoffSession.ps1`, `hook.ps1`, `bring-back.mjs`) | `crestore.jsonl` | each run (mode, counts by route and reason, how long it took); each session started or skipped (route, fragment, why); each `-Prepare` answer; each start from a handoff; each session recorded, with the session it carries on | P4 | live since 2026-11-25 (its hook's first real lines 15:31Z) |
| handoff-guard | `handoff-guard-<sid8>.jsonl` | each hold of `/exit`, `/clear` or `/resume`, the handoff turn it asked for, the release and why; the 90 % trigger | P4 | live since 2026-11-25 17:31Z (0.2.4). Its install unloaded it in 20 running sessions until a reload at 20:42Z (field log) |
| hub-guard, the idle part and its gate | `hub-guard-<sid8>.jsonl` | the idle handoff fired or skipped, and why | P4 | 0.6.1 built and tested in staging; installed only after FR-152's AC8 window ends on 2026-11-30 18:17Z. The cold part keeps its `events.log` and stays untouched until FR-152 closes. |

### P5: the report

A script reads the journal and the transcripts. Per tool it counts each event and outcome, and it lists the failures
with their reasons. It measures latency, for example from a Pack & Clear to the next session's first request, or from
a hold to the person's next step. It sets tokens avoided against tokens spent: a re-read a hold or a fresh start
avoided, the context a pack replaced, what a resume sent. It also follows the chains from each session to the one that
carried it on.
Day 7 is 2026-12-02 and day 14 is 2026-12-09, counted from P0. A writer installed later is read over its own days, and
the report says how many. The reports stay beside the journal (`~/.claude/journal/reports/`) and are not published.
Each defect they find becomes its own issue, written without session ids, fingerprints or account names.

### Kill switches

- **The journal:** `~/.claude/journal/off` or `CLAUDE_JOURNAL=off` stops every writer at once.
- **A writer:** the tool's previous version. Cache Keeper reverts to its previous commit in the installed work tree.
  acct-sync and crestore have no git, so each change leaves a backup folder beside the tool.
- **P0:** removing the key. A removal also reaches running sessions at once: a session with the child marker would
  stop saving mid-conversation. Its transcript would then end early while the session carries on, so acct-sync and
  crestore would take a stale transcript for the current one. Plan a removal; don't use it as a quick off switch.

## Phases

| Phase | Scope | Status | Kill switch |
|---|---|---|---|
| P0 | A transcript for every session: the flag in the user settings' `env`, proven first in the pty harness | **done 2026-11-25 11:36:10Z** (field log) | removing the key (above) |
| P1 | No tool takes a fragment for the whole conversation: acct-sync's clear refusal, packs and `wake`; crestore's restore and launcher | **done 2026-11-25**: the clear refusal at 11:45Z, the rest by 13:50Z, read on the live sessions (field log) | the backup folders |
| P1b | `bring-back.mjs` never resumes a fragment; acct-sync's `plan` and wake's "a resume sends" column know fragments | **done 2026-11-25** by 17:11Z: `bring-back.mjs` refuses to resume a fragment and its list marks it; `plan` and wake's "a resume sends" column show "-" for a fragment, with null costs in their JSON (field log) | the backup folders |
| P2 | The journal's contract (`~/.claude/journal/README.md`): where, a line, never written, 30 days, the off switch, the writer rules | **done 2026-11-25** | the off switch |
| P3 | Cache Keeper: the status line's history (0.4.5), the module's events (0.4.6) | the status line **live since 2026-11-25 12:27Z** (0.4.5); the module **live since 2026-11-25 14:35Z** (0.4.6) | the off switch; the previous commit |
| P4 | acct-sync, crestore, handoff-guard, hub-guard's idle part and its gate | acct-sync's and crestore's lines **live since 2026-11-25**; handoff-guard 0.2.4 **live since 2026-11-25 17:31Z**; hub-guard's idle part **live since 2026-11-30 18:40Z**, in hub-guard 0.7.0 (0.6.1 plus FR-161) | the off switch; the previous version |
| P5 | The report script | **0.1.0 on 2026-11-25** (its first run 20:22Z); **0.2.0 on 2026-11-27** (the outages and the day-7 checks); **0.2.1 to 0.2.3 on 2026-12-02 and 12-03** (the day-7 read's miscounts, #4798, and the new lines of crestore 2026.12.02 and Cache Keeper 0.5.4) | — (it only reads) |
| P6 | The field: the day-7 and day-14 reports, and an issue for each defect they find | **done 2026-12-10.** Day 7 **read 2026-12-02**: 10 defects, each its own issue (#4790 to #4799). Day 14 **read 2026-12-10**, 36.5 h after it was due, because its one-shot schedule ended with the host restart of 2026-12-08: 6 new defects, each its own issue (#4931 to #4936). #4791, #4792 and #4796 were closed as fixed, and #4793 was re-scoped (field log) | — |
| P7 | Docs: a section of `agent-hub.md` §12 on the journal, its writers, the report and the kill switches; the FR-8 and FR-152 cross-links | **written 2026-12-10**: [§12.7](../agent-hub.md#127-the-session-tools-journal), linked from FR-8, FR-152 and `docs/README.md` (AC10) | — |

## Acceptance criteria

- [ ] **AC1** Every session started after P0 saves a transcript, with or without `CLAUDE_CODE_CHILD_SESSION`. Evidence:
  the sessions Cache Keeper saw start after P0, each with its transcript on disk.
- [ ] **AC2** A fragment is never packed or resumed as if it were the whole conversation: acct-sync's packs, `wake`
  and `plan`, crestore's restore and launcher, and `bring-back.mjs`. One cell each, on the live fragments.
- [ ] **AC3** Every session that made a request has its cost history in the journal.
- [ ] **AC4** Each action and decision of the tools in P3 and P4 leaves one journal line: one cell per kind.
- [x] **AC5** No secret in the journal: no account address or id, no token, no prompt text, no file content. Evidence:
  a scan of every day folder. **Met:** on 2026-12-10 at 22:29Z the report's scan read all 16 day folders, 2026-11-25
  to 12-10, 365,974 lines with the excluded ones, and found nothing (field log).
- [ ] **AC6** The journal stays bounded: days past 30 are deleted, and its size per day is measured.
- [ ] **AC7** A journal write never fails or slows a tool: each tool's tests pass, and a failed write is dropped.
- [x] **AC8** The report runs on the journal, and the day-7 and day-14 reports are written. **Met:** the day-7 report
  on 2026-12-02 (journal-report 0.2.0) and the day-14 report on 2026-12-10 (0.2.3, 339,365 lines), each with its fix
  list ruled (field log).
- [x] **AC9** Each defect the reports find has its own issue. **Met:** every defect of both reports has its own issue,
  #4790 to #4799 and #4931 to #4936. Every other line of both fix lists is ruled fixed, covered by FR-161 (#4573), or
  not a defect.
- [x] **AC10** Docs, written before the close (P7). **Met:**
  [`agent-hub.md` §12.7](../agent-hub.md#127-the-session-tools-journal), linked from `docs/README.md`, FR-8 and FR-152.

What the six open criteria wait for, as the day-14 read left them:

| AC | Waits for |
|---|---|
| AC1 | #4936's fix. All 754 sessions that made a request have their transcript, but the report counts 2 sessions that never got a message as missing one. |
| AC2 | A run of `bring-back.mjs`, which never ran in the range. In the day-14 read acct-sync's `wake` and crestore's restores route fragments as fragments, and no transcript has begun mid-session since 2026-11-26. |
| AC3 | #4794. 340 of 165,330 responses had no status line within 3 minutes, 79 of them after Cache Keeper 0.5.4, most in one status line that stopped inside a turn and was not told. |
| AC4 | The kinds no tool has written yet: Cache Keeper's `view-wait`; acct-sync's `label`, `sync`, `share`, `unshare`, `shared` and `sync-session`; crestore's `bring-back` and `bring-back-session`. |
| AC6 | The first folder old enough to delete: 2026-11-25's, on 2026-12-26. The size is measured: the 16 folders to 2026-12-10 hold 123 MiB, 3.0 to 17.5 MiB a day, 98 % of it the status line's. |
| AC7 | A read of each tool's tests and dropped writes, which the report does not hold. |

## Open decisions

| # | Decision | Recommendation |
|---|---|---|
| **D1** | Transcripts for every session (P0). | **Yes. Decided 2026-11-25 by the operator.** |
| **D2** | Publish the logging in the tools' public repositories. | **Not yet. Decided 2026-11-25 by the operator.** Local commits only; publishing waits for what the two weeks show. |
| D3 | How long the journal is kept. | 30 days, which covers both reports with room for a late read. Taken as recommended; D4 accepts its size. |
| **D4** | The status line writes a line for each changed figure: 2 to 3 a request, about 12 MB a day and about 360 MB at 30 days. Trim it? | **Keep every line, no trimming before the reports. Decided 2026-11-25 by the operator.** |
| D5 | A fragment with no handoff of its own: crestore brings it back from acct-sync's pack of the saved part, or lists it as one it cannot bring back. | The pack: the saved part is on disk, and the pack says what is missing. Taken as recommended 2026-11-25. |
| D6 | The clear refusal reads the first 4 MiB, while packs, `wake` and crestore search the whole file, so a large healed fragment is still refused at a clear. Search the whole file there too? | No. A refusal makes Pack & Clear pack the engine's export, which is whole by construction. A `/clear` drops the context, so the proven path wins over the richer one. Taken as recommended 2026-11-25. |

## Out of scope

- Product code: nothing in roomler changes.
- Fixing what the reports find. Each fix is its own issue (AC9).
- hub-guard's cold part, until FR-152 closes.
- The text of prompts, replies, handoffs and packs. The journal records what happened, never what was said.
- Publishing the tools' changes (D2).

## Docs

P7's section is [`agent-hub.md` §12.7](../agent-hub.md#127-the-session-tools-journal), written on 2026-12-10. It
covers where the lines go, what a line holds and never holds, the writers, the report and its two reads, the off
switch, the kill switches and the 30-day prune. FR-8 and FR-152 link it, and `agent-hub.md`'s row in `docs/README.md`
names it.

## Field log

| Date | Read | Result |
|---|---|---|
| 2026-11-24 | The audit, read-only: the sessions active in six hours, and what each tool keeps | 45 of 75 sessions had no transcript. Only hub-guard's cold rotation kept a record of each decision (Evidence). |
| 2026-11-25 | P0's lab, before 11:36Z, in the pty harness with throwaway sessions | A session carrying `CLAUDE_CODE_CHILD_SESSION` saved its transcript with the flag in its settings. The same flag added to the `--settings` file of a session already running was not applied. The throwaway sessions' records were removed afterwards. |
| 2026-11-25 | P0 live, 11:36:10Z: the flag added to the user settings' `env` (backed up first) | The session that made the change had the flag in its own environment within about 30 s. Running sessions that had saved nothing began fragments: 8 by 11:47Z, 10 by 12:05Z. |
| 2026-11-25 | P1, 11:45Z: acct-sync's clear refusal | On a fragment, `handoff --kind clear` exits 1 with "no session matches … as a whole transcript", and Cache Keeper's `packOf()` reads that as no transcript, so Pack & Clear packs the export. On a whole transcript it packs as before. |
| 2026-11-25 | P2 and P3's status line: Cache Keeper 0.4.5, installed in one burst 12:26:57–12:27:06Z | 185 tests pass (180 before). At 12:39Z: 41 session files, 322 lines, none unparsable, each file's last line equal to its live snapshot. 45 snapshots were still written within 120 s. About 12 MB a day at this load, 2 to 3 lines a request (D4). |
| 2026-11-25 | The install's reload, 12:27Z | Reloading the module made Claude Code write one informational entry into every running session. 14 sessions that had saved nothing since 11:36Z began fragments within 30 s, 13 of them a 1 to 2 KB header and that one entry. Harmless. A plugin install is a moment that starts fragments. |
| 2026-11-25 | P1, acct-sync's packs and `wake`, crestore's restore and launcher (done by 13:50Z) | Outputs for whole transcripts were unchanged: 35 of 35 on 3 sessions after masking clock values. After the last change it was 31 of 35, and the other 4 differed only because one session's cache went cold between the runs. `wake` on the fragments went from 10 of 10 resumed to 10 of 10 handed off, in all three modes. crestore's new test has 26 checks. |
| 2026-11-25 | P1: a fragment heals at its next compaction | Three fragments compacted between 12:11Z and 13:50Z. Each time, Claude Code wrote the part it had never saved back into the file, after the saved part, ending at the session's root. Packs, `wake` and crestore now read a healed file as whole (D6). |
| 2026-11-25 | P1's read on the live sessions, about 14:00Z: 20 flagged sessions | `wake --mode resume`: 18 handed off with the `fragment` mark, and the 2 healed ones resumed. Restart packs of two fragments carry the line on where the saved part begins, and their resume line says what a resume would load. A clear on a healed file over 4 MiB is still refused (D6). crestore `-AsIfRestarted -List -From auto` on the real registry, with stand-ins first in `PATH`: 16 sessions from their own handoff and 1 from a pack, each marked partial transcript, and nothing started. crestore's suite: all passed, 17 sections, 475 checks. |
| 2026-11-25 | P3's module: Cache Keeper 0.4.6, installed in one burst 14:34:44–14:35:25Z | 204 tests pass (185 in 0.4.5). At 14:45Z, 36 active sessions ran 0.4.6 and 7 still ran 0.4.5, each of those inside a turn begun before the burst; since the burst, 202 status lines in 16 files and 10 module lines, none unparsable. At 14:55Z the day held 4 module files with 13 lines: usage 5, warn 2, hold 1, hold-end 1, clear-start 2, clear-end 2. The install's reload began a second wave of fragments, as at 12:27Z. |
| 2026-11-25 | P4 and P1b: acct-sync's and crestore's lines and `bring-back.mjs`'s refusal, changed in place after a backup folder of each tool, the final code by 16:30Z | crestore's hook wrote its first real lines at 15:31Z, and acct-sync its first at 16:09Z, for a Pack & Clear. crestore's suite: all passed, 17 sections, 528 checks (475 before). acct-sync on frozen inputs, the old tool and the new back to back: 101 outputs the same and 13 different, each of the 13 a fragment's (`plan`, its JSON, `wake`: a resume shows "-", its costs are null), as intended. `bring-back.mjs`'s list marks 12 closed fragments as partial and not resumed. At 17:14Z the day held 51 acct-sync and 122 crestore lines, none unparsable. |
| 2026-11-25 | P4, handoff-guard 0.2.4, installed in one burst 17:30:50–17:31:32Z | 182 tests pass (139 in 0.2.3). At 17:55Z the day held 19 handoff-guard files, one `session-start` line each from the reload, none unparsable; no hold or release in the field yet. The same burst unloaded the guard in 20 running sessions (next row). |
| 2026-11-25 | handoff-guard's install outage from 17:31Z, read in the plugin notices Claude Code writes into each transcript (the report's outages section) | The burst rewrote `hooks/hooks.json` in place. 20 running sessions read it half-written, as naming no hooks module, and unloaded the guard at 17:31:08–17:31:19Z; 3 more began while it was out. None got it back by itself, nor at a turn end. A `touch` of `hooks.json` at 20:42:20Z, its bytes unchanged, reloaded it: the first at 20:42:30Z, 10 within 2 minutes and 3 more by 21:27Z, with 10 take-up lines. The other 10 never got it back: 3 ended, and 7 idle ones were cut by the reset of 2026-11-26. Since then an install copies only the files that changed and never rewrites `hooks.json` in place. |
| 2026-11-25 | P5: the report, journal-report 0.1.0, its first run at 20:22Z, over the day | 20 tests pass. It read 11,786 lines and 66 sessions in 1.3 s. A rerun at 20:45Z read 12,441 lines and 69 sessions in 1.8 s and drafted 18 fix-list lines, with no address in its output and no path or full session id in its text. A hand check: its one Pack & Clear (174k) is the journal's one `clear-start` with `way: pack`, 174,441 tokens. |
| 2026-11-25 | P4, hub-guard 0.6.1 (the idle part's lines), read in its staging copy at 21:30–21:50Z; not installed | 147 tests pass, 0 fail, and the cold part is identical to 0.6.0's. A dry run of the install on the real folder changes exactly 5 files, `hooks.json` not among them. The install refuses `--go` on the real folder before 2026-11-30 18:17Z, when FR-152's AC8 window ends; it renames each file from a temporary copy beside it, `plugin.json` last. |
| 2026-11-26 | The host reset, read in the journal's gap and the transcripts (the report's outages section) | No journal line and no transcript entry from 08:59:41Z to 13:19:04Z; the System log reaches back only to 20:14Z. 55 sessions were cut, 15 of them hub workers. 32 came back on 2026-11-27 at 07:24–07:25Z exactly as crestore planned them: 16 from a pack, 12 from their own handoff, 4 resumed. 5 were left out as idle, 2 hub workers were respawned by their hub and 13 were not, and 3 never came back. Four short outages followed that evening, 19:54Z to 22:13Z, 5 to 29 minutes each with a boot in the System log; each cut one session, resumed by hand. |
| 2026-11-26 | crestore's restore at 14:06Z | Its run line: 32 offered and 32 started, but none came up. The VS Code extension became active only at 17:31:49Z and discarded 38 expired requests. crestore records "started" when a session is only queued: a row for the day-7 fix list. |
| 2026-11-27 | The restart: a boot at 06:41:47Z, then crestore's restore at 07:24:25Z | 32 started and 32 of 32 up: 28 from a handoff or a pack, 4 resumed; the extension spawned 32 and discarded none. The restart cut 1 session, left out after a dry run offered it. 33 sessions alive since 07:20Z, none without handoff-guard. |
| 2026-11-27 | acct-sync, a pack of a healed transcript: found 08:20Z, fixed in acct-sync 2026.11.27 at 09:20Z | A healed file holds its never-saved part after the saved part, and acct-sync read it in file order. 2 of the 9 restart packs written at 07:24Z said a finished turn still had a tool call with no result; 7 healed files had such a false open call, and 9 their prompts out of order. 2026.11.27 reads in conversation order only where a line names a parent that a later line holds, so a file in order costs nothing: 27 of 1,989 transcripts are reordered. Its tests pass: 23 synthetic checks, and packs of two healed copies, where the old tool fails 6; 46 outputs for 3 whole transcripts are unchanged. |
| 2026-11-27 | P5: journal-report 0.2.0, its check run at 09:07Z over 2026-11-25 to 2026-11-27 | 34 tests pass (20 in 0.1.0). It read 29,586 lines and 111 sessions in 5.8 s and drafted 37 fix-list lines; a rerun at 09:12Z read 29,881 lines and 117 sessions in 7 s. New: the outages, a plugin install's from the transcripts' notices and the host's from the boot times and the journal's gaps (6 in the range), and the day-7 checks. Those so far: 11 falls of Cache Keeper's 7-day figure, 8 of them a stale reading and 3 another login's; 7 cold re-reads with no hold before them, none of them typed; 31 hub-worker starts whose `continues` names a session last seen more than a day before (16 on 11-25, 15 on 11-26, none after the restart); 0 fragments begun since 2026-11-26, against 36 whole transcripts. Past its full-scan day the report does not read a transcript whole, so a later idle run gets no handoff-write time: the day-7 run reads with `--full-scan-until 2026-12-01`. |
| 2026-11-27 | acct-sync, records cut at U+2028 and U+2029: found 09:14Z, fixed in acct-sync 2026.11.27.2 at 09:57Z | Its line reader also ended a record at U+2028, U+2029 and a lone carriage return. A transcript can hold the first two raw, so such a record was dropped and its tool call read as open: 2 records in 1 file of 2,011 on disk. 2026.11.27.2 ends a record at a newline only. Its tests pass: 126 on lines, 23 on order, 20 on packs, and crestore's suite all passed. A pack of a copy of that file now ends with its last turn run to its end, where the old tool said 2 tool calls had no result; a newline-only count finds 7,393 calls and 7,393 results. |
| 2026-11-30 | P4: hub-guard's idle part, installed at 18:40Z in hub-guard 0.7.0, which is 0.6.1 plus FR-161 | Its first idle line came at 18:49:56Z. The report reads hub-guard's idle runs from its own lines since then, and from the transcripts before. |
| 2026-12-02 | P6: the day-7 report, journal-report 0.2.0 at 09:13Z over 2026-11-25 to 12-01, and its fix list ruled with the 13 rows found by hand | It read 201,100 journal lines and 4,054 MB of transcripts in 19.1 s; 452 sessions made a request. Section 9 drafted 43 lines: 15 defect, 16 check, 12 info. Ruled: 10 lines are tool defects, in 8 issues (handoff-guard #4790 to #4793, Cache Keeper #4794 and #4797, crestore #4795 and #4796); 7 are the report's own miscounts (#4798); 2 are fixed; 2 are FR-161's (#4573); 22 are not defects (two host outages, the account's spent usage limit, correct refusals and designed skips). Of the 13 rows found by hand, 3 are defects (crestore's two, in #4795 and #4796, and acct-sync's quote after a U+2028, #4799), 6 are fixed and 4 are FR-161's. Found on the way: a session's status line that stops unnoticed (#4794) let Cache Keeper 0.5.2's gate clear a warm 320k context on 12-01 at 21:41Z, against FR-161's AC4, which is reopened. |
| 2026-12-10 | P6: the day-14 report, journal-report 0.2.3 at 21:44Z over 2026-11-25 to 12-08 (`--full-scan-until 2026-12-01`), and its fix list ruled with the 16 rows found by hand. The read was due 12-09 at 09:13Z. Its one-shot schedule ended with the host restart of 12-08 19:00Z, so it ran 36.5 h late | It read 339,365 journal lines and 7,689 MB of transcripts in 29.9 s, and 754 sessions made a request. Section 9 drafted 51 lines: 12 defect, 24 check, 15 info. Ruled: 4 lines are new tool defects, each with its own issue (handoff-guard #4931, Cache Keeper #4932, hub-guard #4933 and #4934). 7 lines fall under day 7's issues (#4790 and #4792 to #4796). 2 are the report's own miscounts (#4936). 3 are fixed and 3 are FR-161's (#4573). 32 are not defects: host outages and a restart, spent usage limits, correct refusals and designed skips. Of the 16 rows found by hand, 1 is a new defect (#4935): acct-sync's restart pack, which missed the schedule of this very read. 3 more fall under day 7's issues (#4794 to #4796), 7 are fixed, 4 are FR-161's and 1 is not a defect. Of day 7's issues, #4791, #4792 and #4796 were closed as fixed, with field cases after their installs. #4790 stayed open, because no shell-written hub handoff came up to test its fix; #4794, because a status line that stopped inside a running turn went untold; and #4795, because no claude has started inside a woken session since its install. #4793 was re-scoped to a give-up for a run another tool kept, and to starts at a spent window |
| 2026-12-10 | AC5: a fresh scan of every day folder, journal-report 0.2.3 at 22:29Z over 2026-11-25 to 12-10 | It read 365,974 lines in 50.9 s, the excluded ones too, and its AC5 section found nothing: no e-mail or credential shape, no UUID or 8-hex value outside the fields that hold one, no free text, no field or event outside the contract. The 16 day folders hold 123 MiB, 3.0 to 17.5 MiB a day, 98 % of it the status line's. None is old enough to delete before 2026-12-26 (AC6). |

## Related

FR-8 (#780, crestore) · FR-136 (#3457, hub-guard) · FR-152 (#4290, the cold rotation; its `events.log` is the
model for this journal) · FR-161 (#4573, which took over this FR's fix-list rows on cold re-reads; its gate, its replay
and the journal lines they write are in
[`agent-hub.md` §12.6](../agent-hub.md#126-the-session-tools-no-re-read-a-pack-would-replace)) · Cache Keeper, the hold
for a person's cold prompt.
