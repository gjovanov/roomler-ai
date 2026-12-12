// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-148 P4b-6 step 6b — a decode stall, or a decoder failing past R1's budget,
// restarts the viewer's decode path in place, keeping the peer, the consent and
// the input channel, and the media watchdog tells it from a dead transport,
// which still re-creates the session.
//
// Through the real composable, on a data-channel session: the peer is a fake
// `RTCPeerConnection`, the socket the WS store with its I/O stubbed, and the
// decode worker a fake that answers as the real one does: `decoder-configured`
// at its start, the moved channels' arrival, and to `restart-decode` one
// `request-keyframe` and `decode-restarted` with its whole key frame counts.
// Each second of a stall is one `stats` window from it (bytes on, no frame
// out), then the watchdog's tick. Every cell runs both ways the page delivers
// the video channels (R-13). The pure rules are in `rcDecodeRestart.spec.ts`,
// the worker's half in `workers/rcDcWorkerDeadline.spec.ts`.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'

vi.mock('@/api/client', () => ({ api: { get: vi.fn(async () => ({ ice_servers: [] })) } }))

import { decodeErrorStage, decodeErrorWireMessage, useRemoteControl } from '@/composables/useRemoteControl'
import { rememberedCellFailures } from '@/composables/videoCells'
import type { Agent, AgentCapabilities } from '@/stores/agents'
import { useWsStore } from '@/stores/ws'

const AGENT = '69f0000000000000000000c3'
const TENANT = '69f0000000000000000000a1'
const S1 = '69f0000000000000000000d1'
const PERMS = 'VIEW | INPUT | CLIPBOARD | FILES | RECORD'
const DC = 'data-channel-vp9-444'
/** Today's line when the watchdog re-creates a stalled session. */
const RECREATE = 'keyframe probe unanswered — re-creating session'

/** A device that sends VP9 over the data channel with chunk framing: the auto
 *  rank's pick on the default dial (`useRemoteControl.videoDeadline.spec.ts`). */
function caps(): AgentCapabilities {
  return {
    codecs: ['h264', 'vp9'],
    has_input_permission: true,
    supports_clipboard: true,
    supports_file_transfer: true,
    max_simultaneous_sessions: 2,
    hw_encoders: ['openh264-sw', 'libvpx-vp9-444-sw'],
    transports: ['webrtc', DC],
    video_cells: [
      { codec: 'h264', backend: 'openh264', chroma: ['yuv420'], hw: false },
      { codec: 'vp9', backend: 'libvpx', chroma: ['yuv420', 'yuv444'], hw: false },
    ],
    video: ['chunk-framing'],
  } as unknown as AgentCapabilities
}

class FakeChannel {
  readyState: 'connecting' | 'open' | 'closing' | 'closed' = 'connecting'
  binaryType = 'blob'
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  onmessage: ((ev: { data: unknown }) => void) | null = null
  readonly sent: unknown[] = []
  constructor(readonly label: string) {}
  send(d: unknown) {
    this.sent.push(d)
  }
  open() {
    this.readyState = 'open'
    this.onopen?.()
  }
  close() {
    if (this.readyState === 'closed') return
    this.readyState = 'closed'
    this.onclose?.()
  }
  addEventListener() {}
  removeEventListener() {}
}

class FakePc {
  static all: FakePc[] = []
  connectionState = 'new'
  closed = false
  readonly channels: FakeChannel[] = []
  onconnectionstatechange: (() => void) | null = null
  ontrack: unknown = null
  onicecandidate: unknown = null
  constructor(public config: unknown) {
    FakePc.all.push(this)
  }
  createDataChannel(label: string) {
    const c = new FakeChannel(label)
    this.channels.push(c)
    return c
  }
  addTransceiver() {
    return {}
  }
  getConfiguration() {
    return this.config
  }
  setConfiguration(c: unknown) {
    this.config = c
  }
  /** No RTP: on a data-channel session the picture is the worker's alone. */
  async getStats() {
    return new Map()
  }
  async createOffer() {
    return { type: 'offer', sdp: 'v=0\r\n' }
  }
  async setLocalDescription() {}
  async setRemoteDescription() {}
  async addIceCandidate() {}
  close() {
    this.closed = true
    this.connectionState = 'closed'
  }
  setState(s: string) {
    this.connectionState = s
    this.onconnectionstatechange?.()
  }
  addEventListener() {}
  removeEventListener() {}
  getReceivers() {
    return []
  }
  getTransceivers() {
    return []
  }
  getSenders() {
    return []
  }
}

type Msg = Record<string, any>

/** The decode worker, answering as `rc-dc-worker.ts` does. */
class FakeWorker {
  static all: FakeWorker[] = []
  readonly posts: Msg[] = []
  onmessage: ((ev: MessageEvent) => void) | null = null
  terminated = false
  /** Its whole key frame counts, `[video-bytes, video-deadline]`. */
  kf: [number, number] = [0, 0]
  /** Frames out of its decoder, from the session's start. */
  frames = 1
  bytes = 0
  /** Restarts since its last frame out. */
  restarts = 0
  constructor() {
    FakeWorker.all.push(this)
  }
  postMessage(msg: Msg) {
    this.posts.push(msg)
    const later = (m: Msg) => setTimeout(() => this.say(m), 0)
    if (msg.type === 'init-canvas') later({ type: 'decoder-configured', codec: msg.codec, pref: 'no-preference', colorSpace: null })
    if (msg.type === 'video-channel') later({ type: 'video-channel-attached' })
    if (msg.type === 'restart-decode') {
      this.restarts++
      later({ type: 'request-keyframe' })
      later({ type: 'decode-restarted', attempt: this.restarts, framesDecoded: this.frames, kfWhole: [...this.kf] })
    }
  }
  say(data: Msg) {
    if (!this.terminated) this.onmessage?.({ data } as MessageEvent)
  }
  terminate() {
    this.terminated = true
  }
  of(type: string) {
    return this.posts.filter((p) => p.type === type)
  }
  /** One stats window: bytes on (unless `bytes` is false), and its counts as they stand. */
  stats(bytes = true) {
    if (bytes) this.bytes += 10_000
    this.say({ type: 'stats', fps: 0, bytesReceivedTotal: this.bytes, framesDecodedTotal: this.frames, kf: [...this.kf] })
  }
  /** A frame out of the decoder. */
  paint() {
    this.frames++
    this.restarts = 0
  }
}

class FakeOffscreenCanvas {
  constructor(
    public width: number,
    public height: number,
  ) {}
}

function makeRig() {
  setActivePinia(createPinia())
  const ws = useWsStore()
  const sent: Msg[] = []
  const handlers = new Map<string, Set<(m: any) => void>>()
  ws.sendRaw = (m: unknown) => {
    sent.push(m as Msg)
  }
  ws.onRcMessage = (t: string, h: (m: any) => void) => {
    let s = handlers.get(t)
    if (!s) {
      s = new Set()
      handlers.set(t, s)
    }
    s.add(h)
    return () => {
      handlers.get(t)?.delete(h)
    }
  }
  ws.forceRedial = vi.fn()
  ws.setTenantAffinity = vi.fn()
  ws.getDialedTid = () => TENANT
  ws.status = 'connected'
  globalThis.fetch = vi.fn(async () => ({})) as unknown as typeof fetch
  const agent = ref({ id: AGENT, capabilities: caps() } as unknown as Agent)
  const rc = useRemoteControl(agent, { userId: () => null })
  const pc = () => FakePc.all[FakePc.all.length - 1]!
  const ch = (label: string) => pc().channels.find((c) => c.label === label)!
  return {
    rc,
    sent,
    deliver(m: Msg) {
      for (const h of [...(handlers.get(m.t) ?? [])]) h(m)
    },
    pc,
    ch,
    w: () => FakeWorker.all[FakeWorker.all.length - 1]!,
    sentOf: (t: string) => sent.filter((m) => m.t === t),
    /** What the page sent the agent on this session's `control` channel, by `t`. */
    controlOf: (t: string) =>
      ch('control')
        .sent.map((s) => JSON.parse(s as string) as Msg)
        .filter((m) => m.t === t),
  }
}
type Rig = ReturnType<typeof makeRig>

async function flush(ms = 0) {
  await vi.advanceTimersByTimeAsync(ms)
}

/** A live data-channel session, its control and input channels open; with
 *  `painted`, its first frame out and a tick that counted it, so the next
 *  frameless tick is the stall's first. */
async function live(painted = true): Promise<Rig> {
  const r = makeRig()
  await r.rc.connect(AGENT, PERMS, false, TENANT)
  r.deliver({ t: 'rc:session.created', session_id: S1, agent_id: AGENT })
  r.deliver({ t: 'rc:ready', session_id: S1 })
  await flush()
  r.deliver({ t: 'rc:sdp.answer', session_id: S1, sdp: 'v=0\r\n' })
  await flush()
  r.pc().setState('connected')
  r.ch('control').open()
  r.ch('input').open()
  await flush(1_000)
  expect(r.rc.phase.value).toBe('connected')
  expect(r.rc.dcActive.value).toBe(true)
  if (painted) {
    r.w().say({ type: 'first-frame', width: 1920, height: 1080 })
    r.w().stats()
    await flush(1_000)
  }
  return r
}

/** `n` seconds of a stall: a stats window (bytes on unless `bytes` is false,
 *  no frame out), then the watchdog's tick. */
async function stall(r: Rig, n: number, bytes = true) {
  for (let i = 0; i < n; i++) {
    r.w().stats(bytes)
    await flush(1_000)
  }
}

/** The worker's answer to a restart the last tick asked for. The fake answers
 *  in a 0 ms timer, which fake timers put 1 ms on when it is set while they
 *  run a timer, as the tick is: past the end of the stall second it came in. */
async function answer() {
  await flush(1)
}

let warn: { mock: { calls: unknown[][] } }
/** Every console.warn line, its arguments joined as the console shows them. */
const lines = () => warn.mock.calls.map((args) => args.map(String).join(' '))
const cellOf = () => [...rememberedCellFailures(AGENT, navigator.userAgent)]

beforeAll(() => {
  ;(globalThis as unknown as { VideoDecoder: unknown }).VideoDecoder = {
    isConfigSupported: async (config: { codec: string }) => ({ supported: true, config }),
  }
  Object.defineProperty(navigator, 'mediaCapabilities', {
    configurable: true,
    value: { decodingInfo: async () => ({ supported: true, smooth: true, powerEfficient: true }) },
  })
})
beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(1_800_000_000_000)
  localStorage.clear()
  // No loopback probe: the page would fetch 127.0.0.1 for a relay.
  localStorage.setItem('roomler-rc-local-relay', '0')
  vi.stubGlobal('RTCPeerConnection', FakePc)
  vi.stubGlobal('Worker', FakeWorker)
  vi.stubGlobal('OffscreenCanvas', FakeOffscreenCanvas)
  FakePc.all = []
  FakeWorker.all = []
  warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
  vi.spyOn(console, 'info').mockImplementation(() => {})
})
afterEach(() => {
  vi.useRealTimers()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
  localStorage.clear()
})

describe('FR-148 P4b-6 step 6b — rc:decode-error names the restart', () => {
  it('a restart in place is stage restart on the wire, which an agent of today reads as other', () => {
    expect(decodeErrorStage('decode-restarted')).toBe('restart')
    expect(decodeErrorWireMessage('vp9-444', 'decode-restarted', 'attempt 2, why stall', 'vp09.01.10.08')).toEqual({
      t: 'rc:decode-error',
      stage: 'restart',
      path: 'vp9-444',
      codec: 'vp09.01.10.08',
      error: 'attempt 2, why stall',
    })
    // Every other spelling is as before.
    expect(decodeErrorStage('decoder-configure-error')).toBe('configure')
    expect(decodeErrorStage('decode-recovering')).toBe('decode')
  })
})

const RELAYED = 'the channels relayed by the page'
const MOVED = 'the channels moved into the worker'

describe.each([RELAYED, MOVED])('FR-148 P4b-6 step 6b — the decode path restarts in place, %s', (mode) => {
  beforeEach(() => {
    if (mode === MOVED) localStorage.setItem('roomler-rc-dc-worker', '1')
  })

  /** The session as the restart must leave it: the same peer, worker and
   *  channels, all open, and nothing said to the server. */
  function kept(r: Rig, w: FakeWorker) {
    expect(r.sentOf('rc:terminate')).toEqual([])
    expect(r.pc().closed).toBe(false)
    expect(FakePc.all).toHaveLength(1)
    expect(r.ch('input').readyState).toBe('open')
    expect(r.ch('control').readyState).toBe('open')
    expect(r.rc.phase.value).toBe('connected')
    expect(r.rc.dcActive.value).toBe(true)
    expect(r.w()).toBe(w)
    expect(w.terminated).toBe(false)
    expect(w.of('close')).toEqual([])
  }

  it('cell 2: tick 10 of a decode stall restarts the decode path and sends no rc:terminate', async () => {
    const r = await live()
    const w = r.w()
    await stall(r, 9)
    // Tick 6's probe, as before.
    expect(r.controlOf('rc:keyframe')).toHaveLength(1)
    expect(w.of('restart-decode')).toEqual([])
    await stall(r, 1)
    expect(r.sentOf('rc:terminate')).toEqual([])
    expect(w.of('restart-decode')).toEqual([{ type: 'restart-decode', why: 'stall' }])
    kept(r, w)
    await answer()
    expect(lines()).toContain('[rc] vp9-444 decode path restarted in place - attempt 1, why stall, bytes moving, pc connected')
    expect(r.controlOf('rc:decode-error')).toEqual([
      { t: 'rc:decode-error', stage: 'restart', path: 'vp9-444', codec: w.of('init-canvas')[0]!.codec, error: 'attempt 1, why stall' },
    ])
    // The worker's key-frame ask went to the agent.
    expect(r.controlOf('rc:keyframe')).toHaveLength(2)
    // Ticks past 10 no longer re-create on their own while the ladder runs.
    await stall(r, 1)
    kept(r, w)
    expect(lines().filter((l) => l.includes(RECREATE))).toEqual([])
    if (mode === RELAYED) {
      // The page relays the channel to the same worker as before the restart.
      const buf = new ArrayBuffer(16)
      r.ch('video-bytes').onmessage!({ data: buf })
      expect(w.of('chunk').at(-1)).toMatchObject({ type: 'chunk', bytes: buf })
    }
  })

  it("cell 3: a decoder failing past R1's budget on a data-channel session keeps the path and restarts it in place", async () => {
    const r = await live()
    const w = r.w()
    w.say({ type: 'decoder-error', error: 'Decoding error.' })
    await flush()
    expect(lines().filter((l) => l.includes('auto-fallback to <video>'))).toEqual([])
    kept(r, w)
    expect(w.of('restart-decode')).toEqual([{ type: 'restart-decode', why: 'error' }])
    // FR-132 — the error is counted on the agent once, and the restart after it.
    expect(r.controlOf('rc:decode-error').map((m) => [m.stage, m.error])).toEqual([
      ['decode', 'Decoding error.'],
      ['restart', 'attempt 1, why error'],
    ])
    expect(lines()).toContain('[rc] vp9-444 decode path restarted in place - attempt 1, why error, bytes moving, pc connected')
    // A decode() that throws on the restarted decoder waits for the ladder's next step, 2 s on.
    w.say({ type: 'decode-error', error: 'A key frame is required' })
    await stall(r, 1)
    expect(w.of('restart-decode')).toHaveLength(1)
    await stall(r, 1)
    expect(w.of('restart-decode').map((m) => m.why)).toEqual(['error', 'error'])
    kept(r, w)
  })

  it('cell 4: decoder-configure-error after the first frame joins the ladder', async () => {
    const r = await live()
    const w = r.w()
    const configureError = { type: 'decoder-configure-error', codec: w.of('init-canvas')[0]!.codec, error: 'Unsupported configuration' }
    w.say(configureError)
    await flush()
    kept(r, w)
    expect(w.of('restart-decode')).toEqual([{ type: 'restart-decode', why: 'error' }])
    expect(r.controlOf('rc:decode-error').map((m) => m.stage)).toEqual(['configure', 'restart'])
    // The new decoder's configure() fails too: each restart on the ladder,
    // and the three, each fed a key frame, are the codec verdict (R-12).
    for (const wait of [2, 4]) {
      w.kf[0]++
      w.say(configureError)
      await stall(r, wait)
    }
    expect(w.of('restart-decode').map((m) => m.why)).toEqual(['error', 'error', 'error'])
    w.kf[0]++
    await stall(r, 7)
    expect(cellOf()).toEqual([])
    await stall(r, 1)
    expect(cellOf()).toHaveLength(1)
    expect(lines().filter((l) => l.includes('decoder cannot take this stream'))).toHaveLength(1)
  })

  it('cell 6: three restarts each fed a whole key frame with no frame out take the ban path', async () => {
    const r = await live()
    const w = r.w()
    const codec = w.of('init-canvas')[0]!.codec
    await stall(r, 10)
    // A whole key frame lands after each restart, on either channel; no frame comes out.
    w.kf[0]++
    await stall(r, 2)
    w.kf[1]++
    await stall(r, 4)
    w.kf[0]++
    expect(w.of('restart-decode')).toHaveLength(3)
    await stall(r, 7)
    kept(r, w)
    expect(cellOf()).toEqual([])
    await stall(r, 1)
    // Tick 24: the verdict, which bans the cell as a failure before the first frame does.
    const [cell] = cellOf()
    expect(cell).toMatch(/^vp9:yuv4(20|44)$/)
    expect(lines()).toContain(
      `[rc] vp9-444 decoder cannot take this stream (${cell}, ${codec}) - ${DC} banned for this page, renegotiating`,
    )
    expect(lines().filter((l) => l.includes(RECREATE))).toEqual([])
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
    expect(FakePc.all[0]!.closed).toBe(true)
    expect(w.terminated).toBe(true)
    // And renegotiates: every request after the verdict asks for another
    // transport (with no answer from a server, the page asks again at 4 s).
    await flush(5_000)
    const requests = r.sentOf('rc:session.request')
    expect(requests.length).toBeGreaterThanOrEqual(2)
    expect(requests[0]!.preferred_transport).toBe(DC)
    expect(requests.slice(1).map((q) => q.preferred_transport)).not.toContain(DC)
  })

  it('cell 7: restarts whose key frames never land whole hand over to the re-create after 3', async () => {
    const r = await live()
    const w = r.w()
    await stall(r, 23)
    expect(w.of('restart-decode')).toHaveLength(3)
    kept(r, w)
    await stall(r, 1)
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
    expect(FakePc.all[0]!.closed).toBe(true)
    expect(lines()).toContain('[rc] media stalled 24 s, 3 restarts in place, 0 fed a whole key frame — re-creating session')
    expect(cellOf()).toEqual([])
  })

  it('cell 8: a mixed run of three restarts hands over to the re-create', async () => {
    const r = await live()
    const w = r.w()
    await stall(r, 10)
    w.kf[1]++
    await stall(r, 13)
    kept(r, w)
    await stall(r, 1)
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
    expect(lines()).toContain('[rc] media stalled 24 s, 3 restarts in place, 1 fed a whole key frame — re-creating session')
    expect(cellOf()).toEqual([])
  })

  it('cell 9: a frame out resets the ladder and both counts', async () => {
    const r = await live()
    const w = r.w()
    await stall(r, 12)
    expect(w.of('restart-decode')).toHaveLength(2)
    // A frame out, after two restarts that were fed nothing.
    w.paint()
    await stall(r, 1)
    // A new stall: nothing at what was the old ladder's step, its restart at its own tick 10.
    await stall(r, 9)
    expect(w.of('restart-decode')).toHaveLength(2)
    await stall(r, 1)
    expect(w.of('restart-decode')).toHaveLength(3)
    await answer()
    expect(lines().filter((l) => l.includes('decode path restarted in place - attempt 1, why stall'))).toHaveLength(2)
    // Three restarts, each fed: the verdict, which the two before the frame would have made a mixed run.
    w.kf[0]++
    await stall(r, 2)
    w.kf[0]++
    await stall(r, 4)
    w.kf[0]++
    await stall(r, 7)
    kept(r, w)
    await stall(r, 1)
    expect(cellOf()).toHaveLength(1)
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
  })

  // Bytes read as stopped once the worker's count has not grown for 3 s, at
  // tick 13; the peer and `control` at the next tick, 11.
  it.each([
    ['bytes stop', 13, 2, (_r: Rig): void => {}, false],
    ['pc leaves connected', 11, 1, (r: Rig): void => r.pc().setState('disconnected'), true],
    ['control closes', 11, 1, (r: Rig): void => void (r.ch('control').readyState = 'closing'), true],
  ] as const)(
    'cell 10: a stall that turns transport mid-ladder re-creates at once (%s)',
    async (_what, at, restarts, turn, bytes) => {
      const r = await live()
      const w = r.w()
      await stall(r, 10)
      expect(w.of('restart-decode')).toHaveLength(1)
      turn(r)
      await stall(r, at - 11, bytes)
      expect(r.sentOf('rc:terminate')).toEqual([])
      await stall(r, 1, bytes)
      expect(r.sentOf('rc:terminate')).toHaveLength(1)
      expect(w.of('restart-decode')).toHaveLength(restarts)
      expect(FakePc.all[0]!.closed).toBe(true)
      expect(lines().filter((l) => l.includes('re-creating session'))).toHaveLength(1)
      expect(cellOf()).toEqual([])
    },
  )

  // ── Guard cells: green on 6a and after ──────────────────────────────────

  // The state as the watchdog reads it, its event not yet come: the peer's own
  // `disconnected` fuse, and `control`'s close handler, re-create on their own.
  it.each([
    ['no bytes', (_r: Rig): void => {}, false],
    ['pc not connected', (r: Rig): void => void (r.pc().connectionState = 'connecting'), true],
    ['control closed', (r: Rig): void => void (r.ch('control').readyState = 'closing'), true],
  ] as const)(
    'guard: a stall with %s re-creates at tick 10 through teardown, pc closed and input closed (R15, R21)',
    async (_what, turn, bytes) => {
      const r = await live()
      const w = r.w()
      turn(r)
      await stall(r, 9, bytes)
      expect(r.sentOf('rc:terminate')).toEqual([])
      await stall(r, 1, bytes)
      expect(r.sentOf('rc:terminate')).toHaveLength(1)
      expect(w.of('restart-decode')).toEqual([])
      expect(lines().filter((l) => l.includes(RECREATE))).toHaveLength(1)
      expect(FakePc.all[0]!.closed).toBe(true)
      expect(FakePc.all[0]!.channels.find((c) => c.label === 'input')!.readyState).toBe('closed')
      expect(w.terminated).toBe(true)
    },
  )

  it.each([
    ['rc:media-unavailable', { t: 'rc:media-unavailable', code: 'no_display', hint: '' }],
    ['a consent wait', { t: 'rc:media-waiting', for: 'person_at_screen', waits_ms: 60_000, hint: '' }],
  ] as const)('guard: %s holds the count at 0: no probe, no restart, no re-create', async (_what, said) => {
    const r = await live()
    const w = r.w()
    r.ch('control').onmessage!({ data: JSON.stringify(said) })
    await stall(r, 30)
    expect(r.controlOf('rc:keyframe')).toEqual([])
    expect(w.of('restart-decode')).toEqual([])
    expect(r.sentOf('rc:terminate')).toEqual([])
  })

  it('guard: a failure before the first frame bans the transport and renegotiates', async () => {
    const r = await live(false)
    const w = r.w()
    w.say({ type: 'decoder-error', error: 'Unsupported configuration' })
    await flush()
    expect(w.of('restart-decode')).toEqual([])
    expect(w.terminated).toBe(true)
    expect(lines()).toContain(`[rc] ${DC} banned for this page (decoder failed before first frame) - reconnecting on the next-best transport`)
    expect(cellOf()).toHaveLength(1)
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
  })

  it('guard: with roomler-rc-decode-recover=0 the watchdog re-creates at tick 10 whatever moves', async () => {
    localStorage.setItem('roomler-rc-decode-recover', '0')
    const r = await live()
    const w = r.w()
    await stall(r, 9)
    expect(r.sentOf('rc:terminate')).toEqual([])
    await stall(r, 1)
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
    expect(lines().filter((l) => l.includes(RECREATE))).toHaveLength(1)
    expect(w.of('restart-decode')).toEqual([])
  })

  it('guard: with roomler-rc-decode-recover=0 an error after the first frame stops the path, as before', async () => {
    localStorage.setItem('roomler-rc-decode-recover', '0')
    const r = await live()
    const w = r.w()
    w.say({ type: 'decoder-error', error: 'Decoding error.' })
    await flush()
    expect(lines().filter((l) => l.includes('auto-fallback to <video>'))).toHaveLength(1)
    expect(w.of('restart-decode')).toEqual([])
    expect(w.terminated).toBe(true)
    expect(r.rc.dcActive.value).toBe(false)
    expect(r.sentOf('rc:terminate')).toEqual([])
  })
})
