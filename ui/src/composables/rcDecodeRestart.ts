// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-148 P4b-6 step 6b — the media watchdog tells a decode stall from a dead
 * transport, and a decode stall restarts the viewer's decode path in place.
 *
 * Before 6b the watchdog re-created the session at its tenth frameless tick
 * whatever still moved, and a data-channel decoder that failed past R1's
 * budget took its path down to a `<video>` nothing fed. In the lab the
 * session was re-created every 31 to 38 s while the peer stayed connected and
 * `video-deadline` bytes kept arriving. A decode stall now restarts the decode
 * path in place (the worker's `restart-decode`), which keeps the peer, the
 * consent and the input channel. A dead transport is re-created, as before.
 *
 * ```
 * tick 6 ─▶ probe (rc:keyframe)
 * tick 10 ─┬─ transport ─▶ re-create (scheduleReconnect, FR-93's ladder)
 *          └─ decode ────▶ restart 1 ─2 s─▶ restart 2 ─4 s─▶ restart 3 ─8 s─▶ end
 *                           │ a frame out: reset          │
 *                           └ turns transport: re-create  └ fed each time: verdict, else re-create
 * ```
 *
 * - `decode`: no frame out, bytes moving, the peer `connected`, `control` open.
 *   Any other stall is `transport`. A frame out, or the agent having said why
 *   there are none (`rc:media-unavailable`, a consent wait), is no stall, as
 *   for `nextStallTicks`.
 * - The end, 8 s after the third restart with still no frame out: the codec
 *   verdict if each restart was fed a whole key frame (the worker's whole key
 *   frame count rose after it), else the re-create: none fed (R-24b) or a mixed
 *   run (R-25). Every stall ends, about 24 s from its first stalled tick.
 * - A decoder error after the first frame restarts on the same ladder: at
 *   once when no restart came in the last 2 s, else at the ladder's next step.
 *
 * Pure: no Vue, no WebCodecs and no clock of its own. The composable's
 * watchdog and its worker messages call it; `nextStallAction` stays the base.
 */

export type StallClass = 'none' | 'decode' | 'transport'

/** What one watchdog tick reads. */
export interface StallSignals {
  /** A frame came out since the last tick (`mediaAdvanced`). */
  advanced: boolean
  /** The worker's byte count grew lately (`bytesMoving`). */
  bytesAdvanced: boolean
  pcState: string | null
  controlOpen: boolean
  /** `rc:media-unavailable`, or a consent wait (`agentIsWaiting`). */
  agentSaidNoPixels: boolean
}

export function classifyStall(s: StallSignals): StallClass {
  if (s.advanced || s.agentSaidNoPixels) return 'none'
  return s.bytesAdvanced && s.pcState === 'connected' && s.controlOpen ? 'decode' : 'transport'
}

/** Bytes move while the worker's count grew within this window. The worker
 *  reports its count on a chunk, a second apart at most, so a tick-to-tick
 *  compare would read a late report as a stop. */
export const STALL_BYTES_FRESH_MS = 3_000

export function bytesMoving(grewAtMs: number | null, nowMs: number): boolean {
  return grewAtMs !== null && nowMs - grewAtMs <= STALL_BYTES_FRESH_MS
}

/** The worker's whole key frame counts, `[video-bytes, video-deadline]`,
 *  summed; null for anything else (an unframed session counts none). */
export function kfWholeSum(v: unknown): number | null {
  if (!Array.isArray(v) || v.length !== 2) return null
  if (!v.every((n) => typeof n === 'number' && Number.isInteger(n) && n >= 0)) return null
  return v[0] + v[1]
}

/** The wait after each restart: the next restart, or after the last, the end. */
export const DECODE_RESTART_WAITS_MS: readonly number[] = [2_000, 4_000, 8_000]
/** Restarts never come closer than this, a ladder reset between or not: a
 *  stream that fails every new decoder at once asks one key frame per step. */
const DECODE_RESTART_MIN_GAP_MS = DECODE_RESTART_WAITS_MS[0]!

export type RestartWhy = 'error' | 'stall'

export type DecodeRestartStep =
  | { do: 'none' }
  | { do: 'probe' }
  | { do: 'restart'; attempt: number; why: RestartWhy }
  /** The session is re-created: a transport stall, or a ladder that ended
   *  with `fed` of its `restarts` fed a whole key frame. */
  | { do: 'recreate'; restarts: number; fed: number }
  /** The codec verdict: ban the transport for the cell and renegotiate. */
  | { do: 'verdict' }

export interface DecodeRestartLadder {
  /** One watchdog tick. `base` is `nextStallAction`'s answer. */
  tick(nowMs: number, cls: StallClass, base: 'none' | 'probe' | 'reconnect'): DecodeRestartStep
  /** The decoder failed after the first frame. */
  error(nowMs: number): DecodeRestartStep
  /** The worker's `decode-restarted`, with its whole key frame count summed.
   *  The why of the restart it answers; null when none was asked. */
  restarted(kfSum: number | null): RestartWhy | null
  /** A stats window's whole key frame count summed. */
  noteKf(kfSum: number | null): void
  /** The decode path stopped: forget everything. */
  clear(): void
  /** Restarts in the ladder in progress; 0 when there is none. */
  readonly attempts: number
}

export function createDecodeRestartLadder(): DecodeRestartLadder {
  let attempts = 0
  let nextAt = 0
  // The stall ended (re-create or verdict); nothing more until a reset.
  let ended = false
  // Per answered restart of this ladder: a whole key frame came after it.
  let fed: boolean[] = []
  // The newest answer's count, which the next reading is compared with.
  let base: number | null = null
  // Posts of this ladder not yet answered, and of earlier ones.
  let unanswered = 0
  let strays = 0
  // Every post's why, oldest first, answered or not.
  let whys: RestartWhy[] = []
  let lastRestartAt: number | null = null
  let pendingError = false

  const credit = (kfSum: number | null) => {
    if (fed.length > 0 && base !== null && kfSum !== null && kfSum > base) fed[fed.length - 1] = true
  }
  const reset = () => {
    strays += unanswered
    unanswered = 0
    attempts = 0
    ended = false
    fed = []
    base = null
  }
  const restart = (nowMs: number, why: RestartWhy): DecodeRestartStep => {
    attempts++
    unanswered++
    whys.push(why)
    lastRestartAt = nowMs
    nextAt = nowMs + DECODE_RESTART_WAITS_MS[attempts - 1]!
    pendingError = false
    return { do: 'restart', attempt: attempts, why }
  }
  const end = (step: DecodeRestartStep): DecodeRestartStep => {
    attempts = 0
    ended = true
    pendingError = false
    return step
  }
  const spaced = (nowMs: number) => lastRestartAt === null || nowMs - lastRestartAt >= DECODE_RESTART_MIN_GAP_MS

  return {
    tick(nowMs, cls, baseAction) {
      if (cls === 'none') reset()
      if (ended) return { do: 'none' }
      if (attempts > 0) {
        if (cls === 'transport') return end({ do: 'recreate', restarts: attempts, fed: fed.filter(Boolean).length })
        if (nowMs < nextAt) return baseAction === 'probe' ? { do: 'probe' } : { do: 'none' }
        if (attempts < DECODE_RESTART_WAITS_MS.length) return restart(nowMs, pendingError ? 'error' : 'stall')
        const allFed = fed.length === attempts && fed.every(Boolean)
        return end(allFed ? { do: 'verdict' } : { do: 'recreate', restarts: attempts, fed: fed.filter(Boolean).length })
      }
      if (pendingError && spaced(nowMs)) return restart(nowMs, 'error')
      if (baseAction === 'reconnect' && cls === 'decode') return spaced(nowMs) ? restart(nowMs, 'stall') : { do: 'none' }
      if (baseAction === 'reconnect') return end({ do: 'recreate', restarts: 0, fed: 0 })
      return baseAction === 'probe' ? { do: 'probe' } : { do: 'none' }
    },
    error(nowMs) {
      if (ended) return { do: 'none' }
      if (attempts > 0 || !spaced(nowMs)) {
        pendingError = true
        return { do: 'none' }
      }
      return restart(nowMs, 'error')
    },
    restarted(kfSum) {
      const why = whys.shift()
      if (why === undefined) return null
      if (strays > 0) {
        strays--
        return why
      }
      if (unanswered === 0) return why
      unanswered--
      credit(kfSum)
      fed.push(false)
      base = kfSum
      return why
    },
    noteKf(kfSum) {
      credit(kfSum)
    },
    clear() {
      reset()
      strays = 0
      whys = []
      lastRestartAt = null
      pendingError = false
    },
    get attempts() {
      return attempts
    },
  }
}
