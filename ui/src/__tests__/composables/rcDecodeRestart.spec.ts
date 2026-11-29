// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-148 P4b-6 step 6b — the media watchdog's two verdicts and the ladder of
// restarts in place (`rcDecodeRestart.ts`), pure: what a stalled tick is, when
// the decode path restarts, and how every stall ends. The watchdog's base
// decision is the real `nextStallAction`. The same cells through the real
// composable are in `useRemoteControl.decodeRestart.spec.ts`.
import { describe, expect, it } from 'vitest'
import {
  DECODE_RESTART_WAITS_MS,
  STALL_BYTES_FRESH_MS,
  bytesMoving,
  classifyStall,
  createDecodeRestartLadder,
  kfWholeSum,
  type DecodeRestartStep,
  type StallClass,
  type StallSignals,
} from '@/composables/rcDecodeRestart'
import { RC_STALL_FAIL_TICKS, RC_STALL_PROBE_TICKS, nextStallAction } from '@/composables/useRemoteControl'

/** A decode stall's readings: no frame out, bytes moving, the peer connected,
 *  `control` open, and nothing said by the agent. */
const STALLED: StallSignals = {
  advanced: false,
  bytesAdvanced: true,
  pcState: 'connected',
  controlOpen: true,
  agentSaidNoPixels: false,
}

describe('FR-148 P4b-6 step 6b — the watchdog tells a decode stall from a dead transport', () => {
  it('cell 1: classifyStall: bytes moving, pc connected, control open, no frames → decode', () => {
    expect(classifyStall(STALLED)).toBe('decode')
  })

  it('reads every other stall as transport: no bytes, the peer not connected, or control not open', () => {
    expect(classifyStall({ ...STALLED, bytesAdvanced: false })).toBe('transport')
    for (const pcState of ['new', 'connecting', 'disconnected', 'failed', 'closed', null]) {
      expect(classifyStall({ ...STALLED, pcState }), String(pcState)).toBe('transport')
    }
    expect(classifyStall({ ...STALLED, controlOpen: false })).toBe('transport')
  })

  it('reads no stall where a frame came out or the agent said why there are none, as nextStallTicks does', () => {
    expect(classifyStall({ ...STALLED, advanced: true })).toBe('none')
    expect(classifyStall({ ...STALLED, agentSaidNoPixels: true })).toBe('none')
    expect(classifyStall({ ...STALLED, agentSaidNoPixels: true, bytesAdvanced: false, pcState: null })).toBe('none')
  })

  it('reads bytes as moving while the worker’s count grew within the window', () => {
    expect(bytesMoving(null, 5_000)).toBe(false)
    expect(bytesMoving(5_000, 5_000 + STALL_BYTES_FRESH_MS)).toBe(true)
    expect(bytesMoving(5_000, 5_000 + STALL_BYTES_FRESH_MS + 1)).toBe(false)
    // Wider than one stats window: the worker reports on a chunk, a second apart at most.
    expect(STALL_BYTES_FRESH_MS).toBeGreaterThanOrEqual(2_000)
  })

  it('sums the worker’s two whole key frame counts, and reads nothing else as a count', () => {
    expect(kfWholeSum([2, 5])).toBe(7)
    expect(kfWholeSum([0, 0])).toBe(0)
    for (const bad of [null, undefined, [1], [1, 2, 3], [-1, 2], [1.5, 2], ['1', '2'], '1,2', { a: 1 }]) {
      expect(kfWholeSum(bad), JSON.stringify(bad)).toBeNull()
    }
  })
})

/** A watchdog over one stall: each tick a second on, its base the real
 *  `nextStallAction`, the worker answering each restart with `kf` as it then
 *  stands (`answer`). */
function watch() {
  const l = createDecodeRestartLadder()
  let now = 1_000_000
  let ticks = 0
  let kf = 0
  const log: string[] = []
  const name = (s: DecodeRestartStep) =>
    s.do === 'restart' ? `restart ${s.attempt} ${s.why}` : s.do === 'recreate' ? `recreate ${s.restarts} fed ${s.fed}` : s.do
  const act = (s: DecodeRestartStep) => {
    if (s.do !== 'none') log.push(`${ticks}: ${name(s)}`)
    // The worker answers at once, with its count as it stands.
    if (s.do === 'restart') l.restarted(kf)
    return s
  }
  return {
    l,
    log,
    get now() {
      return now
    },
    tick(cls: StallClass = 'decode') {
      now += 1_000
      ticks = cls === 'none' ? 0 : ticks + 1
      return act(l.tick(now, cls, nextStallAction(ticks)))
    },
    run(n: number, cls: StallClass = 'decode') {
      for (let i = 0; i < n; i++) this.tick(cls)
    },
    error() {
      return act(l.error(now))
    },
    /** A whole key frame lands, and a stats window reports it. */
    keyFrame() {
      kf++
      l.noteKf(kf)
    },
  }
}

describe('FR-148 P4b-6 step 6b — the ladder: every stall ends', () => {
  it('probes at tick 6, restarts at tick 10, then 2, 4 and 8 s on, and ends 24 s from the first stalled tick (R-25)', () => {
    expect(RC_STALL_PROBE_TICKS).toBe(6)
    expect(RC_STALL_FAIL_TICKS).toBe(10)
    expect(DECODE_RESTART_WAITS_MS).toEqual([2_000, 4_000, 8_000])
    const w = watch()
    w.run(40)
    expect(w.log).toEqual(['6: probe', '10: restart 1 stall', '12: restart 2 stall', '16: restart 3 stall', '24: recreate 3 fed 0'])
  })

  it('ends in the codec verdict when each of the three restarts was fed a whole key frame and no frame came out', () => {
    const w = watch()
    w.run(10)
    w.keyFrame()
    w.run(2)
    w.keyFrame()
    w.run(4)
    w.keyFrame()
    w.run(8)
    expect(w.log.slice(-1)).toEqual(['24: verdict'])
  })

  it('hands over to the re-create when none of the three was fed a whole key frame (R-24b)', () => {
    const w = watch()
    w.run(24)
    expect(w.log.slice(-1)).toEqual(['24: recreate 3 fed 0'])
  })

  it('hands over to the re-create on a mixed run, some fed and some not (R-25)', () => {
    for (const fed of [[1], [3], [1, 2], [2, 3], [1, 3]]) {
      const w = watch()
      w.run(10)
      if (fed.includes(1)) w.keyFrame()
      w.run(2)
      if (fed.includes(2)) w.keyFrame()
      w.run(4)
      if (fed.includes(3)) w.keyFrame()
      w.run(8)
      expect(w.log.slice(-1), JSON.stringify(fed)).toEqual([`24: recreate 3 fed ${fed.length}`])
    }
  })

  it('credits a key frame to the restart it followed: a stats window before the next answer, or that answer itself', () => {
    const l = createDecodeRestartLadder()
    const t = (s: number) => 1_000_000 + s * 1_000
    for (let s = 1; s < 10; s++) l.tick(t(s), 'decode', nextStallAction(s))
    expect(l.tick(t(10), 'decode', nextStallAction(10))).toEqual({ do: 'restart', attempt: 1, why: 'stall' })
    expect(l.restarted(4)).toBe('stall')
    // A window from before the restart reads no more than its answer did.
    l.noteKf(4)
    l.tick(t(11), 'decode', nextStallAction(11))
    expect(l.tick(t(12), 'decode', nextStallAction(12)).do).toBe('restart')
    // The key frame landed after restart 1, and only restart 2's answer says so.
    expect(l.restarted(5)).toBe('stall')
    for (let s = 13; s < 16; s++) l.tick(t(s), 'decode', nextStallAction(s))
    expect(l.tick(t(16), 'decode', nextStallAction(16)).do).toBe('restart')
    // A window between restart 3's post and its answer is restart 2's.
    l.noteKf(5)
    expect(l.restarted(5)).toBe('stall')
    // A window after restart 3's answer that reads more: restart 3 was fed.
    l.noteKf(7)
    for (let s = 17; s < 24; s++) expect(l.tick(t(s), 'decode', nextStallAction(s))).toEqual({ do: 'none' })
    // Restart 2 was fed nothing: 5 at its answer, 5 until restart 3's.
    expect(l.tick(t(24), 'decode', nextStallAction(24))).toEqual({ do: 'recreate', restarts: 3, fed: 2 })
  })

  it('a frame out resets the ladder and both counts: the next stall starts at its tick 10, its counts from nothing', () => {
    const w = watch()
    w.run(12)
    w.keyFrame()
    expect(w.log).toEqual(['6: probe', '10: restart 1 stall', '12: restart 2 stall'])
    w.tick('none')
    w.log.length = 0
    w.run(10)
    w.keyFrame()
    w.run(2)
    w.keyFrame()
    w.run(4)
    w.keyFrame()
    w.run(8)
    // Fed 3 of 3 from its own start: the two before the frame count for nothing.
    expect(w.log).toEqual(['6: probe', '10: restart 1 stall', '12: restart 2 stall', '16: restart 3 stall', '24: verdict'])
  })

  it('re-creates at once a stall that turns transport mid-ladder, and at tick 10 one that was transport from the start', () => {
    for (const at of [11, 12, 15, 17, 23]) {
      const w = watch()
      w.run(at - 1)
      expect(w.tick('transport').do, String(at)).toBe('recreate')
      expect(w.log.at(-1)).toMatch(new RegExp(`^${at}: recreate \\d fed 0$`))
    }
    const t = watch()
    t.run(9, 'transport')
    expect(t.tick('transport')).toEqual({ do: 'recreate', restarts: 0, fed: 0 })
    expect(t.log).toEqual(['6: probe', '10: recreate 0 fed 0'])
  })

  it('an error restarts at once when no restart came in the last 2 s, and else waits for the next step, which it names', () => {
    const w = watch()
    w.run(3)
    expect(w.error()).toEqual({ do: 'restart', attempt: 1, why: 'error' })
    // During the wait: the next step, 2 s on, is the error's.
    expect(w.error()).toEqual({ do: 'none' })
    w.tick()
    expect(w.tick()).toEqual({ do: 'restart', attempt: 2, why: 'error' })
    // A stall step with no error between is the stall's.
    w.run(4)
    expect(w.log.slice(-1)).toEqual(['9: restart 3 stall'])
    // An error during the last wait ends nothing early: the end comes 8 s on.
    w.error()
    w.run(7)
    expect(w.log.slice(-1)).toEqual(['9: restart 3 stall'])
    w.tick()
    expect(w.log.slice(-1)).toEqual(['17: recreate 3 fed 0'])
  })

  it('an error within 2 s of a restart before a frame out waits out the 2 s, then restarts', () => {
    const w = watch()
    w.run(10)
    w.tick('none')
    expect(w.error()).toEqual({ do: 'none' })
    expect(w.tick('none')).toEqual({ do: 'restart', attempt: 1, why: 'error' })
  })

  it('counts for nothing an answer to a restart the ladder no longer waits on', () => {
    const l = createDecodeRestartLadder()
    expect(l.restarted(3)).toBeNull()
    for (let s = 1; s <= 10; s++) l.tick(1_000 * s, 'decode', nextStallAction(s))
    // A frame out before restart 1's answer: the answer belongs to no ladder.
    l.tick(11_000, 'none', 'none')
    expect(l.restarted(3)).toBe('stall')
    expect(l.attempts).toBe(0)
  })
})
