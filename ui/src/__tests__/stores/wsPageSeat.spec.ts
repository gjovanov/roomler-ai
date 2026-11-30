// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-162 P2 (#4686) — the page's part of a seat for each page.
 *
 * A pod gives each page of a person one seat, by the id the page sends as
 * `page=` on every dial. When the person holds more pages than the pod keeps
 * connected, the pod tells one page so: a `socket:seat_ended` line, then a
 * close with code 4030. That page waits for its person. No path of it dials by
 * itself until it comes into view again or its person presses the notice's
 * button. Every other end of a socket is answered with a dial 3 s later.
 *
 * The page takes itself for connected at the server's `connected` frame, not at
 * the socket's open, so a dial that is told sets nothing off on the page.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { setActivePinia, createPinia } from 'pinia'
import { watch } from 'vue'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'

vi.mock('@/plugins/router', () => ({
  default: { push: vi.fn() },
}))

vi.mock('@/composables/usePush', () => ({
  subscribePush: vi.fn(() => Promise.resolve()),
  unsubscribePush: vi.fn(() => Promise.resolve()),
}))

vi.mock('@/api/client', () => ({
  api: { get: vi.fn(), post: vi.fn(), put: vi.fn(), delete: vi.fn() },
}))

vi.mock('@/stores/conference', () => ({
  useConferenceStore: vi.fn(() => ({ isInCall: false, roomId: null, leaveRoom: vi.fn() })),
}))

/** Every socket the store made, oldest first. */
const dials: FakeSocket[] = []

/**
 * A browser WebSocket as the store sees it, driven by the test the way the
 * server drives a real one. Like a browser, it delivers a frame only while
 * OPEN, and a `close()` from the page starts the closing handshake without a
 * close event: that comes when the test ends the socket.
 */
class FakeSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3

  readonly url: string
  readyState = FakeSocket.CONNECTING
  onopen: ((ev: Event) => void) | null = null
  onmessage: ((ev: { data: string }) => void) | null = null
  onclose: ((ev: { code: number; reason: string; wasClean: boolean }) => void) | null = null
  onerror: ((ev: Event) => void) | null = null
  readonly sent: string[] = []
  closedByPage = false

  constructor(url: string) {
    this.url = url
    dials.push(this)
  }

  send(data: string) {
    this.sent.push(data)
  }

  close() {
    this.closedByPage = true
    if (this.readyState < FakeSocket.CLOSING) this.readyState = FakeSocket.CLOSING
  }

  /** The upgrade is answered. */
  opens() {
    this.readyState = FakeSocket.OPEN
    this.onopen?.(new Event('open'))
  }

  /** The server writes a text frame. */
  says(frame: unknown) {
    if (this.readyState !== FakeSocket.OPEN) return
    this.onmessage?.({ data: JSON.stringify(frame) })
  }

  /** The socket ends, and its close event carries `code`. */
  ends(code: number, reason = '') {
    this.readyState = FakeSocket.CLOSED
    this.onclose?.({ code, reason, wasClean: code !== 1006 })
  }

  /** The error event a browser fires ahead of a failed socket's close. */
  fails() {
    this.onerror?.(new Event('error'))
  }
}

vi.stubGlobal('WebSocket', FakeSocket)

import { useWsStore } from '@/stores/ws'

const TID = '0123456789abcdef01234567'
/** 16 random bytes in base64url with no padding. */
const PAGE_ID_SHAPE = /^[A-Za-z0-9_-]{22}$/
const SEAT_ENDED = { type: 'socket:seat_ended' }

function connectedFrame(connectionId: string) {
  return { type: 'connected', user_id: '65aaaaaaaaaaaaaaaaaaaaaa', connection_id: connectionId }
}

function last(): FakeSocket {
  const s = dials[dials.length - 1]
  if (!s) throw new Error('no dial was made')
  return s
}

function pageOf(s: FakeSocket): string | null {
  return new URL(s.url).searchParams.get('page')
}

function pings(s: FakeSocket): number {
  return s.sent.filter((m) => (JSON.parse(m) as { type?: string }).type === 'ping').length
}

let visibility: DocumentVisibilityState = 'visible'

/** The page is shown or hidden, and the document says so. */
function showPage(state: DocumentVisibilityState) {
  visibility = state
  document.dispatchEvent(new Event('visibilitychange'))
}

let reconnected = 0
const onReconnected = () => {
  reconnected += 1
}

/**
 * A Storage that records its writes. Both of the browser's are replaced by one
 * for each test: a Node that has a `localStorage` of its own (Node 25 and
 * later) keeps it in place of jsdom's, so the test sets what the store reads.
 */
function memoryStorage() {
  const items = new Map<string, string>()
  return {
    get length() {
      return items.size
    },
    key: (i: number) => [...items.keys()][i] ?? null,
    getItem: (k: string) => items.get(k) ?? null,
    setItem: vi.fn((k: string, v: string) => {
      items.set(k, String(v))
    }),
    removeItem: vi.fn((k: string) => {
      items.delete(k)
    }),
    clear: vi.fn(() => items.clear()),
  }
}

let local = memoryStorage()
let session = memoryStorage()

/** A store whose first socket is open and has had its `connected` frame. */
function connectedStore() {
  const ws = useWsStore()
  ws.connect()
  const s = last()
  s.opens()
  s.says(connectedFrame('c-1'))
  return { ws, s }
}

/** A connected store whose seat the pod then ended: the line, then the close. */
function parkedStore() {
  const { ws, s } = connectedStore()
  s.says(SEAT_ENDED)
  s.ends(4030, 'seat-ended')
  return { ws, s }
}

beforeEach(() => {
  setActivePinia(createPinia())
  vi.useFakeTimers()
  dials.length = 0
  reconnected = 0
  visibility = 'visible'
  Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => visibility })
  local = memoryStorage()
  session = memoryStorage()
  vi.stubGlobal('localStorage', local)
  vi.stubGlobal('sessionStorage', session)
  vi.stubGlobal('location', { protocol: 'http:', host: 'localhost:5000', pathname: '/' })
  window.addEventListener('ws:reconnected', onReconnected)
})

afterEach(() => {
  // A parked store listens for the page's visibility. A sign-out ends that,
  // so no test starts with a listener of the one before it.
  useWsStore().disconnect()
  window.removeEventListener('ws:reconnected', onReconnected)
  delete (document as unknown as Record<string, unknown>).visibilityState
  vi.useRealTimers()
})

describe('FR-162 P2: the page names itself on every dial', () => {
  it('carries one 22-character page id on every dial, after the tid when there is one', () => {
    const ws = useWsStore()
    ws.connect()
    const first = last()
    const id = pageOf(first)
    expect(id ?? '').toMatch(PAGE_ID_SHAPE)
    expect(new URL(first.url).search).toBe(`?page=${id}`)

    // A drop: the dial 3 s later names the same page.
    first.opens()
    first.says(connectedFrame('c-1'))
    first.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(2)
    expect(new URL(last().url).search).toBe(`?page=${id}`)

    // With a tid: the tid first, then the same page.
    ws.setTenantAffinity(TID)
    last().opens()
    last().says(connectedFrame('c-2'))
    ws.forceRedial()
    expect(dials).toHaveLength(3)
    expect(new URL(last().url).search).toBe(`?tid=${TID}&page=${id}`)
  })

  it('keeps the id in memory: nothing goes to localStorage, sessionStorage or a cookie', () => {
    const cookie = document.cookie
    const { ws, s } = connectedStore()
    s.ends(1006)
    vi.advanceTimersByTime(3_000)
    ws.forceRedial()
    expect(dials).toHaveLength(3)
    expect(local.setItem).not.toHaveBeenCalled()
    expect(session.setItem).not.toHaveBeenCalled()
    expect(local.length).toBe(0)
    expect(session.length).toBe(0)
    expect(document.cookie).toBe(cookie)
  })

  it('makes a new id when the page loads again', async () => {
    useWsStore().connect()
    const before = pageOf(last())
    vi.resetModules()
    const pinia = await import('pinia')
    const reloaded = await import('@/stores/ws')
    pinia.setActivePinia(pinia.createPinia())
    reloaded.useWsStore().connect()
    expect(dials).toHaveLength(2)
    const after = pageOf(last())
    expect(after ?? '').toMatch(PAGE_ID_SHAPE)
    expect(after).not.toBe(before)
  })
})

describe("FR-162 P2: connected is the server's connected frame", () => {
  it('stays connecting at the open, and is connected with its id at the frame', () => {
    const ws = useWsStore()
    ws.connect()
    const s = last()
    s.opens()
    expect(ws.status).toBe('connecting')
    expect(ws.connectionId).toBeNull()
    s.says(connectedFrame('c-1'))
    expect(ws.status).toBe('connected')
    expect(ws.connectionId).toBe('c-1')
  })

  it('says reconnected once on a later connection, at its frame and not at its open', () => {
    const { s } = connectedStore()
    // A page's first connection is no reconnect.
    expect(reconnected).toBe(0)
    s.ends(1006)
    vi.advanceTimersByTime(3_000)
    const again = last()
    again.opens()
    expect(reconnected).toBe(0)
    again.says(connectedFrame('c-2'))
    expect(reconnected).toBe(1)
    vi.advanceTimersByTime(60_000)
    expect(reconnected).toBe(1)
  })

  it('starts the 30 s ping at the frame, and runs one ping when the frame comes twice', () => {
    const ws = useWsStore()
    ws.connect()
    const s = last()
    s.opens()
    vi.advanceTimersByTime(30_000)
    expect(pings(s)).toBe(0)
    s.says(connectedFrame('c-1'))
    s.says(connectedFrame('c-1'))
    vi.advanceTimersByTime(30_000)
    expect(pings(s)).toBe(1)
    vi.advanceTimersByTime(30_000)
    expect(pings(s)).toBe(2)
  })
})

describe('FR-162 P2: a page told that its seat ended', () => {
  it('parks at the line and the 4030 close after it, and dials by no path of its own', () => {
    const { ws, s } = parkedStore()
    expect(ws.parked).toBe(true)
    expect(ws.status).toBe('disconnected')
    expect(ws.connectionId).toBeNull()
    // The page closes the socket it was told on, and sends nothing more on it.
    expect(s.closedByPage).toBe(true)

    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(30_000)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(10 * 60_000)
    expect(dials).toHaveLength(1)
    expect(pings(s)).toBe(0)

    ws.connect()
    expect(dials).toHaveLength(1)
    ws.forceRedial()
    expect(dials).toHaveLength(1)
    expect(ws.parked).toBe(true)
  })

  it('parks at a 4030 close with no line before it', () => {
    const { ws, s } = connectedStore()
    s.ends(4030, 'seat-ended')
    expect(ws.parked).toBe(true)
    expect(ws.status).toBe('disconnected')
    expect(ws.connectionId).toBeNull()

    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(30_000)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(10 * 60_000)
    expect(dials).toHaveLength(1)

    ws.connect()
    expect(dials).toHaveLength(1)
    ws.forceRedial()
    expect(dials).toHaveLength(1)
  })

  it('sets off nothing when the line is the first frame of a dial', () => {
    const { s } = connectedStore()
    s.ends(1006)
    vi.advanceTimersByTime(3_000)
    const ws = useWsStore()
    const seen: string[] = []
    const stop = watch(
      () => ws.status,
      (v) => seen.push(v),
      { flush: 'sync' },
    )
    const told = last()
    told.opens()
    told.says(SEAT_ENDED)
    told.ends(4030, 'seat-ended')
    stop()
    expect(seen).not.toContain('connected')
    expect(reconnected).toBe(0)
    expect(ws.parked).toBe(true)
    expect(ws.connectionId).toBeNull()
    vi.advanceTimersByTime(10 * 60_000)
    expect(pings(told)).toBe(0)
    expect(dials).toHaveLength(2)
  })
})

describe('FR-162 P2: a parked page dials again when its person comes back to it', () => {
  it('dials once when the page comes into view again', () => {
    visibility = 'hidden'
    const { ws } = parkedStore()
    showPage('visible')
    expect(ws.parked).toBe(false)
    expect(dials).toHaveLength(2)
    expect(ws.status).toBe('connecting')
    // Another event while that dial is under way makes no second one.
    showPage('visible')
    expect(dials).toHaveLength(2)
  })

  it('stays parked while in view, until the page is hidden and shown again', () => {
    const { ws } = parkedStore()
    vi.advanceTimersByTime(10 * 60_000)
    expect(dials).toHaveLength(1)
    showPage('hidden')
    expect(dials).toHaveLength(1)
    expect(ws.parked).toBe(true)
    showPage('visible')
    expect(dials).toHaveLength(2)
    expect(ws.parked).toBe(false)
  })

  it("dials once when its person presses the notice's button", () => {
    const { ws } = parkedStore()
    ws.resume()
    expect(ws.parked).toBe(false)
    expect(dials).toHaveLength(2)
    ws.resume()
    expect(dials).toHaveLength(2)
  })

  it('answers an ordinary end of the socket it dials back with a dial 3 s later', () => {
    const { ws } = parkedStore()
    ws.resume()
    const again = last()
    again.opens()
    again.says(connectedFrame('c-2'))
    expect(ws.status).toBe('connected')
    expect(ws.connectionId).toBe('c-2')
    again.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(3)
  })

  it('says reconnected at its first frame after a park, even when it was told at its first dial', () => {
    // What the page shows was fetched before the park, and pushes did not
    // reach it while it was parked: the shell refetches at `ws:reconnected`.
    const ws = useWsStore()
    ws.connect()
    const told = last()
    told.opens()
    told.says(SEAT_ENDED)
    told.ends(4030, 'seat-ended')
    ws.resume()
    const again = last()
    again.opens()
    expect(reconnected).toBe(0)
    again.says(connectedFrame('c-2'))
    expect(reconnected).toBe(1)
  })
})

describe('FR-162 P2: every other end is answered with a dial 3 s later', () => {
  it.each([1006, 1000, 4003])('redials 3 s after a close with code %i', (code) => {
    const { ws, s } = connectedStore()
    s.ends(code)
    expect(ws.status).toBe('disconnected')
    expect(ws.connectionId).toBeNull()
    vi.advanceTimersByTime(2_999)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(1)
    expect(dials).toHaveLength(2)
  })

  it('redials 3 s after an error with no open, and says nothing of a reconnect', () => {
    const { s } = connectedStore()
    s.ends(1006)
    vi.advanceTimersByTime(3_000)
    const refused = last()
    refused.fails()
    expect(refused.closedByPage).toBe(true)
    refused.ends(1006)
    vi.advanceTimersByTime(2_999)
    expect(dials).toHaveLength(2)
    vi.advanceTimersByTime(1)
    expect(dials).toHaveLength(3)
    expect(reconnected).toBe(0)
  })
})

describe('FR-162 P2: a sign-out', () => {
  it('clears the parked state, and the next sign-in dials', () => {
    const { ws } = parkedStore()
    ws.disconnect()
    expect(ws.parked).toBe(false)
    ws.connect()
    expect(dials).toHaveLength(2)
  })

  it('does not park on a 4030 close of the socket the sign-out closed', () => {
    const { ws, s } = connectedStore()
    ws.disconnect()
    s.ends(4030, 'seat-ended')
    expect(ws.parked).toBe(false)
    ws.connect()
    expect(dials).toHaveLength(2)
  })
})

// The shell is too large to mount; its banners are read from the source, as
// `components/orgChangeSourceSites.spec.ts` reads its other sites.
describe("FR-162 P2: the shell's notice", () => {
  const shell = readFileSync(resolve(process.cwd(), 'src/components/layout/AppLayout.vue'), 'utf8').replace(
    /\r\n/g,
    '\n',
  )

  it('shows the parked notice in place of the connecting and disconnected banners', () => {
    const parked = shell.indexOf('v-if="wsStore.parked"')
    const connecting = shell.indexOf(`v-else-if="wsStore.status === 'connecting'"`)
    const disconnected = shell.indexOf(`v-else-if="wsStore.status === 'disconnected'"`)
    expect(parked).toBeGreaterThan(-1)
    expect(connecting).toBeGreaterThan(parked)
    expect(disconnected).toBeGreaterThan(connecting)
  })

  it("dials back from the notice's button", () => {
    const start = shell.indexOf('v-if="wsStore.parked"')
    expect(start).toBeGreaterThan(-1)
    const notice = shell.slice(start, shell.indexOf('</v-alert>', start))
    expect(notice).toContain('@click="wsStore.resume()"')
    expect(notice).toContain('Reconnect')
  })
})
