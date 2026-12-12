// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-17 stages A + C — the receive half of per-chunk framing, with a
 * bounded reorder buffer.
 *
 * The agent splits each frame into 16 KiB DataChannel messages. Before
 * FR-17 those messages were a bare byte stream: the receiver concatenated
 * them and trusted SCTP's reliable+ordered guarantee to deliver every one,
 * in order, forever. That guarantee is exactly what stage B gives up — an
 * unordered / partially-reliable channel is what stops one lost chunk from
 * head-of-line-blocking every frame behind it (`send_wait_max` hit
 * 10,263 ms in the field on a healthy agent).
 *
 * A byte stream cannot survive that, because a receiver has no way to tell
 * "the next 16 KiB of this frame" from "the first 16 KiB of the next one".
 * So each message carries an 8-byte prefix:
 *
 *   bytes [0..4)  frame_seq,   u32 little-endian
 *   bytes [4..6)  chunk_idx,   u16 little-endian
 *   bytes [6..8)  chunk_count, u16 little-endian
 *
 * ## Stage C — why in-order assembly was not enough (FR-59 P7)
 *
 * Stage A's assembler required chunk `n+1` to follow chunk `n`. Under an
 * ordered channel that is free; under stage B's UNORDERED one it is
 * wrong in the common case, not the rare one: chunk 2 of a frame routinely
 * arrives before chunk 1, and the strict rule read every such frame as a
 * break. The result was a keyframe request per frame — worse than the
 * head-of-line blocking stage B exists to remove. That is why the FR
 * recorded stage C as "blocked on a reorder buffer".
 *
 * So a frame is now assembled into SLOTS indexed by `chunk_idx`, in any
 * order, and emitted whole the moment every announced slot is filled.
 * Reordering within a frame is therefore invisible.
 *
 * ⚠️ Emission is whole-frame rather than per-chunk. That costs no latency:
 * the byte assembler downstream cannot decode a partial frame either, so
 * the decode still happens on the last chunk — the only difference is
 * where the bytes waited.
 *
 * ⚠️ A frame still incomplete when a NEWER one COMPLETES is abandoned,
 * with a gap reported. Holding it would re-introduce exactly the
 * head-of-line delay the unordered channel exists to remove, and it would
 * buy nothing: the codec is delta-chained, so a frame whose predecessor
 * never arrived is undecodable anyway and the gap is what asks for the IDR
 * that repairs the chain. What was abandoned goes with the gap (FR-148
 * P4b-6, `abandoned`): each frame's seq, whether its header came, and if so
 * whether it was discardable, for the frame order to judge.
 *
 * ⚠️ Unless the newer frame is a KEY frame (FR-148 P4b-2, D55). A key frame
 * needs no frame before it, so a partial it overtakes is a straggler: counted
 * in `stragglers`, with no gap, since a gap would ask for a key frame the
 * decoder already has. The flag is read from the record's own header, as the
 * agent's `video_bytes_is_keyframe` reads it. An eviction stays a gap: when it
 * runs, the frame that forced it is not whole yet, so whether it is a key
 * frame is not known.
 *
 * ⚠️ ONE STATE PER CHANNEL (FR-148 P4b-6, step 6a). The viewer reads two video
 * channels, `video-bytes` and `video-deadline`, with one frame_seq space across
 * both. Until 6a they fed one state, so a newer frame completing on
 * `video-deadline` abandoned a reference still crossing `video-bytes`. The
 * worker now keeps a state for each, so a frame here is overtaken only by a
 * newer frame on its own channel, and the order ACROSS the channels is the
 * frame order's alone (`rc-frame-order.ts`): it drops a frame that completes
 * behind the last frame it handed over (the old channel's frames after a
 * switch, which this module dropped as stragglers while it was one), with
 * the same window, and keeps the referenced frames in order.
 *
 * ⚠️ `gap` IS the counter, made visible: it is true on exactly the
 * messages that make `gaps` grow, on every path, and the test "raises the
 * flag exactly when the counter moves" holds every path to that. The
 * worker acts on the flag alone — it hands what was abandoned to the frame
 * order, which says whether a frame anyone needs was lost, and so whether to
 * ask for the resync IDR (FR-148 P4b-6) — and reads the counter only into
 * its stats, so a path that counts an abandonment without raising the flag
 * is a frame written off with no repair asked for. Two such paths shipped
 * in #1169 and stood until 2026-10-29: an overtaken frame abandoned as the
 * overtaking one COMPLETED (only the eviction path said so), and a
 * `chunk_count` collision. Under the unordered opt-in with
 * `maxRetransmits: 0` a lost chunk never arrives, so the first was the
 * common loss case: the next frame reached the decoder as a delta against a
 * reference that never came, and nothing asked for the IDR.
 *
 * ⚠️ At most [`MAX_PARTIAL_FRAMES`] frames are held. Unbounded buffering
 * on a lossy link is a memory leak with a slow fuse: every frame that
 * loses a chunk would be retained forever, on the exact link where frames
 * lose chunks.
 *
 * ⚠️ This module is deliberately ONE module, written to be shared by the two
 * decode workers that FR-135 R3 has since merged into one, rather than copied
 * into each. The rule "what counts as a gap" has to be one function: FR-10
 * shipped a spacing rule that lived in one of its two call sites and the
 * other one silently didn't have it, which is the defect this file's
 * existence is meant to prevent.
 */

/** Size of the per-message prefix, in bytes. Locked against the agent's
 *  `peer.rs::CHUNK_HEADER_BYTES` by tests on both sides. */
export const CHUNK_HEADER_BYTES = 8

/** How many partially-assembled frames may be held at once. Two is the
 *  reordering depth a 16 KiB-chunked stream actually needs (a frame and
 *  its successor overlapping); three leaves one spare so a brief burst
 *  does not evict a frame that was about to complete. */
export const MAX_PARTIAL_FRAMES = 3

/** One frame being assembled out of order. */
interface PartialFrame {
  /** Payloads by `chunk_idx`; `null` for a slot not yet arrived. */
  slots: (Uint8Array | null)[]
  /** How many slots are filled — cheaper than scanning, and the only
   *  completion test. */
  filled: number
  /** Total payload bytes held, so the emit does one allocation. */
  bytes: number
}

export interface ChunkFramingState {
  /** Frames being assembled, keyed by `frame_seq`. A `Map` because
   *  insertion order IS arrival order, which is what the eviction rule
   *  needs. */
  partials: Map<number, PartialFrame>
  /** `frame_seq` of the most recently COMPLETED (or abandoned) frame, so
   *  a late chunk of it is recognised as a straggler rather than mistaken
   *  for a new frame. */
  lastSeq: number | null
  /** Cumulative gap count, surfaced in the worker's stats so a field
   *  session can distinguish "the transport lost chunks" from "the
   *  decoder is unhappy". A counter nothing reads is not evidence. */
  gaps: number
  /** Cumulative count of messages that could not be placed. */
  discarded: number
  /** Cumulative count of late chunks belonging to a frame already moved
   *  past. Under an unordered channel these are expected; a rising count
   *  with steady fps is the transport working, not failing. It also counts
   *  the chunks a partial frame held when a key frame overtook it (FR-148
   *  P4b-2), or a restart in place wrote it off (step 6b, `dropPartials`):
   *  moved past too, and no loss. */
  stragglers: number
  /** True between an unclassifiable message and the next one we can
   *  place. It exists so a run of garbage is reported as ONE break: each
   *  `gap` costs a keyframe request, and an IDR is the largest frame on
   *  the thinnest pipe. */
  resyncing: boolean
}

export function createChunkFraming(): ChunkFramingState {
  return {
    partials: new Map(),
    lastSeq: null,
    gaps: 0,
    discarded: 0,
    stragglers: 0,
    resyncing: false,
  }
}

export interface ChunkFramingResult {
  /** A COMPLETE frame's payload bytes, or null when this message did not
   *  complete one. */
  payload: Uint8Array | null
  /** True when this message revealed that a frame can no longer be
   *  completed — equivalently, exactly when it made `gaps` grow. The
   *  caller hands `abandoned` to the frame order, which says whether a
   *  keyframe is to be requested (FR-148 P4b-6).
   *  Reported ONCE per message, not once per discarded message or per
   *  abandoned frame, so a long loss doesn't look like a burst of
   *  independent failures — each `gap` costs a keyframe request, and an
   *  IDR is the largest frame on the thinnest pipe. */
  gap: boolean
  /** FR-148 P4b-5a — on a message that completed a frame, whether that frame
   *  is a key frame, read from its record's header as the supersede rule
   *  reads it; absent on every message that completed none. The worker counts
   *  the key frames it completes whole by it, per channel, for the agent's
   *  `path delivery` line. */
  key?: boolean
  /** FR-148 P4b-6 — on a message that completed a frame, as `key`: whether it
   *  is discardable (bit 1 of its flags; a key frame never is), its
   *  `frame_seq`, and how many messages it came in. The frame order reads the
   *  first two; the third is what the worker counts if the order drops the
   *  frame as late. */
  discardable?: boolean
  seq?: number
  chunks?: number
  /** FR-148 P4b-6 — on a message that raised `gap`, the partial frames it
   *  abandoned, in the order they began. Empty when it abandoned none it
   *  could name: an unclassifiable message that found nothing in flight. */
  abandoned?: AbandonedFrame[]
}

/** FR-148 P4b-6 — a partial frame abandoned, as the frame order reads it
 *  (its rule 5: a referenced frame lost is a gap, a discardable one is not). */
export interface AbandonedFrame {
  seq: number
  /** Its first chunk came, so its record's header, and the flags in it, did. */
  header: boolean
  /** Bit 1 of those flags, on a frame that is no key frame; false when the
   *  header never came. */
  discardable: boolean
  /** How many of its messages came. */
  chunks: number
}

/** How far back a `frame_seq` may be and still count as a late chunk of a
 *  frame we have moved past, rather than the start of a new stream.
 *
 *  ⚠️ Bounded on purpose. "Older than what we have" is the natural rule,
 *  but an UNBOUNDED version deadlocks the moment the sender's counter
 *  restarts (a fresh send task begins again at 1): every subsequent frame
 *  would look ancient, be straggled, and the picture would stop for good
 *  with no gap reported and nothing in the logs. A window turns that
 *  failure into a single resync. 64 frames is ~1 s of video at 60 fps —
 *  far beyond any plausible reordering, far below a counter restart.
 *  The frame order reads a whole frame late by the same window (FR-148
 *  P4b-6). */
export const STRAGGLER_WINDOW = 64

/** Wrap-safe "`a` is newer than `b`". The agent advances `frame_seq` with
 *  `wrapping_add`, so 0 legitimately follows 0xffffffff — a plain `>`
 *  would read that wrap as a jump backwards. The frame order compares by it
 *  too (FR-148 P4b-6). */
export function isNewer(a: number, b: number): boolean {
  return ((a - b) >>> 0) > 0 && ((a - b) >>> 0) < 0x80000000
}

/** Wrap-safe "`seq` belongs to a frame we have already moved past, and
 *  recently enough that reordering explains it".
 *
 *  ⚠️ Includes `back === 0`, i.e. a late chunk of the frame we JUST
 *  completed. Stage A needed `back > 0` because a live frame and
 *  `lastSeq` shared one variable, so equality was the normal mid-frame
 *  case; here a live frame has its own entry in `partials` and this test
 *  is only reached when there is none — so equality can only mean "that
 *  frame is already gone". Without it, a re-delivered chunk of a
 *  delivered frame starts assembling it again, and the next real frame
 *  then evicts a ghost. */
function isStraggler(seq: number, lastSeq: number | null): boolean {
  if (lastSeq === null) return false
  return ((lastSeq - seq) >>> 0) <= STRAGGLER_WINDOW
}

/** Concatenate a completed frame's slots into one buffer. */
function assemble(p: PartialFrame): Uint8Array {
  const out = new Uint8Array(p.bytes)
  let at = 0
  for (const slot of p.slots) {
    if (slot === null) continue
    out.set(slot, at)
    at += slot.length
  }
  return out
}

/**
 * Validate and place one framed DataChannel message.
 *
 * Returns the COMPLETE frame when this message finished one, or `null`
 * otherwise; `gap` is set when a frame was abandoned.
 */
export function stripChunkPrefix(
  st: ChunkFramingState,
  bytes: Uint8Array,
): ChunkFramingResult {
  // A message too short to carry a prefix cannot be classified at all —
  // treat it as a break rather than guessing, since the alternative is
  // reading `chunk_idx` out of frame payload bytes.
  if (bytes.byteLength < CHUNK_HEADER_BYTES) {
    return abandonAll(st)
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, CHUNK_HEADER_BYTES)
  const seq = view.getUint32(0, true)
  const idx = view.getUint16(4, true)
  const count = view.getUint16(6, true)
  const payload = bytes.subarray(CHUNK_HEADER_BYTES)

  // `chunk_count` of zero is out of spec: the agent floors it at one so
  // that even a zero-length frame is announced as one chunk.
  if (count === 0 || idx >= count) {
    return abandonAll(st)
  }

  // ⚠️ A STRAGGLER: a chunk of a frame we have already completed or
  // abandoned. Under stage A's ordered channel this cannot happen; under
  // an unordered one it is routine. Treating it as a gap would let a late
  // chunk of an already-lost frame destroy the HEALTHY frame after it,
  // and that cascades — every dropped frame costs an IDR.
  if (!st.partials.has(seq) && isStraggler(seq, st.lastSeq)) {
    st.stragglers++
    return { payload: null, gap: false }
  }

  let partial = st.partials.get(seq)
  if (partial === undefined) {
    // Evict before inserting, so the map never exceeds its bound. The
    // oldest INSERTED entry goes: it has been waiting longest and is the
    // least likely to still complete.
    const evicted: AbandonedFrame[] = []
    while (st.partials.size >= MAX_PARTIAL_FRAMES) {
      const oldest = st.partials.entries().next()
      if (oldest.done) break
      st.partials.delete(oldest.value[0])
      evicted.push(abandonedFrame(oldest.value[0], oldest.value[1]))
    }
    partial = { slots: new Array(count).fill(null), filled: 0, bytes: 0 }
    st.partials.set(seq, partial)
    if (evicted.length > 0) {
      st.gaps++
      // The evicted frame is unrecoverable, but THIS one is still live —
      // report the loss and keep assembling, because dropping the new
      // frame too would turn one lost frame into two.
      placeChunk(st, partial, idx, payload)
      const done = finish(st, seq, partial)
      return { ...done, gap: true, abandoned: [...evicted, ...(done.abandoned ?? [])] }
    }
  } else if (partial.slots.length !== count) {
    // The same seq announcing a different chunk_count is not a frame we
    // can trust; two different frames are colliding on one sequence
    // number, and guessing which is right would splice their bytes.
    // The frame is written off: what we held of it never reaches the
    // decoder and the next frame is a delta against it, so the caller is
    // told, as on an eviction — not only the counter.
    st.partials.delete(seq)
    st.lastSeq = seq
    st.gaps++
    return { payload: null, gap: true, abandoned: [abandonedFrame(seq, partial)] }
  }

  if (partial.slots[idx] !== null) {
    // A duplicate slot: harmless under an unreliable channel, and not a
    // reason to touch the frame.
    st.stragglers++
    return { payload: null, gap: false }
  }
  placeChunk(st, partial, idx, payload)
  return finish(st, seq, partial)
}

function placeChunk(
  st: ChunkFramingState,
  p: PartialFrame,
  idx: number,
  payload: Uint8Array,
): void {
  // Any message we can place ends the break episode: `resyncing` means
  // "we could not classify the last one", not "a frame was lost".
  st.resyncing = false
  p.slots[idx] = payload
  p.filled++
  p.bytes += payload.length
}

/** Emit `seq` if it is now complete, abandoning any OLDER partials — they
 *  can no longer be delivered in order, and the codec's delta chain is
 *  broken past them regardless. `gap` is set when anything was abandoned:
 *  `seq` is about to reach the decoder as a delta against a frame that
 *  will never arrive, and only the caller can ask for the IDR that repairs
 *  that. This is the ONE place the completion path's flag comes from —
 *  a `false` written at the call site is how it went unreported for eight
 *  weeks (header, "`gap` IS the counter").
 *
 *  When `seq` is a KEY frame, nothing it overtook is lost: it needs no frame
 *  before it, so the older partials are stragglers and `gap` stays false
 *  (FR-148 P4b-2). The frame is named a key frame or not in `key` (FR-148
 *  P4b-5a), and discardable or not in `discardable`, with its `seq` and
 *  `chunks`; what it abandoned is named in `abandoned` (FR-148 P4b-6). */
function finish(
  st: ChunkFramingState,
  seq: number,
  partial: PartialFrame,
): ChunkFramingResult {
  if (partial.filled < partial.slots.length) return { payload: null, gap: false }
  const out = assemble(partial)
  st.partials.delete(seq)
  const { key, discardable } = recordFlags(out)
  const abandoned: AbandonedFrame[] = []
  for (const [older, held] of [...st.partials]) {
    if (!isNewer(older, seq)) {
      st.partials.delete(older)
      if (key) {
        st.stragglers += held.filled
      } else {
        st.gaps++
        abandoned.push(abandonedFrame(older, held))
      }
    }
  }
  st.lastSeq = seq
  const done = { payload: out, key, discardable, seq, chunks: partial.slots.length }
  return abandoned.length > 0 ? { ...done, gap: true, abandoned } : { ...done, gap: false }
}

/** A record's flags: bit 0 of byte 4, the flags byte of the 13-byte header
 *  the agent's `frame_video_bytes` writes, says key frame, as its
 *  `video_bytes_is_keyframe` reads it; bit 1 says discardable, nothing
 *  predicts from it (FR-148 P4b-6), on a frame that is no key frame. A record
 *  too short for a header is neither. */
function recordFlags(record: Uint8Array): { key: boolean; discardable: boolean } {
  if (record.length <= 4) return { key: false, discardable: false }
  const key = (record[4] & 0x01) !== 0
  return { key, discardable: !key && (record[4] & 0x02) !== 0 }
}

/** A partial frame as it is abandoned: its flags are known when its first
 *  chunk, which carries the record's header, came. */
function abandonedFrame(seq: number, p: PartialFrame): AbandonedFrame {
  const first = p.slots[0]
  if (!first || first.length <= 4) return { seq, header: false, discardable: false, chunks: p.filled }
  return { seq, header: true, discardable: recordFlags(first).discardable, chunks: p.filled }
}

/** An unclassifiable message: nothing in flight can be trusted.
 *
 *  Reported ONCE per break episode. A run of garbage is one loss, not
 *  one per message: each `gap` costs a keyframe request, and an IDR is
 *  the largest frame on the thinnest pipe — reporting per message would
 *  answer a burst of loss with a burst of the most expensive frames
 *  there are, on the link least able to carry them. */
function abandonAll(st: ChunkFramingState): ChunkFramingResult {
  const firstBreak = !st.resyncing
  st.resyncing = true
  const abandoned = [...st.partials].map(([seq, p]) => abandonedFrame(seq, p))
  st.partials.clear()
  if (firstBreak) {
    st.gaps++
    return { payload: null, gap: true, abandoned }
  }
  st.discarded++
  return { payload: null, gap: false }
}

/** FR-148 P4b-6 step 6b — the decode path restarts in place, and every frame
 *  still partial is written off: it would reach a new decoder that never saw
 *  what it predicts from, and the restart asks for a key frame itself. Its
 *  chunks count as stragglers, moved past as when a key frame overtakes them,
 *  and no gap is raised. `lastSeq` moves up to the newest frame written off,
 *  so its late chunks are stragglers too, not the start of a frame that can
 *  never complete. */
export function dropPartials(st: ChunkFramingState): void {
  for (const [seq, p] of st.partials) {
    st.stragglers += p.filled
    if (st.lastSeq === null || isNewer(seq, st.lastSeq)) st.lastSeq = seq
  }
  st.partials.clear()
}
