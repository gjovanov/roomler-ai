// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-148 P4b-6 step 6a — the frame order (`rc-frame-order.ts`), pure: which
 * whole frames go on to the decoder, and when, now that each video channel has
 * an assembler of its own. And how a record's flags byte is read for it
 * (`rc-chunk-framing.ts`).
 *
 * The rules are the ruled ones (FR-148 P4b-6, §2.3): 1 a key frame is
 * admitted; 2 a referenced delta off the ordered channel is admitted; 3 one off
 * an unordered channel only if it follows the last frame handed over, else a
 * gap; 4 a discardable delta follows, waits for, or is dropped behind, the
 * frame before it; 5 a partial lost on an unordered channel is a gap only if it
 * was referenced. Rule 0 is the straggler rule, moved here from the one shared
 * assembler. The worker's half, with a fake decoder, is in
 * `rcDcWorkerDeadline.spec.ts`.
 */
import { describe, it, expect } from 'vitest'
import {
  createFrameOrder,
  ORDER_HOLD_FRAMES,
  ORDER_HOLD_MS,
  type FrameOrder,
  type OrderCounts,
} from '@/workers/rc-frame-order'
import { createChunkFraming, stripChunkPrefix, type AbandonedFrame } from '@/workers/rc-chunk-framing'
import { agentChunks, seeded, wireRecord } from './dcFrames'

type Kind = 'key' | 'ref' | 'disc'
type Lane = 'bytes' | 'deadline'

/** Frame `seq` as the order sees it. A discardable frame comes off
 *  `video-deadline` and every other off `video-bytes` unless `lane` says. Its
 *  item is its seq, so what is handed over reads as seqs. */
function f(seq: number, kind: Kind, lane: Lane = kind === 'disc' ? 'deadline' : 'bytes') {
  return { seq, key: kind === 'key', discardable: kind === 'disc', unordered: lane === 'deadline', item: seq }
}

/** A partial frame an assembler abandoned. */
function lostPart(seq: number, header: boolean, discardable = false): AbandonedFrame {
  return { seq, header, discardable, chunks: 1 }
}

function counts(c: Partial<OrderCounts> = {}): OrderCounts {
  return { gaps_unordered: 0, held: 0, late_discardable: 0, lost_discardable: 0, ...c }
}

/** An order with the switch on, as every session has it unless the browser set
 *  `roomler-rc-decode-recover=0`. */
function on(): FrameOrder<number> {
  const o = createFrameOrder<number>()
  o.setEnabled(true)
  return o
}

describe('FR-148 P4b-6 — the frame order, rule by rule', () => {
  it('rule 1: admits a key frame off either channel, and drops what it holds older than it', () => {
    const o = on()
    expect(o.frame(f(1, 'key', 'deadline'), 0)).toEqual({ outcome: 'admitted', handOver: [1] })
    expect(o.last).toBe(1)
    // 3 waits for 2, and 6 for 5.
    expect(o.frame(f(3, 'disc'), 10).outcome).toBe('held')
    expect(o.frame(f(6, 'disc'), 10).outcome).toBe('held')
    // Key frame 5: 3 can never follow now, and 6 follows 5 at once.
    expect(o.frame(f(5, 'key'), 20)).toEqual({ outcome: 'admitted', handOver: [5, 6] })
    expect(o.last).toBe(6)
    expect(o.counts()).toEqual(counts({ held: 2, late_discardable: 1 }))
  })

  it('rule 2: admits a referenced delta off the ordered channel whatever came before it', () => {
    const o = on()
    o.frame(f(1, 'key'), 0)
    // 2 and 3 never came: on video-deadline, discardable or lost. Every
    // referenced frame before 4 came on its own ordered, reliable channel.
    expect(o.frame(f(4, 'ref'), 0)).toEqual({ outcome: 'admitted', handOver: [4] })
    expect(o.counts()).toEqual(counts())
  })

  it('rule 3: a referenced delta off an unordered channel follows the last frame handed over, or is one gap, and what comes behind it waits for a key frame', () => {
    const o = on()
    // Nothing handed over yet: there is no chain for it to follow.
    expect(o.frame(f(1, 'ref', 'deadline'), 0)).toEqual({ outcome: 'refused', handOver: [] })
    o.frame(f(2, 'key', 'deadline'), 0)
    expect(o.frame(f(3, 'ref', 'deadline'), 0)).toEqual({ outcome: 'admitted', handOver: [3] })
    // 4 is lost whole: 5 does not follow 3.
    expect(o.frame(f(5, 'ref', 'deadline'), 0)).toEqual({ outcome: 'gap', handOver: [] })
    expect(o.last).toBe(3)
    // One gap: the deltas behind it are refused, and not counted again.
    expect(o.frame(f(6, 'ref', 'deadline'), 0)).toEqual({ outcome: 'refused', handOver: [] })
    expect(o.counts()).toEqual(counts({ gaps_unordered: 1 }))
    // A key frame mends the chain.
    expect(o.frame(f(7, 'key', 'deadline'), 0).outcome).toBe('admitted')
    expect(o.frame(f(8, 'ref', 'deadline'), 0)).toEqual({ outcome: 'admitted', handOver: [8] })
  })

  it('rule 4: a discardable delta follows the frame before it, or waits for it, and is dropped once a newer frame is handed over', () => {
    const o = on()
    o.frame(f(1, 'key'), 0)
    o.frame(f(2, 'ref'), 0)
    expect(o.frame(f(3, 'disc'), 0)).toEqual({ outcome: 'admitted', handOver: [3] })
    // 5 ahead of 4: it waits, and goes right behind it.
    expect(o.frame(f(5, 'disc'), 10)).toEqual({ outcome: 'held', handOver: [] })
    expect(o.frame(f(4, 'ref'), 20)).toEqual({ outcome: 'admitted', handOver: [4, 5] })
    // 7 comes after 8 went: late, and dropped.
    o.frame(f(6, 'ref'), 30)
    o.frame(f(8, 'ref'), 40)
    expect(o.frame(f(7, 'disc'), 50)).toEqual({ outcome: 'late', handOver: [] })
    expect(o.counts()).toEqual(counts({ held: 1, late_discardable: 1 }))
  })

  it('rule 5: a partial lost on an unordered channel is a gap only if it was referenced, by its header, or with none while no discardable frame has come', () => {
    const o = on()
    o.frame(f(1, 'key'), 0)
    // Its header says referenced: a gap.
    expect(o.lost(true, [lostPart(2, true)], 0)).toBe(true)
    // Its header says discardable: lost, and no gap.
    expect(o.lost(true, [lostPart(3, true, true)], 0)).toBe(false)
    // No header, and no discardable frame has come whole: read as referenced.
    expect(o.lost(true, [lostPart(4, false)], 0)).toBe(true)
    // A message nothing could place, with nothing held: the same.
    expect(o.lost(true, [], 0)).toBe(true)
    // Once one has come, an agent that marks frames sends only those there.
    expect(o.frame(f(9, 'disc'), 0).outcome).toBe('held')
    expect(o.lost(true, [lostPart(5, false)], 0)).toBe(false)
    expect(o.lost(true, [], 0)).toBe(false)
    // One referenced partial among discardable ones is a gap.
    expect(o.lost(true, [lostPart(6, true, true), lostPart(7, true)], 0)).toBe(true)
    // The ordered channel loses nothing it carries: a loss there is a gap, as R1 has it.
    expect(o.lost(false, [lostPart(8, true, true)], 0)).toBe(true)
    expect(o.counts()).toEqual(counts({ gaps_unordered: 4, held: 1, lost_discardable: 4 }))
  })

  it('rule 0: drops a frame no newer than the last handed over, asking nothing; one further back than the straggler window starts a new stream', () => {
    const o = on()
    o.frame(f(100, 'key'), 0)
    expect(o.frame(f(99, 'ref', 'deadline'), 0)).toEqual({ outcome: 'late', handOver: [] })
    expect(o.frame(f(100, 'ref'), 0)).toEqual({ outcome: 'late', handOver: [] })
    expect(o.frame(f(36, 'key'), 0)).toEqual({ outcome: 'late', handOver: [] })
    // 65 back: a sender whose counter restarted, as the assembler reads it.
    expect(o.frame(f(35, 'key'), 0)).toEqual({ outcome: 'admitted', handOver: [35] })
    // A loss behind the frames handed over costs nothing either.
    expect(o.lost(true, [lostPart(30, true)], 0)).toBe(false)
    expect(o.counts()).toEqual(counts())
  })

  it('with the switch off, rules 3 to 5 are off and nothing is counted; rules 0 to 2 hold', () => {
    const o = createFrameOrder<number>()
    expect(o.enabled).toBe(false)
    o.frame(f(1, 'key', 'deadline'), 0)
    // Rule 3 off: 3 does not follow 1 and is admitted, as before.
    expect(o.frame(f(3, 'ref', 'deadline'), 0)).toEqual({ outcome: 'admitted', handOver: [3] })
    // Rule 4 off: a discardable frame is a delta, admitted as it comes.
    expect(o.frame(f(5, 'disc'), 0)).toEqual({ outcome: 'admitted', handOver: [5] })
    // Rule 5 off: every loss asks, as before.
    expect(o.lost(true, [lostPart(6, true, true)], 0)).toBe(true)
    expect(o.lost(true, [], 0)).toBe(true)
    // Rule 0 holds either way.
    expect(o.frame(f(4, 'ref'), 0)).toEqual({ outcome: 'late', handOver: [] })
    expect(o.lost(true, [lostPart(2, true)], 0)).toBe(false)
    expect(o.counts()).toEqual(counts())
  })

  it('forgets the session on reset', () => {
    const o = on()
    o.frame(f(1, 'key'), 0)
    o.frame(f(3, 'disc'), 0)
    o.reset()
    expect(o.last).toBeNull()
    expect(o.counts()).toEqual(counts())
    expect(o.frame(f(2, 'ref', 'deadline'), 0).outcome).toBe('refused')
    expect(o.enabled).toBe(true)
  })
})

describe('FR-148 P4b-6 — the frame order, its cells', () => {
  it('cell 8: a discardable frame whose predecessor was a lost discardable frame is held, then dropped, never decoded', () => {
    const o = on()
    const handed: number[] = []
    const feed = (seq: number, kind: Kind, at: number) => {
      const v = o.frame(f(seq, kind), at)
      handed.push(...v.handOver)
      return v.outcome
    }
    feed(10, 'key', 0)
    // 11 is discardable and lost whole. 12 is discardable too, and rule 4 asks
    // for the frame just before it, not for its reference.
    expect(feed(12, 'disc', 5)).toBe('held')
    // 13 is handed over: 12 can no longer follow, and goes.
    expect(feed(13, 'ref', 10)).toBe('admitted')
    // The same with nothing newer coming: the bound drops it.
    expect(feed(15, 'disc', 20)).toBe('held')
    expect(o.lost(true, [lostPart(14, true, true)], 20 + ORDER_HOLD_MS + 1)).toBe(false)
    expect(handed).toEqual([10, 13])
    expect(o.counts()).toEqual(counts({ held: 2, late_discardable: 2, lost_discardable: 1 }))
  })

  /** A stream of `n` frames as an agent sends it, and as the two channels
   *  deliver it: `layered`, as 6d's encoder will make it (odd frames
   *  referenced, on `video-bytes`, which loses nothing and keeps order but
   *  now and then holds a frame back for a retransmit; even ones discardable,
   *  on `video-deadline`, which loses and reorders them); otherwise as an
   *  agent of today under `video_deadline = on` (every frame referenced, all
   *  on `video-deadline`). Every 30th frame is a key frame. */
  function play(seed: number, layered: boolean, n = 600) {
    const rnd = seeded(seed)
    const kinds: Kind[] = []
    type Arrival = { at: number; seq: number; lost?: 'part' }
    const arrivals: Arrival[] = []
    let bytesAt = 0
    for (let seq = 1; seq <= n; seq++) {
      const kind: Kind = seq % 30 === 1 ? 'key' : layered && seq % 2 === 0 ? 'disc' : 'ref'
      kinds[seq] = kind
      const sent = seq * 33
      if (layered && kind !== 'disc') {
        bytesAt = Math.max(bytesAt, sent + 2 + (rnd(8) === 0 ? 150 : rnd(30)))
        arrivals.push({ at: bytesAt, seq })
        continue
      }
      const fate = rnd(10)
      if (fate === 0) continue // lost whole
      arrivals.push({ at: sent + rnd(layered ? 200 : 40), seq, ...(fate === 1 ? { lost: 'part' as const } : {}) })
    }
    arrivals.sort((a, b) => a.at - b.at || a.seq - b.seq)
    const o = on()
    const handed: number[] = []
    for (const a of arrivals) {
      const kind = kinds[a.seq]!
      if (a.lost) {
        o.lost(true, [{ seq: a.seq, header: rnd(2) === 0, discardable: kind === 'disc', chunks: 1 }], a.at)
        continue
      }
      handed.push(...o.frame(f(a.seq, kind, layered && kind !== 'disc' ? 'bytes' : 'deadline'), a.at).handOver)
    }
    return { kinds, handed, counts: o.counts() }
  }

  it.each([0x1234, 0xbeef, 0x51ed, 0x2545f491])(
    'cell 8: by induction, hands no frame over while a referenced frame before it is missing (seed %i)',
    (seed) => {
      for (const layered of [true, false]) {
        const { kinds, handed, counts: c } = play(seed, layered)
        // Not vacuous: layered, every referenced frame and some discardable
        // ones go, some of those after a wait; unlayered, the chains between
        // the losses.
        expect(handed.length, `layered ${layered}: decoded`).toBeGreaterThan(layered ? 300 : 40)
        if (layered) expect(c.held, 'some waited').toBeGreaterThan(0)
        const before = new Set<number>()
        let prev = 0
        for (const h of handed) {
          // In order, never twice.
          expect(h, `layered ${layered}`).toBeGreaterThan(prev)
          prev = h
          // Every referenced frame from the last key frame up to it went first.
          let k = h
          while (kinds[k] !== 'key') k--
          for (let r = k; r < h; r++) {
            if (kinds[r] !== 'disc') expect(before.has(r), `layered ${layered}: ${h} without ${r}`).toBe(true)
          }
          before.add(h)
        }
      }
    },
  )

  it('cell 9: the hold is bounded: 300 ms and two frames, whichever comes first', () => {
    expect(ORDER_HOLD_MS).toBe(300)
    expect(ORDER_HOLD_FRAMES).toBe(2)
    // Time: 3 waits from 0 ms. At 300 ms it still goes behind 2.
    const a = on()
    a.frame(f(1, 'key'), 0)
    a.frame(f(3, 'disc'), 0)
    expect(a.frame(f(2, 'ref'), 300)).toEqual({ outcome: 'admitted', handOver: [2, 3] })
    // At 301 ms it has gone, whatever comes next.
    const b = on()
    b.frame(f(1, 'key'), 0)
    b.frame(f(3, 'disc'), 0)
    expect(b.frame(f(2, 'ref'), 301)).toEqual({ outcome: 'admitted', handOver: [2] })
    expect(b.counts()).toEqual(counts({ held: 1, late_discardable: 1 }))
    // Frames: a third frame to wait drops the one that has waited longest, at once.
    const c = on()
    c.frame(f(1, 'key'), 0)
    c.frame(f(3, 'disc'), 0)
    c.frame(f(5, 'disc'), 1)
    expect(c.frame(f(7, 'disc'), 2).outcome).toBe('held')
    expect(c.counts()).toEqual(counts({ held: 3, late_discardable: 1 }))
    expect(c.frame(f(2, 'ref'), 3)).toEqual({ outcome: 'admitted', handOver: [2] })
    expect(c.frame(f(4, 'ref'), 4)).toEqual({ outcome: 'admitted', handOver: [4, 5] })
    expect(c.frame(f(6, 'ref'), 5)).toEqual({ outcome: 'admitted', handOver: [6, 7] })
  })

  it('cell 11: records 0x00, 0x01, 0x02 and 0x03 read as delta, key, discardable delta, and key', () => {
    const st = createChunkFraming()
    const read = (seq: number, flags: number) => {
      const r = stripChunkPrefix(st, new Uint8Array(agentChunks(seq, wireRecord(flags, seq * 1_000, 4))[0]!))
      expect(r.payload).not.toBeNull()
      return [r.seq, r.key, r.discardable]
    }
    expect(read(1, 0x00)).toEqual([1, false, false])
    expect(read(2, 0x01)).toEqual([2, true, false])
    expect(read(3, 0x02)).toEqual([3, false, true])
    expect(read(4, 0x03)).toEqual([4, true, false])
    // A partial's bit comes from its header, when chunk 0 came: frames 1 to 3
    // each lose a chunk, and frame 4 completes over them.
    const lossy = createChunkFraming()
    const two = (seq: number, flags: number) => agentChunks(seq, wireRecord(flags, seq * 1_000, 20_000))
    stripChunkPrefix(lossy, new Uint8Array(two(1, 0x02)[0]!))
    stripChunkPrefix(lossy, new Uint8Array(two(2, 0x02)[1]!))
    stripChunkPrefix(lossy, new Uint8Array(two(3, 0x03)[0]!))
    const r = stripChunkPrefix(lossy, new Uint8Array(agentChunks(4, wireRecord(0x00, 4_000, 4))[0]!))
    expect(r.gap).toBe(true)
    expect([r.seq, r.key, r.discardable, r.chunks]).toEqual([4, false, false, 1])
    expect(r.abandoned).toEqual([
      { seq: 1, header: true, discardable: true, chunks: 1 },
      { seq: 2, header: false, discardable: false, chunks: 1 },
      { seq: 3, header: true, discardable: false, chunks: 1 },
    ])
  })

  it('cell 12: frame_seq across the wrap: rule 3 and rule 4 hold at 0xFFFFFFFF to 0', () => {
    // Rule 3: 0 follows 0xffffffff.
    const r3 = on()
    r3.frame(f(0xfffffffe, 'key', 'deadline'), 0)
    expect(r3.frame(f(0xffffffff, 'ref', 'deadline'), 0)).toEqual({ outcome: 'admitted', handOver: [0xffffffff] })
    expect(r3.frame(f(0, 'ref', 'deadline'), 0)).toEqual({ outcome: 'admitted', handOver: [0] })
    // And 1 does not, with 0 lost whole.
    const gap = on()
    gap.frame(f(0xffffffff, 'key', 'deadline'), 0)
    expect(gap.frame(f(1, 'ref', 'deadline'), 0)).toEqual({ outcome: 'gap', handOver: [] })
    // Rule 4: 0 waits for 0xffffffff, and goes right behind it.
    const r4 = on()
    r4.frame(f(0xfffffffe, 'key'), 0)
    expect(r4.frame(f(0, 'disc'), 0).outcome).toBe('held')
    expect(r4.frame(f(0xffffffff, 'ref'), 0)).toEqual({ outcome: 'admitted', handOver: [0xffffffff, 0] })
    // And 0xffffffff, after 1 went, is behind it.
    const late = on()
    late.frame(f(1, 'key'), 0)
    expect(late.frame(f(0xffffffff, 'disc'), 0)).toEqual({ outcome: 'late', handOver: [] })
  })
})

describe('FR-148 P4b-6 step 6b — the frame order on a restart in place', () => {
  it('cell 12: restart() drops what it holds as late_discardable, breaks the chain, keeps last so an older frame is still late, and keeps the counts and sawDiscardable', () => {
    const o = on()
    o.frame(f(1, 'key'), 0)
    o.frame(f(2, 'ref', 'deadline'), 0)
    // 4 and 5 wait for 3; a partial lost with its header gone counts as
    // discardable once discardable frames have come (rule 5).
    expect(o.frame(f(4, 'disc'), 10).outcome).toBe('held')
    expect(o.frame(f(5, 'disc'), 11).outcome).toBe('held')
    expect(o.lost(true, [lostPart(6, false)], 12)).toBe(false)
    const before = counts({ held: 2, lost_discardable: 1 })
    expect(o.counts()).toEqual(before)

    o.restart()
    expect(o.counts()).toEqual({ ...before, late_discardable: 2 })
    expect(o.last).toBe(2)
    expect(o.enabled).toBe(true)
    // The chain is broken: the delta that follows the last frame handed over
    // is refused until a key frame, and asks nothing (no new gap).
    expect(o.frame(f(3, 'ref', 'deadline'), 20)).toEqual({ outcome: 'refused', handOver: [] })
    // `last` stays: a frame no newer than it is late, so nothing older paints.
    expect(o.frame(f(2, 'disc'), 20)).toEqual({ outcome: 'late', handOver: [] })
    expect(o.frame(f(1, 'key'), 20)).toEqual({ outcome: 'late', handOver: [] })
    // Rule 5's inference stays: a headerless partial is still read as discardable.
    expect(o.lost(true, [lostPart(7, false)], 21)).toBe(false)
    // What it held is gone: the key frame that mends the chain hands over itself alone.
    expect(o.frame(f(8, 'key'), 22)).toEqual({ outcome: 'admitted', handOver: [8] })
    expect(o.frame(f(9, 'ref', 'deadline'), 23)).toEqual({ outcome: 'admitted', handOver: [9] })
    expect(o.counts()).toEqual({ ...before, late_discardable: 3, lost_discardable: 2 })
  })
})
