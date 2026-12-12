// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
import { beforeEach, describe, expect, it } from 'vitest'
import type { AgentCapabilities } from '@/stores/agents'
import {
  CELL_FAILURE_PREFIX,
  availabilityFromRows,
  cellCodecOfTransport,
  cellsFromCaps,
  choiceFromPicker,
  chromaSelectable,
  codecSelectable,
  forgetCellFailures,
  legacyCells,
  pickerFromChoice,
  rankRows,
  rememberCellFailure,
  rememberedCellFailures,
  resolveChroma,
  PICKER_CHROMAS,
  PICKER_CODECS,
  SESSION_SUPPORTS_444,
  type Availability,
  type Cell,
  type CellCodec,
  type DecodeTable,
  type PickerCodec,
} from '@/composables/videoCells'
import {
  RC_CODEC_CHOICES,
  codecChoiceToSettings,
  settingsToCodecChoice,
} from '@/composables/useRemoteControl'

const base: AgentCapabilities = {
  codecs: [],
  hw_encoders: [],
  has_input_permission: true,
  supports_clipboard: true,
  supports_file_transfer: true,
  max_simultaneous_sessions: 2,
} as AgentCapabilities

/** The recorded 0.4.79 hello of the dev box (RTX 5090 Laptop + Radeon 610M),
 *  before `video_cells` existed — the fixture every legacy reading is judged
 *  against. */
const devBox0479: AgentCapabilities = {
  ...base,
  hw_encoders: [
    'openh264-sw',
    'mf-h264-hw',
    'ffmpeg-hevc_nvenc',
    'ffmpeg-av1_nvenc',
    'ffmpeg-h264_nvenc',
    'libvpx-vp9-444-sw',
  ],
  codecs: ['h264', 'h265', 'av1'],
  transports: ['data-channel-hevc', 'data-channel-av1', 'data-channel-h264', 'data-channel-vp9-444'],
  vp9_chroma: 'yuv444',
  hevc_chroma: ['yuv420', 'yuv444'],
}

/** FR-135 R13 — the picker's verdicts as the page builds them: the one rank's
 *  rows over `cells`, for a browser that answers every question yes but `no`
 *  (W1-W7 with the first rung of each ladder, M1-M4; the track decodes), on a
 *  device that offers each codec on its data channel. */
function verdicts(cells: Cell[], no: string[] = []): Availability {
  const rung = {
    W1: 'vp09.01.10.08',
    W2: 'vp09.00.10.08',
    W3: 'hev1.1.6.L153.B0',
    W4: 'hev1.4.10.L153.B0',
    W5: 'av01.0.13M.08',
    W6: 'avc1.640034',
    W7: 'avc1.F40034',
  } as const
  const w = {} as DecodeTable['w']
  for (const id of Object.keys(rung) as (keyof typeof rung)[]) w[id] = no.includes(id) ? null : rung[id]
  const m = {} as DecodeTable['m']
  for (const id of ['M1', 'M2', 'M3', 'M4'] as const) m[id] = !no.includes(id)
  const dc = new Set<CellCodec>(['h264', 'hevc', 'av1', 'vp9'])
  return availabilityFromRows(rankRows({ cells, dc, table: { w, m, r: 'yes' }, failed: new Set(), capsLoaded: true }))
}

describe('FR-77 cellsFromCaps — one derivation for the picker and the chips', () => {
  it('reads a legacy hello exactly as the rc.199 picker read it', () => {
    const cells = cellsFromCaps(devBox0479)
    const find = (codec: string, backend: string) => cells.find((c) => c.codec === codec && c.backend === backend)
    expect(find('h264', 'openh264')).toEqual({ codec: 'h264', backend: 'openh264', chroma: ['yuv420'], hw: false })
    expect(find('h264', 'mf')).toEqual({ codec: 'h264', backend: 'mf', chroma: ['yuv420'], hw: true })
    expect(find('hevc', 'nvenc')).toEqual({ codec: 'hevc', backend: 'nvenc', chroma: ['yuv420', 'yuv444'], hw: true })
    expect(find('av1', 'nvenc')).toEqual({ codec: 'av1', backend: 'nvenc', chroma: ['yuv420'], hw: true })
    expect(find('h264', 'nvenc')).toEqual({ codec: 'h264', backend: 'nvenc', chroma: ['yuv420'], hw: true })
    expect(find('vp9', 'libvpx')).toEqual({ codec: 'vp9', backend: 'libvpx', chroma: ['yuv420', 'yuv444'], hw: false })
    // The transports added nothing the labels had not already named.
    expect(cells).toHaveLength(6)
  })

  it('a legacy non-nvenc HEVC host has no 4:4:4 cell', () => {
    const cells = legacyCells({ ...base, hw_encoders: ['ffmpeg-hevc_qsv'], hevc_chroma: ['yuv420'] })
    expect(cells).toEqual([{ codec: 'hevc', backend: 'qsv', chroma: ['yuv420'], hw: true }])
  })

  it('a transport with no encoder label still names its codec (rows saved before labels existed)', () => {
    const cells = legacyCells({ ...base, transports: ['data-channel-av1', 'data-channel-vp9-444'] })
    expect(cells).toEqual([
      { codec: 'av1', backend: '', chroma: ['yuv420'], hw: true },
      { codec: 'vp9', backend: '', chroma: ['yuv420', 'yuv444'], hw: false },
    ])
  })

  it('prefers video_cells when the agent sent them, skipping what this bundle cannot name', () => {
    const cells = cellsFromCaps({
      ...devBox0479,
      video_cells: [
        { codec: 'hevc', backend: 'nvenc', chroma: ['yuv420', 'yuv444'], hw: true },
        { codec: 'hevc', backend: 'qsv', chroma: ['yuv420'], hw: true },
        { codec: 'vvc', backend: 'nvenc', chroma: ['yuv420'], hw: true },
        { codec: 'av1', backend: 'vulkan', chroma: ['yuv420', 'yuv422'], hw: true },
        { codec: 'vp9', backend: 'libvpx', chroma: ['yuv999'], hw: false },
      ],
    })
    expect(cells).toEqual([
      { codec: 'hevc', backend: 'nvenc', chroma: ['yuv420', 'yuv444'], hw: true },
      { codec: 'hevc', backend: 'qsv', chroma: ['yuv420'], hw: true },
      // an unknown backend name is kept (it is only shown), an unknown codec
      // or an entirely unknown chroma list is dropped
      { codec: 'av1', backend: 'vulkan', chroma: ['yuv420'], hw: true },
    ])
  })

  it('an empty video_cells list falls back to the legacy fields (a probe that died)', () => {
    expect(cellsFromCaps({ ...devBox0479, video_cells: [] })).toHaveLength(6)
    expect(cellsFromCaps(undefined)).toEqual([])
    expect(cellsFromCaps(null)).toEqual([])
  })

  it('maps transports to codecs', () => {
    expect(cellCodecOfTransport('data-channel-vp9-444')).toBe('vp9')
    expect(cellCodecOfTransport('data-channel-hevc')).toBe('hevc')
    expect(cellCodecOfTransport('webrtc')).toBeNull()
    expect(cellCodecOfTransport(null)).toBeNull()
  })
})

describe('FR-77 the two-axis picker ↔ the stored choice', () => {
  // #3651 — the property: every pair the picker offers survives the stored
  // choice, its chroma included, except on a codec that has one chroma in a
  // session (AV1), whose chroma reads back as "auto" by design. It is written
  // over the two lists, so a codec or a chroma added to either fails here
  // until its pair is carried. A pair the stored choice could not hold is how
  // "Standard (4:2:0)" on HEVC and H.264 snapped back to "Auto (follows
  // Priority)", and how the session then opened in 4:4:4 on Sharper.
  const oneChroma = (codec: PickerCodec) => codec !== 'auto' && !SESSION_SUPPORTS_444[codec]
  const pairs = PICKER_CODECS.flatMap((codec) => PICKER_CHROMAS.map((chroma) => ({ codec, chroma })))

  it('every (codec, chroma) pair maps to a stored choice and back, its chroma included', () => {
    for (const { codec, chroma } of pairs) {
      const choice = choiceFromPicker(codec, chroma)
      expect(RC_CODEC_CHOICES).toContain(choice)
      expect(pickerFromChoice(choice), `${codec} × ${chroma} → ${choice}`).toEqual({
        codec,
        chroma: oneChroma(codec) ? 'auto' : chroma,
      })
    }
  })

  it('…and through the settings the choice is stored as: what the per-browser default reads back', () => {
    // The page shows `settingsToCodecChoice(transport, chroma)` of the four
    // refs the choice set, which is also what a reload reads back from the
    // per-browser default; with and without the legacy H.264 RTP mapping.
    for (const h264Rtp of [false, true]) {
      for (const { codec, chroma } of pairs) {
        const choice = choiceFromPicker(codec, chroma)
        const s = codecChoiceToSettings(choice, { h264Rtp })
        expect(settingsToCodecChoice(s.videoTransport, s.chroma), `${codec} × ${chroma}, h264Rtp ${h264Rtp}`).toBe(choice)
      }
    }
  })

  it('pairs that differ in chroma are different stored choices, except on a one-chroma codec', () => {
    for (const codec of PICKER_CODECS) {
      const choices = new Set(PICKER_CHROMAS.map((chroma) => choiceFromPicker(codec, chroma)))
      expect(choices.size, codec).toBe(oneChroma(codec) ? 1 : PICKER_CHROMAS.length)
    }
  })

  it('locks the pairs the connect path already understands', () => {
    expect(choiceFromPicker('hevc', 'yuv444')).toBe('hevc-444')
    expect(choiceFromPicker('vp9', 'yuv444')).toBe('vp9-444')
    expect(choiceFromPicker('vp9', 'yuv420')).toBe('vp9-420')
    expect(choiceFromPicker('vp9', 'auto')).toBe('vp9')
    expect(choiceFromPicker('auto', 'yuv444')).toBe('auto-444')
    expect(choiceFromPicker('auto', 'yuv420')).toBe('auto-420')
    expect(choiceFromPicker('auto', 'auto')).toBe('auto')
    // #3651 — HEVC and H.264 carry an explicit 4:2:0 as VP9 and Auto do. The
    // plain value stays chroma "Auto": what a page before the change stored
    // still means "follows Priority".
    expect(choiceFromPicker('hevc', 'yuv420')).toBe('hevc-420')
    expect(choiceFromPicker('h264', 'yuv420')).toBe('h264-420')
    expect(choiceFromPicker('hevc', 'auto')).toBe('hevc')
    expect(choiceFromPicker('h264', 'auto')).toBe('h264')
    expect(pickerFromChoice('hevc')).toEqual({ codec: 'hevc', chroma: 'auto' })
    expect(pickerFromChoice('h264')).toEqual({ codec: 'h264', chroma: 'auto' })
    for (const choice of RC_CODEC_CHOICES) {
      // every stored choice reads back onto the two axes
      const { codec, chroma } = pickerFromChoice(choice)
      expect(PICKER_CODECS).toContain(codec)
      expect(PICKER_CHROMAS).toContain(chroma)
    }
  })

  it('resolveChroma: explicit wins, Auto follows the dial only when the pair can', () => {
    expect(resolveChroma('yuv444', 'balanced', false)).toBe('yuv444')
    expect(resolveChroma('yuv420', 'sharper', true)).toBe('yuv420')
    expect(resolveChroma('auto', 'sharper', true)).toBe('yuv444')
    expect(resolveChroma('auto', 'sharper', false)).toBe('yuv420')
    expect(resolveChroma('auto', 'balanced', true)).toBe('yuv420')
    expect(resolveChroma('auto', 'smoother', true)).toBe('yuv420')
  })
})

describe('FR-77 codecSelectable / chromaSelectable — validity is a matrix', () => {
  const cells = cellsFromCaps(devBox0479)

  it('codecSelectable / chromaSelectable cross the two dropdowns', () => {
    // A Chrome with no HEVC Rext and no H.264 High 4:4:4.
    const a = verdicts(cells, ['W4', 'W7'])
    expect(codecSelectable(a, 'auto', 'yuv444').ok).toBe(true)
    expect(codecSelectable(a, 'hevc', 'yuv444').ok).toBe(false)
    expect(codecSelectable(a, 'hevc', 'auto').ok).toBe(true)
    expect(codecSelectable(a, 'av1', 'yuv444').ok).toBe(false)
    expect(codecSelectable(a, 'vp9', 'yuv444').ok).toBe(true)
    expect(chromaSelectable(a, 'auto', 'auto').ok).toBe(true)
    expect(chromaSelectable(a, 'auto', 'yuv444').ok).toBe(true) // VP9 can
    expect(chromaSelectable(a, 'av1', 'yuv444').ok).toBe(false)
    expect(chromaSelectable(a, 'hevc', 'yuv444')).toMatchObject({ ok: false, reason: 'browserNoHevcRext' })
    const none = verdicts(cells, ['W1', 'W2', 'W4', 'W7'])
    expect(chromaSelectable(none, 'auto', 'yuv444')).toMatchObject({ ok: false, reason: 'no444Anywhere' })
  })
})

describe('FR-77 remembered decode failures', () => {
  const A = 'agent-aaa'
  beforeEach(() => forgetCellFailures(A))

  it('remembers per device × cell under the browser build that failed, and forgets on a new one', () => {
    rememberCellFailure(A, 'hevc', 'yuv444', 'UA/1')
    expect(rememberedCellFailures(A, 'UA/1')).toEqual(new Set(['hevc:yuv444']))
    expect(rememberedCellFailures(A, 'UA/2')).toEqual(new Set())
    expect(rememberedCellFailures('agent-bbb', 'UA/1')).toEqual(new Set())
    rememberCellFailure(A, 'vp9', 'yuv444', 'UA/1')
    expect(rememberedCellFailures(A, 'UA/1')).toEqual(new Set(['hevc:yuv444', 'vp9:yuv444']))
    forgetCellFailures(A)
    expect(globalThis.localStorage?.getItem(CELL_FAILURE_PREFIX + A)).toBeNull()
  })

  it('survives garbage in storage', () => {
    globalThis.localStorage?.setItem(CELL_FAILURE_PREFIX + A, '{not json')
    expect(rememberedCellFailures(A, 'UA/1')).toEqual(new Set())
  })
})

describe('FR-77 picker subtitles read from the live site (2026-09-07)', () => {
  // CORPLAP-3's 0.4.83 cells: no HEVC cell at all.
  const corplap3 = cellsFromCaps({
    ...base,
    video_cells: [
      { codec: 'h264', backend: 'openh264', chroma: ['yuv420'], hw: false },
      { codec: 'h264', backend: 'mf', chroma: ['yuv420'], hw: false },
      { codec: 'vp9', backend: 'qsv', chroma: ['yuv420'], hw: true },
      { codec: 'av1', backend: 'qsv', chroma: ['yuv420'], hw: true },
      { codec: 'h264', backend: 'qsv', chroma: ['yuv420'], hw: true },
      { codec: 'vp9', backend: 'libvpx', chroma: ['yuv420', 'yuv444'], hw: false },
    ],
  })

  it('a codec greyed on both chroma formats quotes the 4:2:0 reason, not the 4:4:4 one', () => {
    const a = verdicts(corplap3, ['W7'])
    expect(codecSelectable(a, 'hevc', 'auto')).toMatchObject({ ok: false, reason: 'agentNoHevc' })
    // …while a codec that opens only in 4:4:4 (never the case today) would still surface that cell.
    expect(codecSelectable(a, 'vp9', 'auto').ok).toBe(true)
  })

  it('the 4:2:0 entry under codec Auto describes the format, not whichever codec passed first', () => {
    const a = verdicts(corplap3, ['W7'])
    expect(chromaSelectable(a, 'auto', 'yuv420')).toMatchObject({ ok: true, reason: 'chroma420' })
    expect(chromaSelectable(a, 'auto', 'yuv444')).toMatchObject({ ok: true, reason: 'vp9444' })
  })
})

describe('FR-77 P3b — H.264 4:4:4 and hardware VP9 4:4:4 cells', () => {
  const nvidiaHost = cellsFromCaps({
    ...base,
    video_cells: [
      { codec: 'h264', backend: 'nvenc', chroma: ['yuv420', 'yuv444'], hw: true },
      { codec: 'hevc', backend: 'nvenc', chroma: ['yuv420', 'yuv444'], hw: true },
      { codec: 'vp9', backend: 'libvpx', chroma: ['yuv420', 'yuv444'], hw: false },
    ],
  })
  const intelHost = cellsFromCaps({
    ...base,
    video_cells: [
      { codec: 'h264', backend: 'qsv', chroma: ['yuv420'], hw: true },
      { codec: 'vp9', backend: 'qsv', chroma: ['yuv420', 'yuv444'], hw: true },
      { codec: 'vp9', backend: 'libvpx', chroma: ['yuv420', 'yuv444'], hw: false },
    ],
  })

  it('VP9 4:4:4 says hardware encode when a hardware profile-1 cell exists', () => {
    const intel = verdicts(intelHost)
    expect(intel.vp9.yuv444).toMatchObject({ ok: true, reason: 'vp9444hw', hw: true })
    const nvidia = verdicts(nvidiaHost)
    expect(nvidia.vp9.yuv444).toMatchObject({ ok: true, reason: 'vp9444', hw: false })
  })

  it('the picker maps H.264 + 4:4:4 to its own stored choice and back', () => {
    expect(choiceFromPicker('h264', 'yuv444')).toBe('h264-444')
    // #3651 — and 4:2:0 to its own (it used to collapse into plain `h264`).
    expect(choiceFromPicker('h264', 'yuv420')).toBe('h264-420')
    expect(pickerFromChoice('h264-444')).toEqual({ codec: 'h264', chroma: 'yuv444' })
  })
})
