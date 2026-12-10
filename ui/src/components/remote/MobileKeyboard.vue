<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Copyright (C) 2026 G ROX EOOD -->
<template>
  <div v-if="open" class="mobile-keyboard-shell" data-testid="mobile-keyboard">
    <!--
      Off-screen capture target. The OS soft keyboard appears when
      THIS textarea has focus, but we never let the user see what's
      "in" the textarea — content is cleared after every input event
      (`flushInputBuffer`) so it never visibly accumulates. iOS Safari
      refuses to surface a keyboard for elements with `display:none`
      or `visibility:hidden`; instead we keep a 1×1 transparent
      textarea in-document via `transform: translate(-9999px)` per
      the Monaco / CodeMirror mobile-pattern.

      `data-rc-capture` marks this textarea as a capture surface of the
      HOST's: the viewer's window-level key listener steps aside for
      every other editable element on the page (#2869, the files
      drawer's path field typed into the host) but keeps forwarding
      keydowns aimed here — a Backspace on this always-empty textarea
      raises no `input` event, so the keydown is the only way it
      reaches the host. And one owner per key (#2888): every HID key it
      can map — a named key, a chord, a modifier — it forwards with the
      browser's default prevented and propagation stopped, so neither
      this textarea nor `onKeyDown` below sees it; a printable character
      with no chord, or a dead key, it leaves to THIS textarea, whose
      `onInput` types it and applies the toolbar's sticky Ctrl / Alt / Win
      (the only chord mechanism a phone has) and whose composition events
      carry a dead key's composed character; what it drops — an IME keydown, the OS
      keyboard's own code-less keys — is this component's too, through
      `onInput` / `onCompositionEnd` / `onKeyDown`. `isViewerOwnInput`
      and `isSoftKeyboardTarget` in `useRemoteControl.ts` read the
      attribute; their specs lock the pairing, and `ui/e2e-harness/`
      proves it in a real browser.
    -->
    <textarea
      ref="captureRef"
      class="mobile-keyboard-capture"
      data-rc-capture="soft-keyboard"
      autocapitalize="off"
      autocorrect="off"
      autocomplete="off"
      spellcheck="false"
      enterkeyhint="enter"
      aria-label="Remote keyboard input"
      @input="onInput"
      @compositionstart="onCompositionStart"
      @compositionend="onCompositionEnd"
      @keydown="onKeyDown"
      @blur="onBlur"
    />
    <!--
      Floating toolbar with the keys the soft keyboard doesn't expose
      reliably. `inputmode='none'` prevents the toolbar buttons
      themselves from popping the keyboard down on iOS when tapped
      via accidental focus shifts.
    -->
    <div class="mobile-keyboard-toolbar" role="toolbar" aria-label="Special keys">
      <button
        v-for="key in specialKeys"
        :key="key.label"
        type="button"
        class="mkb-btn"
        :class="{ 'mkb-btn-mod': key.kind === 'mod', 'mkb-btn-mod-active': key.kind === 'mod' && pinnedMods[key.mod] }"
        :title="key.title"
        @pointerdown.prevent="onSpecialKey(key)"
      >
        {{ key.label }}
      </button>
      <button
        type="button"
        class="mkb-btn mkb-btn-close"
        title="Hide keyboard"
        @pointerdown.prevent="$emit('close')"
      >
        ▾
      </button>
    </div>
  </div>
</template>

<script setup lang="ts">
/*
 * Mobile virtual keyboard for the remote-control viewer (Plan 4).
 *
 * The remote viewer is a `<video>` (or a canvas on a data-channel path);
 * tapping it doesn't trigger the OS soft keyboard. This component
 * surfaces a hidden `<textarea>` that, when focused, tells iOS /
 * Android to show their software keyboard. Typed characters arrive
 * as `input` events and are forwarded to the host as `key_text`
 * messages over the input DC — the agent's `enigo.text()` types
 * them via the OS Unicode-typing API, so emoji / CJK / accented
 * Latin all round-trip without browser-side HID mapping.
 *
 * Special keys (Esc / Tab / Enter / Backspace / arrows + sticky
 * Ctrl / Alt / Meta modifiers) live in a floating toolbar because
 * the OS keyboard doesn't reliably expose them on iOS especially.
 *
 * IME composition (Pinyin / Kana / Hangul): suppressed on the
 * `input` event path while `isComposing === true`; the composed
 * string flushes as a single `key_text` on `compositionend`. Matches
 * the planner's "v1 sends composed string only on compositionend"
 * design — per-keystroke composition deferred to a follow-up.
 */
import { ref, watch, nextTick, computed } from 'vue'

const props = defineProps<{
  open: boolean
}>()

const emit = defineEmits<{
  close: []
  /** Plain typed text (no special keys). */
  keyText: [text: string]
  /** Special-key down/up (e.g. Backspace, Enter, Esc). `mods`
   *  bitfield matches `useRemoteControl.sendKey` (0x01 Ctrl /
   *  0x02 Shift / 0x04 Alt / 0x08 Meta); `sendKey` turns Ctrl into Cmd
   *  on a Mac host, as the physical keyboard's path does. */
  key: [code: number, down: boolean, mods: number]
}>()

const captureRef = ref<HTMLTextAreaElement | null>(null)
const isComposing = ref(false)
/** Sticky-modifier flags. Tap once to arm; the next `keyText` or
 *  special-key press fires it AND clears it (sticky-once). Tap
 *  again before pressing anything to clear without firing. */
const pinnedMods = ref<{ ctrl: boolean; alt: boolean; meta: boolean }>({
  ctrl: false,
  alt: false,
  meta: false,
})

/** HID codes per USB HID Usage Tables (page 0x07) — same numbers
 *  the Rust agent's `hid_to_key` accepts. Lifted from the existing
 *  `kbdCodeToHid` table so we don't drift; re-importing it would
 *  be cleaner long-term. */
const HID = {
  Enter: 0x28,
  Escape: 0x29,
  Backspace: 0x2a,
  Tab: 0x2b,
  ArrowRight: 0x4f,
  ArrowLeft: 0x50,
  ArrowDown: 0x51,
  ArrowUp: 0x52,
  Home: 0x4a,
  End: 0x4d,
  PageUp: 0x4b,
  PageDown: 0x4e,
  Delete: 0x4c,
} as const

/** Modifier-bit encoding — matches `decideKeyAction` /
 *  `useRemoteControl.sendKey`. */
const MOD = { Ctrl: 0x01, Shift: 0x02, Alt: 0x04, Meta: 0x08 } as const

type SpecialKey =
  | { kind: 'key'; label: string; title: string; hid: number }
  | { kind: 'mod'; label: string; title: string; mod: 'ctrl' | 'alt' | 'meta' }

const specialKeys = computed<SpecialKey[]>(() => [
  { kind: 'key', label: 'Esc', title: 'Escape', hid: HID.Escape },
  { kind: 'key', label: 'Tab', title: 'Tab', hid: HID.Tab },
  { kind: 'mod', label: 'Ctrl', title: 'Sticky Ctrl', mod: 'ctrl' },
  { kind: 'mod', label: 'Alt', title: 'Sticky Alt', mod: 'alt' },
  { kind: 'mod', label: 'Win', title: 'Sticky Win/Cmd', mod: 'meta' },
  { kind: 'key', label: '←', title: 'Left arrow', hid: HID.ArrowLeft },
  { kind: 'key', label: '↑', title: 'Up arrow', hid: HID.ArrowUp },
  { kind: 'key', label: '↓', title: 'Down arrow', hid: HID.ArrowDown },
  { kind: 'key', label: '→', title: 'Right arrow', hid: HID.ArrowRight },
  { kind: 'key', label: 'Home', title: 'Home', hid: HID.Home },
  { kind: 'key', label: 'End', title: 'End', hid: HID.End },
  { kind: 'key', label: 'Del', title: 'Delete', hid: HID.Delete },
])

/** Compose the current modifier bitfield from sticky pinned mods.
 *  Cleared after consumption (sticky-once semantics). */
function consumeModBits(): number {
  let bits = 0
  if (pinnedMods.value.ctrl) bits |= MOD.Ctrl
  if (pinnedMods.value.alt) bits |= MOD.Alt
  if (pinnedMods.value.meta) bits |= MOD.Meta
  pinnedMods.value = { ctrl: false, alt: false, meta: false }
  return bits
}

/** Send a special key as down → up with whatever sticky modifier
 *  bits were active. The host needs both edges; rapid tap = key
 *  press. The modifiers travel in `mods` and nowhere else: the agent taps
 *  the whole chord on the `down` ("press Ctrl, press X, release X, release
 *  Ctrl", `input/arbiter.rs` `chord_tap`, #3046), so nothing can stay down
 *  when a frame is lost on the unreliable input channel. That is why there
 *  are no separate modifier frames here: a lost Ctrl-up would be a stuck Ctrl
 *  on the host. An agent older than that ignores `mods` and types the bare
 *  key. */
function emitSpecialKey(hid: number) {
  const mods = consumeModBits()
  emit('key', hid, true, mods)
  emit('key', hid, false, mods)
}

function onSpecialKey(key: SpecialKey) {
  if (key.kind === 'mod') {
    pinnedMods.value = {
      ...pinnedMods.value,
      [key.mod]: !pinnedMods.value[key.mod],
    }
    // Re-focus the capture textarea so the keyboard stays up after
    // toolbar interaction. Without this iOS can dismiss the kbd.
    captureRef.value?.focus()
    return
  }
  emitSpecialKey(key.hid)
  captureRef.value?.focus()
}

/** The HID usage of a character a sticky modifier can chord with, or `null`
 *  for one it cannot: a symbol's key depends on the host's layout. */
function chordableHid(ch: string): number | null {
  const lower = ch.toLowerCase()
  if (lower >= 'a' && lower <= 'z') return 0x04 + (lower.charCodeAt(0) - 'a'.charCodeAt(0))
  if (ch >= '1' && ch <= '9') return 0x1e + (ch.charCodeAt(0) - '1'.charCodeAt(0))
  if (ch === '0') return 0x27
  if (ch === ' ') return 0x2c
  return null
}

/** Accept text input from the OS soft keyboard. We rely on the
 *  textarea's `value` rather than `event.data` because the latter
 *  is empty for some Android keyboards on certain input types. After
 *  reading we clear the textarea so the next keystroke arrives in
 *  isolation — the textarea is purely an event source, never a
 *  text container the user sees. */
function onInput(ev: Event) {
  // IME composition in progress — wait for compositionend.
  if (isComposing.value) return
  const e = ev as InputEvent
  // Some browsers fire `input` for delete operations too. Detect via
  // inputType and route deletes to the Backspace HID instead of
  // sending an empty `key_text`.
  if (e.inputType === 'deleteContentBackward') {
    emitSpecialKey(HID.Backspace)
    flushInputBuffer()
    return
  }
  if (e.inputType === 'deleteContentForward') {
    emitSpecialKey(HID.Delete)
    flushInputBuffer()
    return
  }
  if (
    e.inputType === 'insertLineBreak' ||
    e.inputType === 'insertParagraph'
  ) {
    emitSpecialKey(HID.Enter)
    flushInputBuffer()
    return
  }
  // Anything else → treat as text-typed.
  const ta = captureRef.value
  if (!ta) return
  const text = ta.value
  if (text) {
    // Modifiers stickily applied to the FIRST char only — typical
    // user flow is "tap Ctrl then tap V" → Ctrl+V, not "tap Ctrl
    // then type 'word'" → Ctrl+w/Ctrl+o/Ctrl+r/Ctrl+d.
    const mods = consumeModBits()
    if (mods !== 0) {
      // Map the first char back to a HID best-effort. ASCII letters, digits
      // and Space can carry modifiers; everything else falls through as
      // plain text. This matches the operator's typical "Ctrl+letter" or
      // "Win+1" intent without trying to be clever about Ctrl+? layouts.
      const hid = chordableHid(text[0])
      if (hid !== null) {
        emit('key', hid, true, mods)
        emit('key', hid, false, mods)
        // Send the rest as plain text (no mods).
        if (text.length > 1) {
          emit('keyText', text.slice(1))
        }
        flushInputBuffer()
        return
      }
    }
    emit('keyText', text)
  }
  flushInputBuffer()
}

function onCompositionStart() {
  isComposing.value = true
}

function onCompositionEnd(ev: CompositionEvent) {
  isComposing.value = false
  // Send the composed string as a single key_text event. The OS-
  // typing API on the agent side handles the multi-codepoint case
  // natively (CJK / emoji).
  if (ev.data) {
    emit('keyText', ev.data)
  }
  // Clear the textarea: in-progress composition leaves text behind
  // that we don't want to re-emit on the next `input`.
  flushInputBuffer()
}

/** A special key the OS soft keyboard sends as a `keydown` with no
 *  physical `code` (Enter; Tab and the arrows on keyboards that have
 *  them): the viewer's window listener cannot map it and leaves it
 *  alone, so it is this component's. ⚠️ A hardware keyboard's Enter /
 *  Tab / Escape / arrows never get here (#2888): the listener owns every
 *  key it can map — it forwards the frame, prevents the default and
 *  stops propagation before this handler runs. The `defaultPrevented`
 *  check is the second lock on that: a keydown someone already handled
 *  is not ours. Measured in `ui/e2e-harness/` before the fix: with the
 *  soft keyboard open and the pointer off the stage, every hardware
 *  Enter, Tab, Escape and arrow reached the host twice — once from the
 *  listener, once from here.
 *
 *  Backspace and Delete are here for the same reason (#2909): the listener
 *  maps by `code`, so a code-less one is dropped, and on this always-empty
 *  textarea the browser's default deletes nothing, so no `input` event
 *  carries it either — without these two cases it reached the host through
 *  nobody. A `keyCode` 229 one is the IME's, editing its own composition:
 *  what it commits arrives through `input` / `compositionend`. */
function onKeyDown(ev: KeyboardEvent) {
  if (isComposing.value || ev.defaultPrevented) return
  const passthrough = ((): number | null => {
    switch (ev.key) {
      case 'Backspace':
        return ev.keyCode === 229 ? null : HID.Backspace
      case 'Delete':
        return ev.keyCode === 229 ? null : HID.Delete
      case 'Tab':
        return HID.Tab
      case 'Enter':
        return HID.Enter
      case 'Escape':
        return HID.Escape
      case 'ArrowLeft':
        return HID.ArrowLeft
      case 'ArrowRight':
        return HID.ArrowRight
      case 'ArrowUp':
        return HID.ArrowUp
      case 'ArrowDown':
        return HID.ArrowDown
      default:
        return null
    }
  })()
  if (passthrough !== null) {
    ev.preventDefault()
    emitSpecialKey(passthrough)
  }
}

/** Reset textarea content + cursor to fresh-empty state. Called
 *  after every input/composition event so the next keystroke
 *  arrives in isolation. */
function flushInputBuffer() {
  const ta = captureRef.value
  if (!ta) return
  ta.value = ''
  // Re-set cursor to 0 so the next input event always reports text
  // anchored to position 0 (Android Gboard quirk).
  ta.setSelectionRange(0, 0)
}

/** Auto-focus the capture textarea when the parent shows us. iOS
 *  Safari requires the focus call to happen inside a user gesture;
 *  the parent toggles `open` from a tap handler, so the synchronous
 *  focus inside the watcher's `nextTick` callback satisfies that. */
watch(
  () => props.open,
  (open) => {
    if (open) {
      void nextTick(() => {
        captureRef.value?.focus()
      })
    } else {
      // Reset sticky modifiers on hide so a stale Ctrl from a
      // previous session doesn't carry over.
      pinnedMods.value = { ctrl: false, alt: false, meta: false }
      flushInputBuffer()
    }
  },
)

/** When the capture textarea loses focus (user tapped outside the
 *  keyboard / video), the OS keyboard goes down. Tell the parent
 *  to update its toolbar toggle so the icon reflects state. */
function onBlur() {
  emit('close')
}
</script>

<style scoped>
.mobile-keyboard-shell {
  position: fixed;
  bottom: 0;
  left: 0;
  right: 0;
  /*
   * Pin to the visualViewport's bottom edge so on iOS Safari (where
   * the keyboard pushes the layout viewport up) the toolbar still
   * sits above the keyboard rectangle. Falls back gracefully when
   * `visualViewport` API is missing (older browsers).
   */
  padding-bottom: env(safe-area-inset-bottom, 0);
  z-index: 2000;
  pointer-events: none;
}

.mobile-keyboard-capture {
  position: absolute;
  /*
   * iOS Safari refuses to bring up the soft keyboard for elements
   * with display:none / visibility:hidden / opacity:0. Use a
   * tiny visible-but-off-screen layout instead. The `transform`
   * places the element 9999px off-screen so it can't catch
   * pointer events accidentally; `pointer-events:none` belt-and-
   * suspenders.
   */
  width: 1px;
  height: 1px;
  opacity: 0.01;
  transform: translate(-9999px, 0);
  pointer-events: none;
  border: 0;
  padding: 0;
  font-size: 16px;
  /* iOS auto-zooms inputs with font-size < 16px on focus — we don't
   * want any zoom because the textarea is invisible. 16px also
   * happens to be the threshold below which Safari triggers
   * accessibility zoom on tap-and-hold. */
  background: transparent;
  color: transparent;
  caret-color: transparent;
}

.mobile-keyboard-toolbar {
  position: absolute;
  bottom: 0;
  left: 0;
  right: 0;
  display: flex;
  flex-wrap: wrap;
  justify-content: center;
  gap: 4px;
  padding: 6px 8px;
  background: rgba(20, 20, 20, 0.92);
  backdrop-filter: blur(4px);
  -webkit-backdrop-filter: blur(4px);
  pointer-events: auto;
}

.mkb-btn {
  appearance: none;
  border: 0;
  border-radius: 6px;
  background: rgba(255, 255, 255, 0.12);
  color: #fff;
  font-size: 14px;
  font-weight: 500;
  min-width: 44px;
  /* 44 px is the iOS / Android touch-target floor — anything
   * smaller is non-trivially mis-tappable in motion. */
  height: 36px;
  padding: 0 10px;
  cursor: pointer;
  transition: background-color 80ms ease;
}

.mkb-btn:active {
  background: rgba(255, 255, 255, 0.24);
}

.mkb-btn-mod-active {
  background: #1976d2;
  /* Match Vuetify's primary blue; signals "armed for next press". */
}

.mkb-btn-close {
  margin-left: auto;
  background: rgba(255, 255, 255, 0.18);
}
</style>
