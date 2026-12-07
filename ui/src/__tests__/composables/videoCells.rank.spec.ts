// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-135 R13 (#4897) — the one rank's pure parts: the table of what this
// browser decodes (`probeDecodes`, `decodes`), the rows (`rankRows`), the
// picker's verdicts from them (`availabilityFromRows`) and the pick
// (`pickRow`). The composable end to end is `useRemoteControl.rankTruthTable.spec.ts`.
import { afterEach, describe, expect, it, vi } from 'vitest'
import type { AgentCapabilities } from '@/stores/agents'
import {
  AV1_CODEC_STRING,
  H264_DC_CODEC_CANDIDATES,
  H264_HIGH444_CODEC_CANDIDATES,
  HEVC_MAIN_CODEC_STRING,
  HEVC_REXT_CODEC_STRING,
  RANK_LEGACY_STORAGE_KEY,
  isAv1DecodeSupported,
  isAv1HwDecodeSupported,
  isH264DcDecodeSupported,
  isH264High444DecodeSupported,
  isH264HwDecodeSupported,
  isHevcDecodeSupported,
  isHevcHwDecodeSupported,
  isHevcRextDecodeSupported,
  isVp9HwDecodeSupported,
  isVp9_420DecodeSupported,
  isVp9_444DecodeSupported,
  storedRankLegacy,
  type RcPriority,
} from '@/composables/useRemoteControl'
import {
  CELL_CHROMAS,
  CELL_CODECS,
  DECODE_QUESTION_IDS,
  DECODE_QUESTIONS,
  HARDWARE_QUESTIONS,
  agentCan,
  availabilityFromRows,
  cellsFromCaps,
  chromaSelectable,
  dcCodecsFromCaps,
  decodeAnswers,
  decodeHw,
  decodes,
  failedCellKeys,
  pickRow,
  rankRows,
  rtpH264,
  rtpTrackEncodeHw,
  type Cell,
  type CellChroma,
  type CellCodec,
  type DecodeTable,
  type PickerChroma,
  type PickerCodec,
  type RankRow,
} from '@/composables/videoCells'

type VideoCells = typeof import('@/composables/videoCells')

// ── Tables: one browser's answers ───────────────────────────────────────────

type Q = Exclude<(typeof DECODE_QUESTION_IDS)[number], 'R'>
const FIRST_RUNG = {
  W1: 'vp09.01.10.08',
  W2: 'vp09.00.10.08',
  W3: 'hev1.1.6.L153.B0',
  W4: 'hev1.4.10.L153.B0',
  W5: 'av01.0.13M.08',
  W6: 'avc1.640034',
  W7: 'avc1.F40034',
} as const

/** A table where every question answers yes except `no`. */
function table(no: Q[] = [], r: DecodeTable['r'] = 'yes'): DecodeTable {
  const w = {} as DecodeTable['w']
  for (const id of ['W1', 'W2', 'W3', 'W4', 'W5', 'W6', 'W7'] as const) w[id] = no.includes(id) ? null : FIRST_RUNG[id]
  const m = {} as DecodeTable['m']
  for (const id of ['M1', 'M2', 'M3', 'M4'] as const) m[id] = !no.includes(id)
  return { w, m, r }
}

const CHROME = table()
const CHROME_NOHEVC = table(['W3', 'W4', 'M1'])
const HEVC_SLOW = table(['M1'])
const FIREFOX = table(['W1', 'W3', 'W4', 'W7', 'M1', 'M2', 'M3', 'M4'])
const FIREFOX_NOH264 = table(['W1', 'W3', 'W4', 'W6', 'W7', 'M1', 'M2', 'M3', 'M4'], 'no')
const TABLES: [string, DecodeTable][] = [
  ['chrome', CHROME],
  ['chrome-nohevc', CHROME_NOHEVC],
  ['chrome-hevc-slow', HEVC_SLOW],
  ['firefox', FIREFOX],
  ['firefox-noh264', FIREFOX_NOH264],
]

// ── Devices: cells, and the codecs offered on a data channel ────────────────

interface Device {
  cells: Cell[]
  dc: CellCodec[]
}
const cell = (codec: CellCodec, backend: string, chroma: CellChroma[], hw: boolean): Cell => ({ codec, backend, chroma, hw })
const LIBVPX = cell('vp9', 'libvpx', ['yuv420', 'yuv444'], false)
const OPENH264 = cell('h264', 'openh264', ['yuv420'], false)
const DEVICES: Record<string, Device> = {
  nvenc: {
    cells: [
      OPENH264,
      cell('h264', 'nvenc', ['yuv420', 'yuv444'], true),
      cell('hevc', 'nvenc', ['yuv420', 'yuv444'], true),
      cell('av1', 'nvenc', ['yuv420'], true),
      LIBVPX,
    ],
    dc: ['h264', 'hevc', 'av1', 'vp9'],
  },
  // R13's risk 11.3: a hardware VP9 cell now takes row 7.
  vaapiVp9: { cells: [OPENH264, cell('vp9', 'vaapi', ['yuv420'], true), LIBVPX], dc: ['h264', 'vp9'] },
  qsvVp9: { cells: [OPENH264, cell('vp9', 'qsv', ['yuv420', 'yuv444'], true), LIBVPX], dc: ['h264', 'vp9'] },
  libvpx: { cells: [OPENH264, LIBVPX], dc: ['h264', 'vp9'] },
  h264NoHevc: { cells: [OPENH264, cell('h264', 'nvenc', ['yuv420', 'yuv444'], true), LIBVPX], dc: ['h264', 'vp9'] },
  // A Media Foundation HEVC: a cell with no data channel.
  mfHevc: { cells: [cell('h264', 'mf', ['yuv420'], true), cell('hevc', 'mf', ['yuv420'], true)], dc: [] },
  openh264: { cells: [OPENH264], dc: ['h264'] },
}

function rows(
  d: Device,
  t: DecodeTable | null,
  opts: { failed?: string[]; capsLoaded?: boolean } = {},
): RankRow[] {
  const capsLoaded = opts.capsLoaded ?? true
  return rankRows({
    cells: capsLoaded ? d.cells : [],
    dc: new Set(capsLoaded ? d.dc : []),
    table: t,
    failed: new Set(opts.failed ?? []),
    capsLoaded,
  })
}

function pick(r: RankRow[], codec: PickerCodec, chroma: PickerChroma, priority: RcPriority = 'sharper', rtpOnly = false) {
  return pickRow(r, { codec, chroma, priority, rtpOnly })
}

const row = (r: RankRow[], codec: CellCodec, chroma: CellChroma) =>
  r.find((x) => x.transport !== 'webrtc' && x.codec === codec && x.chroma === chroma)!
const rtp = (r: RankRow[]) => r.find((x) => x.transport === 'webrtc')!
const ran = (p: { row: RankRow }) => (p.row.transport === 'webrtc' ? 'rtp' : `${p.row.codec}:${p.row.chroma}`)

describe('FR-135 R13 — the twelve questions', () => {
  it('ask the exact strings the legacy probes and the decode worker use', () => {
    expect(DECODE_QUESTIONS.hevc.yuv420!.ladder).toEqual([HEVC_MAIN_CODEC_STRING])
    expect(DECODE_QUESTIONS.hevc.yuv444!.ladder).toEqual([HEVC_REXT_CODEC_STRING])
    expect(DECODE_QUESTIONS.av1.yuv420!.ladder).toEqual([AV1_CODEC_STRING])
    expect(DECODE_QUESTIONS.av1.yuv444).toBeNull()
    expect(DECODE_QUESTIONS.h264.yuv420!.ladder).toEqual([...H264_DC_CODEC_CANDIDATES])
    expect(DECODE_QUESTIONS.h264.yuv444!.ladder).toEqual([...H264_HIGH444_CODEC_CANDIDATES])
    expect(DECODE_QUESTIONS.vp9.yuv420!.ladder).toEqual(['vp09.00.10.08'])
    expect(DECODE_QUESTIONS.vp9.yuv444!.ladder).toEqual(['vp09.01.10.08'])
    expect(HARDWARE_QUESTIONS).toEqual({
      M1: HEVC_MAIN_CODEC_STRING,
      M2: AV1_CODEC_STRING,
      M3: 'vp09.00.10.08',
      M4: 'avc1.64002A',
    })
    expect(DECODE_QUESTION_IDS).toEqual(['W1', 'W2', 'W3', 'W4', 'W5', 'W6', 'W7', 'M1', 'M2', 'M3', 'M4', 'R'])
  })

  it('decodes(): pending until the table answers; AV1 4:4:4 is no session at all', () => {
    expect(decodes(null, 'hevc', 'yuv420')).toEqual({ answer: 'pending', reason: 'checking' })
    expect(decodes(CHROME, 'av1', 'yuv444')).toEqual({ answer: 'no', reason: 'av1NoHw444' })
    expect(decodes(CHROME, 'hevc', 'yuv444')).toEqual({ answer: 'yes', string: HEVC_REXT_CODEC_STRING })
    expect(decodes(table([], 'no'), 'h264', 'yuv420')).toEqual({ answer: 'yes', string: 'avc1.640034' })
  })

  it('decodes(): HEVC needs the hardware grade as well (R13 Q1), and says so', () => {
    expect(decodes(HEVC_SLOW, 'hevc', 'yuv420')).toEqual({
      answer: 'no',
      string: HEVC_MAIN_CODEC_STRING,
      reason: 'browserHevcNotSmooth',
    })
    expect(decodes(HEVC_SLOW, 'hevc', 'yuv444').reason).toBe('browserHevcNotSmooth')
    // The other codecs' grade orders the rank; it never refuses a decode.
    expect(decodes(FIREFOX, 'av1', 'yuv420').answer).toBe('yes')
    expect(decodes(FIREFOX, 'vp9', 'yuv420').answer).toBe('yes')
  })

  it('decodes(): each no names its cause', () => {
    expect(decodes(FIREFOX, 'vp9', 'yuv444').reason).toBe('browserVp9Profile0Only')
    expect(decodes(table(['W1', 'W2']), 'vp9', 'yuv444').reason).toBe('browserNoVp9')
    expect(decodes(table(['W2']), 'vp9', 'yuv420').reason).toBe('browserNoVp9Profile0')
    expect(decodes(FIREFOX, 'hevc', 'yuv444').reason).toBe('browserNoHevc')
    expect(decodes(table(['W4']), 'hevc', 'yuv444').reason).toBe('browserNoHevcRext')
    expect(decodes(CHROME_NOHEVC, 'hevc', 'yuv420').reason).toBe('browserNoHevc')
    expect(decodes(table(['W5']), 'av1', 'yuv420').reason).toBe('browserNoAv1')
    expect(decodes(FIREFOX, 'h264', 'yuv444').reason).toBe('browserNoH264High444')
    expect(decodes(FIREFOX_NOH264, 'h264', 'yuv420').reason).toBe('browserNoH264')
  })

  it('decodeHw(): the grade, null while pending, false where decode is software everywhere', () => {
    expect(decodeHw(null, 'hevc', 'yuv420')).toBeNull()
    expect(decodeHw(CHROME, 'hevc', 'yuv444')).toBe(true)
    expect(decodeHw(HEVC_SLOW, 'hevc', 'yuv444')).toBe(false)
    expect(decodeHw(CHROME, 'vp9', 'yuv444')).toBe(false)
    expect(decodeHw(CHROME, 'h264', 'yuv444')).toBe(false)
    expect(decodeHw(CHROME, 'vp9', 'yuv420')).toBe(true)
    expect(decodeHw(table(['M3']), 'vp9', 'yuv420')).toBe(false)
    expect(decodeHw(table(['M4']), 'h264', 'yuv420')).toBe(false)
    expect(decodeHw(CHROME, 'av1', 'yuv444')).toBe(false)
  })

  it('rtpH264() and decodeAnswers(): the record\'s twelve characters, in order', () => {
    expect(rtpH264(null)).toBe('unknown')
    expect(rtpH264(FIREFOX_NOH264)).toBe('no')
    expect(decodeAnswers(null)).toBe('UUUUUUUUUUUU')
    expect(decodeAnswers(CHROME)).toBe('YYYYYYYYYYYY')
    expect(decodeAnswers(FIREFOX)).toBe('NYNNYYNNNNNY')
    expect(decodeAnswers(FIREFOX_NOH264)).toBe('NYNNYNNNNNNN')
    expect(decodeAnswers(table(['M2'], 'unknown'))).toBe('YYYYYYYYNYYU')
  })
})

describe('FR-135 R13 — probeDecodes asks the browser once a page', () => {
  /** A browser that accepts `w` in WebCodecs and grades `m` hardware-smooth,
   *  with a receiver that lists `receiver`. */
  function browser(w: string[], m: string[], receiver: string[] | null = ['video/H264', 'video/VP8', 'video/VP9']) {
    const isConfigSupported = vi.fn(async (cfg: { codec: string }) => ({ supported: w.includes(cfg.codec) }))
    const decodingInfo = vi.fn(async (cfg: { video?: { contentType?: string } }) => {
      const codec = /codecs="([^"]+)"/.exec(cfg.video?.contentType ?? '')?.[1] ?? ''
      const yes = m.includes(codec)
      return { supported: yes, smooth: yes, powerEfficient: yes }
    })
    vi.stubGlobal('VideoDecoder', { isConfigSupported })
    Object.defineProperty(navigator, 'mediaCapabilities', { configurable: true, value: { decodingInfo } })
    if (receiver) {
      vi.stubGlobal('RTCRtpReceiver', {
        getCapabilities: (kind: string) => (kind === 'video' ? { codecs: receiver.map((mimeType) => ({ mimeType })) } : null),
      })
    }
    return { isConfigSupported, decodingInfo }
  }

  /** A fresh module: its answers are kept per page (module scope). */
  async function page(): Promise<VideoCells> {
    vi.resetModules()
    return import('@/composables/videoCells')
  }

  afterEach(() => {
    vi.unstubAllGlobals()
    delete (navigator as unknown as { mediaCapabilities?: unknown }).mediaCapabilities
  })

  it('answers each question with the first string its ladder accepts', async () => {
    browser(
      ['vp09.00.10.08', 'hev1.1.6.L153.B0', 'hev1.4.10.L153.B0', 'av01.0.13M.08', 'avc1.640033', 'avc1.64002A', 'avc1.F4002A'],
      ['hev1.1.6.L153.B0', 'avc1.64002A'],
    )
    const t = await (await page()).probeDecodes()
    expect(t.w).toEqual({
      W1: null,
      W2: 'vp09.00.10.08',
      W3: 'hev1.1.6.L153.B0',
      W4: 'hev1.4.10.L153.B0',
      W5: 'av01.0.13M.08',
      W6: 'avc1.640033',
      W7: 'avc1.F4002A',
    })
    expect(t.m).toEqual({ M1: true, M2: false, M3: false, M4: true })
    expect(t.r).toBe('yes')
  })

  it('asks each string once a page: 11 WebCodecs and 4 hardware questions, then none', async () => {
    const { isConfigSupported, decodingInfo } = browser([], [])
    const vc = await page()
    await vc.probeDecodes()
    await vc.probeDecodes()
    expect(isConfigSupported).toHaveBeenCalledTimes(11)
    expect(decodingInfo).toHaveBeenCalledTimes(4)
  })

  it('asks MediaCapabilities exactly what the legacy probe asks', async () => {
    const { decodingInfo } = browser([], [HEVC_MAIN_CODEC_STRING])
    await (await page()).probeDecodes()
    const mine = decodingInfo.mock.calls.find((c) => JSON.stringify(c[0]).includes(HEVC_MAIN_CODEC_STRING))![0]
    decodingInfo.mockClear()
    await isHevcHwDecodeSupported()
    expect(decodingInfo.mock.calls[0]![0]).toEqual(mine)
  })

  it('a question that throws answers no, and is asked again on the next connect', async () => {
    const { isConfigSupported } = browser([], [])
    let thrown = false
    isConfigSupported.mockImplementation(async (cfg: { codec: string }) => {
      if (cfg.codec === AV1_CODEC_STRING && !thrown) {
        thrown = true
        throw new Error('GPU process starting')
      }
      return { supported: cfg.codec === AV1_CODEC_STRING }
    })
    const vc = await page()
    expect((await vc.probeDecodes()).w.W5).toBeNull()
    const calls = isConfigSupported.mock.calls.length
    expect((await vc.probeDecodes()).w.W5).toBe(AV1_CODEC_STRING)
    // Only the question that threw is asked again.
    expect(isConfigSupported.mock.calls.length).toBe(calls + 1)
    expect(isConfigSupported.mock.calls.at(-1)![0]).toEqual({ codec: AV1_CODEC_STRING })
  })

  it('a browser with no WebCodecs and no MediaCapabilities answers no to each, and is asked again later', async () => {
    const vc = await page()
    const t = await vc.probeDecodes()
    expect(Object.values(t.w).every((s) => s === null)).toBe(true)
    expect(Object.values(t.m).every((b) => b === false)).toBe(true)
    expect(t.r).toBe('unknown')
    browser(['av01.0.13M.08'], [])
    expect((await vc.probeDecodes()).w.W5).toBe('av01.0.13M.08')
  })

  it('the receiver: H.264 listed, not listed, or nothing a negotiation picks', async () => {
    const vc = await page()
    browser([], [], ['video/VP8', 'video/VP9'])
    expect(vc.receiverH264()).toBe('no')
    browser([], [], ['video/rtx', 'video/red', 'video/ulpfec'])
    expect(vc.receiverH264()).toBe('unknown')
    browser([], [], ['video/H264'])
    expect(vc.receiverH264()).toBe('yes')
    vi.stubGlobal('RTCRtpReceiver', {
      getCapabilities: () => {
        throw new Error('no')
      },
    })
    expect(vc.receiverH264()).toBe('unknown')
  })

  it('agrees with every legacy probe, answer for answer, until R13\'s second PR deletes them', async () => {
    const strings = [
      'vp09.01.10.08',
      'vp09.00.10.08',
      HEVC_MAIN_CODEC_STRING,
      HEVC_REXT_CODEC_STRING,
      AV1_CODEC_STRING,
      ...H264_DC_CODEC_CANDIDATES,
      ...H264_HIGH444_CODEC_CANDIDATES,
    ]
    const hw = Object.values(HARDWARE_QUESTIONS)
    // Every string answering yes, then each one alone answering no.
    const sets: [string[], string[]][] = [[strings, hw], [[], []]]
    for (const s of strings) sets.push([strings.filter((x) => x !== s), hw])
    for (const h of hw) sets.push([strings, hw.filter((x) => x !== h)])
    for (const [w, m] of sets) {
      browser(w, m)
      const t = await (await page()).probeDecodes()
      expect(t.w.W1 !== null).toBe(await isVp9_444DecodeSupported())
      expect(t.w.W2 !== null).toBe(await isVp9_420DecodeSupported())
      expect(t.w.W3 !== null).toBe(await isHevcDecodeSupported())
      expect(t.w.W4 !== null).toBe(await isHevcRextDecodeSupported())
      expect(t.w.W5 !== null).toBe(await isAv1DecodeSupported())
      expect(t.w.W6).toBe(await isH264DcDecodeSupported())
      expect(t.w.W7).toBe(await isH264High444DecodeSupported())
      expect(t.m.M1).toBe(await isHevcHwDecodeSupported())
      expect(t.m.M2).toBe(await isAv1HwDecodeSupported())
      expect(t.m.M3).toBe(await isVp9HwDecodeSupported())
      expect(t.m.M4).toBe(await isH264HwDecodeSupported())
    }
  })
})

describe('FR-135 R13 — rankRows: one row per way a session can run', () => {
  it('eight data-channel rows, codec by chroma, then the RTP track', () => {
    const r = rows(DEVICES.nvenc!, CHROME)
    expect(r.map((x) => `${x.transport}/${x.chroma}`)).toEqual([
      'data-channel-h264/yuv420',
      'data-channel-h264/yuv444',
      'data-channel-hevc/yuv420',
      'data-channel-hevc/yuv444',
      'data-channel-av1/yuv420',
      'data-channel-av1/yuv444',
      'data-channel-vp9-444/yuv420',
      'data-channel-vp9-444/yuv444',
      'webrtc/yuv420',
    ])
    expect(r.filter((x) => x.ok).map((x) => x.reason)).toEqual(['h264', 'h264444', 'hevc', 'hevc444', 'av1', 'vp9420', 'vp9444', 'h264'])
    expect(row(r, 'av1', 'yuv444').reason).toBe('av1NoHw444')
    // The row carries the decoder's string; the RTP track has none.
    expect(row(r, 'hevc', 'yuv444').string).toBe(HEVC_REXT_CODEC_STRING)
    expect(row(r, 'vp9', 'yuv420').string).toBe('vp09.00.10.08')
    expect(rtp(r).string).toBeNull()
  })

  it('the gates in the legacy picker\'s order: a failure, the session, the browser, the device, its data channel', () => {
    expect(row(rows(DEVICES.nvenc!, CHROME, { failed: ['hevc:yuv444'] }), 'hevc', 'yuv444').reason).toBe('failedBefore')
    expect(row(rows(DEVICES.nvenc!, CHROME, { failed: ['hevc:yuv444'] }), 'hevc', 'yuv420').ok).toBe(true)
    expect(row(rows(DEVICES.nvenc!, null), 'av1', 'yuv444').reason).toBe('av1NoHw444')
    expect(row(rows(DEVICES.nvenc!, null), 'hevc', 'yuv420').reason).toBe('checking')
    expect(row(rows(DEVICES.nvenc!, FIREFOX), 'vp9', 'yuv444').reason).toBe('browserVp9Profile0Only')
    const vaapi = rows(DEVICES.vaapiVp9!, CHROME)
    expect(row(vaapi, 'hevc', 'yuv420').reason).toBe('agentNoHevc')
    expect(row(vaapi, 'hevc', 'yuv444').reason).toBe('agentNoHevc444')
    expect(row(vaapi, 'av1', 'yuv420').reason).toBe('agentNoAv1')
    expect(row(vaapi, 'h264', 'yuv444').reason).toBe('agentNoH264_444')
    const mf = rows(DEVICES.mfHevc!, CHROME)
    expect(row(mf, 'hevc', 'yuv420').reason).toBe('agentNoDcHevc')
    expect(row(mf, 'h264', 'yuv420').reason).toBe('agentNoDcH264')
    expect(rtp(mf).ok).toBe(true)
  })

  it('before the device record: VP9, AV1 and HEVC 4:2:0 are optimistic; 4:4:4 and H.264 on the data channel wait for it', () => {
    const r = rows(DEVICES.nvenc!, CHROME, { capsLoaded: false })
    for (const codec of ['hevc', 'av1', 'vp9'] as const) {
      expect(row(r, codec, 'yuv420'), codec).toMatchObject({ ok: true, optimistic: true })
    }
    // A chroma mismatch is a black screen, and only some devices send H.264
    // over the data channel: no reason names a device the page has not read.
    for (const [codec, chroma] of [['hevc', 'yuv444'], ['vp9', 'yuv444'], ['h264', 'yuv444'], ['h264', 'yuv420']] as const) {
      expect(row(r, codec, chroma), `${codec}:${chroma}`).toMatchObject({ ok: false, reason: 'deviceUnknown' })
    }
    expect(row(r, 'av1', 'yuv444').reason).toBe('av1NoHw444')
    // What the browser lacks is still said first.
    expect(row(rows(DEVICES.nvenc!, FIREFOX, { capsLoaded: false }), 'vp9', 'yuv444').reason).toBe('browserVp9Profile0Only')
    expect(rtp(r)).toMatchObject({ ok: true, reason: 'h264' })
  })

  it('the RTP track: checking, no H.264 in the receiver, or yes (an empty list reads yes)', () => {
    expect(rtp(rows(DEVICES.openh264!, null))).toMatchObject({ ok: false, reason: 'checking', decodes: 'pending' })
    expect(rtp(rows(DEVICES.openh264!, FIREFOX_NOH264))).toMatchObject({ ok: false, reason: 'browserNoH264' })
    expect(rtp(rows(DEVICES.openh264!, table([], 'unknown')))).toMatchObject({ ok: true, reason: 'h264' })
  })
})

describe('FR-135 R13 — the picker reads the rows', () => {
  it('a cell\'s verdict is its row\'s; H.264 4:2:0 runs on its data channel or the track', () => {
    const mf = availabilityFromRows(rows(DEVICES.mfHevc!, CHROME))
    expect(mf.h264.yuv420).toEqual({ ok: true, reason: 'h264', hw: true })
    expect(mf.hevc.yuv420).toEqual({ ok: false, reason: 'agentNoDcHevc', hw: true })
    const none = availabilityFromRows(rows(DEVICES.openh264!, FIREFOX_NOH264))
    expect(none.h264.yuv420).toEqual({ ok: false, reason: 'browserNoH264', hw: false })
    expect(availabilityFromRows(rows(DEVICES.nvenc!, null)).h264.yuv420.reason).toBe('checking')
  })

  it('says nothing about hardware before the device record', () => {
    const a = availabilityFromRows(rows(DEVICES.nvenc!, CHROME, { capsLoaded: false }))
    expect(a.hevc.yuv420.ok).toBe(true)
    expect(a.hevc.yuv420.hw).toBeUndefined()
    // H.264 4:2:0 is offered on the track, as before R13; 4:4:4 waits for the record.
    expect(a.h264.yuv420).toMatchObject({ ok: true, reason: 'h264' })
    expect(a.h264.yuv420.hw).toBeUndefined()
    expect(a.vp9.yuv444).toMatchObject({ ok: false, reason: 'deviceUnknown' })
  })

  it('the chroma dropdown under codec Auto, before the device record: not known yet, never "no cell exists"', () => {
    const before = availabilityFromRows(rows(DEVICES.nvenc!, CHROME, { capsLoaded: false }))
    expect(chromaSelectable(before, 'auto', 'yuv444')).toEqual({ ok: false, reason: 'deviceUnknown' })
    expect(chromaSelectable(before, 'auto', 'yuv420')).toEqual({ ok: true, reason: 'chroma420' })
    // A browser that decodes no 4:4:4 at all says so, record or not.
    const firefox = availabilityFromRows(rows(DEVICES.nvenc!, FIREFOX, { capsLoaded: false }))
    expect(chromaSelectable(firefox, 'auto', 'yuv444')).toEqual({ ok: false, reason: 'no444Anywhere' })
    // With the record, a device with no 4:4:4 cell says so.
    const known = availabilityFromRows(rows(DEVICES.openh264!, CHROME))
    expect(chromaSelectable(known, 'auto', 'yuv444')).toEqual({ ok: false, reason: 'no444Anywhere' })
  })
})

describe('FR-135 R13 — pickRow: codec Auto, rung by rung', () => {
  it('1: HEVC 4:4:4 with hardware on both ends, on Sharper', () => {
    const p = pick(rows(DEVICES.nvenc!, CHROME), 'auto', 'auto')
    expect([ran(p), p.reason, p.rung.slice(0, 2)]).toEqual(['hevc:yuv444', null, '1:'])
  })

  it('2-4: an explicit 4:4:4 takes H.264 4:4:4, then a hardware VP9 cell, then software VP9', () => {
    expect(ran(pick(rows(DEVICES.h264NoHevc!, CHROME), 'auto', 'yuv444'))).toBe('h264:yuv444')
    expect(pick(rows(DEVICES.qsvVp9!, CHROME), 'auto', 'yuv444').rung.slice(0, 2)).toBe('3:')
    expect(pick(rows(DEVICES.libvpx!, CHROME), 'auto', 'yuv444').rung.slice(0, 2)).toBe('4:')
  })

  it('5: AV1 with hardware on both ends, when 4:4:4 is not asked for', () => {
    expect(ran(pick(rows(DEVICES.nvenc!, CHROME), 'auto', 'auto', 'smoother'))).toBe('av1:yuv420')
    expect(ran(pick(rows(DEVICES.nvenc!, CHROME), 'auto', 'yuv420'))).toBe('av1:yuv420')
  })

  it('6: HEVC 4:2:0 when AV1 decodes in software only', () => {
    expect(ran(pick(rows(DEVICES.nvenc!, table(['M2'])), 'auto', 'yuv420'))).toBe('hevc:yuv420')
  })

  it('7: VP9 4:2:0 on any hardware VP9 cell, `vp9_vaapi` included (risk 11.3)', () => {
    const p = pick(rows(DEVICES.vaapiVp9!, CHROME), 'auto', 'auto')
    expect([ran(p), p.rung.slice(0, 2), p.row.string]).toEqual(['vp9:yuv420', '7:', 'vp09.00.10.08'])
    // Without the hardware grade, a browser that decodes VP9 profile 0 only
    // keeps the track (row 9 needs every software chroma to decode).
    expect(ran(pick(rows(DEVICES.vaapiVp9!, FIREFOX), 'auto', 'auto'))).toBe('rtp')
  })

  it('8: H.264 on its data channel with hardware on both ends', () => {
    expect(ran(pick(rows(DEVICES.h264NoHevc!, CHROME), 'auto', 'yuv420'))).toBe('h264:yuv420')
  })

  it('9: a software VP9 cell where every chroma it has decodes, at the dial\'s chroma', () => {
    expect(ran(pick(rows(DEVICES.libvpx!, CHROME), 'auto', 'auto'))).toBe('vp9:yuv444')
    expect(ran(pick(rows(DEVICES.libvpx!, CHROME), 'auto', 'auto', 'smoother'))).toBe('vp9:yuv420')
    expect(ran(pick(rows(DEVICES.libvpx!, FIREFOX), 'auto', 'auto'))).toBe('rtp')
  })

  it('10: the RTP track; never an optimistic row', () => {
    expect(ran(pick(rows(DEVICES.openh264!, CHROME), 'auto', 'auto'))).toBe('rtp')
    expect(ran(pick(rows(DEVICES.nvenc!, CHROME, { capsLoaded: false }), 'auto', 'auto'))).toBe('rtp')
  })

  it('11: where the track does not decode, the best data-channel row that does', () => {
    expect(ran(pick(rows(DEVICES.nvenc!, FIREFOX_NOH264), 'auto', 'auto'))).toBe('av1:yuv420')
    expect(ran(pick(rows(DEVICES.libvpx!, FIREFOX_NOH264), 'auto', 'yuv444'))).toBe('vp9:yuv420')
  })

  it('12: nothing decodes: the track anyway, and the page says why', () => {
    const p = pick(rows(DEVICES.openh264!, FIREFOX_NOH264), 'auto', 'auto')
    expect([ran(p), p.reason]).toEqual(['rtp', 'nothingDecodes'])
  })

  it('12, before the device record: the track anyway, and the page says what this browser lacks, not what the device sends', () => {
    const r = rows(DEVICES.nvenc!, FIREFOX_NOH264, { capsLoaded: false })
    for (const [codec, chroma] of [['auto', 'auto'], ['h264', 'auto'], ['h264', 'yuv420']] as const) {
      const p = pick(r, codec, chroma)
      expect([ran(p), p.reason], `${codec}/${chroma}`).toEqual(['rtp', 'browserNoH264'])
    }
  })
})

describe('FR-135 R13 — pickRow: an explicit pick', () => {
  it('runs the pick at the dial\'s chroma when it can', () => {
    const p = pick(rows(DEVICES.libvpx!, CHROME), 'vp9', 'auto')
    expect([ran(p), p.reason, p.row.string]).toEqual(['vp9:yuv444', null, 'vp09.01.10.08'])
  })

  it('an explicit chroma it cannot run: the other chroma, and the reason', () => {
    const p = pick(rows(DEVICES.libvpx!, FIREFOX), 'vp9', 'yuv444')
    expect([ran(p), p.reason, p.row.string]).toEqual(['vp9:yuv420', 'browserVp9Profile0Only', 'vp09.00.10.08'])
  })

  it('a codec that does not decode here: the Auto order, and why', () => {
    const p = pick(rows(DEVICES.nvenc!, HEVC_SLOW), 'hevc', 'auto')
    expect([ran(p), p.reason]).toEqual(['av1:yuv420', 'browserHevcNotSmooth'])
  })

  it('H.264 4:2:0 runs on the track when its data channel cannot', () => {
    const p = pick(rows(DEVICES.mfHevc!, CHROME), 'h264', 'yuv420')
    expect([ran(p), p.reason]).toEqual(['rtp', null])
  })

  it('takes the ladder rung the browser accepted as the worker\'s string', () => {
    const t = { ...CHROME, w: { ...CHROME.w, W6: 'avc1.64002A' } }
    expect(pick(rows(DEVICES.openh264!, t), 'h264', 'yuv420').row.string).toBe('avc1.64002A')
  })

  it('an optimistic 4:2:0 row before the device record', () => {
    expect(ran(pick(rows(DEVICES.nvenc!, CHROME, { capsLoaded: false }), 'hevc', 'yuv420'))).toBe('hevc:yuv420')
  })

  it('before the device record (an external page never gets one), an explicit H.264 runs the RTP track, as before R13', () => {
    const r = rows(DEVICES.nvenc!, CHROME, { capsLoaded: false })
    for (const chroma of ['auto', 'yuv420'] as const) {
      const p = pick(r, 'h264', chroma)
      expect([p.row.transport, p.reason], chroma).toEqual(['webrtc', null])
    }
  })

  it('before the device record, an explicit VP9 4:4:4 on Sharper runs VP9 4:2:0, and says the device is not known yet', () => {
    const p = pick(rows(DEVICES.nvenc!, CHROME, { capsLoaded: false }), 'vp9', 'yuv444', 'sharper')
    expect([ran(p), p.reason, p.row.string]).toEqual(['vp9:yuv420', 'deviceUnknown', 'vp09.00.10.08'])
  })

  it('`roomler-rc-h264-rtp` keeps H.264 on the track, unless the track does not decode', () => {
    expect(ran(pick(rows(DEVICES.nvenc!, CHROME), 'h264', 'auto', 'sharper', true))).toBe('rtp')
    const p = pick(rows(DEVICES.nvenc!, FIREFOX_NOH264), 'h264', 'auto', 'sharper', true)
    expect([ran(p), p.reason]).toEqual(['av1:yuv420', 'browserNoH264'])
  })
})

describe('FR-135 R13 — one rank for the picker and connect, over every table and device', () => {
  const profile: Record<string, RegExp> = {
    'h264:yuv420': /^avc1\.64/,
    'h264:yuv444': /^avc1\.F4/,
    'hevc:yuv420': /^hev1\.1\./,
    'hevc:yuv444': /^hev1\.4\./,
    'av1:yuv420': /^av01\.0\./,
    'vp9:yuv420': /^vp09\.00\./,
    'vp9:yuv444': /^vp09\.01\./,
  }
  const choices: [PickerCodec, PickerChroma][] = []
  for (const codec of ['auto', ...CELL_CODECS] as PickerCodec[]) {
    for (const chroma of ['auto', ...CELL_CHROMAS] as PickerChroma[]) choices.push([codec, chroma])
  }

  // A reason that states a fact about the device: before its record the page
  // has read none, so no caption may say one.
  const DEVICE_CLAIM = /^agentNo|^nothingDecodes$/

  function sweep(r: RankRow[], beforeRecord: boolean) {
    const a = availabilityFromRows(r)
    for (const [codec, chroma] of choices) {
      for (const priority of ['sharper', 'smoother'] as RcPriority[]) {
        const p = pick(r, codec, chroma, priority)
        const at = `${codec}/${chroma}/${priority} → ${ran(p)}`
        if (beforeRecord) {
          // C, before the record: a session that runs a greyed row is on the
          // RTP track and states a reason, and no reason is a device's.
          if (!a[p.row.codec][p.row.chroma].ok) {
            expect(p.row.transport, at).toBe('webrtc')
            expect(p.reason, at).not.toBeNull()
          }
          if (p.reason !== null) expect(p.reason, at).not.toMatch(DEVICE_CLAIM)
        } else if (p.reason !== 'nothingDecodes') {
          // C: what runs is a cell the picker offers, unless nothing decodes.
          expect(a[p.row.codec][p.row.chroma].ok, at).toBe(true)
        } else {
          expect(p.row.transport, at).toBe('webrtc')
        }
        // E: the worker's profile is the chroma the request asks for.
        if (p.row.string !== null) expect(p.row.string, at).toMatch(profile[`${p.row.codec}:${p.row.chroma}`]!)
        // F: a cell the picker offers, picked explicitly, runs.
        if (codec !== 'auto' && chroma !== 'auto' && a[codec][chroma].ok) {
          expect([p.row.codec, p.row.chroma, p.reason], at).toEqual([codec, chroma, null])
        }
      }
    }
  }

  for (const [tid, t] of TABLES) {
    for (const [did, d] of Object.entries(DEVICES)) {
      it(`${did} on ${tid}`, () => sweep(rows(d, t), false))
    }
  }

  // Every external page, for its whole life: no device record.
  for (const [tid, t] of TABLES) {
    it(`before the device record, on ${tid}`, () => sweep(rows(DEVICES.nvenc!, t, { capsLoaded: false }), true))
  }
})

describe('FR-135 R13 — the device and the failures the rows read', () => {
  it('dcCodecsFromCaps: the transports, else the encoders of a row saved before them; H.264 by its transport only', () => {
    const caps = (transports: string[] | undefined, hw_encoders: string[]) =>
      ({ transports, hw_encoders }) as Pick<AgentCapabilities, 'transports' | 'hw_encoders'>
    expect([...dcCodecsFromCaps(caps(['data-channel-av1', 'data-channel-hevc', 'data-channel-h264', 'data-channel-vp9-444'], []))].sort())
      .toEqual(['av1', 'h264', 'hevc', 'vp9'])
    expect([...dcCodecsFromCaps(caps(undefined, ['ffmpeg-av1_nvenc', 'ffmpeg-hevc_qsv', 'libvpx-vp9-444-sw', 'mf-h264-hw']))].sort())
      .toEqual(['av1', 'hevc', 'vp9'])
    expect(dcCodecsFromCaps(caps(['webrtc'], ['mf-h265-hw'])).size).toBe(0)
    expect(dcCodecsFromCaps(null).size).toBe(0)
  })

  it('the pill\'s HW/SW on the RTP track: H.264 there is Media Foundation, then OpenH264, so only an `mf` hardware cell reads HW', () => {
    const caps = (o: Record<string, unknown>) => o as unknown as AgentCapabilities
    // A Mac: OpenH264 serves the track; VideoToolbox's H.264 serves the data channel and the recorder only.
    const mac = cellsFromCaps(caps({
      video_cells: [
        { codec: 'h264', backend: 'openh264', chroma: ['yuv420'], hw: false },
        { codec: 'h264', backend: 'videotoolbox', chroma: ['yuv420'], hw: true },
        { codec: 'hevc', backend: 'videotoolbox', chroma: ['yuv420'], hw: true },
      ],
    }))
    // An agent that sends no cells: its FFmpeg H.264 is a data-channel encoder too.
    const old = cellsFromCaps(caps({ hw_encoders: ['openh264-sw', 'ffmpeg-h264_vaapi'], transports: ['webrtc', 'data-channel-h264'] }))
    // Windows with Media Foundation's hardware H.264, from cells or from the legacy names.
    const mf = cellsFromCaps(caps({
      video_cells: [
        { codec: 'h264', backend: 'openh264', chroma: ['yuv420'], hw: false },
        { codec: 'h264', backend: 'mf', chroma: ['yuv420'], hw: true },
        { codec: 'hevc', backend: 'mf', chroma: ['yuv420'], hw: true },
      ],
    }))
    const mfLegacy = cellsFromCaps(caps({ hw_encoders: ['openh264-sw', 'mf-h264-hw'] }))
    // A Media Foundation H.264 the probe found to be software is not hardware.
    const mfSw = [cell('h264', 'mf', ['yuv420'], false), OPENH264]
    expect({
      mac: rtpTrackEncodeHw(mac, 'H264'),
      old: rtpTrackEncodeHw(old, 'h264'),
      mf: rtpTrackEncodeHw(mf, 'h264'),
      mfLegacy: rtpTrackEncodeHw(mfLegacy, 'h264'),
      mfSw: rtpTrackEncodeHw(mfSw, 'h264'),
    }).toEqual({ mac: false, old: false, mf: true, mfLegacy: true, mfSw: false })
    // VP9, AV1 and HEVC read the device's cells as before: every encoder that serves them on the track is hardware.
    for (const cells of [mac, old, mf, DEVICES.nvenc!.cells, DEVICES.vaapiVp9!.cells, DEVICES.libvpx!.cells, []]) {
      for (const [name, codec] of [['h265', 'hevc'], ['hevc', 'hevc'], ['av1', 'av1'], ['vp9', 'vp9']] as const) {
        expect(rtpTrackEncodeHw(cells, name), name).toBe(agentCan(cells, codec, 'yuv420').hw)
      }
    }
    expect(rtpTrackEncodeHw(mac, 'H265')).toBe(true)
    expect(rtpTrackEncodeHw(DEVICES.libvpx!.cells, 'vp9')).toBe(false)
    // A codec the stats name that is no cell reads SW.
    expect(rtpTrackEncodeHw(DEVICES.nvenc!.cells, 'vp8')).toBe(false)
    expect(rtpTrackEncodeHw(DEVICES.nvenc!.cells, '')).toBe(false)
  })

  it('failedCellKeys: a 4:2:0 failure and a ban cover the codec, a 4:4:4 failure its cell only', () => {
    expect([...failedCellKeys(new Set(['hevc:yuv420']), [])].sort()).toEqual(['hevc:yuv420', 'hevc:yuv444'])
    expect([...failedCellKeys(new Set(['vp9:yuv444']), [])]).toEqual(['vp9:yuv444'])
    expect([...failedCellKeys(new Set(), ['data-channel-av1', 'webrtc'])].sort()).toEqual(['av1:yuv420', 'av1:yuv444'])
    expect([...failedCellKeys(new Set(['nonsense']), [])]).toEqual(['nonsense'])
  })
})

describe('FR-135 R13 — the switch, `roomler-rc-rank-legacy`', () => {
  afterEach(() => {
    vi.unstubAllGlobals()
    try {
      localStorage.removeItem(RANK_LEGACY_STORAGE_KEY)
    } catch {
      /* stubbed */
    }
  })

  it('is `1` only; anything else, nothing, or storage that throws is the one rank', () => {
    expect(RANK_LEGACY_STORAGE_KEY).toBe('roomler-rc-rank-legacy')
    expect(storedRankLegacy()).toBe(false)
    localStorage.setItem(RANK_LEGACY_STORAGE_KEY, '1')
    expect(storedRankLegacy()).toBe(true)
    // Exactly `1`, read as `roomler-rc-h264-rtp` is read: no trim.
    for (const v of ['0', 'true', 'on', '', ' 1 ', '1 ', ' 1', '01']) {
      localStorage.setItem(RANK_LEGACY_STORAGE_KEY, v)
      expect(storedRankLegacy()).toBe(false)
    }
    vi.stubGlobal('localStorage', {
      getItem: () => {
        throw new Error('SecurityError')
      },
    })
    expect(storedRankLegacy()).toBe(false)
  })
})
