// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
import { describe, it, expect, vi } from 'vitest'
import { beginAttempt, type RcConnectTiming } from '@/composables/rcConnectTiming'
import {
  buildConnectTimingUpload,
  createConnectTimingUploader,
  mobileBrowser,
  uaFamily,
  RC_CONNECT_LOG_TARGET,
  RC_CONNECT_RECORD_VERSION,
  RC_CONNECT_UPLOAD_MAX_PER_MIN,
  RC_CONNECT_UPLOAD_PATH,
  type RcConnectUploadContext,
} from '@/composables/rcConnectTimingUpload'

const TENANT = '69f0000000000000000000a1'
const SESSION = '69f0000000000000000000b2'
const AGENT = '69f0000000000000000000c3'
const OTHER_ORG = '69f0000000000000000000d4'

const painted: RcConnectTiming = {
  attempt: 1,
  afterDrop: false,
  hidden: false,
  marks: {
    ws_ready: 12,
    turn_ready: 76,
    probes_ready: 104,
    request_sent: 107,
    session_created: 150,
    ready: 203,
    offer_sent: 212,
    answer: 426,
    pc_connected: 1576,
    dc_open: 2364,
    first_frame: 2736,
  },
}

/** A `requesting` stall: the request went out and nothing answered. */
const stalledRequesting: RcConnectTiming = {
  attempt: 1,
  afterDrop: false,
  hidden: true,
  marks: { ws_ready: 12, turn_ready: 76, probes_ready: 104, request_sent: 107 },
}

function ctx(over: Partial<RcConnectUploadContext> = {}): RcConnectUploadContext {
  return {
    tenantId: TENANT,
    agentOrgId: TENANT,
    agentId: AGENT,
    sessionId: SESSION,
    outcome: 'first_frame',
    ...over,
  }
}

describe('FR-22 part 4 — the connect record', () => {
  it('is one browser-source line the ingest route can file: tenant, session, target, level', () => {
    const body = buildConnectTimingUpload(painted, ctx(), 1_758_826_800_000)
    expect(body).not.toBeNull()
    expect(body!.tenant_id).toBe(TENANT)
    expect(body!.source).toBe('browser')
    expect(body!.session_id).toBe(SESSION)
    expect(body!.lines).toHaveLength(1)
    const line = body!.lines[0]
    expect(line.target).toBe(RC_CONNECT_LOG_TARGET)
    expect(line.level).toBe('INFO')
    // Canonical extended JSON — the one shape bson::DateTime is locked to
    // accept on this route (agent_log.rs, browser_connect_timing_record_parses).
    expect(line.ts).toEqual({ $date: { $numberLong: '1758826800000' } })
    expect(line.msg).toBe(
      'attempt 1 ttff 2736ms — ws_ready:+12 turn_ready:+64 probes_ready:+28 request_sent:+3 '
      + 'session_created:+43 ready:+53 offer_sent:+9 answer:+214 pc_connected:+1150 dc_open:+788 first_frame:+372',
    )
  })

  it('carries the attempt, afterDrop, the outcome, the hidden flag, the ttff and every mark reached', () => {
    const f = buildConnectTimingUpload(painted, ctx(), 0)!.lines[0].fields
    expect(f.v).toBe(RC_CONNECT_RECORD_VERSION)
    // 3 since FR-135 R13 (`painted_by`, `pick`, `rank`, `decodes`, `ua`, `mobile`).
    expect(RC_CONNECT_RECORD_VERSION).toBe(3)
    expect(f.outcome).toBe('first_frame')
    expect(f.attempt).toBe(1)
    expect(f.after_drop).toBe(false)
    expect(f.hidden).toBe(false)
    expect(f.stalled_at).toBeNull()
    expect(f.ttff_ms).toBe(2736)
    expect(f.agent_id).toBe(AGENT)
    expect(f.marks).toEqual(painted.marks)
    // Same org as the page: no cross-org field to mislead a miner.
    expect(f.agent_org_id).toBeUndefined()
  })

  it('names the phase a stall died in, and omits the session it never got', () => {
    // A request that no hub ever answered has no `rc:session.created`, so
    // no session id — which is exactly why such a stall leaves no server
    // row, and why this record is the only place its phase can be read.
    const body = buildConnectTimingUpload(stalledRequesting, ctx({ sessionId: null, outcome: 'abandoned' }), 0)!
    expect(body.session_id).toBeUndefined()
    expect('session_id' in body).toBe(false)
    const line = body.lines[0]
    expect(line.level).toBe('WARN')
    expect(line.msg).toContain('INCOMPLETE (stalled waiting for session_created)')
    expect(line.fields.outcome).toBe('abandoned')
    expect(line.fields.stalled_at).toBe('session_created')
    expect(line.fields.ttff_ms).toBeNull()
    // An unreached mark is ABSENT, never zero: its absence is the finding.
    expect(line.fields.marks).toEqual(stalledRequesting.marks)
    expect('session_created' in line.fields.marks).toBe(false)
  })

  it('flags a hidden tab so paint timing from it can be excluded', () => {
    // Standing rule (2026-09-07): no rAF in a hidden tab, so first_frame
    // there is not a paint anyone saw. The 2026-09-25 field read was
    // blocked by exactly such a tab; the record must make them filterable.
    const f = buildConnectTimingUpload({ ...painted, hidden: true }, ctx(), 0)!.lines[0].fields
    expect(f.hidden).toBe(true)
  })

  it('records the device org only when it differs from the page tenant, and the rc:error code when one ended the attempt', () => {
    const f = buildConnectTimingUpload(
      stalledRequesting,
      ctx({ agentOrgId: OTHER_ORG, sessionId: null, outcome: 'retried', errorCode: 'agent_offline' }),
      0,
    )!.lines[0].fields
    expect(f.agent_org_id).toBe(OTHER_ORG)
    expect(f.error_code).toBe('agent_offline')
    expect(f.outcome).toBe('retried')
  })

  it("#3582 — names the page's build, so a field read can tell a stale viewer directly", () => {
    const f = buildConnectTimingUpload(painted, ctx({ build: 'a8924d0890b924c2' }), 0)!.lines[0].fields
    expect(f.build).toBe('a8924d0890b924c2')
    // Absent, never a guess, where the page has none (the dev server, an older shell)…
    expect('build' in buildConnectTimingUpload(painted, ctx(), 0)!.lines[0].fields).toBe(false)
    expect('build' in buildConnectTimingUpload(painted, ctx({ build: null }), 0)!.lines[0].fields).toBe(false)
    // …and hex by shape: nothing else rides in the slot.
    const odd = buildConnectTimingUpload(painted, ctx({ build: 'https://evil.example/x' }), 0)!
    expect('build' in odd.lines[0].fields).toBe(false)
  })

  it("#3582 — the uploader fills the page's build in, from its option or the shell", () => {
    const fetch = vi.fn((_u: string, _i: RequestInit) => Promise.resolve({ ok: true }))
    createConnectTimingUploader({ fetch, build: 'a8924d0890b924c2' }).send(painted, ctx())
    expect(JSON.parse(fetch.mock.calls[0][1].body as string).lines[0].fields.build).toBe('a8924d0890b924c2')

    const meta = document.createElement('meta')
    meta.setAttribute('name', 'roomler-build')
    meta.setAttribute('content', '0123456789abcdef')
    document.head.appendChild(meta)
    try {
      createConnectTimingUploader({ fetch }).send(painted, ctx())
      expect(JSON.parse(fetch.mock.calls[1][1].body as string).lines[0].fields.build).toBe('0123456789abcdef')
    } finally {
      meta.remove()
    }
  })

  it('files nothing without a tenant, and drops ids that are not ObjectId hex', () => {
    expect(buildConnectTimingUpload(painted, ctx({ tenantId: null }), 0)).toBeNull()
    expect(buildConnectTimingUpload(painted, ctx({ tenantId: 'not-a-tenant' }), 0)).toBeNull()
    const body = buildConnectTimingUpload(
      painted,
      ctx({ sessionId: 'sess_abc', agentId: 'https://evil.example/x' }),
      0,
    )!
    expect(body.session_id).toBeUndefined()
    expect(body.lines[0].fields.agent_id).toBeNull()
  })

  it('is timing metadata only — no URL, no token, no message text, by shape', () => {
    // The error code is the one free-text slot in the record. It is
    // constrained to the server's snake_case code vocabulary, so a field
    // that arrived carrying anything else is recorded as `other` rather
    // than forwarded — the record never trusts the sender for this.
    const body = buildConnectTimingUpload(painted, ctx({ errorCode: 'Bearer eyJhbGciOiJIUzI1NiJ9.x.y' }), 0)!
    const json = JSON.stringify(body)
    expect(json).not.toMatch(/https?:\/\//)
    expect(json).not.toContain('Bearer ')
    expect(json).not.toContain('eyJ')
    expect(body.lines[0].fields.error_code).toBe('other')
    expect(buildConnectTimingUpload(painted, ctx({ errorCode: 'agent_on_other_pod' }), 0)!.lines[0].fields.error_code)
      .toBe('agent_on_other_pod')
    expect(json.length).toBeLessThan(1200)
  })

  it('uses the recorder\'s own hidden flag, which starts from the tab state and is sticky', () => {
    const r = beginAttempt(1, false, false)
    expect(r.snapshot().hidden).toBe(false)
    r.noteHidden()
    expect(r.snapshot().hidden).toBe(true)
    const started = beginAttempt(2, false, true)
    expect(started.snapshot().hidden).toBe(true)
  })
})

describe('FR-22 part 4 — the uploader is best effort by construction', () => {
  type FetchLike = (input: string, init: RequestInit) => Promise<unknown>
  function makeFetch(impl?: () => Promise<unknown>) {
    const f: FetchLike = impl ?? (() => Promise.resolve({ ok: true, status: 201 }))
    return vi.fn<FetchLike>(f)
  }

  it('POSTs one record per attempt to the browser log route, keepalive, same-origin, no auth header', () => {
    const fetch = makeFetch()
    const up = createConnectTimingUploader({ fetch, now: () => 1_758_826_800_000 })
    up.send(painted, ctx())
    expect(fetch).toHaveBeenCalledTimes(1)
    const [url, init] = fetch.mock.calls[0]
    expect(url).toBe(RC_CONNECT_UPLOAD_PATH)
    expect(init.method).toBe('POST')
    expect(init.keepalive).toBe(true)
    expect(init.credentials).toBe('same-origin')
    expect(init.headers).toEqual({ 'Content-Type': 'application/json' })
    const body = JSON.parse(init.body as string)
    expect(body.source).toBe('browser')
    expect(body.lines[0].target).toBe(RC_CONNECT_LOG_TARGET)
    expect(up.sentCount()).toBe(1)
  })

  it('never throws and never surfaces a rejected POST', async () => {
    const errors: unknown[] = []
    const onRejection = (e: PromiseRejectionEvent) => { errors.push(e.reason); e.preventDefault() }
    globalThis.addEventListener?.('unhandledrejection', onRejection)
    try {
      const rejecting = createConnectTimingUploader({ fetch: makeFetch(() => Promise.reject(new Error('offline'))) })
      expect(() => rejecting.send(painted, ctx())).not.toThrow()
      const throwing = createConnectTimingUploader({
        fetch: vi.fn<FetchLike>(() => { throw new TypeError('Failed to fetch') }),
      })
      expect(() => throwing.send(painted, ctx())).not.toThrow()
      const refused = createConnectTimingUploader({ fetch: makeFetch(() => Promise.resolve({ ok: false, status: 403 })) })
      expect(() => refused.send(painted, ctx())).not.toThrow()
      // Let the settlements run; nothing may have escaped.
      await new Promise((r) => setTimeout(r, 0))
      expect(errors).toEqual([])
    } finally {
      globalThis.removeEventListener?.('unhandledrejection', onRejection)
    }
  })

  it('does not retry a failed POST — one attempt, one request', async () => {
    const fetch = makeFetch(() => Promise.reject(new Error('offline')))
    const up = createConnectTimingUploader({ fetch })
    up.send(painted, ctx())
    await new Promise((r) => setTimeout(r, 0))
    expect(fetch).toHaveBeenCalledTimes(1)
  })

  it('caps itself under the per-IP governor: a flapping ladder drops records rather than throttling the API', () => {
    let t = 0
    const fetch = makeFetch()
    const up = createConnectTimingUploader({ fetch, now: () => t })
    for (let i = 0; i < RC_CONNECT_UPLOAD_MAX_PER_MIN + 5; i++) {
      t += 1000
      up.send(stalledRequesting, ctx({ sessionId: null, outcome: 'abandoned' }))
    }
    expect(fetch).toHaveBeenCalledTimes(RC_CONNECT_UPLOAD_MAX_PER_MIN)
    expect(RC_CONNECT_UPLOAD_MAX_PER_MIN).toBeLessThan(60)
    // The window slides: a minute later the cap is available again.
    t += 60_000
    up.send(painted, ctx())
    expect(fetch).toHaveBeenCalledTimes(RC_CONNECT_UPLOAD_MAX_PER_MIN + 1)
  })

  it('sends nothing when there is no tenant to file under, and does not count it against the cap', () => {
    const fetch = makeFetch()
    const up = createConnectTimingUploader({ fetch })
    up.send(painted, ctx({ tenantId: null }))
    expect(fetch).not.toHaveBeenCalled()
    expect(up.sentCount()).toBe(0)
  })

  it('does nothing where there is no fetch at all', () => {
    const saved = globalThis.fetch
    // @ts-expect-error — simulating an environment with no fetch
    globalThis.fetch = undefined
    try {
      const up = createConnectTimingUploader()
      expect(() => up.send(painted, ctx())).not.toThrow()
      expect(up.sentCount()).toBe(0)
    } finally {
      globalThis.fetch = saved
    }
  })
})

describe('FR-135 R13 — v3: who painted, what ran, which rank, what this browser decodes', () => {
  const CHROME_WIN =
    'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36'
  const EDGE_WIN = `${CHROME_WIN} Edg/131.0.0.0`
  const FIREFOX_LINUX = 'Mozilla/5.0 (X11; Linux x86_64; rv:133.0) Gecko/20100101 Firefox/133.0'
  const SAFARI_MAC =
    'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Safari/605.1.15'
  const CHROME_IOS =
    'Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/131.0.6778.73 Mobile/15E148 Safari/604.1'
  const CHROME_ANDROID =
    'Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36'
  const FIREFOX_ANDROID = 'Mozilla/5.0 (Android 14; Mobile; rv:133.0) Gecko/133.0 Firefox/133.0'
  const IPAD = 'Mozilla/5.0 (iPad; CPU OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1'

  it('carries the six fields when the session gives them', () => {
    const f = buildConnectTimingUpload(
      painted,
      ctx({ paintedBy: 'dc', pick: 'dc:hevc:yuv444', rank: 'one', decodes: 'YYYYYYYYNNNY', ua: 'chromium', mobile: false }),
      0,
    )!.lines[0].fields
    expect(f.painted_by).toBe('dc')
    expect(f.pick).toBe('dc:hevc:yuv444')
    expect(f.rank).toBe('one')
    expect(f.decodes).toBe('YYYYYYYYNNNY')
    expect(f.ua).toBe('chromium')
    expect(f.mobile).toBe(false)
  })

  it('a `<video>` paint rides the record that closes the attempt, on the RTP row', () => {
    const f = buildConnectTimingUpload(
      stalledRequesting,
      ctx({ outcome: 'closed', paintedBy: 'video', pick: 'rtp:h264', rank: 'one', decodes: 'NYNNYYNNNNNY' }),
      0,
    )!.lines[0].fields
    expect(f.painted_by).toBe('video')
    expect(f.pick).toBe('rtp:h264')
    expect(f.rank).toBe('one')
    expect(f.outcome).toBe('closed')
  })

  it('omits each one it does not have: absent, never a guess', () => {
    const f = buildConnectTimingUpload(painted, ctx(), 0)!.lines[0].fields
    for (const k of ['painted_by', 'pick', 'rank', 'decodes', 'ua', 'mobile']) expect(k in f).toBe(false)
    const n = buildConnectTimingUpload(
      painted,
      ctx({ paintedBy: null, pick: null, rank: null, decodes: null, ua: null, mobile: null }),
      0,
    )!.lines[0].fields
    for (const k of ['painted_by', 'pick', 'rank', 'decodes', 'ua', 'mobile']) expect(k in n).toBe(false)
  })

  it('takes each by shape, so no free text rides in: no user-agent, no version, no model', () => {
    const odd = buildConnectTimingUpload(
      painted,
      ctx({
        paintedBy: 'canvas' as never,
        pick: 'dc:hevc:yuv444 Chrome/131.0',
        rank: 'beta' as never,
        decodes: 'YYYYYYYYNNNYY',
        ua: CHROME_WIN as never,
        mobile: 'yes' as never,
      }),
      0,
    )!
    const f = odd.lines[0].fields
    for (const k of ['painted_by', 'pick', 'rank', 'decodes', 'ua', 'mobile']) expect(k in f).toBe(false)
    const json = JSON.stringify(odd)
    expect(json).not.toContain('Chrome/')
    expect(json).not.toContain('Mozilla')
    // The other picks are rejected too: a codec or a chroma the cells do not
    // name, the RTP track with any codec but H.264, the twelve answers in
    // anything but Y, N and U.
    for (const pick of ['dc:vp8:yuv420', 'dc:h264:yuv422', 'rtp:vp9', 'webrtc', 'dc:h264']) {
      expect('pick' in buildConnectTimingUpload(painted, ctx({ pick }), 0)!.lines[0].fields).toBe(false)
    }
    for (const decodes of ['yyyyyyyyyyyy', 'YYYYYYYYYYY', 'YYYYYYYYYYYX', '']) {
      expect('decodes' in buildConnectTimingUpload(painted, ctx({ decodes }), 0)!.lines[0].fields).toBe(false)
    }
    // `legacy`, the rank before R13, is no value a page sends since R13's
    // second PR deleted it (older records may still hold it).
    expect('rank' in buildConnectTimingUpload(painted, ctx({ rank: 'legacy' as never }), 0)!.lines[0].fields).toBe(false)
    // Nor is `transform`, the RTP transform worker that PR deleted.
    expect('painted_by' in buildConnectTimingUpload(painted, ctx({ paintedBy: 'transform' as never }), 0)!.lines[0].fields).toBe(false)
  })

  it('stays a small record with all six', () => {
    const body = buildConnectTimingUpload(
      painted,
      ctx({ build: 'a8924d0890b924c2', paintedBy: 'video', pick: 'dc:vp9:yuv420', rank: 'one', decodes: 'UUUUUUUUUUUU', ua: 'other', mobile: true }),
      0,
    )!
    expect(JSON.stringify(body).length).toBeLessThan(1400)
  })

  it('uaFamily: the engine, every iOS browser is WebKit, and nothing finer', () => {
    expect(uaFamily(CHROME_WIN)).toBe('chromium')
    expect(uaFamily(EDGE_WIN)).toBe('chromium')
    expect(uaFamily(CHROME_ANDROID)).toBe('chromium')
    expect(uaFamily(FIREFOX_LINUX)).toBe('firefox')
    expect(uaFamily(FIREFOX_ANDROID)).toBe('firefox')
    expect(uaFamily(SAFARI_MAC)).toBe('webkit')
    expect(uaFamily(CHROME_IOS)).toBe('webkit')
    expect(uaFamily(IPAD)).toBe('webkit')
    expect(uaFamily('')).toBe('other')
    expect(uaFamily('curl/8.5.0')).toBe('other')
  })

  it('mobileBrowser: a phone or a tablet by its user agent, else the browser\'s own hint', () => {
    expect(mobileBrowser(CHROME_WIN)).toBe(false)
    expect(mobileBrowser(CHROME_ANDROID)).toBe(true)
    expect(mobileBrowser(FIREFOX_ANDROID)).toBe(true)
    expect(mobileBrowser(CHROME_IOS)).toBe(true)
    expect(mobileBrowser(IPAD)).toBe(true)
    expect(mobileBrowser(SAFARI_MAC)).toBe(false)
    // A user agent that names a phone or a tablet wins over Chromium's
    // `userAgentData.mobile`, which a tablet's Chrome reports as false.
    expect(mobileBrowser(CHROME_ANDROID, false)).toBe(true)
    // With nothing in the user agent, Chromium's hint decides.
    expect(mobileBrowser(CHROME_WIN, true)).toBe(true)
    expect(mobileBrowser(CHROME_WIN, null)).toBe(false)
  })

  it('mobileBrowser: an iPad on its desktop-class user agent and an Android tablet\'s Chrome are tablets; a Mac and a Windows desktop are not', () => {
    // iPadOS Safari sends the Mac's user agent by default and has no
    // `userAgentData`; no Mac has a touch screen.
    const IPADOS_SAFARI =
      'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Safari/605.1.15'
    expect(mobileBrowser(IPADOS_SAFARI, undefined, undefined, 5)).toBe(true)
    // Chrome on an Android tablet: `mobile` false, platform Android, in its
    // tablet user agent (no `Mobile` token) and in desktop mode (a Linux one).
    const ANDROID_TABLET_CHROME =
      'Mozilla/5.0 (Linux; Android 14; SM-X710) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36'
    const DESKTOP_MODE_CHROME =
      'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36'
    expect(mobileBrowser(ANDROID_TABLET_CHROME, false, 'Android', 5)).toBe(true)
    expect(mobileBrowser(DESKTOP_MODE_CHROME, false, 'Android', 5)).toBe(true)
    expect(mobileBrowser(DESKTOP_MODE_CHROME, false, 'iOS', 5)).toBe(true)
    // The same desktop-mode user agent on a Linux desktop is not.
    expect(mobileBrowser(DESKTOP_MODE_CHROME, false, 'Linux', 0)).toBe(false)
    // A Mac (no touch points, or one from a stray digitizer) and a Windows
    // desktop, touch screen or not, are not.
    expect(mobileBrowser(SAFARI_MAC, undefined, undefined, 0)).toBe(false)
    expect(mobileBrowser(SAFARI_MAC, undefined, undefined, 1)).toBe(false)
    expect(mobileBrowser(CHROME_WIN, false, 'Windows', 0)).toBe(false)
    expect(mobileBrowser(CHROME_WIN, false, 'Windows', 10)).toBe(false)
  })
})
