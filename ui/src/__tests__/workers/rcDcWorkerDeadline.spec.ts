// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-148 P4b-2 (D55) — the data-channel worker reads two video channels:
 * `video-bytes`, reliable and ordered, and `video-deadline`, unordered with no
 * retransmits. The agent sends each frame on one of them and keeps one
 * frame_seq space across both (P4b-3). Since P4b-6 step 6a each channel has an
 * assembler of its own, and the frame order (`rc-frame-order.ts`) decides
 * which whole frames go on to the gate and the decoder, and in what order.
 *
 * Black-box, in the manner of `rcDcWorker.spec.ts`: the real worker, driven
 * through the messages the page sends it, with WebCodecs replaced by recording
 * fakes. Each cell runs both ways the page can deliver the channels: relayed
 * (`chunk`, with `deadline: true` on a message off `video-deadline`) and moved
 * into the worker (`video-channel`, FR-135 R3). One codec: the chunk path does
 * not look at it (`rcDcWorker.spec.ts` covers every codec).
 *
 * The cells are the brief's: 1 order across the channels, 2 stragglers, 3 one
 * key-frame ask per gap, 4 an old agent (nothing on `video-deadline`). P4b-6
 * step 6a's cells follow them; its pure cells are in `rcFrameOrder.spec.ts`.
 * Step 6b's worker cells come last: the page's `restart-decode`, 5 and 11, the
 * page's half in `composables/useRemoteControl.decodeRestart.spec.ts`.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { agentChunks, oldAgentStream, wireFrame, wireRecord, type StreamFrame } from './dcFrames'

type DecoderInit = { output: (frame: unknown) => void; error: (err: unknown) => void }
type Decoded = { type: string; timestamp: number; data: Uint8Array }

class FakeDecoder {
  static instances: FakeDecoder[] = []
  static isConfigSupported = vi.fn(async (_config: VideoDecoderConfig) => ({ supported: true }))
  readonly chunks: Decoded[] = []
  state: 'unconfigured' | 'configured' | 'closed' = 'unconfigured'
  decodeQueueSize = 0
  constructor(readonly init: DecoderInit) {
    FakeDecoder.instances.push(this)
  }
  configure(_config: VideoDecoderConfig): void {
    this.state = 'configured'
  }
  decode(chunk: Decoded): void {
    this.chunks.push(chunk)
  }
  close(): void {
    this.state = 'closed'
  }
}

class FakeChunk {
  type: string
  timestamp: number
  data: Uint8Array
  constructor(init: Decoded) {
    this.type = init.type
    this.timestamp = init.timestamp
    this.data = init.data
  }
}

/** A channel as the worker sees one the page moved to it. */
class FakeChannel {
  binaryType = 'blob'
  readyState: 'connecting' | 'open' | 'closing' | 'closed' = 'connecting'
  onmessage: ((ev: { data: unknown }) => void) | null = null
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  deliver(data: unknown): void {
    this.onmessage?.({ data })
  }
  open(): void {
    this.readyState = 'open'
    this.onopen?.()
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

type Scope = {
  postMessage: (msg: unknown) => void
  onmessage: ((ev: { data: unknown }) => void) | null
  onmessageerror: ((ev: unknown) => void) | null
}
const scope = self as unknown as Scope
let originalPost: Scope['postMessage']
let posted: Record<string, unknown>[] = []
let clock = 0
/** How many of the decoder's chunks have come out of it. */
let painted = 0
const ofType = (t: string) => posted.filter((m) => m.type === t)

beforeEach(() => {
  vi.resetModules()
  FakeDecoder.instances = []
  vi.stubGlobal('VideoDecoder', FakeDecoder)
  vi.stubGlobal('EncodedVideoChunk', FakeChunk)
  // No rAF: the first frame starts the viewer-rate bursts, whose late report
  // would land after this file restores `postMessage` (`rcDcWorker.spec.ts`).
  vi.stubGlobal('requestAnimationFrame', undefined)
  clock = 100_000
  painted = 0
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
  scope.onmessageerror = null
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

async function boot(init: Record<string, unknown>) {
  await import('@/workers/rc-dc-worker')
  const onmessage = scope.onmessage!
  onmessage({ data: { type: 'init-canvas', canvas: fakeCanvas(), ...init } })
  return (msg: Record<string, unknown>) => onmessage({ data: msg })
}

/** The decoder puts out every frame it was given, at once. */
function paintAll(): void {
  const dec = FakeDecoder.instances.at(-1)!
  while (painted < dec.chunks.length) dec.init.output(fakeFrame(dec.chunks[painted++]!.timestamp))
}

const decoded = () => FakeDecoder.instances[0]!.chunks.map((c) => [c.type, c.timestamp])

const RELAYED = 'relayed by the page'
const MOVED = 'moved into the worker'
const MODES = [RELAYED, MOVED] as const
type Mode = (typeof MODES)[number]

interface Session {
  /** One message off `video-bytes`. */
  bytes: (buf: ArrayBuffer) => void
  /** One message off `video-deadline`. */
  deadline: (buf: ArrayBuffer) => void
}

/** A framed session whose two channels reach the worker the `mode` way. The
 *  session defaults are the page's: framing negotiated, recovery on; `init`
 *  overrides them. The decoder keeps up (each message's frames come out at
 *  once), so the backlog shed, which also closes the gate and asks, stays out
 *  of every cell; `paint` false leaves the frames in the decoder instead. */
async function session(mode: Mode, init: Record<string, unknown> = {}, paint = true): Promise<Session> {
  const send = await boot({ chunkFraming: true, decodeRecover: true, ...init })
  const thenPaint = (deliver: (buf: ArrayBuffer) => void) => (buf: ArrayBuffer) => {
    deliver(buf)
    if (paint) paintAll()
  }
  if (mode === RELAYED) {
    const sentAt = () => performance.timeOrigin + clock
    return {
      bytes: thenPaint((buf) => send({ type: 'chunk', bytes: buf, sentAt: sentAt() })),
      deadline: thenPaint((buf) => send({ type: 'chunk', bytes: buf, sentAt: sentAt(), deadline: true })),
    }
  }
  const bytesCh = new FakeChannel()
  const deadlineCh = new FakeChannel()
  send({ type: 'video-channel', channel: bytesCh, deadline: deadlineCh })
  bytesCh.open()
  deadlineCh.open()
  return {
    bytes: thenPaint((buf) => bytesCh.deliver(buf)),
    deadline: thenPaint((buf) => deadlineCh.deliver(buf)),
  }
}

const CHANNELS = ['video-bytes', 'video-deadline'] as const
type Channel = (typeof CHANNELS)[number]
const on = (s: Session, ch: Channel) => (ch === 'video-bytes' ? s.bytes : s.deadline)

describe.each(MODES)('FR-148 P4b-2 — two video channels into the one worker, %s', (mode) => {
  it('cell 1: assembles frames whose chunks interleave across the two channels, by frame_seq', async () => {
    const s = await session(mode)
    // Frames 1-3 on video-bytes; the switch's key frame 4 and its deltas 5-6 on
    // video-deadline; the switch back at key frame 7, and 8 behind it.
    const frames = [
      wireFrame(true, 1_000, 40_000),
      wireFrame(false, 2_000, 900),
      wireFrame(false, 3_000, 20_000),
      wireFrame(true, 4_000, 40_000),
      wireFrame(false, 5_000, 20_000),
      wireFrame(false, 6_000, 700),
      wireFrame(true, 7_000, 20_000),
      wireFrame(false, 8_000, 800),
    ]
    const chunks = frames.map((f, i) => agentChunks(i + 1, f))
    const channelOf = (seq: number): Channel => (seq >= 4 && seq <= 6 ? 'video-deadline' : 'video-bytes')
    // The two channels race each other, and a frame's chunks on the unordered
    // one arrive in any order.
    const arrival: [number, number][] = [
      [1, 0], [1, 1], [1, 2], [2, 0], [3, 0], [4, 1], [3, 1], [4, 0], [5, 1], [4, 2], [5, 0],
      [7, 0], [6, 0], [7, 1], [8, 0],
    ]
    for (const [seq, idx] of arrival) {
      clock += 1
      on(s, channelOf(seq))(chunks[seq - 1]![idx]!)
    }
    paintAll()

    expect(decoded()).toEqual([
      ['key', 1_000], ['delta', 2_000], ['delta', 3_000], ['key', 4_000],
      ['delta', 5_000], ['delta', 6_000], ['key', 7_000], ['delta', 8_000],
    ])
    // Each frame whole, its own bytes and no other frame's.
    const dec = FakeDecoder.instances[0]!
    dec.chunks.forEach((c, i) => expect(c.data, `frame ${i + 1}`).toEqual(frames[i]!.subarray(13)))
    expect(ofType('frame-rejected')).toEqual([])
    expect(ofType('request-keyframe')).toEqual([])
    expect(ofType('awaiting-keyframe')).toEqual([])
  })

  it.each([
    ['video-deadline', 'video-bytes'],
    ['video-bytes', 'video-deadline'],
  ] as const)(
    'cell 2: a key frame whole on %s drops the frame still partial on %s as a straggler, and asks for nothing',
    async (keyOn, oldOn) => {
      const s = await session(mode)
      const frames = [
        wireFrame(true, 1_000, 900),
        wireFrame(false, 2_000, 900),
        wireFrame(false, 3_000, 20_000), // two chunks: in flight on the old channel at the switch
        wireFrame(true, 4_000, 40_000), // the switch's key frame, three chunks
        wireFrame(false, 5_000, 900),
      ]
      const c = frames.map((f, i) => agentChunks(i + 1, f))
      on(s, oldOn)(c[0]![0]!)
      on(s, oldOn)(c[1]![0]!)
      paintAll()
      clock += 1_000 // past the resync debounce: an ask here would go out
      posted = []

      on(s, oldOn)(c[2]![0]!) // frame 3's first chunk; then the agent switches
      for (const m of c[3]!) on(s, keyOn)(m) // the key frame, whole, on the other channel
      on(s, oldOn)(c[2]![1]!) // frame 3's last chunk, late
      on(s, keyOn)(c[4]![0]!) // a delta behind the key frame
      paintAll()

      expect(ofType('frame-rejected')).toEqual([])
      expect(ofType('request-keyframe')).toEqual([])
      expect(decoded()).toEqual([['key', 1_000], ['delta', 2_000], ['key', 4_000], ['delta', 5_000]])
      // Counted where the stats put chunks of a frame moved past, not as loss:
      // the chunk frame 3 held when the key frame completed, and its late one.
      clock += 1_200
      on(s, keyOn)(agentChunks(6, wireFrame(false, 6_000, 900))[0]!)
      const stats = ofType('stats').at(-1)!
      expect(stats.chunkGaps).toBe(0)
      expect(stats.chunkStragglers).toBe(2)
    },
  )

  it.each(CHANNELS)('cell 3: a gap in the referenced frames, revealed on %s, gives one key-frame ask per debounce window', async (ch) => {
    const s = await session(mode)
    const send = on(s, ch)
    let seq = 0
    const whole = (key: boolean) => {
      seq++
      for (const m of agentChunks(seq, wireFrame(key, seq * 1_000, 900))) send(m)
    }
    /** A two-chunk referenced frame whose second chunk never arrives: its
     *  first carries the record's header, which says so (FR-148 P4b-6, rule 5). */
    const lost = () => {
      seq++
      send(agentChunks(seq, wireFrame(false, seq * 1_000, 20_000))[0]!)
    }
    whole(true)
    whole(false)
    paintAll()
    clock += 1_000 // past the resync debounce
    posted = []

    // One loss: the next frame completes over it.
    lost()
    whole(false)
    expect(ofType('frame-rejected')).toEqual([{ type: 'frame-rejected', reason: 'chunk-gap', gaps: 1 }])
    expect(ofType('request-keyframe')).toHaveLength(1)
    // A second loss and the deltas behind both, all inside the 250 ms window:
    // each gap is reported, and the window still asks once.
    clock += 50
    lost()
    whole(false)
    for (let i = 0; i < 15; i++) {
      clock += 10
      whole(false)
    }
    paintAll()
    expect(ofType('frame-rejected')).toHaveLength(2)
    expect(ofType('request-keyframe')).toHaveLength(1)

    // The next window. Behind the gap the gate holds the deltas and asks once a
    // window until the key frame lands, on either channel: the frames lost were
    // referenced, and the deltas behind them need them. (Before P4b-6 they
    // decoded on video-deadline, against the references that never came.)
    clock += 100
    whole(false)
    clock += 10
    whole(false)
    expect(ofType('request-keyframe')).toHaveLength(2)
    clock += 300
    whole(false)
    expect(ofType('request-keyframe')).toHaveLength(3)
    // The key frame ends it.
    whole(true)
    clock += 300
    whole(false)
    paintAll()
    expect(ofType('request-keyframe')).toHaveLength(3)
    expect(ofType('keyframe-acquired')).toHaveLength(1)
    const types = FakeDecoder.instances[0]!.chunks.map((c) => c.type)
    // 1-2 before the losses, then the key frame and the delta behind it.
    expect(types).toEqual(['key', 'delta', 'key', 'delta'])
  })
})

// ── Cell 4: a new viewer and an old agent ─────────────────────────────────────

interface Run {
  posted: Record<string, unknown>[]
  decoded: (string | number)[][]
}

/** Play `stream` on `video-bytes` alone, in order and whole, as an agent of
 *  today does, through a fresh worker. In the moved mode `idleDeadline` moves a
 *  `video-deadline` channel beside it that never carries a message. */
async function play(mode: Mode, stream: StreamFrame[], idleDeadline: boolean): Promise<Run> {
  vi.resetModules()
  FakeDecoder.instances = []
  posted = []
  painted = 0
  clock = 100_000
  const send = await boot({ chunkFraming: true, decodeRecover: true })
  let bytes: (buf: ArrayBuffer) => void
  if (mode === RELAYED) {
    bytes = (buf) => send({ type: 'chunk', bytes: buf, sentAt: performance.timeOrigin + clock })
  } else {
    const ch = new FakeChannel()
    const move: Record<string, unknown> = { type: 'video-channel', channel: ch }
    if (idleDeadline) move.deadline = new FakeChannel()
    send(move)
    ch.open()
    bytes = (buf) => ch.deliver(buf)
  }
  for (const f of stream) {
    clock += f.gapMs
    for (const m of agentChunks(f.seq, f.frame)) bytes(m)
    paintAll()
  }
  return { posted: [...posted], decoded: decoded() }
}

/** Today's worker on an ordered, lossless stream, as a model: every frame from
 *  the first key frame on reaches the decoder in order; the leading deltas wait
 *  at the gate, which asks once a debounce window; nothing is lost or late. */
function expectToday(run: Run, stream: StreamFrame[]): void {
  const first = stream.findIndex((f) => f.key)
  expect(run.decoded).toEqual(stream.slice(first).map((f) => [f.key ? 'key' : 'delta', f.timestampUs]))
  const of = (t: string) => run.posted.filter((m) => m.type === t)
  expect(of('frame-rejected')).toEqual([])
  expect(of('backlog-drop')).toEqual([])
  expect(of('keyframe-acquired')).toEqual([{ type: 'keyframe-acquired', droppedBefore: first }])
  expect(of('awaiting-keyframe')).toEqual(first > 0 ? [{ type: 'awaiting-keyframe', dropped: 1 }] : [])
  let t = 100_000
  let lastAsk = 0
  let asks = 0
  for (const f of stream.slice(0, first)) {
    t += f.gapMs
    if (t - lastAsk >= 250) {
      asks++
      lastAsk = t
    }
  }
  expect(of('request-keyframe')).toHaveLength(asks)
  const stats = of('stats')
  expect(stats.length).toBeGreaterThan(1)
  for (const st of stats) {
    expect(st.chunkGaps).toBe(0)
    expect(st.chunkStragglers).toBe(0)
  }
}

describe('FR-148 P4b-2 cell 4 — an old agent: nothing ever arrives on video-deadline', () => {
  const SEEDS = [0x1234, 0xbeef, 0x51ed, 0x2545f491]

  it.each(SEEDS)('seed %i: the worker decodes and says what it does today, frame for frame', async (seed) => {
    const stream = oldAgentStream(seed)
    // The stream is the shape the seed promises: leading deltas or not, key
    // frames apart, and frames across the chunk edges.
    expect(stream.filter((f) => f.key).length).toBeGreaterThan(1)
    expect(stream.some((f) => f.frame.length > 16 * 1024)).toBe(true)

    for (const mode of MODES) expectToday(await play(mode, stream, true), stream)

    // Moved, the idle channel beside video-bytes changes nothing the worker
    // says or decodes: every message, in order, field for field.
    const alone = await play(MOVED, stream, false)
    const beside = await play(MOVED, stream, true)
    expect(beside.decoded).toEqual(alone.decoded)
    expect(beside.posted).toEqual(alone.posted)
  })
})

// ── FR-148 P4b-5a: the key frames the worker completed whole, by channel ──────

describe.each(MODES)('FR-148 P4b-5a — the key frames completed whole, by channel, %s', (mode) => {
  /** The newest `stats`' count, read at a message 1.2 s on: a delta's lone
   *  chunk on `video-bytes`, which counts nothing. */
  const counted = (s: Session, seq: number) => {
    clock += 1_200
    s.bytes(agentChunks(seq, wireFrame(false, seq * 1_000, 900))[0]!)
    return ofType('stats').at(-1)!.kf
  }

  it('counts a key frame whole on the channel it came on, and a delta on neither', async () => {
    const s = await session(mode)
    const frames: [boolean, number, Channel][] = [
      [true, 40_000, 'video-bytes'],
      [false, 900, 'video-bytes'],
      [true, 40_000, 'video-deadline'],
      [false, 20_000, 'video-deadline'],
      [true, 900, 'video-deadline'],
      [false, 900, 'video-deadline'],
    ]
    frames.forEach(([key, size, ch], i) => {
      for (const m of agentChunks(i + 1, wireFrame(key, (i + 1) * 1_000, size))) on(s, ch)(m)
    })
    expect(counted(s, 7)).toEqual([1, 2])
    // Cumulative from the session's start: the next window keeps them.
    for (const m of agentChunks(8, wireFrame(true, 8_000, 900))) s.bytes(m)
    expect(counted(s, 9)).toEqual([2, 2])
  })

  it('counts no key frame the assembler never completed: evicted while partial, or straggling after', async () => {
    const s = await session(mode)
    const c = (seq: number, key: boolean, size: number) => agentChunks(seq, wireFrame(key, seq * 1_000, size))
    for (const m of c(1, true, 900)) s.bytes(m)
    // Key frame 2: two of its three chunks; then the first chunks of deltas 3
    // and 4, and key frame 5, whole in one chunk, which evicts key frame 2 and
    // takes 3 and 4 as stragglers.
    const two = c(2, true, 40_000)
    s.deadline(two[0]!)
    s.deadline(two[1]!)
    for (let seq = 3; seq <= 4; seq++) s.deadline(c(seq, false, 20_000)[0]!)
    for (const m of c(5, true, 900)) s.deadline(m)
    // Key frame 2's last chunk, and frame 3's, late: stragglers.
    s.deadline(two[2]!)
    s.deadline(c(3, false, 20_000)[1]!)
    expect(counted(s, 6)).toEqual([1, 1])
    const stats = ofType('stats').at(-1)!
    expect(stats.chunkGaps).toBe(1)
    expect(stats.chunkStragglers).toBe(4)
  })
})

describe('FR-148 P4b-5a — the count rides every stats of a framed session, and none of an unframed one', () => {
  it('framed: every stats carries both counts, from [0, 0]', async () => {
    const send = await boot({ chunkFraming: true, decodeRecover: true })
    const chunk = (buf: ArrayBuffer, deadline: boolean) =>
      send({ type: 'chunk', bytes: buf, sentAt: performance.timeOrigin + clock, ...(deadline ? { deadline } : {}) })
    for (let seq = 1; seq <= 12; seq++) {
      clock += 400
      const key = seq % 4 === 1
      for (const m of agentChunks(seq, wireFrame(key, seq * 1_000, 900))) chunk(m, seq > 6)
      paintAll()
    }
    const stats = ofType('stats')
    expect(stats.length).toBeGreaterThan(2)
    for (const st of stats) {
      expect(Array.isArray(st.kf) && (st.kf as unknown[]).length === 2, JSON.stringify(st.kf)).toBe(true)
    }
    // Key frames 1 and 5 on video-bytes, 9 on video-deadline.
    expect(stats.at(-1)!.kf).toEqual([2, 1])
  })

  it('unframed: no stats carries the key', async () => {
    const send = await boot({ chunkFraming: false, decodeRecover: true })
    for (let seq = 1; seq <= 12; seq++) {
      clock += 400
      send({ type: 'chunk', bytes: wireFrame(seq % 4 === 1, seq * 1_000, 900).buffer, sentAt: performance.timeOrigin + clock })
      paintAll()
    }
    const stats = ofType('stats')
    expect(stats.length).toBeGreaterThan(2)
    for (const st of stats) expect(st).not.toHaveProperty('kf')
  })
})

// ── FR-148 P4b-6 step 6a: an assembler per channel, and the frame order ───────

describe.each(MODES)('FR-148 P4b-6 step 6a — the frame order between the channels and the decoder, %s', (mode) => {
  const FLAGS = { key: 0x01, ref: 0x00, disc: 0x02 } as const
  type Kind = keyof typeof FLAGS
  /** Frame `seq`'s messages: a key frame, a referenced delta or a discardable
   *  one (bit 1) of `size` payload bytes, timestamped `seq` ms. */
  const rec = (seq: number, kind: Kind, size = 900) => agentChunks(seq, wireRecord(FLAGS[kind], seq * 1_000, size))
  const whole = (s: Session, ch: Channel, seq: number, kind: Kind, size?: number) => {
    for (const m of rec(seq, kind, size)) on(s, ch)(m)
  }
  /** The newest stats, 1.2 s on, read at the lone first chunk of a two-chunk
   *  frame on video-bytes, which completes nothing. */
  const statsNow = (s: Session) => {
    clock += 1_200
    s.bytes(rec(999, 'ref', 20_000)[0]!)
    return ofType('stats').at(-1)!
  }
  const ORDER0 = { gaps_unordered: 0, held: 0, late_discardable: 0, lost_discardable: 0 }

  it('cell 1: a delta lost whole on video-deadline closes the gate and asks one key frame', async () => {
    const s = await session(mode)
    whole(s, 'video-deadline', 1, 'key')
    whole(s, 'video-deadline', 2, 'ref')
    clock += 1_000 // past the resync debounce
    posted = []
    // Frame 3 is lost whole: no chunk of it comes, so no assembler sees it.
    whole(s, 'video-deadline', 4, 'ref')
    expect(ofType('frame-rejected')).toEqual([{ type: 'frame-rejected', reason: 'order-gap', seq: 4, last: 2 }])
    expect(ofType('request-keyframe')).toHaveLength(1)
    clock += 10
    whole(s, 'video-deadline', 5, 'ref')
    expect(ofType('request-keyframe')).toHaveLength(1)
    expect(decoded()).toEqual([['key', 1_000], ['delta', 2_000]])
    // The key frame mends it, and the delta behind it decodes.
    whole(s, 'video-deadline', 6, 'key')
    whole(s, 'video-deadline', 7, 'ref')
    expect(decoded()).toEqual([['key', 1_000], ['delta', 2_000], ['key', 6_000], ['delta', 7_000]])
    expect(ofType('keyframe-acquired')).toHaveLength(1)
    expect(statsNow(s).order).toEqual({ ...ORDER0, gaps_unordered: 1 })
  })

  it('cell 2: a discardable delta ahead of its reference waits for it and decodes after it', async () => {
    const s = await session(mode)
    whole(s, 'video-bytes', 1, 'key')
    clock += 1_000
    posted = []
    // Frame 2, referenced, in two chunks on video-bytes: the first comes, and
    // the second is in flight when 3, discardable and predicting from 2,
    // completes on video-deadline.
    const two = rec(2, 'ref', 20_000)
    s.bytes(two[0]!)
    clock += 5
    whole(s, 'video-deadline', 3, 'disc')
    expect(decoded()).toEqual([['key', 1_000]])
    clock += 5
    s.bytes(two[1]!)
    expect(decoded()).toEqual([['key', 1_000], ['delta', 2_000], ['delta', 3_000]])
    expect(ofType('frame-rejected')).toEqual([])
    expect(ofType('request-keyframe')).toEqual([])
    expect(statsNow(s)).toMatchObject({ chunkGaps: 0, chunkStragglers: 0, order: { ...ORDER0, held: 1 } })
  })

  it('cell 3: a discardable delta behind a newer frame handed over is dropped, never decoded', async () => {
    const s = await session(mode)
    whole(s, 'video-bytes', 1, 'key')
    whole(s, 'video-bytes', 2, 'ref')
    clock += 1_000
    posted = []
    // Frame 3, discardable, in two chunks on video-deadline: its first, then 4
    // on video-bytes, then its last. And 5 comes whole after 6.
    const three = rec(3, 'disc', 20_000)
    s.deadline(three[0]!)
    whole(s, 'video-bytes', 4, 'ref')
    s.deadline(three[1]!)
    whole(s, 'video-bytes', 6, 'ref')
    whole(s, 'video-deadline', 5, 'disc')
    expect(decoded()).toEqual([['key', 1_000], ['delta', 2_000], ['delta', 4_000], ['delta', 6_000]])
    expect(ofType('frame-rejected')).toEqual([])
    expect(ofType('request-keyframe')).toEqual([])
    // Counted where late chunks are: 3's two, and 5's one.
    expect(statsNow(s)).toMatchObject({ chunkGaps: 0, chunkStragglers: 3, order: { ...ORDER0, late_discardable: 2 } })
  })

  it('cell 4: a discardable delta lost, whole or partial, is no gap: no ask, the gate stays open', async () => {
    const s = await session(mode)
    whole(s, 'video-bytes', 1, 'key')
    whole(s, 'video-bytes', 2, 'ref')
    clock += 1_000
    posted = []
    // In part, its header in hand: 3's first chunk, then 5 completes over it
    // on video-deadline, and waits for 4.
    s.deadline(rec(3, 'disc', 20_000)[0]!)
    whole(s, 'video-deadline', 5, 'disc')
    whole(s, 'video-bytes', 4, 'ref')
    // Whole: 7 never comes.
    whole(s, 'video-bytes', 6, 'ref')
    whole(s, 'video-bytes', 8, 'ref')
    whole(s, 'video-deadline', 9, 'disc')
    // In part, its header lost: 11's second chunk alone, read as discardable
    // because discardable frames have come whole (5, 9).
    whole(s, 'video-bytes', 10, 'ref')
    s.deadline(rec(11, 'disc', 20_000)[1]!)
    whole(s, 'video-deadline', 13, 'disc')
    whole(s, 'video-bytes', 12, 'ref')
    expect(ofType('frame-rejected')).toEqual([])
    expect(ofType('request-keyframe')).toEqual([])
    expect(ofType('awaiting-keyframe')).toEqual([])
    expect(decoded().map(([, ts]) => (ts as number) / 1_000)).toEqual([1, 2, 4, 5, 6, 8, 9, 10, 12, 13])
    // The deadline assembler wrote both partials off; the order read both as discardable.
    expect(statsNow(s)).toMatchObject({ chunkGaps: 2, order: { ...ORDER0, held: 2, lost_discardable: 2 } })
  })

  it('cell 5: a partial on video-bytes survives a newer frame completing on video-deadline', async () => {
    const s = await session(mode)
    whole(s, 'video-bytes', 1, 'key')
    clock += 1_000
    posted = []
    // Key frame 2 crosses video-bytes in three chunks, and 3, discardable,
    // completes on video-deadline before 2's last.
    const two = rec(2, 'key', 40_000)
    s.bytes(two[0]!)
    s.bytes(two[1]!)
    whole(s, 'video-deadline', 3, 'disc')
    s.bytes(two[2]!)
    expect(decoded()).toEqual([['key', 1_000], ['key', 2_000], ['delta', 3_000]])
    // Whole: its own bytes, and no other frame's.
    expect(FakeDecoder.instances[0]!.chunks[1]!.data).toEqual(wireRecord(0x01, 2_000, 40_000).subarray(13))
    expect(ofType('frame-rejected')).toEqual([])
    expect(ofType('request-keyframe')).toEqual([])
    expect(statsNow(s)).toMatchObject({ chunkGaps: 0, chunkStragglers: 0, kf: [2, 0] })
  })

  it('cell 7: two frames handed over before either decodes read no gap', async () => {
    const s = await session(mode, {}, false)
    whole(s, 'video-deadline', 1, 'key')
    paintAll()
    clock += 1_000
    posted = []
    // Nothing comes out of the decoder from here: the order hands 3 over
    // behind 2 by its own record of what it handed over.
    whole(s, 'video-deadline', 2, 'ref')
    clock += 1
    whole(s, 'video-deadline', 3, 'ref')
    expect(decoded()).toEqual([['key', 1_000], ['delta', 2_000], ['delta', 3_000]])
    expect(ofType('frame-rejected')).toEqual([])
    expect(ofType('request-keyframe')).toEqual([])
    // And the hole that is one: 4 is lost whole, so 5 is a gap.
    clock += 1
    whole(s, 'video-deadline', 5, 'ref')
    expect(ofType('frame-rejected')).toEqual([{ type: 'frame-rejected', reason: 'order-gap', seq: 5, last: 3 }])
    expect(decoded()).toHaveLength(3)
  })

  it('cell 10: with roomler-rc-decode-recover=0, a gap on video-deadline leaves the gate open and nothing is declared', async () => {
    /** One lossy stream on video-deadline: 3 lost whole, 5 in part with its
     *  header, which says referenced, in hand. */
    const run = async (decodeRecover: boolean) => {
      vi.resetModules()
      FakeDecoder.instances = []
      posted = []
      painted = 0
      clock = 100_000
      const s = await session(mode, { decodeRecover })
      whole(s, 'video-deadline', 1, 'key')
      whole(s, 'video-deadline', 2, 'ref')
      clock += 1_000
      posted = []
      whole(s, 'video-deadline', 4, 'ref')
      s.deadline(rec(5, 'ref', 20_000)[0]!)
      clock += 300
      whole(s, 'video-deadline', 6, 'ref')
      const stats = statsNow(s)
      return {
        decoded: decoded(),
        rejected: ofType('frame-rejected').map((m) => m.reason),
        asks: ofType('request-keyframe').length,
        gated: ofType('awaiting-keyframe').length,
        stats,
      }
    }
    const off = await run(false)
    // Master's path: every delta behind both losses decodes, and the partial
    // one asks, as before.
    expect(off.decoded).toEqual([['key', 1_000], ['delta', 2_000], ['delta', 4_000], ['delta', 6_000]])
    expect(off.rejected).toEqual(['chunk-gap'])
    expect(off.asks).toBe(1)
    expect(off.gated).toBe(0)
    // No counts, and the page declares nothing (`useRemoteControl.videoDeadline.spec.ts`, cell 6).
    expect(off.stats).not.toHaveProperty('order')
    // The same stream with the switch on: the gate closes at the first loss.
    const on2 = await run(true)
    expect(on2.decoded).toEqual([['key', 1_000], ['delta', 2_000]])
    expect(on2.rejected).toEqual(['order-gap', 'chunk-gap'])
    expect(on2.gated).toBe(1)
    expect(on2.stats.order).toEqual({ ...ORDER0, gaps_unordered: 2 })
  })
})

// ── FR-148 P4b-6 step 6b: the decode path restarts in place ──────────────────

describe.each(MODES)('FR-148 P4b-6 step 6b — the decode path restarts in place, %s', (mode) => {
  const rec = (seq: number, key: boolean, size = 900) => agentChunks(seq, wireFrame(key, seq * 1_000, size))
  /** The page's message, whichever way the channels reach the worker. */
  const page = (msg: Record<string, unknown>) => scope.onmessage!({ data: msg })
  /** What decoder `i` was given, as [type, ms]. */
  const fed = (i: number) => FakeDecoder.instances[i]!.chunks.map((c) => [c.type, c.timestamp / 1_000])
  /** The newest decoder puts out what it was given; a closed one, nothing. */
  const out = new Map<FakeDecoder, number>()
  const paint = () => {
    const d = FakeDecoder.instances.at(-1)!
    let n = out.get(d) ?? 0
    while (d.state !== 'closed' && n < d.chunks.length) d.init.output(fakeFrame(d.chunks[n++]!.timestamp))
    out.set(d, n)
  }
  /** The browser's error path: the codec closes, then its callback runs. Closed,
   *  it throws on decode(), as WebCodecs does. */
  const fail = () => {
    const d = FakeDecoder.instances.at(-1)!
    d.state = 'closed'
    d.decode = () => {
      throw new DOMException('Cannot call decode on a closed codec.', 'InvalidStateError')
    }
    d.init.error(new Error('Decoding error.'))
  }
  let total = 0
  const deliver = (s: Session, ch: Channel, m: ArrayBuffer) => {
    total += m.byteLength
    on(s, ch)(m)
    paint()
  }
  const whole = (s: Session, ch: Channel, seq: number, key: boolean) => {
    for (const m of rec(seq, key)) deliver(s, ch, m)
  }
  beforeEach(() => {
    out.clear()
    total = 0
  })

  it('cell 5: restart-decode builds a new decoder, arms the gate, asks one key frame and keeps both channels', async () => {
    const s = await session(mode, {}, false)
    whole(s, 'video-bytes', 1, true)
    whole(s, 'video-deadline', 2, false)
    // Key frame 3 is partial on video-bytes, and 4 on video-deadline, when the page restarts.
    const three = rec(3, true, 20_000)
    const four = rec(4, false, 20_000)
    deliver(s, 'video-bytes', three[0]!)
    deliver(s, 'video-deadline', four[0]!)
    clock += 100
    posted = []
    page({ type: 'restart-decode', why: 'stall' })
    expect(FakeDecoder.instances).toHaveLength(2)
    expect(FakeDecoder.instances[0]!.state).toBe('closed')
    expect(FakeDecoder.instances[1]!.state).toBe('configured')
    expect(ofType('request-keyframe')).toHaveLength(1)
    expect(ofType('decode-restarted')).toEqual([{ type: 'decode-restarted', attempt: 1, framesDecoded: 2, kfWhole: [1, 0] }])
    // A stage of its own: no R1 message.
    expect(ofType('decode-recovering')).toEqual([])
    // Both partials were written off: their last chunks are late, and never decoded.
    deliver(s, 'video-bytes', three[1]!)
    deliver(s, 'video-deadline', four[1]!)
    // The gate is armed: a delta waits for a key frame, and asks nothing more.
    whole(s, 'video-bytes', 5, false)
    expect(fed(1)).toEqual([])
    expect(ofType('awaiting-keyframe')).toHaveLength(1)
    expect(ofType('request-keyframe')).toHaveLength(1)
    // Both channels still feed it: the key frame on one, the delta behind it on the other.
    whole(s, 'video-bytes', 6, true)
    whole(s, 'video-deadline', 7, false)
    expect(fed(1)).toEqual([['key', 6], ['delta', 7]])
    expect(ofType('frame-rejected')).toEqual([])
    expect(ofType('decode-recovered')).toEqual([])
    // framesDecoded and the byte counters run on from before the restart.
    clock += 1_200
    deliver(s, 'video-bytes', rec(8, false, 20_000)[0]!)
    expect(ofType('stats').at(-1)).toMatchObject({
      framesDecodedTotal: 4,
      bytesReceivedTotal: total,
      kf: [2, 0],
      chunkGaps: 0,
      chunkStragglers: 4,
    })
  })

  it("cell 11: a restart posts no decode-recovered and uses none of R1's budget", async () => {
    const s = await session(mode, {}, false)
    whole(s, 'video-bytes', 1, true)
    // R1 replaces a failed decoder in place, and its outage opens.
    clock += 50
    fail()
    expect(ofType('decode-recovering')).toHaveLength(1)
    // The page restarts the path before R1's key frame lands.
    page({ type: 'restart-decode', why: 'stall' })
    whole(s, 'video-bytes', 2, true)
    expect(fed(2)).toEqual([['key', 2]])
    expect(ofType('decode-recovered')).toEqual([])
    // R1's budget is as R1 left it: two more failures are in it, each
    // recovered and reported, and the third is past it.
    for (const seq of [3, 4]) {
      clock += 50
      fail()
      whole(s, 'video-bytes', seq, true)
    }
    expect(ofType('decode-recovering').map((m) => m.attempt)).toEqual([1, 1, 1])
    expect(ofType('decode-recovered')).toHaveLength(2)
    expect(ofType('decoder-error')).toEqual([])
    fail()
    expect(ofType('decoder-error')).toEqual([{ type: 'decoder-error', error: 'Decoding error.' }])
  })

  it("past R1's budget the worker reports once, and its dead decoder takes nothing until the page restarts it", async () => {
    const s = await session(mode, {}, false)
    whole(s, 'video-bytes', 1, true)
    for (const seq of [2, 3, 4]) {
      clock += 50
      fail()
      whole(s, 'video-bytes', seq, true)
    }
    expect(ofType('decode-recovering')).toHaveLength(3)
    fail()
    expect(ofType('decoder-error')).toHaveLength(1)
    // Frames keep coming while the page's ladder waits: none reaches the dead
    // decoder, so none reports again (each report is an rc:decode-error).
    whole(s, 'video-bytes', 5, true)
    whole(s, 'video-bytes', 6, false)
    expect(ofType('decode-error')).toEqual([])
    expect(ofType('decoder-error')).toHaveLength(1)
    // The page's restart brings it back.
    page({ type: 'restart-decode', why: 'error' })
    whole(s, 'video-bytes', 7, true)
    expect(fed(FakeDecoder.instances.length - 1)).toEqual([['key', 7]])
    expect(ofType('decode-restarted')).toEqual([{ type: 'decode-restarted', attempt: 1, framesDecoded: 4, kfWhole: [5, 0] }])
  })
})
