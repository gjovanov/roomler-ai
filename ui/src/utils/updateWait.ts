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

/** The deadlines the push dialogs offer, or none while the server's switch
 *  is off (`features.update_wait`).
 *
 *  The seam: no deadline is offered, as before P2a. */
export function deadlineChoices(_offered: boolean): DeadlineChoice[] {
  return []
}

/** The deadline a push dialog opens on.
 *
 *  The seam: at once, as before P2a. */
export function defaultDeadline(_offered: boolean): number {
  return 0
}

/** One target's line in a push's result, after the device's name.
 *
 *  The seam: nothing per target, as before P2a. */
export function pushLine(_r: PushResult): string {
  return ''
}

/** What a dashboard keeps of one target's result until a word names its
 *  push, or `null` for a result that reached no device.
 *
 *  The seam: nothing is kept, as before P2a. */
export function sentPush(_r: PushResult, _nowMs: number): SentPush | null {
  return null
}

/** The row's marker for a push, from the device's word and the push this
 *  dashboard sent it, or `null` when there is nothing to show.
 *
 *  The seam: no marker, as before P2a. */
export function pushChip(
  _word: UpdateWaitWord | null | undefined,
  _sent: SentPush | null | undefined,
  _nowMs: number,
): PushChip | null {
  return null
}
