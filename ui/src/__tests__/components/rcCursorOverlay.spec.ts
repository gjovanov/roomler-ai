// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #4679 — the viewer draws an application's own pointer image on a canvas over
// the picture (and every pointer under DRM capture), and places it from the
// device's `cursor:pos`. The device used to send one every 8 ms; now it sends a
// position when it changes and re-states a still one once a second. The old
// stream had hidden two faults in the view:
//   - the placement read the stage's size and the `<video>`'s frame size from
//     the page, which nothing reactive follows, so after a window resize, or
//     when the `<video>`'s frame size arrived after the first position, the
//     pointer moved only with the next message;
//   - the paint ran before the render, and the render then resized the canvas
//     for an image of another size, which clears a canvas, so the new pointer
//     vanished until the next message painted it again.
//
// RemoteControl.vue is too large to mount, so these run the view's own code:
// the statements that place and paint the pointer are cut out of its script,
// and the pointer's canvas out of its template, and run against the state the
// composable would hold. The math per scale mode is `remoteCursorMapping`'s.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import ts from 'typescript'
import { computed, defineComponent, markRaw, nextTick, ref, watch, type Ref } from 'vue'
import { mount } from '@vue/test-utils'
import { parse as parseSfc } from '@vue/compiler-sfc'
import { NodeTypes, type ElementNode, type TemplateChildNode } from '@vue/compiler-dom'
import {
  remoteCursorCssFor,
  remoteCursorMapping,
  watchRemoteCursorPaint,
  type RcCursor,
  type RcScaleMode,
} from '@/composables/useRemoteControl'

const source = readFileSync(resolve(process.cwd(), 'src/views/remote/RemoteControl.vue'), 'utf8')
const { descriptor } = parseSfc(source, { filename: 'RemoteControl.vue' })
const script = (descriptor.scriptSetup?.content ?? '').split(/\r?\n/)

/** The top-level statement of the view's script whose first line starts with
 *  `start`: that line when it closes itself, else up to the next line that
 *  starts with a closing bracket. */
function statement(start: string): string {
  const at = script.findIndex((l) => l.startsWith(start))
  expect(at, `the view's script has \`${start}\``).toBeGreaterThanOrEqual(0)
  return from(at)
}
function from(at: number): string {
  const depth = (l: string) => [...l].reduce((n, c) => n + ('({['.includes(c) ? 1 : ')}]'.includes(c) ? -1 : 0), 0)
  if (depth(script[at]!) === 0) return script[at]!
  const end = script.findIndex((l, i) => i > at && /^[)}\]]/.test(l))
  expect(end, `the statement at script line ${at + 1} ends`).toBeGreaterThan(at)
  return script.slice(at, end + 1).join('\n')
}
/** The statement after the comment whose first line starts with `comment`. */
function after(comment: string): string {
  const at = script.findIndex((l) => l.startsWith(comment))
  expect(at, `the view's script has \`${comment}\``).toBeGreaterThanOrEqual(0)
  return from(script.findIndex((l, i) => i > at && !l.startsWith('//')))
}

/** What the view declares to place and paint the pointer, in its own words. */
const VIEW = [
  statement('const stageCss = ref('),
  statement('function measureStage('),
  statement('const videoIntrinsicW = '),
  statement('const videoIntrinsicH = '),
  statement('const isWebCodecsRender = computed'),
  statement('function refreshVideoDims('),
  statement('const remoteCursorCss = computed('),
  statement('const remoteCursorVisible = computed('),
  statement('const remoteCursorSize = computed('),
  statement('const remoteCursorX = computed('),
  statement('const remoteCursorY = computed('),
  statement('function cursorMapping('),
  after('// Paint the current cursor shape onto the canvas'),
].join('\n')
const SCOPE = [
  'ref',
  'computed',
  'watch',
  'rc',
  'stageEl',
  'videoEl',
  'cursorCanvas',
  'remoteCursorCssFor',
  'remoteCursorMapping',
  'watchRemoteCursorPaint',
]
const RETURNS = 'stageCss, measureStage, refreshVideoDims, remoteCursorVisible, remoteCursorSize, remoteCursorX, remoteCursorY'
const viewCode = new Function(
  ...SCOPE,
  `${ts.transpileModule(VIEW, { compilerOptions: { target: ts.ScriptTarget.ES2022 } }).outputText}\nreturn { ${RETURNS} }`,
)

interface ViewState {
  rc: {
    cursor: Ref<RcCursor>
    dcActive: Ref<boolean>
    webcodecsActive: Ref<boolean>
    mediaIntrinsicW: Ref<number>
    mediaIntrinsicH: Ref<number>
    scaleMode: Ref<RcScaleMode>
    scaleCustomPercent: Ref<number>
  }
  stageEl: Ref<HTMLElement | null>
  videoEl: Ref<HTMLVideoElement | null>
  cursorCanvas: Ref<HTMLCanvasElement | null>
}
interface View {
  stageCss: Ref<{ w: number; h: number }>
  measureStage: (el: HTMLElement) => void
  refreshVideoDims: (el: HTMLVideoElement) => void
  remoteCursorVisible: Ref<boolean>
  remoteCursorSize: Ref<{ w: number; h: number }>
  remoteCursorX: Ref<number>
  remoteCursorY: Ref<number>
}

/** The composable's state the view reads, on the data-channel path (the
 *  worker's `first-frame` sets the frame size) or the `<video>` path. */
function state(path: 'data-channel' | 'video'): ViewState {
  return {
    rc: {
      cursor: ref<RcCursor>({ pos: null, shapes: new Map() }),
      dcActive: ref(path === 'data-channel'),
      webcodecsActive: ref(false),
      mediaIntrinsicW: ref(0),
      mediaIntrinsicH: ref(0),
      scaleMode: ref<RcScaleMode>('adaptive'),
      scaleCustomPercent: ref(100),
    },
    stageEl: ref<HTMLElement | null>(null),
    videoEl: ref<HTMLVideoElement | null>(null),
    cursorCanvas: ref<HTMLCanvasElement | null>(null),
  }
}
function view(s: ViewState): View {
  return viewCode(
    ref,
    computed,
    watch,
    s.rc,
    s.stageEl,
    s.videoEl,
    s.cursorCanvas,
    remoteCursorCssFor,
    remoteCursorMapping,
    watchRemoteCursorPaint,
  ) as View
}

/** The stage: a real element whose CSS box the test sets, as a layout does. */
function stage(w: number, h: number) {
  const el = document.createElement('div')
  const box = { w, h }
  Object.defineProperty(el, 'clientWidth', { get: () => box.w })
  Object.defineProperty(el, 'clientHeight', { get: () => box.h })
  return {
    el,
    resize(nw: number, nh: number) {
      box.w = nw
      box.h = nh
    },
  }
}
/** The `<video>`: a real element whose frame size the test sets, as its
 *  decoder does. */
function video() {
  const el = document.createElement('video')
  const frame = { w: 0, h: 0 }
  Object.defineProperty(el, 'videoWidth', { get: () => frame.w })
  Object.defineProperty(el, 'videoHeight', { get: () => frame.h })
  return {
    el,
    decodes(w: number, h: number) {
      frame.w = w
      frame.h = h
    },
  }
}
/** An application's own pointer image: no CSS keyword, so the view draws it.
 *  Its bitmap stays raw, as a real `ImageBitmap` does in a reactive state. */
function shape(w: number, h: number, hotspotX = 0, hotspotY = 0) {
  return { bitmap: markRaw({ width: w, height: h }) as unknown as ImageBitmap, hotspotX, hotspotY }
}
const at = (v: View) => [v.remoteCursorX.value, v.remoteCursorY.value]

describe('#4679 — the drawn pointer is placed from the view\'s own reactive sizes', () => {
  it('the pointer follows a stage resize with no new cursor:pos', () => {
    const s = state('data-channel')
    const st = stage(1000, 500)
    s.stageEl.value = st.el
    const v = view(s)
    v.measureStage(st.el) // the stage observer's first measure
    s.rc.mediaIntrinsicW.value = 1920 // the worker's `first-frame`
    s.rc.mediaIntrinsicH.value = 1080
    s.rc.cursor.value = { pos: { id: 1, x: 960, y: 540 }, shapes: new Map([[1, shape(32, 32, 4, 2)]]) }
    // 1920x1080 fits 1000x500 at 889x500, centred: the picture's middle is the
    // stage's, less the hotspot.
    expect(at(v)[0]).toBeCloseTo(496, 6)
    expect(at(v)[1]).toBeCloseTo(248, 6)

    st.resize(800, 600)
    v.measureStage(st.el) // the stage observer, on the window's resize
    // 800x450 now, bars above and below.
    expect(at(v)[0]).toBeCloseTo(396, 6)
    expect(at(v)[1]).toBeCloseTo(298, 6)
  })

  it('on the <video> path the pointer follows the frame size that arrives after the first cursor:pos', () => {
    const s = state('video')
    const st = stage(1000, 500)
    const vid = video()
    s.stageEl.value = st.el
    s.videoEl.value = vid.el
    const v = view(s)
    v.measureStage(st.el)
    v.refreshVideoDims(vid.el) // the stream attached, no frame decoded yet
    s.rc.cursor.value = { pos: { id: 1, x: 960, y: 540 }, shapes: new Map([[1, shape(32, 32, 4, 2)]]) }
    // No frame size yet: one source pixel is one stage pixel.
    expect(at(v)[0]).toBeCloseTo(956, 6)
    expect(at(v)[1]).toBeCloseTo(538, 6)

    vid.decodes(1920, 1080)
    v.refreshVideoDims(vid.el) // its `loadedmetadata`
    expect(at(v)[0]).toBeCloseTo(496, 6)
    expect(at(v)[1]).toBeCloseTo(248, 6)
    // The two events of the `<video>` that call it on that path.
    const all = script.join('\n')
    expect(all).toMatch(/addEventListener\('loadedmetadata', \(\) => refreshVideoDims\(el\)\)/)
    expect(all).toMatch(/addEventListener\('resize', \(\) => refreshVideoDims\(el\)\)/)
  })

  it('the placement reads no size from the page', () => {
    expect(statement('function cursorMapping(')).not.toMatch(
      /clientWidth|clientHeight|offsetWidth|offsetHeight|getBoundingClientRect|videoWidth|videoHeight/,
    )
  })
})

/** The pointer's canvas, cut out of the view's template. */
function cursorCanvasTemplate(): string {
  const found: ElementNode[] = []
  const walk = (node: TemplateChildNode) => {
    if (node.type !== NodeTypes.ELEMENT) return
    const isCanvas =
      node.tag === 'canvas' &&
      node.props.some((p) => p.type === NodeTypes.ATTRIBUTE && p.name === 'ref' && p.value?.content === 'cursorCanvas')
    if (isCanvas) found.push(node)
    node.children.forEach(walk)
  }
  ;(descriptor.template?.ast?.children ?? []).forEach(walk)
  expect(found).toHaveLength(1)
  return found[0]!.loc.source
}

describe('#4679 — the drawn pointer is painted after the render has sized its canvas', () => {
  // A canvas keeps the image drawn last, and forgets it when its width or
  // height is set, as the HTML canvas does.
  const showing = new WeakMap<HTMLCanvasElement, unknown>()
  const proto = HTMLCanvasElement.prototype
  const dims = (['width', 'height'] as const).map((k) => [k, Object.getOwnPropertyDescriptor(proto, k)!] as const)
  beforeEach(() => {
    vi.spyOn(proto, 'getContext').mockImplementation(function (this: HTMLCanvasElement) {
      const el = this
      return {
        clearRect: () => showing.delete(el),
        drawImage: (img: unknown) => showing.set(el, img),
      } as unknown as CanvasRenderingContext2D
    } as unknown as typeof proto.getContext)
    Object.defineProperty(proto, 'setAttribute', {
      configurable: true,
      writable: true,
      value(this: HTMLCanvasElement, name: string, value: string) {
        if (name === 'width' || name === 'height') showing.delete(this)
        Element.prototype.setAttribute.call(this, name, value)
      },
    })
    for (const [k, d] of dims) {
      Object.defineProperty(proto, k, {
        configurable: true,
        get: d.get,
        set(this: HTMLCanvasElement, v: number) {
          showing.delete(this)
          d.set!.call(this, v)
        },
      })
    }
  })
  afterEach(() => {
    vi.restoreAllMocks()
    delete (proto as unknown as Record<string, unknown>).setAttribute
    for (const [k, d] of dims) Object.defineProperty(proto, k, d)
  })

  it('an image of another size is on the canvas after the render resizes it for that image', async () => {
    const s = state('data-channel')
    const st = stage(1000, 500)
    s.stageEl.value = st.el
    s.rc.mediaIntrinsicW.value = 1920
    s.rc.mediaIntrinsicH.value = 1080
    const arrow = shape(32, 32)
    const hand = shape(48, 48, 16, 0)
    s.rc.cursor.value = { pos: { id: 1, x: 100, y: 100 }, shapes: new Map([[1, arrow]]) }
    const Overlay = defineComponent({
      template: cursorCanvasTemplate(),
      setup() {
        const v = view(s)
        v.measureStage(st.el)
        return { ...v, cursorCanvas: s.cursorCanvas }
      },
    })
    const wrapper = mount(Overlay)
    await nextTick()
    const canvas = wrapper.element as HTMLCanvasElement
    expect(canvas.tagName).toBe('CANVAS')
    expect(s.cursorCanvas.value).toBe(canvas)
    expect([canvas.width, canvas.height]).toEqual([32, 32])
    expect(showing.get(canvas)).toBe(arrow.bitmap)

    // The device changes the image: its shape, then its position.
    s.rc.cursor.value = { ...s.rc.cursor.value, shapes: new Map([[1, arrow], [2, hand]]) }
    s.rc.cursor.value = { ...s.rc.cursor.value, pos: { id: 2, x: 100, y: 100 } }
    await nextTick()
    expect([canvas.width, canvas.height]).toEqual([48, 48])
    expect(showing.get(canvas)).toBe(hand.bitmap)
    wrapper.unmount()
  })
})

describe('remoteCursorMapping — a source pixel in `.video-frame`\'s pixels, per scale mode', () => {
  const m = (mode: RcScaleMode, stageW: number, stageH: number, frameW: number, frameH: number, customPct = 100) =>
    remoteCursorMapping({ stageW, stageH, frameW, frameH, mode, customPct })

  it('adaptive: the picture fits the stage, with bars on the axis whose aspect differs', () => {
    const wide = m('adaptive', 1000, 500, 1920, 1080)
    expect(wide.sx).toBeCloseTo(500 / 1080, 9)
    expect(wide.sy).toBeCloseTo(500 / 1080, 9)
    expect(wide.offsetX).toBeCloseTo((1000 - (500 * 1920) / 1080) / 2, 9)
    expect(wide.offsetY).toBe(0)
    const tall = m('adaptive', 800, 600, 1920, 1080)
    expect(tall.sx).toBeCloseTo(800 / 1920, 9)
    expect(tall.sy).toBeCloseTo(800 / 1920, 9)
    expect(tall.offsetX).toBe(0)
    expect(tall.offsetY).toBeCloseTo((600 - (800 * 1080) / 1920) / 2, 9)
  })

  it('original is 1:1 and custom its percentage, both from the top-left, whatever the stage', () => {
    expect(m('original', 1000, 500, 1920, 1080)).toEqual({ sx: 1, sy: 1, offsetX: 0, offsetY: 0 })
    expect(m('custom', 1000, 500, 1920, 1080, 75)).toEqual({ sx: 0.75, sy: 0.75, offsetX: 0, offsetY: 0 })
  })

  it('without a frame size a source pixel is a stage pixel', () => {
    for (const mode of ['adaptive', 'original', 'custom'] as RcScaleMode[]) {
      expect(m(mode, 1000, 500, 0, 1080)).toEqual({ sx: 1, sy: 1, offsetX: 0, offsetY: 0 })
      expect(m(mode, 1000, 500, 1920, 0)).toEqual({ sx: 1, sy: 1, offsetX: 0, offsetY: 0 })
    }
  })
})
