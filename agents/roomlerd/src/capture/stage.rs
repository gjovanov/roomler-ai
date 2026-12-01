// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R4b (§6.2) — the capture stage.
//!
//! This first part is S16's read (§8.2): what a recycled CPU buffer would save
//! the readback the stage wraps, measured before a pool is written.

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    /// Mean, p50 and p95 of a set of samples, in ms.
    fn summary(samples: &mut [Duration]) -> (f64, f64, f64) {
        samples.sort_unstable();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let mean = samples.iter().map(|d| ms(*d)).sum::<f64>() / samples.len() as f64;
        let at = |q: f64| {
            ms(samples[((q * samples.len() as f64).ceil() as usize).clamp(1, samples.len()) - 1])
        };
        (mean, at(0.50), at(0.95))
    }

    /// FR-135 S16 (§8.2) — does a recycled CPU buffer save 0.5 ms or more of a
    /// 2880×1800 readback?
    ///
    /// The copy is the DXGI-direct CPU path's (`system_context/dxgi_direct.rs`,
    /// the BGRA arm of `capture_frame`): a `vec![0u8; stride * h]` per frame,
    /// then one `copy_nonoverlapping` per row from the mapped staging texture,
    /// whose rows lie `RowPitch` apart. Here the mapped texture is a heap buffer
    /// with a padded pitch, touched before the first frame as a mapped texture
    /// is. Arm (a) allocates per frame as the backend does, and then drops the
    /// frame, which the pump does on its own thread later; arm (b) copies into a
    /// buffer it keeps. The arms take turns, 600 frames each after a warm-up, on
    /// this one thread. What it does not time: the `CopyResource` and the `Map`,
    /// the same on both arms.
    #[test]
    #[ignore = "a measurement for a person to read (FR-135 S16), not a CI gate"]
    fn s16_a_recycled_readback_buffer_against_a_fresh_one() {
        const W: usize = 2880;
        const H: usize = 1800;
        const STRIDE: usize = W * 4;
        // `RowPitch` as a driver that pads a row to 512 bytes gives it.
        const PITCH: usize = 11_776;
        const FRAMES: usize = 600;
        const WARM: usize = 20;

        let mapped = vec![0x5Au8; PITCH * H];
        let copy_rows = |dst: &mut [u8]| {
            assert!(dst.len() >= STRIDE * H);
            // SAFETY: `mapped` holds PITCH * H bytes and `dst` STRIDE * H, and
            // each row copies STRIDE <= PITCH bytes, as the backend's does.
            unsafe {
                for y in 0..H {
                    std::ptr::copy_nonoverlapping(
                        mapped.as_ptr().add(y * PITCH),
                        dst.as_mut_ptr().add(y * STRIDE),
                        STRIDE,
                    );
                }
            }
        };
        let mut kept = vec![0u8; STRIDE * H];

        let (mut fresh, mut fresh_drop, mut recycled) = (Vec::new(), Vec::new(), Vec::new());
        let started = Instant::now();
        for i in 0..2 * (WARM + FRAMES) {
            let record = i >= 2 * WARM;
            if i % 2 == 0 {
                let t = Instant::now();
                let mut bytes = vec![0u8; STRIDE * H];
                copy_rows(&mut bytes);
                let frame = std::hint::black_box(bytes);
                let copied = t.elapsed();
                let t = Instant::now();
                drop(frame);
                let dropped = t.elapsed();
                if record {
                    fresh.push(copied);
                    fresh_drop.push(dropped);
                }
            } else {
                let t = Instant::now();
                copy_rows(&mut kept);
                std::hint::black_box(&kept);
                if record {
                    recycled.push(t.elapsed());
                }
            }
        }
        let took = started.elapsed();

        let (fm, f50, f95) = summary(&mut fresh);
        let (dm, d50, d95) = summary(&mut fresh_drop);
        let (rm, r50, r95) = summary(&mut recycled);
        println!(
            "S16 os={} frames_per_arm={FRAMES} pitch={PITCH} took_s={:.1}",
            std::env::consts::OS,
            took.as_secs_f64()
        );
        println!("S16 fresh    alloc+copy mean={fm:.3} p50={f50:.3} p95={f95:.3} ms");
        println!("S16 fresh    drop       mean={dm:.3} p50={d50:.3} p95={d95:.3} ms");
        println!("S16 recycled copy       mean={rm:.3} p50={r50:.3} p95={r95:.3} ms");
        println!(
            "S16 saved on the capture thread: mean={:.3} p50={:.3} ms; with the drop: mean={:.3} ms",
            fm - rm,
            f50 - r50,
            fm + dm - rm
        );
    }
}
