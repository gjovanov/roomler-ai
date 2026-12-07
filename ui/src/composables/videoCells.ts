// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-77 — the viewer's ONE reading of what a device can encode: a list of
// cells (codec × chroma format), each with the backend that produces it and
// whether that backend is hardware. Two consumers share it — the codec picker
// and the admin device chips — so they cannot disagree about a device.
//
// Pure functions, no Vue, so vitest covers every rule without mounting.
import type { AgentCapabilities } from '@/stores/agents'
import type { RcCodecChoice, RcPriority, RcVideoTransport } from '@/composables/useRemoteControl'

export const CELL_CODECS = ['h264', 'hevc', 'av1', 'vp9'] as const
export type CellCodec = (typeof CELL_CODECS)[number]
export const CELL_CHROMAS = ['yuv420', 'yuv444'] as const
export type CellChroma = (typeof CELL_CHROMAS)[number]

/** One encoder (codec × backend) and the chroma formats it opened in. */
export interface Cell {
  codec: CellCodec
  /** Wire backend name; `''` when a legacy row implied the codec through a
   *  transport only, so the backend is genuinely unknown. */
  backend: string
  chroma: CellChroma[]
  hw: boolean
}

const isCodec = (s: string): s is CellCodec => (CELL_CODECS as readonly string[]).includes(s)
const isChroma = (s: string): s is CellChroma => (CELL_CHROMAS as readonly string[]).includes(s)

/**
 * The cells of a device. Reads `video_cells` when the agent sent them
 * (FR-77 P1+); otherwise derives them from the legacy fields exactly the way
 * the picker and the auto-rank read those fields before FR-77, so a
 * pre-FR-77 agent keeps every entry it has today.
 *
 * Unknown codecs / chroma formats from a NEWER agent are skipped, never an
 * error — the additive-list rule. A caps object with neither is a device
 * that advertised nothing (no cells).
 */
export function cellsFromCaps(caps: AgentCapabilities | null | undefined): Cell[] {
  if (!caps) return []
  const fresh = caps.video_cells
  if (Array.isArray(fresh) && fresh.length > 0) {
    const out: Cell[] = []
    for (const c of fresh) {
      if (!c || typeof c.codec !== 'string' || !isCodec(c.codec)) continue
      const chroma = (Array.isArray(c.chroma) ? c.chroma : []).filter(isChroma)
      if (chroma.length === 0) continue
      out.push({ codec: c.codec, backend: typeof c.backend === 'string' ? c.backend : '', chroma, hw: c.hw === true })
    }
    return out
  }
  return legacyCells(caps)
}

/** The pre-FR-77 fields, read as the rc.199 picker and the rc.190 auto-rank
 *  read them: `ffmpeg-<name>` entries are hardware, `hevc_chroma` says what
 *  the HEVC entry can emit, libvpx does both VP9 profiles, and a transport
 *  with no encoder label (rows saved before either existed) still names a
 *  codec. */
export function legacyCells(caps: AgentCapabilities): Cell[] {
  const out: Cell[] = []
  const hevcChroma = (caps.hevc_chroma ?? []).filter(isChroma)
  for (const enc of caps.hw_encoders ?? []) {
    if (enc === 'openh264-sw') {
      out.push({ codec: 'h264', backend: 'openh264', chroma: ['yuv420'], hw: false })
    } else if (enc === 'mf-h264-hw') {
      out.push({ codec: 'h264', backend: 'mf', chroma: ['yuv420'], hw: true })
    } else if (enc === 'mf-h265-hw') {
      out.push({ codec: 'hevc', backend: 'mf', chroma: ['yuv420'], hw: true })
    } else if (enc === 'mf-av1-hw') {
      out.push({ codec: 'av1', backend: 'mf', chroma: ['yuv420'], hw: true })
    } else if (enc === 'libvpx-vp9-444-sw') {
      out.push({ codec: 'vp9', backend: 'libvpx', chroma: ['yuv420', 'yuv444'], hw: false })
    } else if (enc.startsWith('ffmpeg-')) {
      const name = enc.slice('ffmpeg-'.length)
      const idx = name.indexOf('_')
      if (idx <= 0) continue
      const codec = name.slice(0, idx)
      const backend = name.slice(idx + 1)
      if (!isCodec(codec) || !backend) continue
      const chroma: CellChroma[] =
        codec === 'hevc' && hevcChroma.length > 0
          ? [...new Set<CellChroma>(['yuv420', ...hevcChroma])]
          : ['yuv420']
      out.push({ codec, backend, chroma, hw: true })
    }
  }
  const byTransport: [string, CellCodec][] = [
    ['data-channel-av1', 'av1'],
    ['data-channel-hevc', 'hevc'],
    ['data-channel-h264', 'h264'],
    ['data-channel-vp9-444', 'vp9'],
  ]
  for (const [t, codec] of byTransport) {
    if ((caps.transports ?? []).includes(t) && !out.some((c) => c.codec === codec)) {
      out.push({
        codec,
        backend: '',
        chroma: codec === 'vp9' ? ['yuv420', 'yuv444'] : ['yuv420'],
        // The DC transports were hardware-only by construction, except VP9,
        // whose transport is the libvpx software pump.
        hw: codec !== 'vp9',
      })
    }
  }
  return out
}

/** The codec a data-channel transport carries (`null` for the RTP track /
 *  auto). The `-444` in the VP9 transport's name is historical: it carries
 *  both chroma formats. */
export function cellCodecOfTransport(transport: string | null | undefined): CellCodec | null {
  switch (transport) {
    case 'data-channel-av1':
      return 'av1'
    case 'data-channel-hevc':
      return 'hevc'
    case 'data-channel-h264':
      return 'h264'
    case 'data-channel-vp9-444':
      return 'vp9'
    default:
      return null
  }
}

/** Can the device produce `codec` in `chroma` on any backend, and is any
 *  such backend hardware? */
export function agentCan(cells: Cell[], codec: CellCodec, chroma: CellChroma): { ok: boolean; hw: boolean } {
  const hits = cells.filter((c) => c.codec === codec && c.chroma.includes(chroma))
  return { ok: hits.length > 0, hw: hits.some((c) => c.hw) }
}

/** The pill's HW/SW for a session on the agent's RTP track, from the codec
 *  its stats name (`h264`, `h265` or `hevc`, `av1`, `vp9`; anything else reads
 *  SW). Only a cell that serves the track counts. The track's H.264 is Media
 *  Foundation, then OpenH264 (the agent's `encode/cell_table.rs`: the H.264
 *  rows whose paths hold `Rtp`), and every FFmpeg H.264 cell serves the data
 *  channel and the recorder only, so the track's H.264 is hardware only on a
 *  hardware `mf` cell. HEVC on the track is FFmpeg's hardware cascade, then
 *  Media Foundation, AV1 is Media Foundation alone, and VP9 never rides it, so
 *  those read the device's cells as a whole. Pure. */
export function rtpTrackEncodeHw(cells: Cell[], statsCodec: string): boolean {
  const lower = statsCodec.toLowerCase()
  const codec: CellCodec | null = lower === 'h264'
    ? 'h264'
    : lower === 'h265' || lower === 'hevc'
      ? 'hevc'
      : lower === 'av1' || lower === 'vp9'
        ? lower
        : null
  if (codec === null) return false
  if (codec === 'h264') return cells.some((c) => c.codec === 'h264' && c.backend === 'mf' && c.hw)
  return agentCan(cells, codec, 'yuv420').hw
}

// ── The picker's two axes ──────────────────────────────────────────────────

export const PICKER_CODECS = ['auto', 'av1', 'hevc', 'vp9', 'h264'] as const
export type PickerCodec = (typeof PICKER_CODECS)[number]
export const PICKER_CHROMAS = ['auto', 'yuv420', 'yuv444'] as const
export type PickerChroma = (typeof PICKER_CHROMAS)[number]

/** Which cells the SESSION pump can actually run today, independent of the
 *  device and the browser. H.264 4:4:4 runs since P3b (NVENC High 4:4:4 encode, software
 *  decode in the browser); AV1
 *  4:4:4 has no hardware encoder anywhere (`av1_nvenc` hard-errors on it). */
export const SESSION_SUPPORTS_444: Record<CellCodec, boolean> = {
  hevc: true,
  vp9: true,
  h264: true,
  av1: false,
}

/** Map the two dropdowns onto the stored choice (the persisted, per-agent
 *  value the connect path already understands). Total, and every pair keeps
 *  its chroma, except on AV1, which has one chroma in a session (#3651: HEVC
 *  and H.264 with "Standard (4:2:0)" once collapsed into their plain value,
 *  which follows the dial). The switches here and in `pickerFromChoice` have
 *  no `default` on purpose: a codec or a choice added to its list without a
 *  case fails the type check. */
export function choiceFromPicker(codec: PickerCodec, chroma: PickerChroma): RcCodecChoice {
  switch (codec) {
    case 'auto':
      return chroma === 'yuv444' ? 'auto-444' : chroma === 'yuv420' ? 'auto-420' : 'auto'
    case 'av1':
      return 'av1'
    case 'hevc':
      return chroma === 'yuv444' ? 'hevc-444' : chroma === 'yuv420' ? 'hevc-420' : 'hevc'
    case 'vp9':
      return chroma === 'yuv444' ? 'vp9-444' : chroma === 'yuv420' ? 'vp9-420' : 'vp9'
    case 'h264':
      return chroma === 'yuv444' ? 'h264-444' : chroma === 'yuv420' ? 'h264-420' : 'h264'
  }
}

/** Reverse of `choiceFromPicker`: what the two dropdowns show for a stored
 *  choice. A `-420` / `-444` choice keeps its explicit chroma. A plain codec
 *  (`hevc`, `vp9`, `h264`, `auto`) reads as chroma "auto": it follows the
 *  Priority dial, which is also what a plain `hevc` or `h264` stored before
 *  #3651 still means. `av1` reads as "auto" because AV1 has one chroma. */
export function pickerFromChoice(choice: RcCodecChoice): { codec: PickerCodec; chroma: PickerChroma } {
  switch (choice) {
    case 'av1':
      return { codec: 'av1', chroma: 'auto' }
    case 'hevc':
      return { codec: 'hevc', chroma: 'auto' }
    case 'hevc-444':
      return { codec: 'hevc', chroma: 'yuv444' }
    case 'hevc-420':
      return { codec: 'hevc', chroma: 'yuv420' }
    case 'vp9':
      return { codec: 'vp9', chroma: 'auto' }
    case 'vp9-444':
      return { codec: 'vp9', chroma: 'yuv444' }
    case 'vp9-420':
      return { codec: 'vp9', chroma: 'yuv420' }
    case 'h264':
      return { codec: 'h264', chroma: 'auto' }
    case 'h264-444':
      return { codec: 'h264', chroma: 'yuv444' }
    case 'h264-420':
      return { codec: 'h264', chroma: 'yuv420' }
    case 'auto-444':
      return { codec: 'auto', chroma: 'yuv444' }
    case 'auto-420':
      return { codec: 'auto', chroma: 'yuv420' }
    case 'auto':
      return { codec: 'auto', chroma: 'auto' }
  }
}

/** Resolve an "auto" chroma at connect time: the priority dial decides
 *  (sharper ⇒ 4:4:4 when the pair can do it, else 4:2:0). Explicit chroma
 *  overrides the dial; the dial only ever fills an "auto". */
export function resolveChroma(chroma: PickerChroma, priority: RcPriority, pairCan444: boolean): CellChroma {
  if (chroma === 'yuv444') return 'yuv444'
  if (chroma === 'yuv420') return 'yuv420'
  return priority === 'sharper' && pairCan444 ? 'yuv444' : 'yuv420'
}

// ── Validity: the matrix the two dropdowns grey against ───────────────────

export interface BrowserDecode {
  /** WebCodecs decodes AV1 (dav1d is universal in Chromium). */
  av1: boolean
  /** HEVC decodes AND is hardware-smooth — the double gate the HEVC pick has
   *  always needed (no software HEVC exists in Chrome). */
  hevc: boolean
  /** WebCodecs accepts the HEVC RExt (4:4:4) codec string. Chromium keeps one
   *  RExt profile for every chroma form, so this cannot distinguish 4:4:4
   *  from 4:2:2 — only a real-bytes trial proves it, and a failed trial is
   *  remembered (see `failed`). */
  hevcRext: boolean
  /** FR-77 P3b — VideoDecoder accepts an avc1 High 4:4:4 string (software decode). */
  h264High444?: boolean
  /** WebCodecs accepts VP9 profile 1 (4:4:4); implies profile 0 too. */
  vp9: boolean
}

export interface AvailabilityInputs {
  cells: Cell[]
  /** False until the device record has arrived: AV1 / HEVC / VP9 4:2:0 are
   *  then OPTIMISTIC (`transportForSession` holds the pick to that record at
   *  connect, #3167), while every 4:4:4 cell demands positive proof from both
   *  ends, because a chroma mismatch is a black screen. */
  capsLoaded: boolean
  browser: BrowserDecode
  /** `${codec}:${chroma}` keys of cells whose decoder failed on real bytes
   *  for THIS device in this browser (page-scoped and remembered). */
  failed: ReadonlySet<string>
}

export interface CellVerdict {
  ok: boolean
  /** i18n key under `remote.codec.reason.*` explaining the verdict. */
  reason: string
  /** Hardware on the device side (undefined when the device is unknown). */
  hw?: boolean
}

export type Availability = Record<CellCodec, Record<CellChroma, CellVerdict>>

export const cellKey = (codec: CellCodec, chroma: CellChroma): string => `${codec}:${chroma}`

/** The whole matrix at once, one verdict per cell, so the codec dropdown can
 *  grey an entry against the chosen chroma and the chroma dropdown against
 *  the chosen codec, both from the same truth. */
export function cellAvailability(i: AvailabilityInputs): Availability {
  const verdict = (codec: CellCodec, chroma: CellChroma): CellVerdict => {
    const agent = agentCan(i.cells, codec, chroma)
    const hw = i.capsLoaded ? agent.hw : undefined
    if (i.failed.has(cellKey(codec, chroma))) {
      return { ok: false, reason: 'failedBefore', hw }
    }
    if (chroma === 'yuv444' && !SESSION_SUPPORTS_444[codec]) {
      return { ok: false, reason: 'av1NoHw444', hw }
    }
    switch (codec) {
      case 'av1': {
        if (!i.browser.av1) return { ok: false, reason: 'browserNoAv1', hw }
        if (i.capsLoaded && !agent.ok) return { ok: false, reason: 'agentNoAv1', hw }
        return { ok: true, reason: 'av1', hw }
      }
      case 'hevc': {
        if (!i.browser.hevc) return { ok: false, reason: 'browserNoHevc', hw }
        if (chroma === 'yuv444') {
          if (!i.browser.hevcRext) return { ok: false, reason: 'browserNoHevcRext', hw }
          if (!agent.ok) return { ok: false, reason: 'agentNoHevc444', hw }
          return { ok: true, reason: 'hevc444', hw }
        }
        if (i.capsLoaded && !agent.ok) return { ok: false, reason: 'agentNoHevc', hw }
        return { ok: true, reason: 'hevc', hw }
      }
      case 'vp9': {
        if (!i.browser.vp9) return { ok: false, reason: 'browserNoVp9', hw }
        if (i.capsLoaded && !agent.ok) return { ok: false, reason: 'agentNoVp9', hw }
        return { ok: true, reason: chroma === 'yuv444' ? (agent.hw ? 'vp9444hw' : 'vp9444') : 'vp9420', hw }
      }
      case 'h264':
      default: {
        if (chroma === 'yuv444') {
          // FR-77 P3b — High 4:4:4 Predictive: hardware encode (NVENC) on
          // the agent, software decode here; both ends must say yes.
          if (!i.browser.h264High444) return { ok: false, reason: 'browserNoH264High444', hw }
          if (!agent.ok) return { ok: false, reason: 'agentNoH264_444', hw }
          return { ok: true, reason: 'h264444', hw }
        }
        return { ok: true, reason: 'h264', hw }
      }
        return { ok: true, reason: 'h264', hw }
    }
  }
  const out = {} as Availability
  for (const codec of CELL_CODECS) {
    out[codec] = { yuv420: verdict(codec, 'yuv420'), yuv444: verdict(codec, 'yuv444') }
  }
  return out
}

/** Is a codec entry selectable given the chroma dropdown's value? */
export function codecSelectable(a: Availability, codec: PickerCodec, chroma: PickerChroma): CellVerdict {
  if (codec === 'auto') return { ok: true, reason: 'auto' }
  if (chroma === 'auto') {
    // Any chroma will do; report the best-looking cell.
    const c420 = a[codec].yuv420
    if (c420.ok) return c420
    const c444 = a[codec].yuv444
    if (c444.ok) return c444
    // Neither opens: the 4:2:0 reason is the one that explains the codec itself.
    return c420
  }
  return a[codec][chroma]
}

/** Is a chroma entry selectable given the codec dropdown's value? */
export function chromaSelectable(a: Availability, codec: PickerCodec, chroma: PickerChroma): CellVerdict {
  if (chroma === 'auto') return { ok: true, reason: 'autoChroma' }
  if (codec === 'auto') {
    const verdicts = CELL_CODECS.map((c) => a[c][chroma])
    const any = verdicts.find((v) => v.ok)
    // FR-135 R13 — before the device record a cell may still exist (an
    // external page never gets one): say so, not that none does. The legacy
    // feed never yields `deviceUnknown`.
    if (!any && verdicts.some((v) => v.reason === 'deviceUnknown')) return { ok: false, reason: 'deviceUnknown' }
    if (!any) return { ok: false, reason: chroma === 'yuv444' ? 'no444Anywhere' : 'no420Anywhere' }
    // Under codec Auto the 4:2:0 entry describes the FORMAT, not whichever codec happened to pass first.
    return chroma === 'yuv420' ? { ok: true, reason: 'chroma420' } : any
  }
  return a[codec][chroma]
}

// ── Remembered decode failures (per device × cell, per browser build) ─────

export const CELL_FAILURE_PREFIX = 'roomler-rc-cell-failed.v1:'

interface StoredFailures {
  [key: string]: { ua: string; at: number }
}

function readFailures(agentId: string): StoredFailures {
  try {
    const raw = globalThis.localStorage?.getItem(CELL_FAILURE_PREFIX + agentId)
    if (!raw) return {}
    const parsed: unknown = JSON.parse(raw)
    return parsed && typeof parsed === 'object' ? (parsed as StoredFailures) : {}
  } catch {
    return {}
  }
}

/** Record that `codec:chroma` failed to decode real bytes from `agentId` in
 *  this browser. Keyed with the user-agent string so a browser (or, on
 *  Chromium, a GPU driver bump that changes it) gets a fresh trial. */
export function rememberCellFailure(agentId: string, codec: CellCodec, chroma: CellChroma, ua: string): void {
  try {
    const all = readFailures(agentId)
    all[cellKey(codec, chroma)] = { ua, at: Date.now() }
    globalThis.localStorage?.setItem(CELL_FAILURE_PREFIX + agentId, JSON.stringify(all))
  } catch {
    /* best-effort */
  }
}

/** The cells remembered as failed for `agentId` under THIS `ua`; entries
 *  recorded under another user-agent string are ignored (the trial is worth
 *  repeating after an upgrade) and dropped. */
export function rememberedCellFailures(agentId: string, ua: string): Set<string> {
  const all = readFailures(agentId)
  const out = new Set<string>()
  for (const [key, v] of Object.entries(all)) {
    if (v && v.ua === ua) out.add(key)
  }
  return out
}

export function forgetCellFailures(agentId: string): void {
  try {
    globalThis.localStorage?.removeItem(CELL_FAILURE_PREFIX + agentId)
  } catch {
    /* best-effort */
  }
}

// ── What a session can ask a device for ───────────────────────────────────

/** The DataChannel transports whose pick carries no codec of its own. H.264's
 *  does (`preferredCodec: 'h264'`), which is what makes its RTP fallback safe. */
type CodeclessDcTransport = 'data-channel-av1' | 'data-channel-hevc' | 'data-channel-vp9-444'

/** Does the agent offer this transport? `agentTransports` is what the agent's
 *  own gate on `preferred_transport` reads, which is why this is not a cell
 *  question: a Media Foundation HEVC is a cell with no data channel. The
 *  hw_encoders-derived fallback is for agent rows saved before `transports`
 *  serialization existed. */
export function agentOffersDcTransport(
  transport: CodeclessDcTransport,
  agentTransports: string[],
  agentHwEncoders: string[],
): boolean {
  if (agentTransports.includes(transport)) return true
  switch (transport) {
    case 'data-channel-av1':
      return agentHwEncoders.some((e) => e.startsWith('ffmpeg-av1_'))
    case 'data-channel-hevc':
      return agentHwEncoders.some((e) => e.startsWith('ffmpeg-hevc_'))
    case 'data-channel-vp9-444':
      return agentHwEncoders.includes('libvpx-vp9-444-sw')
  }
}

/** #3167 — the transport a session runs on for the viewer's stored pick. A pick
 *  can name a transport this device never had: the picker greys what the device
 *  lacks, but a choice made on one device is also the browser's default for the
 *  next, and an override outlives the agent losing a cell.
 *
 *  Asking anyway cannot work. The agent honours `preferred_transport` only when
 *  it offers it and otherwise drops to the RTP track without saying so, while
 *  `pc.ontrack` leaves that track alone because this session holds a DataChannel
 *  transport. The session reads connected, a hidden `<video>` plays, and the
 *  canvas stays black for good: the watchdog sees frames on a healthy track.
 *
 *  So such a pick runs the auto rank, for this session only: the pick stays
 *  stored, and works again if the device gains the cell. It does not take the
 *  RTP track the way H.264's does. That one is safe because the pick forces
 *  `preferredCodec: 'h264'`. These carry no codec, so the agent binds the track
 *  to the best one both ends list, and AV1 from an FFmpeg-only host cannot open
 *  there at all.
 *
 *  No caps means the device record has not arrived, and the pick stands, as it
 *  does in the picker. */
export function transportForSession(
  picked: RcVideoTransport,
  caps: Pick<AgentCapabilities, 'transports' | 'hw_encoders'> | null | undefined,
): RcVideoTransport {
  if (
    !caps
    || (picked !== 'data-channel-av1'
      && picked !== 'data-channel-hevc'
      && picked !== 'data-channel-vp9-444')
  ) {
    return picked
  }
  return agentOffersDcTransport(picked, caps.transports ?? [], caps.hw_encoders ?? [])
    ? picked
    : 'auto'
}

// ── FR-135 R13: what this browser decodes, asked once a page ──────────────
//
// One table of the browser's own answers, read by the one rank below. It asks
// the exact string the decode worker configures for each cell, and nothing
// else: the picker used to ask VP9 profile 1 for a profile-0 cell, and the
// rank asked MediaCapabilities alone on two rungs (R13's RED, causes R-A and
// R-C). The strings are the legacy probes' (`useRemoteControl.ts`), moved and
// not changed; a test locks the two copies together until R13's second PR
// deletes the legacy ones.

/** The twelve questions, in the order the `rc.connect` record writes them:
 *  W = `VideoDecoder.isConfigSupported({ codec })`; M = MediaCapabilities'
 *  hardware grade; R = the RTP receiver's caps list H.264. */
export const DECODE_QUESTION_IDS = ['W1', 'W2', 'W3', 'W4', 'W5', 'W6', 'W7', 'M1', 'M2', 'M3', 'M4', 'R'] as const
export type DecodeQuestionId = (typeof DECODE_QUESTION_IDS)[number]
type WebCodecsQuestion = Extract<DecodeQuestionId, `W${number}`>
type HardwareQuestion = Extract<DecodeQuestionId, `M${number}`>

/** What a data-channel cell asks. */
export interface CellQuestion {
  id: WebCodecsQuestion
  /** The strings the decode worker can be configured with: the first one this
   *  browser accepts is the worker's (H.264 declares a level ladder). */
  ladder: readonly string[]
  /** The hardware grade's question; `null` where the decode is software
   *  everywhere (VP9 profile 1, H.264 High 4:4:4). */
  hw: HardwareQuestion | null
}

export const DECODE_QUESTIONS: Readonly<Record<CellCodec, Readonly<Record<CellChroma, CellQuestion | null>>>> = {
  h264: {
    yuv420: { id: 'W6', ladder: ['avc1.640034', 'avc1.640033', 'avc1.64002A'], hw: 'M4' },
    yuv444: { id: 'W7', ladder: ['avc1.F40034', 'avc1.F40033', 'avc1.F4002A'], hw: null },
  },
  hevc: {
    yuv420: { id: 'W3', ladder: ['hev1.1.6.L153.B0'], hw: 'M1' },
    // The Main-profile grade, as the legacy rank pairs Rext with it.
    yuv444: { id: 'W4', ladder: ['hev1.4.10.L153.B0'], hw: 'M1' },
  },
  av1: {
    yuv420: { id: 'W5', ladder: ['av01.0.13M.08'], hw: 'M2' },
    // `SESSION_SUPPORTS_444.av1`: no session runs it, so nothing is asked.
    yuv444: null,
  },
  vp9: {
    yuv420: { id: 'W2', ladder: ['vp09.00.10.08'], hw: 'M3' },
    yuv444: { id: 'W1', ladder: ['vp09.01.10.08'], hw: null },
  },
}

/** The string each hardware question asks MediaCapabilities, with the legacy
 *  probes' fixed query: a file, 1920x1200 at 60 fps, 8 Mbit/s, read as
 *  `supported && smooth && powerEfficient`. */
export const HARDWARE_QUESTIONS: Readonly<Record<HardwareQuestion, string>> = {
  M1: 'hev1.1.6.L153.B0',
  M2: 'av01.0.13M.08',
  M3: 'vp09.00.10.08',
  M4: 'avc1.64002A',
}

/** This browser's answers. A WebCodecs answer is the string its ladder
 *  settled on (`null`: none was accepted). */
export interface DecodeTable {
  w: Record<WebCodecsQuestion, string | null>
  m: Record<HardwareQuestion, boolean>
  /** `unknown`: the receiver lists no codec a negotiation picks (or has no
   *  caps at all), which the agent reads as H.264. */
  r: 'yes' | 'no' | 'unknown'
}

type IsConfigSupported = (cfg: { codec: string }) => Promise<{ supported?: boolean } | undefined>
type DecodingInfo = (cfg: unknown) => Promise<{ supported?: boolean; smooth?: boolean; powerEfficient?: boolean } | undefined>

// One question in flight per string, for the life of the page (module scope,
// as `memoProbe` keeps the legacy probes): the answers describe this browser's
// decoders and this machine's GPU, and a reload asks again. A question that
// throws answers no and is forgotten, so the next connect asks it again.
const webCodecsAsked = new Map<string, Promise<boolean>>()
const hardwareAsked = new Map<string, Promise<boolean>>()

function askWebCodecs(codec: string): Promise<boolean> {
  const held = webCodecsAsked.get(codec)
  if (held) return held
  const vd = (globalThis as unknown as { VideoDecoder?: { isConfigSupported?: IsConfigSupported } }).VideoDecoder
  if (typeof vd?.isConfigSupported !== 'function') return Promise.resolve(false)
  // The codec alone, as the legacy probes ask: the colour space goes to
  // `configure()` only (`rc-decoder-config.ts`).
  const asked = Promise.resolve()
    .then(() => vd.isConfigSupported!({ codec }))
    .then((res) => res?.supported === true)
    .catch(() => {
      webCodecsAsked.delete(codec)
      return false
    })
  webCodecsAsked.set(codec, asked)
  return asked
}

function askHardware(codec: string): Promise<boolean> {
  const held = hardwareAsked.get(codec)
  if (held) return held
  const mc = (globalThis.navigator as unknown as { mediaCapabilities?: { decodingInfo?: DecodingInfo } } | undefined)
    ?.mediaCapabilities
  if (typeof mc?.decodingInfo !== 'function') return Promise.resolve(false)
  const asked = Promise.resolve()
    .then(() =>
      mc.decodingInfo!({
        type: 'file',
        video: { contentType: `video/mp4; codecs="${codec}"`, width: 1920, height: 1200, bitrate: 8_000_000, framerate: 60 },
      }),
    )
    .then((info) => info?.supported === true && info.smooth === true && info.powerEfficient === true)
    .catch(() => {
      hardwareAsked.delete(codec)
      return false
    })
  hardwareAsked.set(codec, asked)
  return asked
}

async function askLadder(ladder: readonly string[]): Promise<string | null> {
  const answers = await Promise.all(ladder.map(askWebCodecs))
  const first = answers.indexOf(true)
  return first < 0 ? null : (ladder[first] ?? null)
}

/** The receiver's answer, read the way `inspectBrowserVideoCodecs` reads it:
 *  only the codecs a negotiation can pick count. Synchronous, and read at each
 *  call. */
export function receiverH264(): DecodeTable['r'] {
  try {
    const rr = (
      globalThis as unknown as {
        RTCRtpReceiver?: { getCapabilities?: (kind: string) => { codecs?: Array<{ mimeType?: string }> } | null }
      }
    ).RTCRtpReceiver
    if (typeof rr?.getCapabilities !== 'function') return 'unknown'
    const names = new Set<string>()
    for (const c of rr.getCapabilities('video')?.codecs ?? []) {
      const mime = (c?.mimeType ?? '').toLowerCase()
      const name = mime.startsWith('video/') ? mime.slice('video/'.length) : ''
      if (['h264', 'h265', 'av1', 'vp9', 'vp8'].includes(name)) names.add(name)
    }
    if (names.size === 0) return 'unknown'
    return names.has('h264') ? 'yes' : 'no'
  } catch {
    return 'unknown'
  }
}

/** Ask this browser the twelve questions (11 `isConfigSupported` calls, 4
 *  `decodingInfo` calls and one `getCapabilities`, once a page). No timeout,
 *  as the legacy probes have none: a bound would turn a slow first GPU-process
 *  start into a worse codec. */
export async function probeDecodes(): Promise<DecodeTable> {
  const wIds: WebCodecsQuestion[] = []
  const ladders: (readonly string[])[] = []
  for (const codec of CELL_CODECS) {
    for (const chroma of CELL_CHROMAS) {
      const q = DECODE_QUESTIONS[codec][chroma]
      if (q) {
        wIds.push(q.id)
        ladders.push(q.ladder)
      }
    }
  }
  const mIds = Object.keys(HARDWARE_QUESTIONS) as HardwareQuestion[]
  const [wAnswers, mAnswers] = await Promise.all([
    Promise.all(ladders.map(askLadder)),
    Promise.all(mIds.map((id) => askHardware(HARDWARE_QUESTIONS[id]))),
  ])
  const w = {} as DecodeTable['w']
  wIds.forEach((id, n) => {
    w[id] = wAnswers[n] ?? null
  })
  const m = {} as DecodeTable['m']
  mIds.forEach((id, n) => {
    m[id] = mAnswers[n] === true
  })
  return { w, m, r: receiverH264() }
}

export type DecodeAnswer = 'yes' | 'no' | 'pending'

/** Does this browser decode the cell's stream, with which string, and if not,
 *  why (an i18n key under `remote.codec.reason.*`)? `t` is `null` until the
 *  table has answered. HEVC also needs the hardware grade (R13 Q1): Chromium has
 *  no software HEVC decoder, so a yes from WebCodecs without it is a platform
 *  decoder that cannot keep up (rc.186's Iris Xe). */
export function decodes(
  t: DecodeTable | null,
  codec: CellCodec,
  chroma: CellChroma,
): { answer: DecodeAnswer; string?: string; reason?: string } {
  const q = DECODE_QUESTIONS[codec][chroma]
  if (!q) return { answer: 'no', reason: 'av1NoHw444' }
  if (!t) return { answer: 'pending', reason: 'checking' }
  const string = t.w[q.id]
  if (string === null) return { answer: 'no', reason: browserNoReason(t, codec, chroma) }
  if (codec === 'hevc' && !t.m.M1) return { answer: 'no', string, reason: 'browserHevcNotSmooth' }
  return { answer: 'yes', string }
}

function browserNoReason(t: DecodeTable, codec: CellCodec, chroma: CellChroma): string {
  switch (codec) {
    case 'h264':
      return chroma === 'yuv444' ? 'browserNoH264High444' : 'browserNoH264'
    case 'hevc':
      return chroma === 'yuv444' && t.w.W3 !== null ? 'browserNoHevcRext' : 'browserNoHevc'
    case 'av1':
      return 'browserNoAv1'
    case 'vp9':
      if (chroma === 'yuv420') return 'browserNoVp9Profile0'
      return t.w.W2 !== null ? 'browserVp9Profile0Only' : 'browserNoVp9'
  }
}

/** The hardware grade: `null` while the table is pending, `false` where the
 *  decode is software everywhere. */
export function decodeHw(t: DecodeTable | null, codec: CellCodec, chroma: CellChroma): boolean | null {
  if (!t) return null
  const hw = DECODE_QUESTIONS[codec][chroma]?.hw
  return hw ? t.m[hw] : false
}

/** Can the RTP track's H.264 decode here? An empty list is `unknown`, which
 *  the rank reads as yes (the legacy reading). */
export function rtpH264(t: DecodeTable | null): DecodeTable['r'] {
  return t ? t.r : 'unknown'
}

/** The twelve answers as the `rc.connect` record (v3) writes them: W1-W7,
 *  M1-M4, then R, each `Y`, `N` or `U` (not known). */
export function decodeAnswers(t: DecodeTable | null): string {
  if (!t) return 'U'.repeat(DECODE_QUESTION_IDS.length)
  return DECODE_QUESTION_IDS.map((id) => {
    if (id === 'R') return t.r === 'yes' ? 'Y' : t.r === 'no' ? 'N' : 'U'
    if (id.startsWith('W')) return t.w[id as WebCodecsQuestion] !== null ? 'Y' : 'N'
    return t.m[id as HardwareQuestion] ? 'Y' : 'N'
  }).join('')
}

// ── FR-135 R13: one rank over the device's cells ──────────────────────────
//
// One pure call, `rankRows`, read by the picker (`availabilityFromRows`) and
// by connect (`pickRow`). A row carries the decoder's string and the request's
// chroma, so the picker, the request and the decoder cannot disagree.

export type RankTransport = 'webrtc' | 'data-channel-av1' | 'data-channel-hevc' | 'data-channel-h264' | 'data-channel-vp9-444'

export const DC_TRANSPORT_OF: Readonly<Record<CellCodec, Exclude<RankTransport, 'webrtc'>>> = {
  h264: 'data-channel-h264',
  hevc: 'data-channel-hevc',
  av1: 'data-channel-av1',
  vp9: 'data-channel-vp9-444',
}

/** One way a session can run: a data-channel cell, or the agent's RTP track
 *  (H.264, 4:2:0). */
export interface RankRow {
  transport: RankTransport
  codec: CellCodec
  chroma: CellChroma
  ok: boolean
  /** The first gate that failed, or the cell's description when `ok`: an i18n
   *  key under `remote.codec.reason.*`. */
  reason: string
  /** The browser's answer for this row (for the RTP row, the receiver's). */
  decodes: DecodeAnswer | 'unknown'
  /** The device has a hardware (`encHw`) or a software (`encSw`) cell for it. */
  encHw: boolean
  encSw: boolean
  /** The hardware grade of this browser's decode (`null` while pending, and
   *  for the RTP row). */
  decHw: boolean | null
  /** The exact string the decode worker is configured with; `null` for the
   *  RTP row, which `<video>` plays. */
  string: string | null
  /** No device record yet: an explicit 4:2:0 pick may take the row (the record
   *  usually lands first), the Auto order never does. */
  optimistic: boolean
}

export interface RankInputs {
  cells: Cell[]
  /** The codecs the device offers on a data channel (`dcCodecsFromCaps`). */
  dc: ReadonlySet<CellCodec>
  table: DecodeTable | null
  /** `codec:chroma` keys that failed on real bytes: the remembered ones and
   *  this page's bans. */
  failed: ReadonlySet<string>
  /** The device record has arrived. */
  capsLoaded: boolean
}

/** The codecs a device offers on a data channel. `transports` is what the
 *  agent's own gate on `preferred_transport` reads; a record saved before it
 *  existed falls back to the encoder names (`agentOffersDcTransport`). H.264's
 *  transport and its encoders shipped together, so it has no fallback. */
export function dcCodecsFromCaps(
  caps: Pick<AgentCapabilities, 'transports' | 'hw_encoders'> | null | undefined,
): Set<CellCodec> {
  const out = new Set<CellCodec>()
  if (!caps) return out
  const t = caps.transports ?? []
  const enc = caps.hw_encoders ?? []
  if (agentOffersDcTransport('data-channel-av1', t, enc)) out.add('av1')
  if (agentOffersDcTransport('data-channel-hevc', t, enc)) out.add('hevc')
  if (agentOffersDcTransport('data-channel-vp9-444', t, enc)) out.add('vp9')
  if (t.includes('data-channel-h264')) out.add('h264')
  return out
}

/** The failed cells the rank reads, from the remembered failures (FR-77) and
 *  the transports this page has banned: a 4:2:0 failure and a ban cover both
 *  chromas of the codec (its transport, as connect has always read them), a
 *  4:4:4 failure that cell only. One reading for the picker and connect, so
 *  the picker greys before the first connect what connect would refuse. */
export function failedCellKeys(remembered: ReadonlySet<string>, banned: Iterable<string>): Set<string> {
  const out = new Set(remembered)
  const codecs = new Set<CellCodec>()
  for (const key of remembered) {
    const [codec, chroma] = key.split(':')
    if (chroma === 'yuv420' && (CELL_CODECS as readonly string[]).includes(codec ?? '')) codecs.add(codec as CellCodec)
  }
  for (const t of banned) {
    const codec = cellCodecOfTransport(t)
    if (codec) codecs.add(codec)
  }
  for (const codec of codecs) {
    out.add(cellKey(codec, 'yuv420'))
    out.add(cellKey(codec, 'yuv444'))
  }
  return out
}

function agentNoReason(codec: CellCodec, chroma: CellChroma): string {
  switch (codec) {
    case 'h264':
      return chroma === 'yuv444' ? 'agentNoH264_444' : 'agentNoDcH264'
    case 'hevc':
      return chroma === 'yuv444' ? 'agentNoHevc444' : 'agentNoHevc'
    case 'av1':
      return 'agentNoAv1'
    case 'vp9':
      return 'agentNoVp9'
  }
}

const AGENT_NO_DC: Readonly<Record<CellCodec, string>> = {
  h264: 'agentNoDcH264',
  hevc: 'agentNoDcHevc',
  av1: 'agentNoDcAv1',
  vp9: 'agentNoDcVp9',
}

function okReason(codec: CellCodec, chroma: CellChroma, encHw: boolean): string {
  switch (codec) {
    case 'h264':
      return chroma === 'yuv444' ? 'h264444' : 'h264'
    case 'hevc':
      return chroma === 'yuv444' ? 'hevc444' : 'hevc'
    case 'av1':
      return 'av1'
    case 'vp9':
      return chroma === 'yuv444' ? (encHw ? 'vp9444hw' : 'vp9444') : 'vp9420'
  }
}

function dcRow(i: RankInputs, codec: CellCodec, chroma: CellChroma): RankRow {
  const hits = i.cells.filter((c) => c.codec === codec && c.chroma.includes(chroma))
  const encHw = hits.some((c) => c.hw)
  const d = decodes(i.table, codec, chroma)
  const row: RankRow = {
    transport: DC_TRANSPORT_OF[codec],
    codec,
    chroma,
    ok: false,
    reason: '',
    decodes: d.answer,
    encHw,
    encSw: hits.some((c) => !c.hw),
    decHw: decodeHw(i.table, codec, chroma),
    string: d.string ?? null,
    optimistic: !i.capsLoaded,
  }
  // The legacy picker's gate order: a failure, the session, the browser, the device.
  let reason: string | null = null
  if (i.failed.has(cellKey(codec, chroma))) reason = 'failedBefore'
  else if (chroma === 'yuv444' && !SESSION_SUPPORTS_444[codec]) reason = 'av1NoHw444'
  else if (d.answer !== 'yes') reason = d.reason ?? 'checking'
  else if (i.capsLoaded && hits.length === 0) reason = agentNoReason(codec, chroma)
  else if (i.capsLoaded && !i.dc.has(codec)) reason = AGENT_NO_DC[codec]
  // Before the device record (an external page never gets one), 4:4:4 needs
  // proof from both ends, because a chroma mismatch is a black screen, and so
  // does H.264 on the data channel, which only some devices send: an explicit
  // H.264 pick then runs the RTP track, as before R13. The reason names no
  // device fact the page has not read.
  else if (!i.capsLoaded && (chroma === 'yuv444' || codec === 'h264')) reason = 'deviceUnknown'
  return reason === null ? { ...row, ok: true, reason: okReason(codec, chroma, encHw) } : { ...row, reason }
}

function rtpRow(i: RankInputs): RankRow {
  const hits = i.cells.filter((c) => c.codec === 'h264' && c.chroma.includes('yuv420'))
  const r = rtpH264(i.table)
  const row: RankRow = {
    transport: 'webrtc',
    codec: 'h264',
    chroma: 'yuv420',
    ok: false,
    reason: '',
    decodes: i.table ? r : 'pending',
    encHw: hits.some((c) => c.hw),
    encSw: hits.some((c) => !c.hw),
    decHw: null,
    string: null,
    optimistic: false,
  }
  if (!i.table) return { ...row, reason: 'checking' }
  if (r === 'no') return { ...row, reason: 'browserNoH264' }
  return { ...row, ok: true, reason: 'h264' }
}

/** Every row a session could run on this device in this browser: one per
 *  (codec, chroma) on the data channel, then the RTP track. Pure. */
export function rankRows(i: RankInputs): RankRow[] {
  const rows: RankRow[] = []
  for (const codec of CELL_CODECS) {
    for (const chroma of CELL_CHROMAS) rows.push(dcRow(i, codec, chroma))
  }
  rows.push(rtpRow(i))
  return rows
}

/** The picker's verdicts, in the shape `codecSelectable` and `chromaSelectable`
 *  read: a cell's verdict is its row's, and H.264 4:2:0 runs if either its
 *  data-channel row or the RTP track does. */
export function availabilityFromRows(rows: readonly RankRow[]): Availability {
  const out = {} as Availability
  const rtp = rows.find((r) => r.transport === 'webrtc')
  for (const codec of CELL_CODECS) {
    const verdict = (chroma: CellChroma): CellVerdict => {
      const dc = rows.find((r) => r.transport !== 'webrtc' && r.codec === codec && r.chroma === chroma)
      const track = codec === 'h264' && chroma === 'yuv420' ? rtp : undefined
      const hw = dc && !dc.optimistic ? dc.encHw : undefined
      if (dc?.ok) return { ok: true, reason: dc.reason, hw }
      if (track?.ok) return { ok: true, reason: track.reason, hw }
      // H.264 4:2:0 reaches every browser on the track, so the track's reason
      // is the one that explains a no.
      return { ok: false, reason: (track ?? dc)?.reason || 'checking', hw }
    }
    out[codec] = { yuv420: verdict('yuv420'), yuv444: verdict('yuv444') }
  }
  return out
}

/** What a person chose: the two dropdowns, the dial, and the legacy H.264 RTP
 *  mapping (`roomler-rc-h264-rtp`), which keeps a plain H.264 pick on the
 *  track. */
export interface RankChoice {
  codec: PickerCodec
  chroma: PickerChroma
  priority: RcPriority
  rtpOnly?: boolean
}

export interface RankPick {
  row: RankRow
  /** Why the session does not run what was chosen (an i18n key under
   *  `remote.codec.reason.*`); `null` when it does. */
  reason: string | null
  /** The rung that took it, for the console. */
  rung: string
}

const RESCUE_ORDER: readonly CellCodec[] = ['av1', 'hevc', 'vp9', 'h264']

/** Codec Auto: the legacy rank's order rung for rung (`pickAutoTransport`),
 *  with each gate now the row's `decodes()` plus the cell's `hw` (R13's design
 *  §2.2). */
function autoOrder(rows: readonly RankRow[], chroma: PickerChroma, priority: RcPriority): RankPick {
  const dc = (codec: CellCodec, ch: CellChroma) =>
    rows.find((r) => r.transport !== 'webrtc' && r.codec === codec && r.chroma === ch)
  const rtp = rows.find((r) => r.transport === 'webrtc')!
  const usable = (r: RankRow | undefined): r is RankRow => !!r && r.ok && !r.optimistic
  const hwPair = (r: RankRow | undefined): r is RankRow => usable(r) && r.encHw && r.decHw === true
  const take = (row: RankRow, rung: string): RankPick => ({ row, reason: null, rung })
  const explicit444 = chroma === 'yuv444'
  const want444 = explicit444 || (chroma !== 'yuv420' && priority === 'sharper')

  const hevc444 = dc('hevc', 'yuv444')
  if (want444 && hwPair(hevc444)) return take(hevc444, '1: HEVC 4:4:4, hardware on both ends')
  const h264444 = dc('h264', 'yuv444')
  if (explicit444 && usable(h264444)) return take(h264444, '2: H.264 4:4:4, hardware encode and software decode')
  const vp9444 = dc('vp9', 'yuv444')
  if (explicit444 && usable(vp9444) && vp9444.encHw) return take(vp9444, '3: VP9 4:4:4 on a hardware cell')
  if (explicit444 && usable(vp9444)) return take(vp9444, '4: VP9 4:4:4')
  const av1 = dc('av1', 'yuv420')
  if (hwPair(av1)) return take(av1, '5: AV1, hardware on both ends')
  const hevc420 = dc('hevc', 'yuv420')
  if (hwPair(hevc420)) return take(hevc420, '6: HEVC, hardware on both ends')
  const vp9420 = dc('vp9', 'yuv420')
  if (hwPair(vp9420)) return take(vp9420, '7: VP9 4:2:0 on a hardware cell')
  const h264420 = dc('h264', 'yuv420')
  if (hwPair(h264420)) return take(h264420, '8: H.264, hardware on both ends')
  // A software VP9 cell, when this browser decodes every chroma it has: Chrome
  // takes it above the track (#2231's order); a browser that decodes profile 0
  // only keeps the track it has always had.
  const vp9Sw = [vp9420, vp9444].filter((r): r is RankRow => !!r && r.encSw && !r.optimistic)
  if (vp9Sw.length > 0 && vp9Sw.every((r) => r.decodes === 'yes')) {
    const vp9 = resolveChroma(chroma, priority, usable(vp9444)) === 'yuv444' ? vp9444 : vp9420
    if (usable(vp9)) return take(vp9, '9: VP9 on its software cell')
  }
  if (rtp.ok) return take(rtp, '10: the RTP track')
  // The track cannot decode here: the best data-channel row that does.
  const order: CellChroma[] = explicit444 ? ['yuv444', 'yuv420'] : ['yuv420', 'yuv444']
  for (const codec of RESCUE_ORDER) {
    for (const ch of order) {
      const r = dc(codec, ch)
      if (usable(r)) return take(r, '11: the RTP track does not decode here')
    }
  }
  // Before the device record every data-channel row is optimistic, and this
  // order takes none, so the page knows nothing of what the device sends: it
  // says what this browser lacks, the track's own reason (`browserNoH264`).
  if (rows.some((r) => r.optimistic)) {
    return { row: rtp, reason: rtp.reason, rung: '12: before the device record, the RTP track does not decode here' }
  }
  return { row: rtp, reason: 'nothingDecodes', rung: '12: nothing this device sends decodes here' }
}

/** The row a session runs for `choice`: the first row the choice allows that
 *  runs. An explicit codec takes its own rows, at the chroma the dial resolves
 *  and then its other chroma (H.264's include the RTP track); when none runs,
 *  the Auto order does, and the pick says why. */
export function pickRow(rows: readonly RankRow[], choice: RankChoice): RankPick {
  const rtp = rows.find((r) => r.transport === 'webrtc')!
  if (choice.rtpOnly) {
    if (rtp.ok) return { row: rtp, reason: null, rung: 'the RTP track, as roomler-rc-h264-rtp keeps H.264' }
    const auto = autoOrder(rows, choice.chroma, choice.priority)
    return { ...auto, reason: auto.reason ?? rtp.reason }
  }
  if (choice.codec === 'auto') return autoOrder(rows, choice.chroma, choice.priority)
  const codec = choice.codec
  const dc = (ch: CellChroma) => rows.find((r) => r.transport !== 'webrtc' && r.codec === codec && r.chroma === ch)
  const first = resolveChroma(choice.chroma, choice.priority, dc('yuv444')?.ok === true)
  const tries: RankRow[] = []
  for (const ch of first === 'yuv444' ? (['yuv444', 'yuv420'] as const) : (['yuv420', 'yuv444'] as const)) {
    const r = dc(ch)
    if (r) tries.push(r)
    if (codec === 'h264' && ch === 'yuv420') tries.push(rtp)
  }
  const hit = tries.find((r) => r.ok)
  if (hit) {
    // An explicit chroma this codec cannot run here: the page says why.
    const asked = choice.chroma === 'auto' ? null : choice.chroma
    const reason = asked !== null && hit.chroma !== asked ? (dc(asked)?.reason ?? null) : null
    return { row: hit, reason, rung: `${codec} as chosen` }
  }
  const auto = autoOrder(rows, choice.chroma, choice.priority)
  return { ...auto, reason: auto.reason ?? tries[0]?.reason ?? null }
}
