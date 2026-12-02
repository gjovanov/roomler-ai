// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #4679 — the cursor channel's `cursor:pos`, through the real composable. A
// device sends one when the pointer changes and re-states a still pointer once
// a second (a device from before #4679 sends one on every 8 ms poll), so an
// identical position must change nothing the page reads, and a position after
// a `cursor:hide` must show the pointer again. The peer is a fake
// `RTCPeerConnection` and the socket the WS store with its I/O stubbed, as in
// `useRemoteControl.bench.spec.ts`.
//
// How the view places and paints the pointer it draws is in
// `components/rcCursorOverlay.spec.ts`.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { effectScope, ref, watch } from 'vue'
import { createPinia, setActivePinia } from 'pinia'

vi.mock('@/api/client', () => ({ api: { get: vi.fn(async () => ({ ice_servers: [] })) } }))

import { useRemoteControl } from '@/composables/useRemoteControl'
import type { Agent, AgentCapabilities } from '@/stores/agents'
import { useWsStore } from '@/stores/ws'

const AGENT = '69f0000000000000000000c3'
const TENANT = '69f0000000000000000000a1'
const PERMS = 'VIEW | INPUT | CLIPBOARD | FILES | RECORD'

class FakeChannel {
  readyState: 'connecting' | 'open' | 'closing' | 'closed' = 'connecting'
  binaryType = 'blob'
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  onmessage: ((ev: { data: unknown }) => void) | null = null
  constructor(readonly label: string) {}
  send() {}
  close() {
    this.readyState = 'closed'
    this.onclose?.()
  }
  addEventListener() {}
  removeEventListener() {}
}

class FakePc {
  static all: FakePc[] = []
  connectionState = 'new'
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
    this.connectionState = 'closed'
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

/** A Windows device with a pointer: it advertises the data-channel transport
 *  beside WebRTC, as the fleet's devices do. */
function caps(): AgentCapabilities {
  return {
    codecs: ['h264', 'vp9'],
    has_input_permission: true,
    supports_clipboard: true,
    supports_file_transfer: true,
    max_simultaneous_sessions: 2,
    hw_encoders: ['openh264-sw', 'libvpx-vp9-444-sw'],
    transports: ['webrtc', 'data-channel-vp9-444'],
    video_cells: [
      { codec: 'h264', backend: 'openh264', chroma: ['yuv420'], hw: false },
      { codec: 'vp9', backend: 'libvpx', chroma: ['yuv420', 'yuv444'], hw: false },
    ],
  } as unknown as AgentCapabilities
}

/** The composable connected as far as its peer: its cursor channel is
 *  subscribed, and `say` hands that channel a message from the device. */
async function connected() {
  setActivePinia(createPinia())
  const ws = useWsStore()
  ws.sendRaw = () => {}
  ws.onRcMessage = () => () => {}
  ws.forceRedial = vi.fn()
  ws.setTenantAffinity = vi.fn()
  ws.getDialedTid = () => TENANT
  ws.status = 'connected'
  const agent = ref({ id: AGENT, capabilities: caps() } as unknown as Agent)
  const rc = useRemoteControl(agent, { userId: () => null })
  await rc.connect(AGENT, PERMS, false, TENANT)
  const cursor = FakePc.all[FakePc.all.length - 1]!.channels.find((c) => c.label === 'cursor')!
  expect(cursor.onmessage).toBeTypeOf('function')
  return {
    rc,
    say: (m: Record<string, unknown>) => cursor.onmessage!({ data: JSON.stringify(m) }),
  }
}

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
  localStorage.clear()
  // No loopback probe: the page would fetch 127.0.0.1 for a relay.
  localStorage.setItem('roomler-rc-local-relay', '0')
  vi.stubGlobal('RTCPeerConnection', FakePc)
  FakePc.all = []
  vi.spyOn(console, 'warn').mockImplementation(() => {})
  vi.spyOn(console, 'info').mockImplementation(() => {})
  vi.spyOn(console, 'log').mockImplementation(() => {})
})
afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
  localStorage.clear()
})

describe('#4679 — the viewer keeps one copy of the pointer and takes only changes', () => {
  it('an identical cursor:pos assigns nothing, and every cursor:pos still marks the pointer tracked and shown', async () => {
    const { rc, say } = await connected()
    say({ t: 'cursor:pos', id: 7, x: 10, y: 20 })
    expect(rc.cursor.value.pos).toEqual({ id: 7, x: 10, y: 20 })
    const held = rc.cursor.value
    const scope = effectScope()
    const reads = vi.fn()
    scope.run(() => watch(rc.cursor, reads, { flush: 'sync' }))

    // A still pointer re-stated (or a device from before #4679 polling): the
    // same object stays, and nothing that reads it runs again.
    say({ t: 'cursor:pos', id: 7, x: 10, y: 20 })
    say({ t: 'cursor:pos', id: 7, x: 10, y: 20 })
    expect(rc.cursor.value).toBe(held)
    expect(reads).not.toHaveBeenCalled()

    // A move, then a new image at the same place: each is taken.
    say({ t: 'cursor:pos', id: 7, x: 11, y: 20 })
    expect(rc.cursor.value).not.toBe(held)
    expect(rc.cursor.value.pos).toEqual({ id: 7, x: 11, y: 20 })
    say({ t: 'cursor:pos', id: 8, x: 11, y: 20 })
    expect(rc.cursor.value.pos).toEqual({ id: 8, x: 11, y: 20 })
    expect(reads).toHaveBeenCalledTimes(2)
    scope.stop()

    // Marking the pointer tracked and shown has nothing to show for an
    // identical message (the pointer is shown whenever a position is held),
    // so the handler's text says it: both run after the guarded assignment,
    // for every `cursor:pos`.
    const src = readFileSync(resolve(process.cwd(), 'src/composables/useRemoteControl.ts'), 'utf8')
    const from = src.indexOf("if (msg.t === 'cursor:pos') {")
    const branch = src.slice(from, src.indexOf("} else if (msg.t === 'cursor:peer') {", from))
    expect(branch).toMatch(/\r?\n( +)if \(next !== cursor\.value\) cursor\.value = next\r?\n/)
    expect(branch).toMatch(/\r?\n( +)\}\r?\n\1hostCursorTracked = true\r?\n\1onHostCursorShown\(\)\r?\n/)
  })

  it('a cursor:pos after a cursor:hide shows the pointer again, at the same place too', async () => {
    const { rc, say } = await connected()
    // The first position is always taken.
    say({ t: 'cursor:pos', id: 3, x: 640, y: 360 })
    expect(rc.cursor.value.pos).toEqual({ id: 3, x: 640, y: 360 })
    say({ t: 'cursor:hide' })
    expect(rc.cursor.value.pos).toBeNull()
    // The same position as before the hide: the viewer holds none now.
    say({ t: 'cursor:pos', id: 3, x: 640, y: 360 })
    expect(rc.cursor.value.pos).toEqual({ id: 3, x: 640, y: 360 })
  })
})
