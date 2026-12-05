// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-135 R17 — CPU frame buffers that come back: the SYSTEM-context DXGI arm
//! copies each frame it reads through the COPY queue into one of these, and the
//! buffer returns to its pool when the last clone of the frame is dropped, as a
//! [`super::gpu_frame::TexturePool`] texture does.
//!
//! A frame of 3840×2160 is 33 MB. A new one each frame costs the allocation and
//! the first touch of every page (S2b part 4 measured 1.16 to 1.7 ms of the
//! readback's CPU time). A pool holds about as many buffers as frames are in
//! flight (one being encoded, the pump's keepalive copy, one being captured,
//! and on a staged session one waiting in the stage's slot), keeps at most
//! [`POOL_KEEP`] free, and empties when the frame's size changes.
//!
//! `Map`'s frames keep their own buffer, `FrameData::Cpu`: only the COPY
//! queue's frames come from here, as `FrameData::Pooled`.

use std::sync::{Arc, Mutex, MutexGuard, Weak};

/// The most free buffers a pool keeps: about 100 MB at 3840×2160.
pub(crate) const POOL_KEEP: usize = 3;

#[derive(Default)]
struct Shared {
    /// The length of the buffers the pool hands out now.
    len: usize,
    free: Vec<Vec<u8>>,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// Buffers of one length, handed out to be filled and taken back when their
/// frame is gone. Owned by the backend that fills them; a frame holds only a
/// weak link, so a frame that outlives its pool frees its buffer.
#[derive(Default)]
pub(crate) struct BytePool {
    shared: Arc<Mutex<Shared>>,
}

impl BytePool {
    /// A buffer of `len` bytes to fill: a free one of that length, or a new one.
    /// A length the pool has not been handing out empties it first. Its bytes are
    /// whatever its last frame left: the caller writes every one of them.
    pub(crate) fn take(&self, len: usize) -> Vec<u8> {
        let mut shared = lock(&self.shared);
        if shared.len != len {
            shared.free.clear();
            shared.len = len;
        }
        shared.free.pop().unwrap_or_else(|| vec![0u8; len])
    }

    /// `bytes`, filled, as a frame's buffer. It comes back here when the last
    /// clone of the frame is dropped, if the pool still hands out that length
    /// and keeps fewer than [`POOL_KEEP`] free.
    pub(crate) fn frame(&self, bytes: Vec<u8>) -> PooledBytes {
        PooledBytes(Arc::new(Inner {
            bytes,
            pool: Arc::downgrade(&self.shared),
        }))
    }

    #[cfg(test)]
    pub(crate) fn free_count(&self) -> usize {
        lock(&self.shared).free.len()
    }
}

struct Inner {
    bytes: Vec<u8>,
    pool: Weak<Mutex<Shared>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let Some(shared) = self.pool.upgrade() else {
            return;
        };
        let mut shared = lock(&shared);
        if !self.bytes.is_empty() && self.bytes.len() == shared.len && shared.free.len() < POOL_KEEP
        {
            shared.free.push(std::mem::take(&mut self.bytes));
        }
    }
}

/// A frame's bytes in a buffer of a [`BytePool`]. A clone is another holder of
/// the same buffer.
#[derive(Clone)]
pub struct PooledBytes(Arc<Inner>);

impl PooledBytes {
    pub fn bytes(&self) -> &[u8] {
        &self.0.bytes
    }

    /// The bytes as a buffer of their own: taken when this is the frame's last
    /// holder (the pool then gets nothing back from this frame and makes a new
    /// buffer at a later one, what `Map` pays every frame), copied otherwise.
    pub fn into_vec(self) -> Vec<u8> {
        match Arc::try_unwrap(self.0) {
            Ok(mut inner) => std::mem::take(&mut inner.bytes),
            Err(shared) => shared.bytes.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEN: usize = 64 * 4 * 8;

    fn filled(pool: &BytePool, len: usize, value: u8) -> PooledBytes {
        let mut bytes = pool.take(len);
        bytes.fill(value);
        pool.frame(bytes)
    }

    /// Red first: a dropped frame's buffer goes back to its pool, and the next
    /// take hands out that same buffer. A clone keeps it until the last one
    /// drops.
    #[test]
    fn a_dropped_frame_s_buffer_returns_to_its_pool() {
        let pool = BytePool::default();
        let frame = filled(&pool, LEN, 7);
        let at = frame.bytes().as_ptr();
        let clone = frame.clone();
        drop(frame);
        assert_eq!(pool.free_count(), 0, "a clone still holds it");
        assert_eq!(clone.bytes()[LEN - 1], 7);
        drop(clone);
        assert_eq!(pool.free_count(), 1);
        let again = pool.take(LEN);
        assert_eq!(again.as_ptr(), at, "the same buffer, not a new one");
        assert_eq!(pool.free_count(), 0);
    }

    /// Red first: the pool keeps at most `POOL_KEEP` free buffers, however many
    /// frames were in flight.
    #[test]
    fn the_pool_keeps_at_most_its_bound() {
        let pool = BytePool::default();
        let frames: Vec<_> = (0..POOL_KEEP + 4)
            .map(|i| filled(&pool, LEN, i as u8))
            .collect();
        drop(frames);
        assert_eq!(pool.free_count(), POOL_KEEP);
    }

    /// Red first: a new size empties the pool, and a frame of the old size that
    /// drops afterwards does not come back.
    #[test]
    fn a_size_change_empties_the_pool_and_refuses_the_old_size() {
        let pool = BytePool::default();
        drop(filled(&pool, LEN, 1));
        let held = filled(&pool, LEN, 2);
        assert_eq!(pool.free_count(), 0);
        drop(filled(&pool, LEN, 3));
        assert_eq!(pool.free_count(), 1);
        let bigger = pool.take(LEN * 2);
        assert_eq!(bigger.len(), LEN * 2);
        assert_eq!(pool.free_count(), 0, "the old size was let go");
        drop(held);
        assert_eq!(
            pool.free_count(),
            0,
            "a frame of the old size is not taken back"
        );
        drop(pool.frame(bigger));
        assert_eq!(pool.free_count(), 1);
    }

    /// A frame that outlives its pool frees its buffer, and its bytes stay
    /// readable until then.
    #[test]
    fn a_frame_outlives_its_pool() {
        let pool = BytePool::default();
        let frame = filled(&pool, LEN, 9);
        drop(pool);
        assert_eq!(frame.bytes()[0], 9);
        drop(frame);
    }

    /// `into_vec` takes the buffer from the last holder and copies it for any
    /// other; the pool gets back only what was not taken.
    #[test]
    fn into_vec_takes_from_the_last_holder_and_copies_otherwise() {
        let pool = BytePool::default();
        let frame = filled(&pool, LEN, 4);
        let at = frame.bytes().as_ptr();
        let taken = frame.into_vec();
        assert_eq!(taken.as_ptr(), at);
        assert_eq!(pool.free_count(), 0, "a taken buffer does not come back");

        let frame = filled(&pool, LEN, 5);
        let clone = frame.clone();
        let copied = frame.into_vec();
        assert_ne!(copied.as_ptr(), clone.bytes().as_ptr());
        assert_eq!(copied, clone.bytes());
        drop(clone);
        assert_eq!(pool.free_count(), 1);
    }
}
