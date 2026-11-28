// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-148 P4b-6 step 6a — the frame order: which whole frames go on to the
 * decoder, and in what order, now that each video channel has an assembler of
 * its own (`rc-chunk-framing.ts`).
 *
 * The viewer reads two channels: `video-bytes`, reliable and ordered, and
 * `video-deadline`, unordered with no retransmits. Until P4b-6 both fed one
 * assembler, which gave the decoder every frame it completed. In the lab under
 * `video_deadline = on` that failed in a chain: a frame lost whole on
 * `video-deadline` was never seen as a gap, the deltas behind it were decoded
 * against a reference that never came, the decoder failed past R1's budget, and
 * the session was re-created every 31 to 38 s. And one assembler for two
 * channels abandoned a reference still crossing `video-bytes` when a newer frame
 * completed on `video-deadline` (FR-148 P4b-6).
 *
 * This module sits between the assemblers and the leading-delta gate. It never
 * hands the decoder a referenced frame out of order, and holds a discardable
 * frame (one nothing predicts from, bit 1 of the record's flags) briefly for
 * the frame before it:
 *
 * ```
 * video-bytes    ─▶ assembler ─┐
 *                              ├─▶ frame order ─▶ gate ─▶ backlog shed ─▶ decoder
 * video-deadline ─▶ assembler ─┘
 * ```
 *
 * 0. A frame no newer than the last frame handed over is late: dropped, and
 *    nothing asked. This is the one assembler's straggler rule, moved here with
 *    the same window (`STRAGGLER_WINDOW`): a frame further back than it reads
 *    as a new stream, a sender whose counter restarted, so a switch between
 *    the channels must not leave the old one that far behind. A partial lost
 *    behind the last frame handed over is no gap either.
 * 1. A key frame is admitted. What is held older than it is dropped.
 * 2. A referenced delta from the ordered channel is admitted: every referenced
 *    frame before it came on the same ordered, reliable channel.
 * 3. A referenced delta from an unordered channel is admitted only if its
 *    `frame_seq` directly follows the last frame handed over. Otherwise it is a
 *    gap: the worker closes the gate and asks for one key frame. The deltas
 *    behind it are refused, and wait as at the gate, until a key frame mends the
 *    chain. Only an agent that sends referenced frames on `video-deadline`, one
 *    of today under `on`, which runs on lab devices alone, meets this rule.
 * 4. A discardable delta is admitted if the last frame handed over is the one
 *    just before it; dropped if a newer frame has been handed over; otherwise
 *    held, at most `ORDER_HOLD_MS` and at most `ORDER_HOLD_FRAMES` frames, until
 *    the frame before it is handed over.
 * 5. A partial frame an assembler abandoned on an unordered channel is a gap
 *    only if it was referenced: its header said so, or its header never came and
 *    no discardable frame has arrived whole this session (an agent that marks
 *    discardable frames sends nothing else there). A loss on the ordered channel
 *    is a gap, as R1 had it; a loss behind the last frame handed over is none.
 * 6. Then the gate, the backlog shed and the decoder, as before: the worker's.
 *
 * ⚠️ "The last frame handed over" is this module's own record, set in the call
 * that hands the frame over. Never the decoder's output: a pipelined
 * decoder's output lags its input, and a rule keyed on it would read every
 * frame as a gap.
 *
 * ⚠️ Rule 4 never admits a frame while a referenced frame before it is missing,
 * by induction: it admits a frame only right behind the frame before it,
 * and that one was admitted by a rule that holds the same. Its cost is only
 * needless drops: a discardable frame whose predecessor was a lost discardable
 * frame waits, then goes, though its own reference was decoded.
 *
 * With `roomler-rc-decode-recover=0` (`setEnabled(false)`), rules 3 to 5 are
 * off, as on master: a delta is admitted as it completes, a discardable one too
 * (a viewer that reads bit 0 alone decodes it as a delta), and every loss asks
 * for a key frame while the gate stays open. Rules 0 to 2 hold either way:
 * order across the channels is this module's job alone. Nothing is counted.
 *
 * Pure: no WebCodecs, no clock of its own (the caller passes the time), and
 * the frame it holds is the caller's, untouched.
 */

import { STRAGGLER_WINDOW, isNewer, type AbandonedFrame } from './rc-chunk-framing'

/** Rule 4: a discardable frame waits this long, at most, for the frame before
 *  it. Longer, and it would paint a picture older than the frames around it. */
export const ORDER_HOLD_MS = 300
/** Rule 4: this many discardable frames wait at once, at most. A third drops
 *  the one that has waited longest. */
export const ORDER_HOLD_FRAMES = 2

/** A whole frame off one channel's assembler. `item` is what the caller hands
 *  the decoder; the order only keeps it while it waits. */
export interface OrderFrame<T> {
  seq: number
  /** Bit 0 of the record's flags. */
  key: boolean
  /** Bit 1 of the record's flags; never with `key`. */
  discardable: boolean
  /** Off `video-deadline`, the unordered channel. */
  unordered: boolean
  item: T
}

/** What became of the frame just given:
 *  - `admitted`: it is first in `handOver`;
 *  - `held`: rule 4 keeps it, and a later call hands it over or drops it;
 *  - `late`: rule 0 or rule 4 dropped it, and nothing is asked;
 *  - `gap`: rule 3 found the chain broken here: close the gate, ask for a key
 *    frame, and drop this frame as the gate drops a delta;
 *  - `refused`: rule 3, with the chain already broken: drop it as the gate
 *    drops a delta. */
export type OrderOutcome = 'admitted' | 'held' | 'late' | 'gap' | 'refused'

export interface OrderVerdict<T> {
  outcome: OrderOutcome
  /** Hand these to the gate and the decoder now, in this order: the frame just
   *  given when admitted, then any held frame that follows it. */
  handOver: T[]
}

/** The order's counts from the session's start, on the worker's stats and on
 *  `rc:decodestat` as `order` (with the switch on alone). */
export interface OrderCounts {
  /** Gaps found on an unordered channel: a referenced delta there that did not
   *  follow the last frame handed over while the chain was whole (rule 3), and
   *  a message whose abandoned partials there were read as referenced (rule 5). */
  gaps_unordered: number
  /** Discardable frames that waited (rule 4). */
  held: number
  /** Discardable frames that came whole and were never handed over: a newer
   *  frame went first, or the hold's bound dropped them. */
  late_discardable: number
  /** Partials abandoned and read as discardable: lost in part (rule 5). */
  lost_discardable: number
}

export interface FrameOrder<T> {
  /** The session's switch, `roomler-rc-decode-recover`. Sticky like the
   *  worker's other session flags; off until the page says otherwise. */
  setEnabled(on: boolean): void
  readonly enabled: boolean
  /** `frame_seq` of the last frame handed over; null before the first. */
  readonly last: number | null
  /** A whole frame. `nowMs` dates it for the hold's bound. */
  frame(f: OrderFrame<T>, nowMs: number): OrderVerdict<T>
  /** An assembler raised `gap` on a message off `unordered` or not, having
   *  abandoned `frames` (none when the message could not be placed at all).
   *  True: it is a gap, so the worker asks for a key frame, and with the switch
   *  on closes the gate. False: no frame anyone needs was lost (rules 0, 5). */
  lost(unordered: boolean, frames: readonly AbandonedFrame[], nowMs: number): boolean
  counts(): OrderCounts
  /** A new session: nothing handed over, nothing held, nothing counted. */
  reset(): void
  /** FR-148 P4b-6 step 6b — the decode path restarts in place: what is held
   *  is dropped, each counted in `late_discardable`, and the chain is broken
   *  until a key frame. `last` stays, so a frame no newer than one already
   *  handed over is still late and a restart never paints an older picture;
   *  the switch, rule 5's inference and the counts stay the session's. */
  restart(): void
}

interface Held<T> {
  seq: number
  at: number
  item: T
}

function zero(): OrderCounts {
  return { gaps_unordered: 0, held: 0, late_discardable: 0, lost_discardable: 0 }
}

export function createFrameOrder<T>(): FrameOrder<T> {
  let enabled = false
  let last: number | null = null
  // The chain from the last key frame is broken: at the start, and from a gap
  // to the next key frame. Rule 3 refuses while it is, without counting again.
  let broken = true
  // A discardable frame has arrived whole this session (rule 5's inference).
  let sawDiscardable = false
  // Oldest first: the order they began to wait in.
  let held: Held<T>[] = []
  let counts = zero()

  /** `seq` comes right after the last frame handed over, across the wrap. */
  const follows = (seq: number) => last !== null && seq === ((last + 1) >>> 0)
  /** Rule 0: `seq` is no newer than the last frame handed over, and within the
   *  window; one further back reads as a new stream. */
  const behind = (seq: number) =>
    last !== null && !isNewer(seq, last) && ((last - seq) >>> 0) <= STRAGGLER_WINDOW

  /** Rule 4's time bound. */
  function expire(nowMs: number): void {
    if (held.length === 0) return
    const keep = held.filter((h) => nowMs - h.at <= ORDER_HOLD_MS)
    counts.late_discardable += held.length - keep.length
    held = keep
  }

  /** Hand `seq` over, then each held frame that follows, in order; then drop
   *  what is held and can follow no more (rules 1 and 4). */
  function handOver(seq: number, item: T): T[] {
    const out = [item]
    last = seq
    for (;;) {
      const i = held.findIndex((h) => follows(h.seq))
      if (i < 0) break
      const [next] = held.splice(i, 1)
      out.push(next!.item)
      last = next!.seq
    }
    const keep = held.filter((h) => isNewer(h.seq, last!))
    counts.late_discardable += held.length - keep.length
    held = keep
    return out
  }

  return {
    setEnabled(on: boolean): void {
      enabled = on
    },
    get enabled() {
      return enabled
    },
    get last() {
      return last
    },
    frame(f: OrderFrame<T>, nowMs: number): OrderVerdict<T> {
      expire(nowMs)
      const discardable = enabled && f.discardable && !f.key
      if (behind(f.seq)) {
        if (discardable) counts.late_discardable++
        return { outcome: 'late', handOver: [] }
      }
      if (f.key) {
        broken = false
        return { outcome: 'admitted', handOver: handOver(f.seq, f.item) }
      }
      if (!enabled || (!discardable && !f.unordered)) {
        return { outcome: 'admitted', handOver: handOver(f.seq, f.item) }
      }
      if (discardable) {
        sawDiscardable = true
        if (follows(f.seq)) return { outcome: 'admitted', handOver: handOver(f.seq, f.item) }
        if (held.some((h) => h.seq === f.seq)) return { outcome: 'late', handOver: [] }
        held.push({ seq: f.seq, at: nowMs, item: f.item })
        counts.held++
        if (held.length > ORDER_HOLD_FRAMES) {
          held.shift()
          counts.late_discardable++
        }
        return { outcome: 'held', handOver: [] }
      }
      // Rule 3.
      if (!broken && follows(f.seq)) return { outcome: 'admitted', handOver: handOver(f.seq, f.item) }
      if (broken) return { outcome: 'refused', handOver: [] }
      broken = true
      counts.gaps_unordered++
      return { outcome: 'gap', handOver: [] }
    },
    lost(unordered: boolean, frames: readonly AbandonedFrame[], nowMs: number): boolean {
      expire(nowMs)
      // A message nothing could place: what it carried is unknown, as for a
      // partial whose header never came.
      let gap = frames.length === 0 && !(enabled && unordered && sawDiscardable)
      for (const p of frames) {
        const discardable = enabled && (p.header ? p.discardable : unordered && sawDiscardable)
        if (discardable) counts.lost_discardable++
        if (behind(p.seq)) continue
        if (discardable && unordered) continue
        gap = true
      }
      if (gap && enabled) {
        broken = true
        if (unordered) counts.gaps_unordered++
      }
      return gap
    },
    counts(): OrderCounts {
      return { ...counts }
    },
    reset(): void {
      last = null
      broken = true
      sawDiscardable = false
      held = []
      counts = zero()
    },
    restart(): void {
      counts.late_discardable += held.length
      held = []
      broken = true
    },
  }
}
