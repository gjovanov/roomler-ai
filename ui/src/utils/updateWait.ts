// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-156 P2a — an update push's deadline, and what each device says about
 * the push it answers.
 *
 * An operator's push carries a deadline: how long the device may wait for its
 * live work to end before it installs (`0` is at once). The server resolves
 * it (900 s when the body names none, at most 7 h, and 0 while
 * `rc.update_wait` is off) and says, for each target, whether the device
 * waits (`waits`: it advertises `update-wait`, from FR-156 P2b) and which
 * push its report will name (`push_id`).
 *
 * The device reports the push as a word on its caps,
 * `capabilities.update_wait`: the push it answers, its state, what it waits
 * for in its own words, until when, and the version. From a push's time
 * until a word that names that push arrives, the row reads "sent, no answer
 * yet", never "waiting" on the strength of `waits` alone. That also covers a
 * control socket that reads green while the device is offline.
 *
 * Mirrors `UpdateWaitWord` (crates/remote_control). A state this page does
 * not know is shown as the device's own word, never as an error.
 */
import { refusalShort } from '@/utils/updateRefusal'

/** `AgentCaps.update_wait` (crates/remote_control/src/models.rs). */
export interface UpdateWaitWord {
  /** The push it answers: the `push_id` its frame carried. */
  push_id?: string
  /** `waiting` · `installing` · `up_to_date` · `done` · `dropped`, and only
   *  ever added to. */
  state?: string
  /** While waiting: what for, in the device's own words. */
  waits_for?: string[]
  /** While waiting: when the deadline passes, unix seconds. */
  until_unix?: number
  /** The release the push installs, or the one the device is already on. */
  version?: string
}

/** One target's answer from either push route (`TriggerUpdateResult`). */
export interface PushResult {
  agent_id: string
  delivered: boolean
  /** The device waits for its live work: delivered, and it advertises
   *  `update-wait`. Not that it IS waiting: only its word says that. */
  waits?: boolean
  /** Set when delivered: the id its word will name. */
  push_id?: string
  /** Set when delivered: the deadline the frame carried, in seconds. */
  deadline_secs?: number
  refused?: string
  refused_code?: string
}

/** A push this dashboard sent, kept until a word names it. */
export interface SentPush {
  push_id: string
  waits: boolean
  deadline_secs: number
  sent_at_ms: number
}

export interface DeadlineChoice {
  title: string
  value: number
}

/** What a row shows of a push: a marker beside presence. */
export interface PushChip {
  text: string
  color: 'info' | 'warning' | 'success'
  tooltip: string
}

/** The deadline a push names when the operator names none (Decision 12). */
export const DEFAULT_DEADLINE_SECS = 900
/** The longest deadline a push may carry: the server clamps to it. */
export const MAX_DEADLINE_SECS = 7 * 3600
/** How long a row says that a device which does not wait installs at once:
 *  after that, its version says what happened. */
export const AT_ONCE_SHOWN_MS = 10 * 60_000
/** How long past a push's deadline a page keeps reading the rows for its
 *  word: a device that waited until then installs, and says so in a later
 *  heartbeat. */
export const FOLLOW_PAST_DEADLINE_MS = 15 * 60_000

/** The states after which a push asks nothing more of the page. */
const ENDED = ['up_to_date', 'done', 'dropped']

/** What the dialogs offer: at once, then 15 min (the default) up to 7 h. */
const CHOICES = [0, 15 * 60, 30 * 60, 3600, 2 * 3600, 4 * 3600, MAX_DEADLINE_SECS]

/** "now", "15 min", "1 h", "1 h 30 min". */
export function deadlineText(secs: number): string {
  if (secs <= 0) return 'now'
  if (secs < 3600) return `${Math.max(1, Math.round(secs / 60))} min`
  const h = Math.floor(secs / 3600)
  const min = Math.round((secs % 3600) / 60)
  return min > 0 ? `${h} h ${min} min` : `${h} h`
}

/** The deadlines the push dialogs offer, or none while the server's switch
 *  is off (`features.update_wait`, which fails closed). */
export function deadlineChoices(offered: boolean): DeadlineChoice[] {
  if (!offered) return []
  return CHOICES.map((value) => ({
    value,
    title:
      value === 0
        ? 'Now: install at once'
        : value === DEFAULT_DEADLINE_SECS
          ? `${deadlineText(value)} (default)`
          : deadlineText(value),
  }))
}

/** The deadline a push dialog opens on: 15 min, or at once while the
 *  server offers no deadline. */
export function defaultDeadline(offered: boolean): number {
  return offered ? DEFAULT_DEADLINE_SECS : 0
}

/** One target's line in a push's result, after the device's name. */
export function pushLine(r: PushResult): string {
  if (r.refused_code || r.refused) return `not updated from here: ${refusalShort(r.refused_code)}`
  if (!r.delivered) return 'offline: it updates on its next periodic check'
  if (!r.waits) return 'installs at once: its roomlerd does not wait for live work'
  const secs = r.deadline_secs ?? DEFAULT_DEADLINE_SECS
  if (secs <= 0) return 'installs now'
  return `waits up to ${deadlineText(secs)} for its live work to end, then installs`
}

/** What a dashboard keeps of one target's result until a word names its
 *  push, or `null` for a result that reached no device. */
export function sentPush(r: PushResult, nowMs: number): SentPush | null {
  if (!r.delivered || !r.push_id) return null
  return {
    push_id: r.push_id,
    waits: !!r.waits,
    deadline_secs: r.deadline_secs ?? 0,
    sent_at_ms: nowMs,
  }
}

/** Whether a page that sent this push should read the rows again for it: for
 *  a device that waits, until its word reaches an end (up to date, done,
 *  dropped) or the push's deadline is `FOLLOW_PAST_DEADLINE_MS` past; for one
 *  that installs at once, while its row says so. */
export function pushFollowed(
  word: UpdateWaitWord | null | undefined,
  sent: SentPush | null | undefined,
  nowMs: number,
): boolean {
  if (!sent) return false
  const age = nowMs - sent.sent_at_ms
  if (!sent.waits) return age < AT_ONCE_SHOWN_MS
  if (age > sent.deadline_secs * 1000 + FOLLOW_PAST_DEADLINE_MS) return false
  if (!word?.push_id || word.push_id !== sent.push_id) return true
  return !ENDED.includes(word.state ?? '')
}

/** A version as a person reads it: a tag's `agent-v` or `v` taken off. */
function shown(version: string | undefined): string {
  return (version ?? '').trim().replace(/^agent-v/, '').replace(/^v(?=\d)/, '')
}

/** "14:05", a deadline's time on this browser's clock. */
function clock(unix: number): string {
  return new Date(unix * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
}

/** The row's marker for a push, from the device's word and the push this
 *  dashboard sent it, or `null` when there is nothing to show.
 *
 *  - A push sent from here that no word names yet: "sent, no answer yet",
 *    or, for a device that does not wait, that it installs at once (for
 *    `AT_ONCE_SHOWN_MS`).
 *  - A word: a wait, an install or a dropped push, whichever push it
 *    answers. "Up to date", "updated" and a state this page does not know
 *    only for the push this dashboard sent: past that, the version says it. */
export function pushChip(
  word: UpdateWaitWord | null | undefined,
  sent: SentPush | null | undefined,
  nowMs: number,
): PushChip | null {
  const answers = !!sent && !!word?.push_id && word.push_id === sent.push_id
  if (sent && !answers) {
    if (sent.waits) {
      return {
        text: 'update sent, no answer yet',
        color: 'info',
        tooltip:
          'The update was sent to this device. It says in a later heartbeat whether it waits ' +
          'or installs; until its word names this update, nothing more is known. A device ' +
          'whose control connection is down never answers.',
      }
    }
    if (nowMs - sent.sent_at_ms < AT_ONCE_SHOWN_MS) {
      return {
        text: 'update sent: installs at once',
        color: 'info',
        tooltip:
          "This device's roomlerd does not wait for live work: it installs a pushed update " +
          'at once, and a remote session on it drops while it restarts.',
      }
    }
  }
  const state = word?.state
  if (!word || !state) return null
  const version = shown(word.version)
  const to = version ? ` to ${version}` : ''
  switch (state) {
    case 'waiting': {
      const what = (word.waits_for ?? []).filter((w) => w)
      const until = word.until_unix ? clock(word.until_unix) : ''
      return {
        text: until ? `update waits until ${until}` : 'update waits',
        color: 'warning',
        tooltip:
          `The update${to} waits for ${what.length > 0 ? what.join(', ') : 'live work'} to end` +
          (until ? `, and installs at ${until} at the latest.` : '.'),
      }
    }
    case 'installing':
      return {
        text: version ? `installing ${version}` : 'installing',
        color: 'info',
        tooltip: `The device is installing the update${to}; it restarts when it is done.`,
      }
    case 'dropped':
      return {
        text: 'update dropped',
        color: 'warning',
        tooltip: 'The device will not act on this update: auto-update is off on it, or the check or download it asked for failed. Push again when the device can reach the update feed.',
      }
    case 'up_to_date':
      return answers
        ? {
            text: version ? `up to date (${version})` : 'up to date',
            color: 'success',
            tooltip: 'The device already runs the release the update named.',
          }
        : null
    case 'done':
      return answers
        ? {
            text: version ? `updated to ${version}` : 'updated',
            color: 'success',
            tooltip: `The device installed the update${to}.`,
          }
        : null
    default:
      return answers
        ? {
            text: `update: ${state}`,
            color: 'info',
            tooltip: `The device says "${state}" about this update.`,
          }
        : null
  }
}
