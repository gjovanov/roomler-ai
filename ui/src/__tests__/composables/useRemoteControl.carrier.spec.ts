// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-148 AC33 — the toolbar's relay or direct word is the carrier the agent
// records, reconciled with this viewer's own leg. The agent says it on the
// session's control channel as `rc:carrier` (`{"t":"rc:carrier","carrier":
// "<code>"}`, `null` while its record is pending). Once one arrives it wins
// over `rc:video-info`'s `transport`, the agent's constrained flag; an agent
// that never sends one leaves today's word, byte for byte.
//
// `pathWord` and the parse are pure; the last block drives the real composable
// with a fake `RTCPeerConnection` and the WS store's I/O stubbed, as
// useRemoteControl.hold.spec.ts does, to show the message reaching the word.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'

vi.mock('@/api/client', () => ({ api: { get: vi.fn(async () => ({ ice_servers: [] })) } }))

import { parseControlInbound, pathWord, useRemoteControl, type RcVideoInfo } from '@/composables/useRemoteControl'
import { useWsStore } from '@/stores/ws'

/** An `rc:video-info` with the flag and its reason as given. */
function info(transport: string, transport_reason?: string): RcVideoInfo {
  return {
    codec: 'h264',
    encoder: 'h264_nvenc',
    hardware: true,
    chroma: 'yuv420',
    transport,
    native_w: 1920,
    native_h: 1080,
    viewers: 1,
    ...(transport_reason === undefined ? {} : { transport_reason }),
  }
}

/** The word as `statsCodecLabel` built it before AC33, kept here as the oracle. */
function todaysWord(flag: RcVideoInfo): string {
  return flag.transport === 'relay'
    ? flag.transport_reason === 'lan-captured'
      ? " · relay · VPN captures the host's LAN"
      : ' · relay'
    : flag.transport === 'direct'
      ? ' · direct'
      : ''
}

const DIRECT_CODES = ['direct', 'overlay_direct']
const RELAY_CODES = ['turn', 'turn_local', 'overlay_turn', 'derp', 'org_relay']
const FLAGS = [info('relay'), info('relay', 'lan-captured'), info('relay', 'other'), info('direct'), info(''), info('mesh')]
const LAN_CAPTURED = " · relay · VPN captures the host's LAN"

describe('FR-148 AC33 — pathWord', () => {
  it('names each of the carrier record codes', () => {
    for (const code of DIRECT_CODES) expect(pathWord(code, info('direct')), code).toBe(' · direct')
    for (const code of RELAY_CODES) expect(pathWord(code, info('relay')), code).toBe(' · relay')
    expect(pathWord('unknown', info('relay'))).toBe('')
  })

  it('a direct carrier wins over a relay flag', () => {
    for (const code of DIRECT_CODES) {
      expect(pathWord(code, info('relay')), code).toBe(' · direct')
      expect(pathWord(code, info('relay', 'lan-captured')), code).toBe(' · direct')
    }
  })

  it("a relay carrier wins over a direct flag, and keeps the flag's lan-captured reason", () => {
    for (const code of RELAY_CODES) {
      expect(pathWord(code, info('direct')), code).toBe(' · relay')
      expect(pathWord(code, info('')), code).toBe(' · relay')
      expect(pathWord(code, null), code).toBe(' · relay')
      expect(pathWord(code, info('relay', 'lan-captured')), code).toBe(LAN_CAPTURED)
      expect(pathWord(code, info('relay', 'other')), code).toBe(' · relay')
    }
  })

  it("with no rc:carrier the word is today's, byte for byte", () => {
    for (const flag of FLAGS) expect(pathWord(undefined, flag), JSON.stringify(flag)).toBe(todaysWord(flag))
    expect(pathWord(undefined, null)).toBe('')
    expect(pathWord(undefined, undefined)).toBe('')
  })

  it('a pending record, unknown and a code this page does not know give no word', () => {
    for (const flag of FLAGS) {
      expect(pathWord(null, flag), JSON.stringify(flag)).toBe('')
      expect(pathWord('unknown', flag), JSON.stringify(flag)).toBe('')
      expect(pathWord('quic_relay', flag), JSON.stringify(flag)).toBe('')
      expect(pathWord('', flag), JSON.stringify(flag)).toBe('')
      expect(pathWord('TURN', flag), JSON.stringify(flag)).toBe('')
    }
  })
})

describe('FR-148 AC33 — the parse', () => {
  const parse = (m: unknown) => parseControlInbound(JSON.stringify(m))

  it('keeps a code, any string, and null', () => {
    expect(parse({ t: 'rc:carrier', carrier: 'turn' })).toEqual({ kind: 'carrier', carrier: 'turn' })
    expect(parse({ t: 'rc:carrier', carrier: 'overlay_direct' })).toEqual({ kind: 'carrier', carrier: 'overlay_direct' })
    expect(parse({ t: 'rc:carrier', carrier: 'quic_relay' })).toEqual({ kind: 'carrier', carrier: 'quic_relay' })
    expect(parse({ t: 'rc:carrier', carrier: null })).toEqual({ kind: 'carrier', carrier: null })
    expect(parseControlInbound('{"t":"rc:carrier","carrier":"direct"}')).toEqual({ kind: 'carrier', carrier: 'direct' })
  })

  it('drops a carrier of any other type, a missing one, and a message that is not JSON', () => {
    for (const carrier of [1, true, false, {}, [], ['turn']]) {
      expect(parse({ t: 'rc:carrier', carrier }), JSON.stringify(carrier)).toBeNull()
    }
    expect(parse({ t: 'rc:carrier' })).toBeNull()
    expect(parseControlInbound('{"t":"rc:carrier","carrier":')).toBeNull()
    expect(parseControlInbound(42)).toBeNull()
  })

  it('still drops a t it does not know', () => {
    expect(parse({ t: 'rc:carrier2', carrier: 'turn' })).toBeNull()
    expect(parse({ t: 'rc:carriers', carrier: 'turn' })).toBeNull()
    expect(parse({ t: 'RC:CARRIER', carrier: 'turn' })).toBeNull()
    expect(parse({ t: 'rc:not-a-message', carrier: 'turn' })).toBeNull()
    expect(parse({ carrier: 'turn' })).toBeNull()
  })
})

// ── Through the real composable ────────────────────────────────────────────

const AGENT = '69f0000000000000000000c3'
const TENANT = '69f0000000000000000000a1'
const S1 = '69f0000000000000000000d1'
const PERMS = 'VIEW | INPUT | CLIPBOARD | FILES | RECORD'

class FakeChannel {
  readyState: 'connecting' | 'open' | 'closed' = 'connecting'
  binaryType = 'blob'
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  onmessage: ((ev: { data: unknown }) => void) | null = null
  sent: unknown[] = []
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
  bytes = 0
  channels: FakeChannel[] = []
  onconnectionstatechange: (() => void) | null = null
  ontrack: unknown = null
  onicecandidate: ((ev: { candidate: unknown }) => void) | null = null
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
  /** RTP bytes that grow on every read, so the media watchdog stays quiet. */
  async getStats() {
    this.bytes += 10_000
    return new Map([['in', { type: 'inbound-rtp', kind: 'video', bytesReceived: this.bytes, timestamp: Date.now() }]])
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

type Msg = Record<string, unknown>

function makeRig() {
  setActivePinia(createPinia())
  const ws = useWsStore()
  const handlers = new Map<string, Set<(m: any) => void>>()
  ws.sendRaw = () => {}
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
  const rc = useRemoteControl(ref(null), { userId: () => null })
  return {
    rc,
    deliver(m: Msg) {
      for (const h of [...(handlers.get(m.t as string) ?? [])]) h(m)
    },
    pc: () => FakePc.all[FakePc.all.length - 1]!,
    control: () => FakePc.all[FakePc.all.length - 1]!.channels.find((c) => c.label === 'control')!,
    /** One message from the agent on the session's control channel. */
    say(m: Msg) {
      FakePc.all[FakePc.all.length - 1]!.channels.find((c) => c.label === 'control')!.onmessage?.({ data: JSON.stringify(m) })
    },
  }
}
type Rig = ReturnType<typeof makeRig>

async function flush(ms = 0) {
  await vi.advanceTimersByTimeAsync(ms)
}

/** A live session: requested, created, offered, answered and connected, its
 *  control channel open. */
async function live(r: Rig) {
  await r.rc.connect(AGENT, PERMS, false, TENANT)
  r.deliver({ t: 'rc:session.created', session_id: S1, agent_id: AGENT })
  r.deliver({ t: 'rc:ready', session_id: S1 })
  await flush()
  r.deliver({ t: 'rc:sdp.answer', session_id: S1, sdp: 'v=0\r\n' })
  await flush()
  r.pc().setState('connected')
  r.control().open()
  await flush(1_000)
  expect(r.rc.phase.value).toBe('connected')
}

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(1_800_000_000_000)
  // No loopback probe: the page would fetch 127.0.0.1 for a relay.
  localStorage.setItem('roomler-rc-local-relay', '0')
  ;(globalThis as unknown as { RTCPeerConnection: unknown }).RTCPeerConnection = FakePc
  FakePc.all = []
})
afterEach(() => {
  vi.useRealTimers()
  localStorage.clear()
})

describe('FR-148 AC33 — rc:carrier through the composable', () => {
  it('the newest rc:carrier is the word, over the flag; an unknown t leaves it', async () => {
    const r = makeRig()
    await live(r)
    r.say({ t: 'rc:video-info', codec: 'h264', encoder: 'h264_nvenc', hardware: true, transport: 'direct' })
    expect(r.rc.sessionCarrier.value).toBeUndefined()
    expect(pathWord(r.rc.sessionCarrier.value, r.rc.videoInfo.value)).toBe(' · direct')

    r.say({ t: 'rc:carrier', carrier: null })
    expect(r.rc.sessionCarrier.value).toBeNull()
    expect(pathWord(r.rc.sessionCarrier.value, r.rc.videoInfo.value)).toBe('')

    r.say({ t: 'rc:carrier', carrier: 'direct' })
    expect(pathWord(r.rc.sessionCarrier.value, r.rc.videoInfo.value)).toBe(' · direct')

    r.say({ t: 'rc:carrier', carrier: 'turn' })
    expect(r.rc.sessionCarrier.value).toBe('turn')
    expect(pathWord(r.rc.sessionCarrier.value, r.rc.videoInfo.value)).toBe(' · relay')

    r.say({ t: 'rc:carriers', carrier: 'direct' })
    r.say({ t: 'rc:carrier', carrier: 7 })
    expect(r.rc.sessionCarrier.value).toBe('turn')

    r.say({ t: 'rc:carrier', carrier: 'direct' })
    expect(pathWord(r.rc.sessionCarrier.value, r.rc.videoInfo.value)).toBe(' · direct')
  })

  it('an ended session forgets its carrier, so the next agent says its own or the flag stands', async () => {
    const r = makeRig()
    await live(r)
    r.say({ t: 'rc:carrier', carrier: 'turn' })
    expect(r.rc.sessionCarrier.value).toBe('turn')
    r.rc.disconnect()
    await flush()
    expect(r.rc.sessionCarrier.value).toBeUndefined()
    expect(r.rc.videoInfo.value).toBeNull()
  })
})
