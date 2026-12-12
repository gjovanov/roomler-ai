// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-135 R13 (#4897): does the viewer's codec rank agree, row by row, with
// what this browser can decode? This file was the RED (19 of 70 cells
// disagreed on the code before R13); it is now the GREEN, in two passes:
//   - the switch unset, R13's one rank: every cell agrees;
//   - `roomler-rc-rank-legacy=1`, the rank before R13: exactly the 19 cells of
//     the truth table's §8 disagree and the other 51 agree, asserted inverted,
//     so the pass shows the switch restores the code before R13 cell for cell.
//     `RC_RANK_RED=1` asserts this pass plainly, which reproduces the RED.
//
// A row is one (transport, codec, chroma, profile string) the viewer can run,
// on a device that offers that row's codec and nothing the auto rank puts
// above it. An answer set is one browser class (FR-135 §12): what its
// `VideoDecoder.isConfigSupported`, `MediaCapabilities.decodingInfo` and
// `RTCRtpReceiver.getCapabilities` answer to the questions the viewer asks,
// handed to the real composable as stand-ins. Everything between those answers
// and the `rc:session.request` is the composable as it ships: its probes, the
// picker's verdicts (`rc.cellVerdicts`, which RemoteControl.vue binds), the
// rank and connect. The peer, the socket and the decode worker are fakes.
//
// `decodes()` is read from the answers alone: WebCodecs on the exact string the
// decode worker configures for the cell, and for H.264 4:2:0 the RTP track as
// well (the receiver lists H.264). MediaCapabilities' hardware answer is a
// grade a rank may order by, never a refusal on its own (§5.5: it says yes
// where WebCodecs refuses `hev1` on some Edge).
//
// Five checks for each (row, answer set):
//   P  the picker's verdict for the row's cell is decodes() for that cell;
//   F  a pick the picker offers runs that pick (its codec, and the chroma it names);
//   C  whatever a session runs is a cell the picker offers, unless nothing this
//      device offers decodes here; then, under the one rank, the session runs
//      the RTP track and the page says why (the rank's last row);
//   D  whatever a session runs decodes here, unless nothing this device offers does;
//   E  the decoder is configured with the profile of the chroma the request asks for.
// Three picks for each row, all on the Priority dial's default (Sharper): the
// row's cell, its codec with chroma Auto, and codec Auto.
//
// The connect path memoises its probes per page (module scope), so each answer
// set gets its own copy of the composable's module: one page load per browser.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi, type MockInstance } from 'vitest'
import { ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'

vi.mock('@/api/client', () => ({ api: { get: vi.fn(async () => ({ ice_servers: [] })) } }))

import type { RcCodecChoice } from '@/composables/useRemoteControl'
import {
  choiceFromPicker,
  codecSelectable,
  rememberCellFailure,
  type Availability,
  type CellChroma,
  type CellCodec,
} from '@/composables/videoCells'
import type { Agent, AgentCapabilities } from '@/stores/agents'

type RcModule = typeof import('@/composables/useRemoteControl')
type WsModule = typeof import('@/stores/ws')
type Rc = ReturnType<RcModule['useRemoteControl']>
type Msg = Record<string, unknown>

const AGENT = '69f0000000000000000000c3'
const TENANT = '69f0000000000000000000a1'
const PERMS = 'VIEW | INPUT | CLIPBOARD | FILES | RECORD'

// ── The questions, and what each browser class answers ─────────────────────

/** The questions the viewer asks a browser, each exactly as it asks it:
 *  W = `VideoDecoder.isConfigSupported({ codec })`; M = MediaCapabilities
 *  `decodingInfo` (type file, 1920x1200, 60 fps, 8 Mbit/s), read as
 *  supported && smooth && powerEfficient; R = the receiver's
 *  `getCapabilities('video')` lists H.264. */
type Question = 'W1' | 'W2' | 'W3' | 'W4' | 'W5' | 'W6' | 'W7' | 'M1' | 'M2' | 'M3' | 'M4' | 'R'
type Answers = Record<Question, boolean>

/** The codec string each WebCodecs question asks. W6 and W7 are ladders: the
 *  viewer takes the first rung this browser accepts. */
const WEBCODECS: Readonly<Record<string, Question>> = {
  'vp09.01.10.08': 'W1', // VP9 profile 1, 4:4:4
  'vp09.00.10.08': 'W2', // VP9 profile 0, 4:2:0
  'hev1.1.6.L153.B0': 'W3', // HEVC Main
  'hev1.4.10.L153.B0': 'W4', // HEVC Rext 4:4:4
  'av01.0.13M.08': 'W5', // AV1 Main
  'avc1.640034': 'W6', // H.264 High
  'avc1.640033': 'W6',
  'avc1.64002A': 'W6',
  'avc1.F40034': 'W7', // H.264 High 4:4:4
  'avc1.F40033': 'W7',
  'avc1.F4002A': 'W7',
}

/** The codec string each MediaCapabilities question asks. */
const MEDIA_CAPABILITIES: Readonly<Record<string, Question>> = {
  'hev1.1.6.L153.B0': 'M1',
  'av01.0.13M.08': 'M2',
  'vp09.00.10.08': 'M3',
  'avc1.64002A': 'M4',
}

interface AnswerSet {
  id: string
  what: string
  a: Answers
}

const Y = true
const N = false
const ALL_YES: Answers = { W1: Y, W2: Y, W3: Y, W4: Y, W5: Y, W6: Y, W7: Y, M1: Y, M2: Y, M3: Y, M4: Y, R: Y }

/** One answer set per browser class FR-135 §12 names that can be stood in for.
 *  Sources: §5.5 is the spec's per-class table; a "record" is one the code
 *  keeps in its own comments; everything else is assumed. Safari (macOS and
 *  iOS) and Chrome Android have no recorded answer to any of these questions,
 *  so they are not stood in for here: their field sessions read them. */
const SETS: AnswerSet[] = [
  // §5.5: every data-channel row and RTP H.264 decode. The hardware answers are assumed.
  { id: 'chrome-hw', what: 'Chrome or Edge desktop, hardware HEVC and AV1', a: ALL_YES },
  // Record: a Chromium with no HEVC decoder (Linux by default, a corporate policy, an old GPU).
  { id: 'chrome-nohevc', what: 'Chrome or Edge desktop, no HEVC', a: { ...ALL_YES, W3: N, W4: N, M1: N } },
  // Record (rc.186): WebCodecs accepted hev1 and the decode backed up at 1080p.
  // MediaCapabilities' answer there is assumed.
  { id: 'chrome-hevc-slow', what: 'Chrome or Edge desktop, HEVC decodes but not hardware-smooth', a: { ...ALL_YES, M1: N } },
  // §5.5 and a record: MediaCapabilities says yes and WebCodecs refuses hev1.
  { id: 'edge-hev1', what: "Edge's hev1 refusal", a: { ...ALL_YES, W3: N, W4: N } },
  // §5.5 and #2231: VP9 profile 0 only; H.264 on the RTP track through OpenH264.
  // The rest is assumed: §5.5 records no release Firefox.
  {
    id: 'firefox',
    what: 'Firefox, VP9 profile 0 only, OpenH264 present',
    a: { W1: N, W2: Y, W3: N, W4: N, W5: Y, W6: Y, W7: N, M1: N, M2: N, M3: N, M4: N, R: Y },
  },
  // §5.5: without OpenH264 the RTP track has no codec in common. No WebCodecs
  // H.264 either is assumed.
  {
    id: 'firefox-noh264',
    what: 'Firefox with no H.264 at all',
    a: { W1: N, W2: Y, W3: N, W4: N, W5: Y, W6: N, W7: N, M1: N, M2: N, M3: N, M4: N, R: N },
  },
  // Hypothetical, recorded nowhere: the Edge pattern (MediaCapabilities yes,
  // WebCodecs no) on AV1 and VP9, the two rungs where the rank asks
  // MediaCapabilities alone.
  {
    id: 'mc-wc-split',
    what: 'hypothetical: MediaCapabilities yes and WebCodecs no on AV1 and VP9',
    a: { W1: N, W2: N, W3: Y, W4: Y, W5: N, W6: Y, W7: Y, M1: Y, M2: Y, M3: Y, M4: Y, R: Y },
  },
]

/** R13 Q1, decided yes: decodes(HEVC) also needs MediaCapabilities'
 *  hardware-smooth answer, as connect's explicit HEVC pick has demanded since
 *  rc.186 (Chromium has no software HEVC decoder). The RED ran with `false`;
 *  the rc.186 rows are red on the legacy rank under either reading, and with
 *  `true` P catches them as well as F. */
const HEVC_DECODES_NEEDS_HW = true

/** The 19 cells the truth table's §8 records red on the rank before R13:
 *  row id to answer-set ids. The legacy pass asserts exactly these disagree. */
const RED_CELLS: Readonly<Record<string, readonly string[]>> = {
  '1': ['firefox-noh264'],
  '2': ['chrome-hevc-slow'],
  '3': ['firefox-noh264', 'mc-wc-split'],
  '4a': ['firefox', 'firefox-noh264'],
  '4b': ['firefox', 'firefox-noh264', 'mc-wc-split'],
  '6': ['chrome-hevc-slow'],
  '7a': ['firefox', 'firefox-noh264'],
  '7b': ['chrome-hw', 'chrome-nohevc', 'chrome-hevc-slow', 'edge-hev1', 'firefox', 'firefox-noh264'],
  '8': ['firefox-noh264'],
}

/** `RC_RANK_RED=1`: the legacy pass asserts plainly, and reproduces the RED. */
const RED_RUN = process.env.RC_RANK_RED === '1'

/** Which rank a pass runs: R13's, or the one before it under the switch. */
type Arm = 'one' | 'legacy'

function webcodecs(a: Answers, codec: string): boolean {
  const q = WEBCODECS[codec]
  return q !== undefined && a[q]
}

/** decodes() for the string a decode worker is configured with. */
function decodesString(a: Answers, codec: string): boolean {
  const yes = webcodecs(a, codec)
  return HEVC_DECODES_NEEDS_HW && /^(hev1|hvc1)\./.test(codec) ? yes && a.M1 : yes
}

/** The browser, as this answer set: WebCodecs, MediaCapabilities and the RTP
 *  receiver each answer by the codec string they are asked about. */
function standIns(a: Answers) {
  vi.stubGlobal('VideoDecoder', {
    isConfigSupported: (config: { codec: string }) =>
      Promise.resolve({ supported: webcodecs(a, config.codec), config }),
  })
  Object.defineProperty(navigator, 'mediaCapabilities', {
    configurable: true,
    value: {
      decodingInfo: (cfg: { video?: { contentType?: string } }) => {
        const m = /codecs="([^"]+)"/.exec(cfg.video?.contentType ?? '')
        const q = m ? MEDIA_CAPABILITIES[m[1]!] : undefined
        const yes = q !== undefined && a[q]
        return Promise.resolve({ supported: yes, smooth: yes, powerEfficient: yes })
      },
    },
  })
  const mimes = a.R ? ['video/H264', 'video/VP8', 'video/VP9'] : ['video/VP8', 'video/VP9']
  vi.stubGlobal('RTCRtpReceiver', {
    getCapabilities: (kind: string) => (kind === 'video' ? { codecs: mimes.map((mimeType) => ({ mimeType })) } : null),
  })
}

// ── The devices ─────────────────────────────────────────────────────────────

type DeviceCell = { codec: CellCodec; backend: string; chroma: CellChroma[]; hw: boolean }

interface Device {
  hwEncoders: string[]
  transports: string[]
  cells: DeviceCell[]
  /** The VP9 chroma the agent encodes when a request names none (its
   *  `ROOMLERD_VP9_CHROMA`), as it advertises it. */
  vp9Chroma?: 'yuv420' | 'yuv444'
}

const OPENH264: DeviceCell = { codec: 'h264', backend: 'openh264', chroma: ['yuv420'], hw: false }
const LIBVPX: DeviceCell = { codec: 'vp9', backend: 'libvpx', chroma: ['yuv420', 'yuv444'], hw: false }

/** Every device has the RTP track (H.264) beside its data-channel transports. */
const DEV = {
  h264: {
    hwEncoders: ['openh264-sw', 'ffmpeg-h264_nvenc'],
    transports: ['webrtc', 'data-channel-h264'],
    cells: [OPENH264, { codec: 'h264', backend: 'nvenc', chroma: ['yuv420'], hw: true }],
  },
  hevc: {
    hwEncoders: ['openh264-sw', 'ffmpeg-hevc_nvenc'],
    transports: ['webrtc', 'data-channel-hevc'],
    cells: [OPENH264, { codec: 'hevc', backend: 'nvenc', chroma: ['yuv420'], hw: true }],
  },
  av1: {
    hwEncoders: ['openh264-sw', 'ffmpeg-av1_nvenc'],
    transports: ['webrtc', 'data-channel-av1'],
    cells: [OPENH264, { codec: 'av1', backend: 'nvenc', chroma: ['yuv420'], hw: true }],
  },
  vp9Sw: {
    hwEncoders: ['openh264-sw', 'libvpx-vp9-444-sw'],
    transports: ['webrtc', 'data-channel-vp9-444'],
    cells: [OPENH264, LIBVPX],
    vp9Chroma: 'yuv444',
  },
  // The agent advertises the VP9 transport on its libvpx probe, so a vp9_qsv
  // host has libvpx too: QSV for 4:2:0, libvpx for a 4:4:4 request.
  vp9Qsv: {
    hwEncoders: ['openh264-sw', 'ffmpeg-vp9_qsv', 'libvpx-vp9-444-sw'],
    transports: ['webrtc', 'data-channel-vp9-444'],
    cells: [OPENH264, { codec: 'vp9', backend: 'qsv', chroma: ['yuv420'], hw: true }, LIBVPX],
    vp9Chroma: 'yuv444',
  },
  h264_444: {
    hwEncoders: ['openh264-sw', 'ffmpeg-h264_nvenc'],
    transports: ['webrtc', 'data-channel-h264'],
    cells: [OPENH264, { codec: 'h264', backend: 'nvenc', chroma: ['yuv420', 'yuv444'], hw: true }],
  },
  hevc444: {
    hwEncoders: ['openh264-sw', 'ffmpeg-hevc_nvenc'],
    transports: ['webrtc', 'data-channel-hevc'],
    cells: [OPENH264, { codec: 'hevc', backend: 'nvenc', chroma: ['yuv420', 'yuv444'], hw: true }],
  },
  // An agent run with ROOMLERD_VP9_CHROMA=yuv420.
  vp9Sw420: {
    hwEncoders: ['openh264-sw', 'libvpx-vp9-444-sw'],
    transports: ['webrtc', 'data-channel-vp9-444'],
    cells: [OPENH264, LIBVPX],
    vp9Chroma: 'yuv420',
  },
  rtpOnly: {
    hwEncoders: ['openh264-sw'],
    transports: ['webrtc'],
    cells: [OPENH264],
  },
} satisfies Record<string, Device>

function capsOf(d: Device): AgentCapabilities {
  return {
    codecs: ['h264'],
    has_input_permission: true,
    supports_clipboard: true,
    supports_file_transfer: true,
    max_simultaneous_sessions: 2,
    hw_encoders: d.hwEncoders,
    transports: d.transports,
    video_cells: d.cells,
    ...(d.vp9Chroma ? { vp9_chroma: d.vp9Chroma } : {}),
  } as unknown as AgentCapabilities
}

// ── The rows ────────────────────────────────────────────────────────────────

interface Row {
  id: string
  what: string
  codec: CellCodec
  chroma: CellChroma
  device: Device
}

const ROWS: Row[] = [
  { id: '1', what: 'DC H.264 4:2:0, avc1.640034 (ladder)', codec: 'h264', chroma: 'yuv420', device: DEV.h264 },
  { id: '2', what: 'DC HEVC 4:2:0, hev1.1.6.L153.B0', codec: 'hevc', chroma: 'yuv420', device: DEV.hevc },
  { id: '3', what: 'DC AV1 4:2:0, av01.0.13M.08', codec: 'av1', chroma: 'yuv420', device: DEV.av1 },
  { id: '4a', what: 'DC VP9 4:2:0, vp09.00.10.08, libvpx device', codec: 'vp9', chroma: 'yuv420', device: DEV.vp9Sw },
  { id: '4b', what: 'DC VP9 4:2:0, vp09.00.10.08, vp9_qsv device', codec: 'vp9', chroma: 'yuv420', device: DEV.vp9Qsv },
  { id: '5', what: 'DC H.264 4:4:4, avc1.F40034 (ladder)', codec: 'h264', chroma: 'yuv444', device: DEV.h264_444 },
  { id: '6', what: 'DC HEVC 4:4:4, hev1.4.10.L153.B0', codec: 'hevc', chroma: 'yuv444', device: DEV.hevc444 },
  {
    id: '7a',
    what: 'DC VP9 4:4:4, vp09.01.10.08, agent default 4:4:4',
    codec: 'vp9',
    chroma: 'yuv444',
    device: DEV.vp9Sw,
  },
  {
    id: '7b',
    what: 'DC VP9 4:4:4, vp09.01.10.08, agent default 4:2:0',
    codec: 'vp9',
    chroma: 'yuv444',
    device: DEV.vp9Sw420,
  },
  { id: '8', what: "RTP <video> H.264, the agent's track", codec: 'h264', chroma: 'yuv420', device: DEV.rtpOnly },
]

// ── decodes(), from the answers alone ───────────────────────────────────────

/** The string the decode worker configures for a data-channel cell (for
 *  H.264, the first rung of its ladder). */
const DC_STRING: Record<CellCodec, Partial<Record<CellChroma, string>>> = {
  h264: { yuv420: 'avc1.640034', yuv444: 'avc1.F40034' },
  hevc: { yuv420: 'hev1.1.6.L153.B0', yuv444: 'hev1.4.10.L153.B0' },
  av1: { yuv420: 'av01.0.13M.08' },
  vp9: { yuv420: 'vp09.00.10.08', yuv444: 'vp09.01.10.08' },
}

const DC_TRANSPORT: Record<CellCodec, string> = {
  h264: 'data-channel-h264',
  hevc: 'data-channel-hevc',
  av1: 'data-channel-av1',
  vp9: 'data-channel-vp9-444',
}

const CODEC_NAME: Record<CellCodec, string> = { h264: 'H.264', hevc: 'HEVC', av1: 'AV1', vp9: 'VP9' }
const cellName = (codec: CellCodec, chroma: CellChroma) =>
  `${CODEC_NAME[codec]} ${chroma === 'yuv444' ? '4:4:4' : '4:2:0'}`
const yesNo = (b: boolean) => (b ? 'yes' : 'no')

function dcDecodes(a: Answers, codec: CellCodec, chroma: CellChroma): boolean {
  const s = DC_STRING[codec][chroma]
  return s !== undefined && decodesString(a, s)
}

/** decodes() for the picker's cell on this device: over the data channel when
 *  the device offers that transport, and for H.264 4:2:0 on the RTP track too. */
function cellDecodes(d: Device, a: Answers, codec: CellCodec, chroma: CellChroma): boolean {
  const dc = d.transports.includes(DC_TRANSPORT[codec]) && dcDecodes(a, codec, chroma)
  const rtp = codec === 'h264' && chroma === 'yuv420' && d.transports.includes('webrtc') && a.R
  return dc || rtp
}

/** The answers behind `cellDecodes`, for a message. */
function decodeWhy(d: Device, a: Answers, codec: CellCodec, chroma: CellChroma): string {
  const parts: string[] = []
  const s = DC_STRING[codec][chroma]
  if (s && d.transports.includes(DC_TRANSPORT[codec])) {
    parts.push(`VideoDecoder.isConfigSupported('${s}') answers ${yesNo(webcodecs(a, s))}`)
    if (codec === 'hevc' && HEVC_DECODES_NEEDS_HW) parts.push(`MediaCapabilities' hardware answer is ${yesNo(a.M1)}`)
  }
  if (codec === 'h264' && chroma === 'yuv420' && d.transports.includes('webrtc')) {
    parts.push(`the RTP receiver ${a.R ? 'lists' : 'does not list'} H.264`)
  }
  return parts.join('; ')
}

/** Everything this device offers that decodes here, by name. */
function decodableHere(d: Device, a: Answers): string[] {
  const out = new Set<string>()
  for (const c of d.cells) {
    if (!d.transports.includes(DC_TRANSPORT[c.codec])) continue
    for (const ch of c.chroma) {
      if (dcDecodes(a, c.codec, ch)) out.add(`${cellName(c.codec, ch)} over the data channel`)
    }
  }
  if (d.transports.includes('webrtc') && a.R) out.add('H.264 on the RTP track')
  return [...out]
}

// ── What a session runs ─────────────────────────────────────────────────────

interface Outcome {
  /** `null`: the RTP track. */
  transport: string | null
  codec: CellCodec
  chroma: CellChroma
  /** The string the decode worker was configured with; `null` when none started. */
  worker: string | null
}

/** What the agent encodes for this request: VP9 takes the request's
 *  `chroma_pref`, else its own default (4:4:4 when unstated); HEVC and H.264
 *  run 4:4:4 only when asked; AV1 is 4:2:0; the RTP track is H.264. */
function outcomeOf(req: Msg, d: Device, worker: string | null): Outcome {
  const t = typeof req.preferred_transport === 'string' ? req.preferred_transport : null
  if (t === null) return { transport: null, codec: 'h264', chroma: 'yuv420', worker }
  const codec = (Object.keys(DC_TRANSPORT) as CellCodec[]).find((c) => DC_TRANSPORT[c] === t)
  if (!codec) throw new Error(`harness: a transport this test does not know: ${t}`)
  const pref = typeof req.chroma_pref === 'string' ? req.chroma_pref : null
  let chroma: CellChroma
  if (codec === 'vp9') chroma = (pref ?? d.vp9Chroma ?? 'yuv444') === 'yuv420' ? 'yuv420' : 'yuv444'
  else if (codec === 'av1') chroma = 'yuv420'
  else chroma = pref === 'yuv444' ? 'yuv444' : 'yuv420'
  return { transport: t, codec, chroma, worker }
}

function outName(o: Outcome): string {
  return o.transport === null
    ? 'H.264 on the RTP track'
    : `${cellName(o.codec, o.chroma)} over the data channel (decoder configured with ${o.worker ?? 'nothing'})`
}

/** The cell a decoder string's profile is for. */
function profileOf(codec: string): { codec: CellCodec; chroma: CellChroma } | null {
  if (/^avc1\.64/i.test(codec)) return { codec: 'h264', chroma: 'yuv420' }
  if (/^avc1\.f4/i.test(codec)) return { codec: 'h264', chroma: 'yuv444' }
  if (/^(hev1|hvc1)\.1\./.test(codec)) return { codec: 'hevc', chroma: 'yuv420' }
  if (/^(hev1|hvc1)\.4\./.test(codec)) return { codec: 'hevc', chroma: 'yuv444' }
  if (codec.startsWith('av01.0.')) return { codec: 'av1', chroma: 'yuv420' }
  if (codec.startsWith('vp09.00.')) return { codec: 'vp9', chroma: 'yuv420' }
  if (codec.startsWith('vp09.01.')) return { codec: 'vp9', chroma: 'yuv444' }
  return null
}

// ── The page ────────────────────────────────────────────────────────────────

class FakeChannel {
  readyState: 'connecting' | 'open' | 'closed' = 'connecting'
  binaryType = 'blob'
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  onmessage: ((ev: { data: unknown }) => void) | null = null
  constructor(readonly label: string) {}
  send() {}
  close() {
    this.readyState = 'closed'
  }
  addEventListener() {}
  removeEventListener() {}
}

class FakePc {
  connectionState = 'new'
  onconnectionstatechange: (() => void) | null = null
  ontrack: unknown = null
  onicecandidate: unknown = null
  constructor(public config: unknown) {}
  createDataChannel(label: string) {
    return new FakeChannel(label)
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

/** The decode worker: records what the page posts it. */
class FakeWorker {
  static last: FakeWorker | null = null
  readonly posts: Msg[] = []
  onmessage: ((ev: MessageEvent) => void) | null = null
  constructor() {
    FakeWorker.last = this
  }
  postMessage(msg: Msg) {
    this.posts.push(msg)
  }
  terminate() {}
}

class FakeOffscreenCanvas {
  constructor(
    public width: number,
    public height: number,
  ) {}
}

/** One copy of the composable's module (and of the WS store it reads) per
 *  answer set: one page load per browser. */
const loaded = new Map<string, { rc: RcModule; ws: WsModule }>()

/** One page for one device, on this answer set's page load. */
function page(set: AnswerSet, caps: AgentCapabilities) {
  const mod = loaded.get(set.id)
  if (!mod) throw new Error(`harness: no page load for ${set.id}`)
  setActivePinia(createPinia())
  const ws = mod.ws.useWsStore()
  const sent: Msg[] = []
  ws.sendRaw = (m: unknown) => {
    sent.push(m as Msg)
  }
  ws.onRcMessage = () => () => {}
  ws.forceRedial = vi.fn()
  ws.setTenantAffinity = vi.fn()
  ws.getDialedTid = () => TENANT
  ws.status = 'connected'
  globalThis.fetch = vi.fn(async () => ({})) as unknown as typeof fetch
  const agent = ref({ id: AGENT, capabilities: caps } as unknown as Agent)
  const rc = mod.rc.useRemoteControl(agent, { userId: () => null })
  return { rc, sent }
}

/** Let the page's probes answer. */
async function settle() {
  await vi.advanceTimersByTimeAsync(0)
  for (let i = 0; i < 50; i++) await Promise.resolve()
}

/** The picker's verdicts: what RemoteControl.vue binds. Under the switch they
 *  are the feed the view built before R13, moved into the composable. */
function pickerOf(rc: Rc): Availability {
  return rc.cellVerdicts.value
}

/** Pick `choice` on a fresh page and connect: the request it sends, the
 *  string its decode worker is configured with, and what the page says about
 *  a pick it does not run. */
async function session(set: AnswerSet, caps: AgentCapabilities, choice: RcCodecChoice) {
  const p = page(set, caps)
  await settle()
  p.rc.codecChoice.value = choice
  FakeWorker.last = null
  await p.rc.connect(AGENT, PERMS, false, TENANT)
  await settle()
  const requests = p.sent.filter((m) => m.t === 'rc:session.request')
  if (requests.length !== 1) throw new Error(`harness: ${requests.length} rc:session.request for "${choice}"`)
  const worker = FakeWorker.last as FakeWorker | null
  const init = worker?.posts.find((m) => m.type === 'init-canvas')
  return {
    req: requests[0]!,
    worker: typeof init?.codec === 'string' ? init.codec : null,
    note: p.rc.rankNote.value?.reason ?? null,
    arm: p.rc.rankArm.value,
  }
}

/** A row's three picks, as `disagreements` makes them: the row's cell, its
 *  codec with chroma Auto (when that is another choice), and codec Auto. */
function choicesOf(row: Row): RcCodecChoice[] {
  const cellPick = choiceFromPicker(row.codec, row.codec === 'av1' ? 'auto' : row.chroma)
  const codecPick = choiceFromPicker(row.codec, 'auto')
  return codecPick !== cellPick ? [cellPick, codecPick, 'auto'] : [cellPick, 'auto']
}

/** What each of a row's picks asks the agent for and configures the decoder
 *  with, on one arm of the switch: `preferred_transport` (absent: the RTP
 *  track), `chroma_pref`, and the decode worker's string. */
async function sessionsOf(row: Row, set: AnswerSet, arm: Arm) {
  if (arm === 'legacy') localStorage.setItem('roomler-rc-rank-legacy', '1')
  else localStorage.removeItem('roomler-rc-rank-legacy')
  const out: Record<string, { preferred_transport: unknown; chroma_pref: unknown; worker: string | null }> = {}
  for (const choice of choicesOf(row)) {
    const s = await session(set, capsOf(row.device), choice)
    if (s.arm !== arm) throw new Error(`harness: "${choice}" ran the ${s.arm} rank, and this side is the ${arm} one`)
    out[choice] = {
      preferred_transport: s.req.preferred_transport ?? null,
      chroma_pref: s.req.chroma_pref ?? null,
      worker: s.worker,
    }
  }
  return out
}

// ── The checks ──────────────────────────────────────────────────────────────

/** Every disagreement of the picker and the connect path with decodes() for
 *  one row on one answer set, on one arm of the switch. */
async function disagreements(row: Row, set: AnswerSet, arm: Arm): Promise<string[]> {
  const a = set.a
  const d = row.device
  const caps = capsOf(d)
  const found: string[] = []

  const first = page(set, caps)
  await settle()
  if (first.rc.rankArm.value !== arm) {
    throw new Error(`harness: the page runs the ${first.rc.rankArm.value} rank, and this pass is the ${arm} one`)
  }
  const avail = pickerOf(first.rc)
  // What this device offers that decodes here: C and D read it.
  const alternatives = decodableHere(d, a)

  // P
  const cell = avail[row.codec][row.chroma]
  const decodes = cellDecodes(d, a, row.codec, row.chroma)
  if (cell.ok !== decodes) {
    found.push(
      `P · the picker ${cell.ok ? 'offers' : 'greys'} ${cellName(row.codec, row.chroma)} ("${cell.reason}"), `
        + `and decodes() says ${yesNo(decodes)}: ${decodeWhy(d, a, row.codec, row.chroma)}`,
    )
  }

  const cellPick = choiceFromPicker(row.codec, row.codec === 'av1' ? 'auto' : row.chroma)
  const codecPick = choiceFromPicker(row.codec, 'auto')
  const picks: { name: string; choice: RcCodecChoice; offered: boolean; chroma: boolean }[] = [
    { name: "the row's cell", choice: cellPick, offered: cell.ok, chroma: true },
  ]
  if (codecPick !== cellPick) {
    picks.push({
      name: 'its codec, chroma Auto',
      choice: codecPick,
      offered: codecSelectable(avail, row.codec, 'auto').ok,
      chroma: false,
    })
  }
  picks.push({ name: 'codec Auto', choice: 'auto', offered: false, chroma: false })

  for (const pick of picks) {
    const { req, worker, note } = await session(set, caps, pick.choice)
    const out = outcomeOf(req, d, worker)
    const label = `pick "${pick.choice}" (${pick.name})`

    // F
    if (pick.offered && (out.codec !== row.codec || (pick.chroma && out.chroma !== row.chroma))) {
      found.push(`F · ${label}: the picker offers it, and the session runs ${outName(out)}`)
    }

    // C. Where nothing this device offers decodes here, the picker greys every
    // cell (P), so no session could run one it offers; the one rank's last
    // row runs the RTP track there, so the agent's `no_common_codec` sentence
    // follows, and the page says why.
    const ran = avail[out.codec][out.chroma]
    if (!ran.ok && alternatives.length > 0) {
      found.push(`C · ${label}: the session runs ${outName(out)}, a cell the picker greys ("${ran.reason}")`)
    }
    if (alternatives.length === 0 && arm === 'one') {
      if (out.transport !== null) {
        found.push(`C · ${label}: nothing this device offers decodes here, and the session asks for ${out.transport}, not the RTP track`)
      }
      if (note !== 'nothingDecodes') {
        found.push(`C · ${label}: nothing this device offers decodes here, and the page says ${JSON.stringify(note)}, not "nothingDecodes"`)
      }
    }

    // D
    if (out.transport !== null && out.worker === null) {
      found.push(`D · ${label}: the request asks for ${out.transport} and no decode worker started`)
    }
    const runs = out.transport === null ? a.R : out.worker !== null && decodesString(a, out.worker)
    if (!runs && alternatives.length > 0) {
      const why = out.transport === null
        ? 'the RTP receiver lists no H.264'
        : `VideoDecoder.isConfigSupported('${out.worker}') answers no`
      found.push(
        `D · ${label}: the session runs ${outName(out)}, which does not decode here (${why}), `
          + `while this device offers ${alternatives.join(' and ')}, which decode${alternatives.length === 1 ? 's' : ''} here`,
      )
    }

    // E
    if (out.transport !== null && out.worker !== null) {
      const p = profileOf(out.worker)
      if (!p || p.codec !== out.codec || p.chroma !== out.chroma) {
        found.push(
          `E · ${label}: the request asks the agent for ${cellName(out.codec, out.chroma)} `
            + `(chroma_pref ${JSON.stringify(req.chroma_pref ?? null)}), and the decoder is configured with `
            + `${out.worker}, ${p ? `the string for ${cellName(p.codec, p.chroma)}` : 'a string this test does not know'}`,
        )
      }
    }
  }
  return found
}

let info: MockInstance | null = null

beforeAll(async () => {
  for (const set of SETS) {
    vi.resetModules()
    const rc = await import('@/composables/useRemoteControl')
    const ws = await import('@/stores/ws')
    loaded.set(set.id, { rc, ws })
  }
}, 120_000)

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(1_800_000_000_000)
  localStorage.clear()
  // No loopback probe: the page would fetch 127.0.0.1 for a relay.
  localStorage.setItem('roomler-rc-local-relay', '0')
  vi.stubGlobal('RTCPeerConnection', FakePc)
  vi.stubGlobal('Worker', FakeWorker)
  vi.stubGlobal('OffscreenCanvas', FakeOffscreenCanvas)
  // Each case connects three times; the connect path narrates every step.
  info = vi.spyOn(console, 'info').mockImplementation(() => {})
})

afterEach(() => {
  info?.mockRestore()
  info = null
  vi.useRealTimers()
  vi.unstubAllGlobals()
  localStorage.clear()
})

describe('FR-135 R13: the stand-ins reach the code', () => {
  for (const set of SETS) {
    it(`${set.id}: the page's probes and the request's browser_caps read back the answer set`, async () => {
      standIns(set.a)
      const caps = capsOf(DEV.vp9Sw)
      const p = page(set, caps)
      await settle()
      expect({
        W1: p.rc.vp9_444Supported.value,
        W3: p.rc.hevcSupported.value,
        W4: p.rc.hevcRextSupported.value,
        W5: p.rc.av1Supported.value,
        W7: p.rc.h264High444Supported.value,
      }).toEqual({ W1: set.a.W1, W3: set.a.W3, W4: set.a.W4, W5: set.a.W5, W7: set.a.W7 })
      expect(p.rc.priority.value, "the Priority dial's default").toBe('sharper')
      const { req } = await session(set, caps, 'auto')
      expect((req.browser_caps as string[]).includes('h264')).toBe(set.a.R)
    })
  }
})

describe.each([
  { arm: 'one' as Arm, title: 'the one rank (roomler-rc-rank-legacy unset)' },
  { arm: 'legacy' as Arm, title: 'the rank before R13 (roomler-rc-rank-legacy=1)' },
])('FR-135 R13, $title', ({ arm }) => {
  beforeEach(() => {
    if (arm === 'legacy') localStorage.setItem('roomler-rc-rank-legacy', '1')
  })

  for (const row of ROWS) {
    describe(`row ${row.id}: ${row.what}`, () => {
      for (const set of SETS) {
        const red = arm === 'legacy' && (RED_CELLS[row.id] ?? []).includes(set.id)
        const title = red && !RED_RUN
          ? `on ${set.id} (${set.what}): disagrees with decodes(), as it did before R13`
          : `on ${set.id} (${set.what}): the picker and the rank agree with decodes()`
        it(title, async () => {
          standIns(set.a)
          const found = await disagreements(row, set, arm)
          if (red && !RED_RUN) {
            expect(
              found,
              `row ${row.id} on ${set.id}: the rank before R13 disagreed here (truth table §8), and the switch must restore it`,
            ).not.toEqual([])
          } else {
            expect(found, `row ${row.id} (${row.what}) on ${set.id}: the ${arm} rank disagrees with decodes()`).toEqual([])
          }
        })
      }
    })
  }
})

// The two passes above show each of the other 51 cells agreeing with
// decodes() under both ranks. This shows each runs the same session under
// both: every pick asks the agent for the same transport and chroma, and
// configures the same decoder. Each device here offers one data-channel codec
// (and the RTP track), so a fallback from one codec to another is not driven.
describe('FR-135 R13: the 51 cells outside the RED run the same session under both ranks', () => {
  for (const row of ROWS) {
    for (const set of SETS) {
      if ((RED_CELLS[row.id] ?? []).includes(set.id)) continue
      it(`row ${row.id} on ${set.id}: each pick, the same request and decoder under both`, async () => {
        standIns(set.a)
        const one = await sessionsOf(row, set, 'one')
        const legacy = await sessionsOf(row, set, 'legacy')
        expect(one, `row ${row.id} on ${set.id}, by pick: the one rank, then the rank before R13`).toEqual(legacy)
      })
    }
  }
})

describe('FR-135 R13: what the switch and the caption leave behind', () => {
  const set = SETS.find((s) => s.id === 'chrome-hevc-slow')!

  /** A connect whose pick (HEVC) does not run here: the page says why. */
  async function noted() {
    standIns(set.a)
    const p = page(set, capsOf(DEV.hevc))
    await settle()
    p.rc.codecChoice.value = 'hevc'
    await p.rc.connect(AGENT, PERMS, false, TENANT)
    await settle()
    expect(p.rc.rankNote.value?.reason, 'the caption before the change').toBe('browserHevcNotSmooth')
    return p
  }

  it('the caption ends with its session: a hang-up clears it', async () => {
    const p = await noted()
    p.rc.disconnect()
    expect(p.rc.rankNote.value).toBeNull()
  })

  it('the caption ends with a new codec', async () => {
    const p = await noted()
    p.rc.codecChoice.value = 'auto'
    expect(p.rc.rankNote.value).toBeNull()
  })

  it('the caption ends with a new chroma', async () => {
    const p = await noted()
    p.rc.codecChoice.value = 'hevc-420'
    expect(p.rc.rankNote.value).toBeNull()
  })

  it('the caption ends with a new dial', async () => {
    const p = await noted()
    p.rc.setPriority('smoother')
    expect(p.rc.rankNote.value).toBeNull()
  })

  it('a page loaded with the switch set asks none of the one rank\'s questions, and its record says so', async () => {
    for (const arm of ['legacy', 'one'] as Arm[]) {
      localStorage.clear()
      localStorage.setItem('roomler-rc-local-relay', '0')
      if (arm === 'legacy') localStorage.setItem('roomler-rc-rank-legacy', '1')
      standIns(SETS[0]!.a)
      const p = page(SETS[0]!, capsOf(DEV.vp9Sw))
      const upload = globalThis.fetch as unknown as MockInstance
      await settle()
      expect(p.rc.decodeTable.value === null, `${arm}: no table`).toBe(arm === 'legacy')
      await p.rc.connect(AGENT, PERMS, false, TENANT)
      await settle()
      p.rc.disconnect()
      const records = upload.mock.calls
        .filter((c) => c[0] === '/api/log/browser')
        .map((c) => JSON.parse(String((c[1] as RequestInit).body)).lines[0].fields as Msg)
      expect(records.map((f) => [f.rank, f.decodes]), arm).toEqual([[arm, arm === 'legacy' ? 'U'.repeat(12) : 'Y'.repeat(12)]])
    }
  })

  it('an external page reads its remembered failures under the key connect files them under', async () => {
    const ext = SETS[0]!
    standIns(ext.a)
    const mod = loaded.get(ext.id)!
    setActivePinia(createPinia())
    const ws = mod.ws.useWsStore()
    const sent: Msg[] = []
    ws.sendRaw = (m: unknown) => {
      sent.push(m as Msg)
    }
    ws.onRcMessage = () => () => {}
    ws.forceRedial = vi.fn()
    ws.setTenantAffinity = vi.fn()
    ws.getDialedTid = () => TENANT
    ws.status = 'connected'
    globalThis.fetch = vi.fn(async () => ({})) as unknown as typeof fetch
    // No device row on an external page: the agent stays null.
    const rc = mod.rc.useRemoteControl(ref<Agent | null>(null), { external: true, userId: () => null })
    // A 4:4:4 failure connect remembered on an earlier visit: it covers that
    // cell only, so no ban of the transport stands in for it (a 4:2:0 one
    // becomes this page's ban at connect). `rememberCellFailure` writes
    // storage only, so the page's own copy of the module reads it.
    rememberCellFailure('ext:CODE42', 'vp9', 'yuv444', navigator.userAgent)
    await settle()
    // The page does not know its device until the login is handed over.
    expect(rc.cellVerdicts.value.vp9.yuv444.reason).toBe('deviceUnknown')
    rc.codecChoice.value = 'vp9-444'
    await rc.connectExternal({ connectCode: 'CODE42', attemptId: 'attempt-1', appKey: new Uint8Array(32) })
    await settle()
    const requests = sent.filter((m) => m.t === 'rc:extauth.session')
    expect(requests).toHaveLength(1)
    // Connect skipped the failed cell and says so, and the picker greys it for the same reason.
    expect([requests[0]!.preferred_transport, requests[0]!.chroma_pref]).toEqual(['data-channel-vp9-444', 'yuv420'])
    expect(rc.rankNote.value?.reason).toBe('failedBefore')
    expect(rc.cellVerdicts.value.vp9.yuv444).toMatchObject({ ok: false, reason: 'failedBefore' })
  })
})
