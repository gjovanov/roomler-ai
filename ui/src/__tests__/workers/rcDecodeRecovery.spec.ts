// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-135 R1 — the recovery decision, the worker wiring, and the gap's gate.
 *
 * The second half is black-box, in the manner of `rcDecodeWorkersColorSpace`:
 * the real DC worker is driven through the messages the composable sends it,
 * once per codec it decodes (`dcCodecs.ts`), with WebCodecs replaced by a
 * recording fake.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import {
  createDecodeRecovery,
  DECODE_RECOVER_MAX_ATTEMPTS,
  DECODE_RECOVER_WINDOW_MS,
} from '@/workers/rc-decode-recovery'
import { createFrameOrder } from '@/workers/rc-frame-order'
import { DC_CODECS } from './dcCodecs'

describe('FR-135 R1 — the recovery decision', () => {
  function enabled() {
    const r = createDecodeRecovery()
    r.setEnabled(true)
    return r
  }

  it('leaves a failure before the first frame to the ban-and-renegotiate path', () => {
    const r = enabled()
    expect(r.onFailure(0, 1_000)).toBe(false)
    expect(r.attempts).toBe(0)
    expect(r.onOutput(2_000)).toBeNull()
  })

  it('is off until the session says otherwise, and the switch turns it off', () => {
    const r = createDecodeRecovery()
    expect(r.onFailure(10, 1_000)).toBe(false)
    r.setEnabled(true)
    expect(r.onFailure(10, 1_000)).toBe(true)
    r.setEnabled(false)
    expect(r.onFailure(10, 1_500)).toBe(false)
  })

  it('leaves what a chunk gap does to the gate to the frame order (FR-148 P4b-6)', () => {
    // R1's gap rule, and its exception for the unordered channel, retired into
    // `rc-frame-order.ts`: a loss closes the gate when the frames behind it
    // need what it lost, on either channel. This module decides failures only.
    expect(createDecodeRecovery()).not.toHaveProperty('gapClosesGate')
    const referenced = { seq: 2, header: true, discardable: false, chunks: 1 }
    const discardable = { seq: 3, header: true, discardable: true, chunks: 1 }
    const order = createFrameOrder()
    // The switch off: every loss asks for a key frame, and the gate stays open.
    expect(order.enabled).toBe(false)
    expect(order.lost(false, [referenced], 0)).toBe(true)
    expect(order.lost(true, [referenced], 0)).toBe(true)
    // On: a loss on video-bytes is a gap, as R1 had it, and so is one on
    // video-deadline that was referenced (rule 5). A discardable one is none.
    order.setEnabled(true)
    expect(order.lost(false, [referenced], 0)).toBe(true)
    expect(order.lost(true, [referenced], 0)).toBe(true)
    expect(order.lost(true, [discardable], 0)).toBe(false)
  })

  it('times an outage from the failure to the first frame, once', () => {
    const r = enabled()
    expect(r.onOutput(500)).toBeNull()
    expect(r.onFailure(10, 1_000)).toBe(true)
    expect(r.attempts).toBe(1)
    expect(r.onOutput(1_240)).toEqual({ ms: 240, attempts: 1 })
    expect(r.attempts).toBe(0)
    expect(r.onOutput(1_250)).toBeNull()
  })

  it('counts a new decoder that fails before a frame as the same outage', () => {
    const r = enabled()
    expect(r.onFailure(10, 1_000)).toBe(true)
    expect(r.onFailure(10, 1_300)).toBe(true)
    expect(r.onOutput(1_700)).toEqual({ ms: 700, attempts: 2 })
  })

  it('gives up past the budget, and the attempts stay spent inside the window', () => {
    const r = enabled()
    for (let i = 0; i < DECODE_RECOVER_MAX_ATTEMPTS; i++) {
      expect(r.onFailure(10, 1_000 + i)).toBe(true)
      // A frame between failures does not refill it: a stream that decodes a
      // key frame and dies on the next delta must not loop for ever.
      expect(r.onOutput(1_000 + i)).not.toBeNull()
    }
    expect(r.onFailure(10, 2_000)).toBe(false)
    expect(r.onFailure(10, 3_000)).toBe(false)
  })

  it('recovers again once the old attempts leave the window', () => {
    const r = enabled()
    for (let i = 0; i < DECODE_RECOVER_MAX_ATTEMPTS; i++) r.onFailure(10, 1_000)
    expect(r.onFailure(10, 1_000 + DECODE_RECOVER_WINDOW_MS - 1)).toBe(false)
    expect(r.onFailure(10, 1_000 + DECODE_RECOVER_WINDOW_MS)).toBe(true)
  })

  it('keeps recovering a fault that recurs more slowly than the budget', () => {
    const r = enabled()
    const every = DECODE_RECOVER_WINDOW_MS / DECODE_RECOVER_MAX_ATTEMPTS + 1
    for (let i = 0; i < 20; i++) {
      expect(r.onFailure(10, i * every)).toBe(true)
      r.onOutput(i * every + 100)
    }
  })
})

type DecoderInit = { output: (frame: unknown) => void; error: (err: unknown) => void }

class FakeDecoder {
  static instances: FakeDecoder[] = []
  static isConfigSupported = vi.fn(async (config: VideoDecoderConfig) => ({ supported: true, config }))
  static throwOnDecode: unknown = null
  readonly configs: VideoDecoderConfig[] = []
  readonly chunks: { type: string; timestamp: number }[] = []
  state: 'unconfigured' | 'configured' | 'closed' = 'unconfigured'
  decodeQueueSize = 0
  constructor(readonly init: DecoderInit) {
    FakeDecoder.instances.push(this)
  }
  configure(config: VideoDecoderConfig): void {
    this.configs.push(config)
    this.state = 'configured'
  }
  decode(chunk: { type: string; timestamp: number }): void {
    if (this.state === 'closed') throw new DOMException('closed', 'InvalidStateError')
    if (FakeDecoder.throwOnDecode) throw FakeDecoder.throwOnDecode
    this.chunks.push(chunk)
  }
  close(): void {
    if (this.state === 'closed') throw new DOMException('closed', 'InvalidStateError')
    this.state = 'closed'
  }
  /** The browser's error path: the codec closes, then the callback runs. */
  fail(err: unknown): void {
    this.state = 'closed'
    this.init.error(err)
  }
}

class FakeChunk {
  type: string
  timestamp: number
  constructor(init: { type: string; timestamp: number }) {
    this.type = init.type
    this.timestamp = init.timestamp
  }
}

function fakeFrame(timestamp: number) {
  return {
    timestamp,
    displayWidth: 1920,
    displayHeight: 1080,
    codedWidth: 1920,
    codedHeight: 1080,
    visibleRect: { x: 0, y: 0, width: 1920, height: 1080 },
    colorSpace: { toJSON: () => ({}) },
    close: () => {},
  }
}

function fakeCanvas() {
  return { width: 0, height: 0, getContext: () => ({ drawImage: () => {} }) }
}

/** One frame as the agent frames it: u32 size, u8 flags (bit 0: key), u64
 *  timestamp, payload. */
function frameBytes(key: boolean, timestampUs: number): Uint8Array {
  const payload = [0, 0, 0, 1, 0x65]
  const buf = new ArrayBuffer(13 + payload.length)
  const view = new DataView(buf)
  view.setUint32(0, payload.length, true)
  view.setUint8(4, key ? 1 : 0)
  view.setUint32(5, timestampUs, true)
  view.setUint32(9, 0, true)
  new Uint8Array(buf, 13).set(payload)
  return new Uint8Array(buf)
}

function bare(key: boolean, timestampUs: number): ArrayBuffer {
  return frameBytes(key, timestampUs).buffer as ArrayBuffer
}

/** The FR-17 prefix: u32 seq, u16 chunk index, u16 chunk count. */
function framedChunk(seq: number, idx: number, count: number, payload: Uint8Array): ArrayBuffer {
  const buf = new ArrayBuffer(8 + payload.length)
  const view = new DataView(buf)
  view.setUint32(0, seq, true)
  view.setUint16(4, idx, true)
  view.setUint16(6, count, true)
  new Uint8Array(buf, 8).set(payload)
  return buf
}

type Scope = {
  postMessage: (msg: unknown) => void
  onmessage: ((ev: { data: unknown }) => void) | null
}
const scope = self as unknown as Scope
let originalPost: Scope['postMessage']
let posted: Record<string, unknown>[] = []
let clock = 0
const ofType = (t: string) => posted.filter((m) => m.type === t)

beforeEach(() => {
  vi.resetModules()
  FakeDecoder.instances = []
  FakeDecoder.throwOnDecode = null
  vi.stubGlobal('VideoDecoder', FakeDecoder)
  vi.stubGlobal('EncodedVideoChunk', FakeChunk)
  // No rAF: the DC worker's first frame starts its viewer-rate bursts
  // (`rc-viewer-hz.ts`), whose late report would land after this file
  // restores `postMessage`.
  vi.stubGlobal('requestAnimationFrame', undefined)
  // A clock the test moves, so a recovery's duration can be asserted.
  clock = 100_000
  vi.spyOn(performance, 'now').mockImplementation(() => clock)
  posted = []
  originalPost = scope.postMessage
  scope.postMessage = (msg) => {
    posted.push(msg as Record<string, unknown>)
  }
})

afterEach(() => {
  scope.postMessage = originalPost
  scope.onmessage = null
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

describe.each(DC_CODECS)('FR-135 R1 — the data-channel worker on $name', ({ codec }) => {
  async function start(init: Record<string, unknown> = { decodeRecover: true }) {
    await import('@/workers/rc-dc-worker')
    const onmessage = scope.onmessage!
    onmessage({ data: { type: 'init-canvas', canvas: fakeCanvas(), codec, ...init } })
    return (msg: Record<string, unknown>) => onmessage({ data: msg })
  }

  /** A session past its first frame, on decoder 0. */
  async function painting(init?: Record<string, unknown>) {
    const send = await start(init)
    send({ type: 'chunk', bytes: bare(true, 1) })
    FakeDecoder.instances[0]!.init.output(fakeFrame(1))
    return send
  }

  it('replaces a decoder that fails after the first frame, and does not report it fatal', async () => {
    const send = await painting()
    posted = []
    FakeDecoder.instances[0]!.fail(new Error('Decoding error.'))

    expect(ofType('decoder-error')).toEqual([])
    expect(ofType('decode-recovering')).toEqual([{ type: 'decode-recovering', error: 'Decoding error.', attempt: 1 }])
    expect(FakeDecoder.instances).toHaveLength(2)
    expect(FakeDecoder.instances[1]!.state).toBe('configured')
    expect(ofType('request-keyframe')).toHaveLength(1)

    // The new decoder's first input is a key frame: deltas wait at the gate.
    send({ type: 'chunk', bytes: bare(false, 2) })
    expect(FakeDecoder.instances[1]!.chunks).toEqual([])
    expect(ofType('awaiting-keyframe')).toHaveLength(1)
    send({ type: 'chunk', bytes: bare(true, 3) })
    expect(FakeDecoder.instances[1]!.chunks.map((c) => c.type)).toEqual(['key'])
  })

  it('reports how long the picture was gone, on the first frame after it', async () => {
    const send = await painting()
    posted = []
    FakeDecoder.instances[0]!.fail(new Error('Decoding error.'))
    clock += 180
    send({ type: 'chunk', bytes: bare(true, 3) })
    expect(ofType('decode-recovered')).toEqual([])
    clock += 60
    FakeDecoder.instances[1]!.init.output(fakeFrame(3))
    expect(ofType('decode-recovered')).toEqual([{ type: 'decode-recovered', ms: 240, attempts: 1 }])
    // Once: the next frame is an ordinary one.
    FakeDecoder.instances[1]!.init.output(fakeFrame(4))
    expect(ofType('decode-recovered')).toHaveLength(1)
  })

  it('recovers when decode() throws too, closing the decoder it still holds', async () => {
    const send = await painting()
    FakeDecoder.throwOnDecode = new DOMException('A key frame is required', 'DataError')
    posted = []
    send({ type: 'chunk', bytes: bare(false, 2) })
    FakeDecoder.throwOnDecode = null

    expect(ofType('decode-error')).toEqual([])
    expect(ofType('decode-recovering')).toHaveLength(1)
    expect(FakeDecoder.instances[0]!.state).toBe('closed')
    expect(FakeDecoder.instances).toHaveLength(2)
    expect(ofType('request-keyframe')).toHaveLength(1)
  })

  it('hands the session to the watchdog path past the budget', async () => {
    const send = await painting()
    posted = []
    for (let i = 0; i < DECODE_RECOVER_MAX_ATTEMPTS; i++) {
      const decoder = FakeDecoder.instances.at(-1)!
      decoder.fail(new Error('Decoding error.'))
      clock += 300
      expect(FakeDecoder.instances.at(-1)).not.toBe(decoder)
      expect(ofType('decoder-error')).toEqual([])
      send({ type: 'chunk', bytes: bare(true, 10 + i) })
      FakeDecoder.instances.at(-1)!.init.output(fakeFrame(10 + i))
    }
    const built = FakeDecoder.instances.length
    FakeDecoder.instances.at(-1)!.fail(new Error('Decoding error.'))
    expect(ofType('decoder-error')).toEqual([{ type: 'decoder-error', error: 'Decoding error.' }])
    expect(FakeDecoder.instances).toHaveLength(built)
  })

  it('reports as before with the switch off, and with no flag', async () => {
    await painting({ decodeRecover: false })
    posted = []
    FakeDecoder.instances[0]!.fail(new Error('Decoding error.'))
    expect(ofType('decoder-error')).toEqual([{ type: 'decoder-error', error: 'Decoding error.' }])
    expect(ofType('decode-recovering')).toEqual([])
    expect(FakeDecoder.instances).toHaveLength(1)
  })

  it('leaves a failure before the first frame to the composable, which bans the transport', async () => {
    const send = await start()
    send({ type: 'chunk', bytes: bare(true, 1) })
    FakeDecoder.instances[0]!.fail(new DOMException('Unsupported configuration', 'NotSupportedError'))
    expect(ofType('decoder-error')).toHaveLength(1)
    expect(FakeDecoder.instances).toHaveLength(1)
  })

  it('keeps the flag across the idempotent visible-canvas re-init', async () => {
    const send = await painting()
    send({ type: 'init-canvas', canvas: fakeCanvas() })
    posted = []
    FakeDecoder.instances[0]!.fail(new Error('Decoding error.'))
    expect(ofType('decoder-error')).toEqual([])
    expect(FakeDecoder.instances).toHaveLength(2)
  })

  it('re-arms the gate on a chunk gap: no delta reaches the decoder until the key frame', async () => {
    const send = await start({ decodeRecover: true, chunkFraming: true })
    const decoder = FakeDecoder.instances[0]!
    send({ type: 'chunk', bytes: framedChunk(1, 0, 1, frameBytes(true, 1)) })
    send({ type: 'chunk', bytes: framedChunk(2, 0, 1, frameBytes(false, 2)) })
    expect(decoder.chunks.map((c) => c.type)).toEqual(['key', 'delta'])
    // Both came out, so no backlog: the shed also re-arms the gate, and this
    // test must pass on the gap's doing alone.
    decoder.init.output(fakeFrame(1))
    decoder.init.output(fakeFrame(2))
    clock += 1_000 // past the resync debounce
    posted = []

    // Frame 3 of two chunks loses its second; frame 4 starts, so 3 can never
    // complete. Frame 4 is a delta against what was lost: the gate drops it.
    send({ type: 'chunk', bytes: framedChunk(3, 0, 2, frameBytes(false, 3)) })
    send({ type: 'chunk', bytes: framedChunk(4, 0, 1, frameBytes(false, 4)) })
    expect(ofType('frame-rejected')).toHaveLength(1)
    expect(ofType('frame-rejected')[0]).toMatchObject({ reason: 'chunk-gap' })
    expect(ofType('request-keyframe')).toHaveLength(1)
    send({ type: 'chunk', bytes: framedChunk(5, 0, 1, frameBytes(false, 5)) })
    expect(decoder.chunks.map((c) => c.type)).toEqual(['key', 'delta'])

    // The key frame opens it, on the same decoder: a gap is no decoder failure.
    send({ type: 'chunk', bytes: framedChunk(6, 0, 1, frameBytes(true, 6)) })
    expect(decoder.chunks.map((c) => c.type)).toEqual(['key', 'delta', 'key'])
    expect(FakeDecoder.instances).toHaveLength(1)
    expect(ofType('keyframe-acquired')).toHaveLength(1)
  })

  it.each([
    ['with the switch off', { decodeRecover: false, chunkFraming: true }, false],
  ])('keeps decoding the deltas behind a chunk gap %s', async (_name, init, deadline) => {
    const send = await start(init)
    const chunk = (bytes: ArrayBuffer) => send(deadline ? { type: 'chunk', bytes, deadline: true } : { type: 'chunk', bytes })
    const decoder = FakeDecoder.instances[0]!
    chunk(framedChunk(1, 0, 1, frameBytes(true, 1)))
    chunk(framedChunk(2, 0, 1, frameBytes(false, 2)))
    decoder.init.output(fakeFrame(1))
    decoder.init.output(fakeFrame(2))
    clock += 1_000 // past the resync debounce
    posted = []

    chunk(framedChunk(3, 0, 2, frameBytes(false, 3)))
    chunk(framedChunk(4, 0, 1, frameBytes(false, 4)))
    chunk(framedChunk(5, 0, 1, frameBytes(false, 5)))
    // The gap is still counted and still asks for a key frame, as it always has.
    expect(ofType('frame-rejected')).toHaveLength(1)
    expect(ofType('request-keyframe')).toHaveLength(1)
    // Frame 3 died with its chunk, and the two behind it reach the decoder.
    expect(decoder.chunks.map((c) => c.type)).toEqual(['key', 'delta', 'delta', 'delta'])
  })

  it('closes the gate behind a referenced frame lost on video-deadline, as on video-bytes (FR-148 P4b-6)', async () => {
    // Before P4b-6 the deltas behind a gap there decoded, a gap being routine
    // on the unordered channel. They are decoded against the frame it lost,
    // and here frame 3's header, in its first chunk, says frames predict from
    // it. A discardable frame's loss closes nothing (`rcDcWorkerDeadline.spec.ts`).
    const send = await start({ decodeRecover: true, chunkFraming: true })
    const chunk = (bytes: ArrayBuffer) => send({ type: 'chunk', bytes, deadline: true })
    const decoder = FakeDecoder.instances[0]!
    chunk(framedChunk(1, 0, 1, frameBytes(true, 1)))
    chunk(framedChunk(2, 0, 1, frameBytes(false, 2)))
    decoder.init.output(fakeFrame(1))
    decoder.init.output(fakeFrame(2))
    clock += 1_000 // past the resync debounce
    posted = []

    chunk(framedChunk(3, 0, 2, frameBytes(false, 3)))
    chunk(framedChunk(4, 0, 1, frameBytes(false, 4)))
    chunk(framedChunk(5, 0, 1, frameBytes(false, 5)))
    expect(ofType('frame-rejected')).toHaveLength(1)
    expect(ofType('request-keyframe')).toHaveLength(1)
    expect(decoder.chunks.map((c) => c.type)).toEqual(['key', 'delta'])
    // The key frame opens it, on the same decoder.
    chunk(framedChunk(6, 0, 1, frameBytes(true, 6)))
    expect(decoder.chunks.map((c) => c.type)).toEqual(['key', 'delta', 'key'])
    expect(FakeDecoder.instances).toHaveLength(1)
  })

  it('closes the gate behind a gap on video-bytes whatever an init-canvas says of the retired opt-in', async () => {
    // FR-148 P4b-2 — `unorderedVideo` is read no more: `video-bytes` is always
    // ordered, so a gap on it re-arms the gate.
    const send = await start({ decodeRecover: true, chunkFraming: true, unorderedVideo: true })
    send({ type: 'init-canvas', canvas: fakeCanvas(), unorderedVideo: true })
    const decoder = FakeDecoder.instances[0]!
    send({ type: 'chunk', bytes: framedChunk(1, 0, 1, frameBytes(true, 1)) })
    decoder.init.output(fakeFrame(1))
    clock += 1_000
    send({ type: 'chunk', bytes: framedChunk(2, 0, 2, frameBytes(false, 2)) })
    send({ type: 'chunk', bytes: framedChunk(3, 0, 1, frameBytes(false, 3)) })
    expect(ofType('frame-rejected')).toHaveLength(1)
    expect(decoder.chunks.map((c) => c.type)).toEqual(['key'])
  })
})
