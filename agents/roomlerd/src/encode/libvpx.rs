// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! VP9 profile 1 (8-bit 4:4:4) software encoder via libvpx.
//!
//! This is the encoder side of Phase Y (VP9 4:4:4 over RTCDataChannel),
//! see `docs/encoders.md`. Sits alongside the existing MF + openh264
//! cascade — the agent's caps probe decides which to advertise based on
//! browser support + host CPU budget. Output frames are length-prefixed
//! and shipped over a `video-bytes` DataChannel rather than a WebRTC
//! video track, which is what makes 4:4:4 actually reachable in the
//! browser (Chrome's WebRTC video pipeline forces 4:2:0 across every
//! codec; WebCodecs `VideoDecoder` doesn't).
//!
//! Choices that match RustDesk's production setup:
//!   - VP9 profile 1, 8-bit 4:4:4 (codec string `vp09.01.10.08`)
//!   - `tune=screen-content` for desktop content
//!   - `cpu-used` defaults to 6, env-overridable via
//!     `ROOMLERD_VP9_CPU_USED` in 4..=9. Was 8 (fastest) pre-rc.33;
//!     6 matches RustDesk's default and doubles the per-macroblock
//!     mode-search budget so motion frames stop falling back to
//!     SKIP/INTRA at the CBR ceiling.
//!   - `lag-in-frames=0` — zero look-ahead, real-time priority
//!   - `kf-max-dist=∞` — periodic IDR disabled (rc.33). The 8 s
//!     periodic IDR competed with motion-frame bit budget; we now
//!     rely on `rc:vp9.request_keyframe` from the viewer + libvpx's
//!     internal scene-change detection (built into the screen-content
//!     tune). Matches RustDesk's pattern.
//!
//! Bound directly against `env_libvpx_sys` (raw FFI). The `vpx-encode`
//! 0.6 wrapper hardcoded `VPX_IMG_FMT_I420` in encode() and exposed no
//! `g_profile` setter, so profile-1 output was unreachable through it
//! — see the libvpx-FFI appendix in `docs/encoders.md`. Talking to libvpx
//! directly costs ~150 LOC of unsafe but lets us configure profile + I444
//! input + zero look-ahead + screen-content tuning, all of which matter
//! for correctness here.
//!
//! BGRA→I444 colour conversion uses `dcv_color_primitives` for AVX2
//! SIMD on x86_64. Without it the conversion is the bottleneck at
//! 1080p+.

#![cfg(feature = "vp9-444")]

use crate::capture::{Frame, PixelFormat};
use crate::encode::{EncodedPacket, VideoEncoder};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use std::os::raw::{c_int, c_uint};
use std::sync::Arc;
use tunnel_core::env::node_env;
use vpx_sys as vpx;

/// Initial bitrate target before any back-channel feedback. The
/// resolution-aware ceiling now lives in the VP9-444 pump (peer.rs):
/// it calls `set_bitrate(encode::initial_bitrate_for_fps(w, h, fps) *
/// quality_factor)` after every encoder rebuild so the encoder runs
/// at e.g. 25–30 Mbps at 4K Quality=High instead of the legacy 8 Mbps
/// flat cap. This constant remains as the boot-time default until the
/// first set_bitrate lands (typically the same loop iteration).
const DEFAULT_BITRATE_BPS: u32 = 8_000_000;

/// Keyframe interval in frames. 240 frames ≈ 8 s at 30 fps / 4 s at
/// 60 fps. Restored in rc.36 after the rc.33 `u32::MAX` value turned
/// out to produce visible "uncover-then-stabilise" blur on common
/// screen-content events (window maximize, app launch, Outlook open).
///
/// Why u32::MAX wasn't enough on its own (rc.33→rc.35): libvpx's
/// screen-content tune has internal scene-change detection that *can*
/// force an IDR on uncovered content, but its threshold is conservative
/// and we observed it not firing on common cases (window-restore,
/// notification toast, modal open). The post-event frame budget is
/// then spread across many deltas — each delta progressively adds
/// detail, producing the "blurry at first, sharp after a second" UX.
///
/// Restoring the periodic IDR every 240 frames is the simplest fix:
/// trades ~100 kbps of overhead for a hard quality-refresh floor.
/// Field-confirmed (the field-test host / a second field-test host, 2026-05-17).
///
/// Followup if this still leaves visible blur on rapid scene changes:
/// switch from `VPX_CBR` to `VPX_VBR` so the encoder can burst above
/// target on scene-change frames + dial in `VP9E_SET_CQ_LEVEL` for
/// content-aware QP.
const KEYFRAME_INTERVAL: u32 = 240;

/// Microsecond timebase numerator/denominator. PTS values are passed in
/// directly as microseconds.
const TIMEBASE_NUM: c_int = 1;
const TIMEBASE_DEN: c_int = 1_000_000;

/// VP9 chroma subsampling. Selects the encoder profile + the BGRA→YUV
/// conversion path + the size of the U/V plane buffers.
///
/// rc.61 — added so the operator can pick between sharpest-text
/// `Yuv444` (profile 1, default, ~1.5× bandwidth) and lower-bandwidth
/// `Yuv420` (profile 0, ~30% bandwidth saving, slight ClearType
/// softening on small text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vp9Chroma {
    /// VP9 profile 0 — horizontal+vertical 2:1 chroma subsampling. Same
    /// as WebRTC's default and what RustDesk uses by default.
    Yuv420,
    /// VP9 profile 1 — full 4:4:4 chroma. Currently the default; sharpest
    /// text rendering, needed for unaltered Windows ClearType.
    Yuv444,
}

impl Vp9Chroma {
    /// #3267 — whether `deny` names libvpx in this chroma.
    fn denied_by(self, deny: &[String]) -> bool {
        use roomler_ai_remote_control::models::ChromaFormat;
        let chroma = match self {
            Self::Yuv420 => ChromaFormat::Yuv420,
            Self::Yuv444 => ChromaFormat::Yuv444,
        };
        crate::encode::cells::cell_denied(deny, crate::encode::cells::LIBVPX_VP9, chroma)
    }

    /// libvpx `g_profile` value (0 or 1).
    pub fn vpx_profile(self) -> c_uint {
        match self {
            Self::Yuv420 => 0,
            Self::Yuv444 => 1,
        }
    }
    /// String token used in `AgentCaps::vp9_chroma` + the browser side.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yuv420 => "yuv420",
            Self::Yuv444 => "yuv444",
        }
    }
}

pub struct Vp9Encoder {
    /// libvpx encoder context. Owned + freed in Drop.
    ctx: vpx::vpx_codec_ctx_t,
    /// Cached cfg so `set_bitrate` can mutate `rc_target_bitrate` and
    /// hand it back to libvpx via `vpx_codec_enc_config_set`.
    cfg: vpx::vpx_codec_enc_cfg_t,
    width: u32,
    height: u32,
    /// Target framerate this encoder was built for. Used to derive
    /// per-packet `duration_us` (and the synthetic PTS fallback when
    /// the input frame has no monotonic timestamp). Set at
    /// construction; the pump rebuilds the encoder on fps changes.
    target_fps: u32,
    /// Chroma format this encoder was built for. Drives plane sizing,
    /// BGRA→YUV conversion path, and the `img.fmt` / chroma-shift
    /// fields populated for each `vpx_codec_encode` call.
    chroma: Vp9Chroma,
    /// Reusable YUV plane buffers — re-allocated on resolution change.
    /// Y is always W*H; U/V are W*H for 4:4:4 or (W/2)*(H/2) for 4:2:0.
    /// Kept around between frames so steady-state encoding doesn't
    /// pressure the allocator.
    y_plane: Vec<u8>,
    u_plane: Vec<u8>,
    v_plane: Vec<u8>,
    /// Frame counter for keyframe forcing + the encoded-packet timestamp.
    frame_idx: u64,
    /// Keyframe-on-next-encode flag, set by `request_keyframe`.
    force_keyframe: bool,
    /// Most-recent bitrate target (as set by REMB/back-channel).
    target_bitrate: u32,
    /// #3472 — the last encode's stamp: the pts handed libvpx, today's pts
    /// for that frame, and when it was handed. A frame fed again is stamped
    /// from them ([`crate::encode::charge::refed_pts`]); FR-148 D51 B4g, and
    /// a frame the pump gated is charged from them
    /// ([`crate::encode::charge::charge`]).
    last_pts: Option<crate::encode::charge::Stamp>,
    /// FR-148 P4b-6 step 6d — the pump's temporal-layer switch
    /// ([`Self::with_layering`]), read once a frame. An encoder built without
    /// one never layers.
    layering: Option<crate::encode::layering::Layering>,
    /// The switch as the last key frame found it, so the layering of every
    /// frame since: a change of the switch lands on a key frame (D5).
    layered: bool,
    /// While layered, the next frame is TL1: the key frame or a TL0 frame came
    /// last.
    tl1_next: bool,
    /// Each encode's flags asked of libvpx, and its packet's flags.
    #[cfg(test)]
    trace: Vec<(vpx::vpx_enc_frame_flags_t, vpx::vpx_codec_frame_flags_t)>,
    /// FR-148 P4b-6 step 6e — a refusing stand-in: while set, an error
    /// resilience change is refused as libvpx would refuse it.
    #[cfg(test)]
    refuse_config_set: bool,
}

// `vpx_codec_ctx_t` contains raw `*const`/`*mut` pointers into
// C-allocated state (libvpx priv struct, iface vtable, error string).
// libvpx is documented as not internally thread-safe for shared
// access, but a single encoder context owned + driven by a single
// thread is fully supported — the entire RustDesk + WebRTC stack
// uses it that way, and our media_pump task is the sole owner of
// the `Vp9Encoder` instance from `encoder_dims` rebuild to drop.
// Safe to assert Send under that ownership invariant.
//
// Sync is intentionally NOT impl'd — libvpx mutates internal state
// on every encode() call, so concurrent shared-reference access
// would race. The pump's exclusive `&mut self` access prevents
// that automatically.
unsafe impl Send for Vp9Encoder {}

impl Vp9Encoder {
    /// Construct at the default 30 fps target + Yuv444 chroma (current
    /// default). Kept for tests and any caller that doesn't have an
    /// fps / chroma in scope.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        Self::new_with_fps_chroma(width, height, 30, Vp9Chroma::Yuv444)
    }

    /// Construct with an explicit target framerate. Defaults chroma to
    /// `Yuv444` (pre-rc.61 behaviour). Caller in `peer.rs` resolves
    /// chroma from env + handshake and uses [`new_with_fps_chroma`].
    pub fn new_with_fps(width: u32, height: u32, target_fps: u32) -> Result<Self> {
        Self::new_with_fps_chroma(width, height, target_fps, Vp9Chroma::Yuv444)
    }

    /// Construct with an explicit target framerate AND chroma format.
    /// rc.61 — the chroma param is new; it picks libvpx profile 0
    /// (`Yuv420`) or 1 (`Yuv444`) and drives the U/V plane sizing.
    pub fn new_with_fps_chroma(
        width: u32,
        height: u32,
        target_fps: u32,
        chroma: Vp9Chroma,
    ) -> Result<Self> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("vp9-444: require non-zero, even dimensions, got {width}x{height}");
        }
        // #3267 — software, but a cell like any other: if an open of it ended
        // the probe's child it would end the daemon's session too.
        if chroma.denied_by(&crate::encode::cells::denied_cells()) {
            bail!(
                "{}:{} is on the device denylist",
                crate::encode::cells::LIBVPX_VP9,
                chroma.as_str()
            );
        }
        let target_fps = target_fps.clamp(1, 240);

        // SAFETY: libvpx public API. We hold no aliasing references to
        // the cfg / ctx during these calls, the iface pointer is
        // returned by libvpx and lives for the process lifetime, and
        // we check every return code.
        //
        // `vpx_codec_enc_cfg_t` contains `g_bit_depth: vpx_bit_depth_t`
        // which is an enum with no 0 variant (starts at VPX_BITS_8 = 8),
        // so `mem::zeroed()` would produce an invalid niche and panic
        // under the rustc 1.95 invalid-value-in-niche check. Use
        // MaybeUninit and let `vpx_codec_enc_config_default` write the
        // whole struct before we treat any fields as initialised.
        let iface = unsafe { vpx::vpx_codec_vp9_cx() };
        if iface.is_null() {
            bail!("vp9-444: vpx_codec_vp9_cx() returned null — libvpx VP9 codec not linked");
        }
        let mut cfg_uninit = std::mem::MaybeUninit::<vpx::vpx_codec_enc_cfg_t>::uninit();
        let err = unsafe { vpx::vpx_codec_enc_config_default(iface, cfg_uninit.as_mut_ptr(), 0) };
        if err != vpx::VPX_CODEC_OK {
            bail!("vp9-444: vpx_codec_enc_config_default failed: {err:?}");
        }
        // SAFETY: vpx_codec_enc_config_default returned OK, which by
        // libvpx's contract means it fully initialised the cfg struct.
        let mut cfg: vpx::vpx_codec_enc_cfg_t = unsafe { cfg_uninit.assume_init() };

        // VP9 profile selects the chroma format the encoder accepts +
        // emits. Profile 0 = 8-bit 4:2:0, Profile 1 = 8-bit 4:4:4.
        // Browser's `VideoDecoder` MUST be configured with the matching
        // codec string (`vp09.00.10.08` vs `vp09.01.10.08`); a mismatch
        // leaves the canvas blank. rc.61 — picked from the `chroma`
        // parameter (env-var-driven via `peer.rs::vp9_chroma_from_env`).
        cfg.g_profile = chroma.vpx_profile();
        cfg.g_w = width as c_uint;
        cfg.g_h = height as c_uint;
        cfg.g_timebase = vpx::vpx_rational {
            num: TIMEBASE_NUM,
            den: TIMEBASE_DEN,
        };
        cfg.rc_target_bitrate = DEFAULT_BITRATE_BPS / 1000; // libvpx wants kbps
        // rc.42 — rate-control mode env-var opt-in. Default stays CBR
        // (pre-rc.42 behaviour); ROOMLERD_VP9_RC_MODE=vbr lets the
        // encoder burst on scene changes at the cost of a spikier
        // bitrate envelope. Plan rc.43 flips the default after one
        // cycle of field data. See [[plan]] cycle 1.1.
        let rc_mode = rc_mode_from_env();
        cfg.rc_end_usage = rc_mode;
        cfg.g_pass = vpx::vpx_enc_pass::VPX_RC_ONE_PASS;
        cfg.g_lag_in_frames = 0;
        cfg.g_threads = num_cpus_for_encode();
        cfg.g_error_resilient = 0;
        cfg.g_bit_depth = vpx::vpx_bit_depth::VPX_BITS_8;
        cfg.g_input_bit_depth = 8;
        // rc.234 — periodic IDRs are OFF by default. The rc.171 theory was
        // that a short periodic IDR (~3 s) "re-sharpens" screen-content text;
        // the field showed the exact inverse (2026-07-25, DEVBOX viewing
        // WINHOST-A/REGAL: "text blurs every ~3 s then stabilizes"): under the
        // rate cap each periodic keyframe QP-starves and IS the blur event,
        // while the deltas are what progressively re-sharpen static text.
        // The reliable SCTP DataChannel needs no periodic IDRs — first frame,
        // late join, and resync are all ON-DEMAND (`request_keyframe` is
        // synchronous on libvpx). `ROOMLERD_VP9_KF_SECONDS=<1..60>`
        // restores a periodic cadence for operators who prefer the old
        // behaviour (rc.38/rc.171 history in git).
        match kf_seconds_from_env() {
            Some(kf_seconds) => {
                cfg.kf_mode = vpx::vpx_kf_mode::VPX_KF_AUTO;
                cfg.kf_min_dist = 0;
                // Knob cap ~60 s (the old 240-frame KEYFRAME_INTERVAL stays
                // as a sanity floor in case target_fps is somehow zero).
                let kf_cap = target_fps.saturating_mul(60).max(KEYFRAME_INTERVAL);
                cfg.kf_max_dist = target_fps.saturating_mul(kf_seconds).clamp(60, kf_cap);
            }
            None => {
                cfg.kf_mode = vpx::vpx_kf_mode::VPX_KF_DISABLED;
                cfg.kf_min_dist = 0;
                cfg.kf_max_dist = 0;
            }
        }
        // Real-time-friendly buffer sizing: 1s buffer at target bitrate
        // with a 0.5s initial / optimal floor. Matches RustDesk's defaults.
        cfg.rc_buf_sz = 1000;
        cfg.rc_buf_initial_sz = 500;
        cfg.rc_buf_optimal_sz = 600;
        cfg.rc_dropframe_thresh = 0;
        // RustDesk-aligned (rc.33): permissive undershoot, tight overshoot,
        // full QP range. Pre-rc.33 the 50/50 + max_q=56 combo forced libvpx
        // to drop *frames* once it hit the buffer ceiling under motion (it
        // couldn't raise QP past 56). Allowing the encoder to ride QP up
        // to 63 trades a momentary text-softness for a continuous frame
        // cadence — RustDesk's failure mode, materially smoother on
        // window-drag motion at 4K than our pre-rc.33 stutter mode.
        cfg.rc_undershoot_pct = 95;
        // rc.42 — VBR mode wants more overshoot headroom so scene-change
        // frames can splurge. CBR keeps the tight 25 % overshoot from
        // rc.33. Both modes share the same permissive 95 % undershoot
        // (idle frames go small no matter what).
        cfg.rc_overshoot_pct = if rc_mode == vpx::vpx_rc_mode::VPX_VBR {
            50
        } else {
            25
        };
        cfg.rc_min_quantizer = 0;
        cfg.rc_max_quantizer = 63;

        let mut ctx: vpx::vpx_codec_ctx_t = unsafe { std::mem::zeroed() };
        let init_err = unsafe {
            vpx::vpx_codec_enc_init_ver(
                &mut ctx,
                iface,
                &cfg,
                0,
                vpx::VPX_ENCODER_ABI_VERSION as c_int,
            )
        };
        if init_err != vpx::VPX_CODEC_OK {
            bail!("vp9-444: vpx_codec_enc_init_ver failed: {init_err:?}");
        }

        // Apply VP9 controls that have no Config-struct equivalent.
        // Failure here is non-fatal but logged — we'd rather encode
        // sub-optimally than refuse to start.
        // Plane allocation. Y is always full-resolution W×H. U/V are
        // full-resolution for 4:4:4, quarter-resolution for 4:2:0
        // (horizontal+vertical 2:1 subsampling). For odd W/H we round
        // UP via integer division on `(W+1)/2 * (H+1)/2` so we don't
        // underrun on a (theoretically possible) odd-dim probe.
        let y_plane_size = (width as usize) * (height as usize);
        let uv_plane_size = match chroma {
            Vp9Chroma::Yuv444 => y_plane_size,
            Vp9Chroma::Yuv420 => {
                let cw = (width as usize).div_ceil(2);
                let ch = (height as usize).div_ceil(2);
                cw * ch
            }
        };
        let mut enc = Self {
            ctx,
            cfg,
            width,
            height,
            target_fps,
            chroma,
            y_plane: vec![0; y_plane_size],
            u_plane: vec![0; uv_plane_size],
            v_plane: vec![0; uv_plane_size],
            frame_idx: 0,
            force_keyframe: true, // first frame is always keyframe
            target_bitrate: DEFAULT_BITRATE_BPS,
            last_pts: None,
            layering: None,
            layered: false,
            tl1_next: false,
            #[cfg(test)]
            trace: Vec::new(),
            #[cfg(test)]
            refuse_config_set: false,
        };
        enc.apply_screen_content_controls();
        Ok(enc)
    }

    /// FR-148 P4b-6 step 6d — this encoder takes `layering` as its
    /// temporal-layer switch. While the switch is on, frames alternate TL0 and
    /// TL1 from a key frame and each TL1 packet is discardable; a change of the
    /// switch lands on a key frame. The VP9 pump hands every encoder it builds
    /// the same switch, so a rebuild keeps it. FR-148 P4b-6 step 6e — the
    /// encoder tells the switch it holds it, and whether it runs CBR, from the
    /// rate-control mode its build read; one that does not turns the switch
    /// off here, before its first frame.
    pub fn with_layering(mut self, layering: crate::encode::layering::Layering) -> Self {
        layering.held_by_libvpx(self.cfg.rc_end_usage == vpx::vpx_rc_mode::VPX_CBR);
        self.layering = Some(layering);
        self
    }

    /// FR-148 P4b-6 step 6d (D1) — error resilience on the layered frames
    /// only: set at the key frame where layering turns on, cleared at the one
    /// where it turns off. Without it a VP9 frame takes motion-vector
    /// candidates from the frame decoded just before it, which for a TL0 frame
    /// is the TL1 frame a decoder that drops TL1 never saw: TL0 alone then
    /// decodes differently from the frame after the first TL1, and fails soon
    /// after. Whether libvpx took the change. FR-148 P4b-6 step 6e —
    /// refused, the cached config keeps the value libvpx holds, so a later
    /// config set (a rate change) carries no refused value.
    fn set_error_resilient(&mut self, on: bool) -> bool {
        let was = self.cfg.g_error_resilient;
        self.cfg.g_error_resilient = if on {
            vpx::VPX_ERROR_RESILIENT_DEFAULT
        } else {
            0
        };
        let took = self.config_set() == vpx::VPX_CODEC_OK;
        if !took {
            self.cfg.g_error_resilient = was;
        }
        took
    }

    /// The cached config, set on libvpx. FR-148 P4b-6 step 6e — a test's
    /// refusing stand-in answers an error instead.
    fn config_set(&mut self) -> vpx::vpx_codec_err_t {
        #[cfg(test)]
        if self.refuse_config_set {
            return vpx::VPX_CODEC_INVALID_PARAM;
        }
        // SAFETY: ctx is alive; cfg is the one libvpx accepted with only
        // `g_error_resilient` changed, which is runtime-settable.
        unsafe { vpx::vpx_codec_enc_config_set(&mut self.ctx, &self.cfg) }
    }

    fn apply_screen_content_controls(&mut self) {
        // CPUUSED default 6 (RustDesk-aligned). Doubles the mode-search
        // budget per macroblock vs the pre-rc.33 default of 8, which
        // restores motion-frame quality at the cost of ~35-45% more
        // encode CPU on the encode thread. Operator escape hatch via
        // `ROOMLERD_VP9_CPU_USED` (clamped 4..=9) lets a CPU-
        // starved host roll back to 7 or 8 without a rebuild.
        let cpu_used = cpu_used_from_env();
        self.set_ctrl(
            vpx::vp8e_enc_control_id::VP8E_SET_CPUUSED as c_int,
            cpu_used,
            "VP8E_SET_CPUUSED",
        );
        // SCREEN tune disables psychovisual prep that's tuned for camera
        // content, preserves sharp text edges. The single biggest lever
        // for desktop content quality at low bitrates.
        self.set_ctrl(
            vpx::vp8e_enc_control_id::VP9E_SET_TUNE_CONTENT as c_int,
            vpx::vp9e_tune_content::VP9E_CONTENT_SCREEN as c_int,
            "VP9E_SET_TUNE_CONTENT",
        );
        // AQ off: adaptive quantization tries to spend bits on faces /
        // edges, which on a desktop screenshot mis-fires and softens
        // text. Off matches RustDesk + Chrome's screen-share defaults.
        self.set_ctrl(
            vpx::vp8e_enc_control_id::VP9E_SET_AQ_MODE as c_int,
            0 as c_uint,
            "VP9E_SET_AQ_MODE",
        );
        // Resolution-adaptive tile-columns (rc.33). At 4K width, fixing
        // log2=2 (4 tile columns / 960px each) bottlenecked deadline
        // mode encoding on the slowest tile. log2=4 (16 cols / 240px)
        // halves the per-tile width and lets encode + decode threads
        // chew through tiles in parallel. RustDesk uses the same ladder.
        let tile_cols_log2: c_int = if self.width >= 3840 {
            4
        } else if self.width >= 1920 {
            2
        } else {
            1
        };
        self.set_ctrl(
            vpx::vp8e_enc_control_id::VP9E_SET_TILE_COLUMNS as c_int,
            tile_cols_log2,
            "VP9E_SET_TILE_COLUMNS",
        );
        // Row-MT (rc.33). Parallelises encode within each tile column;
        // combined with the wider tile-column count at 4K this gives
        // ~2x encode-fps headroom on the realtime deadline. Defaulted
        // off in libvpx pre-1.7, but we ship 1.12 via env-libvpx-sys.
        self.set_ctrl(
            vpx::vp8e_enc_control_id::VP9E_SET_ROW_MT as c_int,
            1 as c_uint,
            "VP9E_SET_ROW_MT",
        );
        // Frame-parallel decoding lets the browser decoder use its
        // tile-column-level parallelism path.
        self.set_ctrl(
            vpx::vp8e_enc_control_id::VP9E_SET_FRAME_PARALLEL_DECODING as c_int,
            1 as c_uint,
            "VP9E_SET_FRAME_PARALLEL_DECODING",
        );
        // Static threshold helps idle desktop frames skip macroblocks.
        self.set_ctrl(
            vpx::vp8e_enc_control_id::VP8E_SET_STATIC_THRESHOLD as c_int,
            100 as c_uint,
            "VP8E_SET_STATIC_THRESHOLD",
        );
        // Noise sensitivity off — desktop content has no noise.
        self.set_ctrl(
            vpx::vp8e_enc_control_id::VP9E_SET_NOISE_SENSITIVITY as c_int,
            0 as c_uint,
            "VP9E_SET_NOISE_SENSITIVITY",
        );
        // FR-130 P1 — the header's colour space and range, for 4:2:0 and 4:4:4
        // alike. libvpx writes them from these two controls ONLY: `img.cs` /
        // `img.range` in `encode_sync` never reach the bitstream (libvpx
        // 1.12 `vp9_cx_iface.c:1876-1888`, `vp9_bitstream.c:1184-1187`), so
        // until FR-130 every VP9 keyframe said CS_UNKNOWN. Unset (the switch
        // off) leaves libvpx's defaults, CS_UNKNOWN at studio range: today's
        // header exactly. VP9 has no primaries or transfer field.
        if let Some(d) = crate::encode::color_desc::active() {
            let c = crate::encode::color_desc::vp9(d);
            self.set_ctrl(
                vpx::vp8e_enc_control_id::VP9E_SET_COLOR_SPACE as c_int,
                c.color_space,
                "VP9E_SET_COLOR_SPACE",
            );
            self.set_ctrl(
                vpx::vp8e_enc_control_id::VP9E_SET_COLOR_RANGE as c_int,
                c.color_range,
                "VP9E_SET_COLOR_RANGE",
            );
        }
    }

    fn set_ctrl<T: Copy>(&mut self, id: c_int, value: T, name: &'static str) {
        // SAFETY: libvpx's variadic control ABI accepts an int-sized
        // argument for every VP9 control we touch (cpuused, tune,
        // aq_mode, tile_columns, frame_parallel, static_threshold,
        // noise_sensitivity, color_space, color_range). We only ever pass
        // `c_int` or `c_uint`, both of which are int-width on every
        // supported target.
        let err = unsafe { vpx::vpx_codec_control_(&mut self.ctx, id, value) };
        if err != vpx::VPX_CODEC_OK {
            tracing::warn!(
                control = name,
                ?err,
                "vp9-444: ctrl set failed (encode will continue with default)"
            );
        }
    }

    /// Runtime cpu-used override. Used by the pump's motion-driven
    /// dynamic-cpu-used heuristic: bump from base (typically 6, env-
    /// configurable) to a faster preset (typically 8) when a
    /// scene-change spike fires, then drop back after motion subsides.
    /// Saves ~40-60 % per-frame encode time on iGPU-class hardware
    /// (the field-test host's Iris Xe is the field-validated case) where SW VP9
    /// 4:4:4 at 1920×1200 is CPU-bound to 8-12 fps with cpu-used=6.
    /// Quality drop is ~20 % per-frame, mostly invisible during motion
    /// (which is when this fires).
    pub fn set_speed(&mut self, cpu_used: c_int) {
        let clamped = cpu_used.clamp(0, 9);
        self.set_ctrl(
            vpx::vp8e_enc_control_id::VP8E_SET_CPUUSED as c_int,
            clamped,
            "VP8E_SET_CPUUSED (runtime)",
        );
    }

    /// FR-74 P3 — cap the WORST quality libvpx may pick (`rc_max_quantizer`,
    /// 0-63; 63 = q-index 255 = the libvpx default and the relay setting).
    ///
    /// Why a cap and not a mode: libvpx's one-pass CBR treats every mouse-wheel
    /// notch of a text scroll as a scene change — it resets its ambient q to
    /// the worst quality and walks it back down ~7 q-index per frame — so a
    /// choppy scroll is rendered at q 255 throughout while the encoder spends
    /// a fifth of its target (offline rounds 1-4, `fr74_p3_offline_*`; the
    /// same shape as CORPLAP-3's 8-13 Mbps at avg q 170-190 in the field).
    /// The target does not enter into it (a doubled target descends
    /// identically), VBR/CQ pin q at 255 for seconds of "debt", and cyclic
    /// refresh, overshoot and the content tune change nothing. Capping the
    /// worst quality is the one lever that bounds the damage without giving
    /// up the rest: notches sit AT the cap, a steady scroll still refines
    /// toward q 0 inside the budget, idle stays lossless, the target stays a
    /// real average bound (14.5 Mbps of 20.7 on the synthetic scroll at cap
    /// 16 vs 17 uncapped). A runtime config change; no IDR is forced.
    pub fn set_max_quantizer(&mut self, max_q: u32) {
        let max_q: c_uint = max_q.min(63);
        if self.cfg.rc_max_quantizer == max_q {
            return;
        }
        let min_q = self.cfg.rc_min_quantizer.min(max_q);
        self.cfg.rc_min_quantizer = min_q;
        self.cfg.rc_max_quantizer = max_q;
        // SAFETY: ctx is alive; cfg is the one libvpx accepted at init with
        // only the two quantizer bounds changed, which are runtime-settable.
        let err = unsafe { vpx::vpx_codec_enc_config_set(&mut self.ctx, &self.cfg) };
        if err != vpx::VPX_CODEC_OK {
            tracing::warn!(
                ?err,
                max_q,
                "vp9-444: vpx_codec_enc_config_set (max quantizer) failed"
            );
        } else {
            tracing::info!(max_q, min_q, "vp9-444: worst-quality cap applied");
        }
    }

    /// The current `rc_max_quantizer` (0-63).
    pub fn max_quantizer(&self) -> u32 {
        self.cfg.rc_max_quantizer
    }

    /// Uses `dcv_color_primitives` AVX2 path on x86_64 with SSE2
    /// fallback. In-place into `self.{y,u,v}_plane`.
    ///
    /// Convert BGRA → I444 or I420 into our reusable plane buffers,
    /// selected by `self.chroma`. Pre-rc.61 this was `bgra_to_i444`;
    /// the I420 path was added in rc.61 to support VP9 profile 0 for
    /// lower-bandwidth sessions.
    fn bgra_to_yuv(&mut self, frame: &Frame) -> Result<()> {
        if frame.width != self.width || frame.height != self.height {
            bail!(
                "vp9-444: frame dim mismatch — encoder configured {}x{}, got {}x{}",
                self.width,
                self.height,
                frame.width,
                frame.height
            );
        }
        // The SOURCE stride, not `width * 4`: a capture backend may hand us
        // padded rows (macOS IOSurfaces routinely do), and reading them at the
        // packed pitch shears the picture. The sibling backends have always
        // passed `frame.stride` through — `encode/ffmpeg/encoder.rs` and
        // `encode/mf/sync_pipeline.rs` — this one silently substituted
        // `width * 4` and was the second half of the macOS distortion.
        let src_stride = (frame.stride as usize).max((frame.width as usize) * 4);
        // Size the floor off the ACTUAL stride. The old `width * height * 4`
        // check passed on a padded buffer and then read past the last row.
        let expected = src_stride * (frame.height as usize);
        if frame.cpu().len() < expected {
            bail!(
                "vp9-444: BGRA buffer too small — need {} bytes ({}x{} at stride {}), got {}",
                expected,
                frame.width,
                frame.height,
                src_stride,
                frame.cpu().len()
            );
        }
        use dcv_color_primitives as dcv;
        let src_format = dcv::ImageFormat {
            pixel_format: dcv::PixelFormat::Bgra,
            color_space: dcv::ColorSpace::Rgb,
            num_planes: 1,
        };
        let (dst_pixfmt, uv_stride) = match self.chroma {
            Vp9Chroma::Yuv444 => (dcv::PixelFormat::I444, self.width as usize),
            Vp9Chroma::Yuv420 => (dcv::PixelFormat::I420, (self.width as usize).div_ceil(2)),
        };
        let dst_format = dcv::ImageFormat {
            pixel_format: dst_pixfmt,
            color_space: dcv::ColorSpace::Bt601,
            num_planes: 3,
        };
        let src_buffers: &[&[u8]] = &[frame.cpu()];
        let src_strides = &[src_stride];
        let dst_buffers: &mut [&mut [u8]] =
            &mut [&mut self.y_plane, &mut self.u_plane, &mut self.v_plane];
        let dst_strides = &[self.width as usize, uv_stride, uv_stride];
        dcv::convert_image(
            self.width,
            self.height,
            &src_format,
            Some(src_strides),
            src_buffers,
            &dst_format,
            Some(dst_strides),
            dst_buffers,
        )
        .map_err(|e| anyhow!("dcv BGRA→YUV failed: {e:?}"))?;
        Ok(())
    }
}

impl Drop for Vp9Encoder {
    fn drop(&mut self) {
        // SAFETY: ctx was successfully initialised in `new` (the
        // `bail!` paths above return before constructing Self), so
        // destroy is the matching teardown.
        unsafe {
            vpx::vpx_codec_destroy(&mut self.ctx);
        }
    }
}

impl Vp9Encoder {
    /// FR-70 M1b — the whole encode, synchronous: BGRA→YUV, `vpx_codec_encode`,
    /// the packet drain. The `VideoEncoder::encode` below is this behind an
    /// `Arc`; the encoder thread calls it directly.
    pub(crate) fn encode_sync(&mut self, frame: &Frame) -> Result<Vec<EncodedPacket>> {
        self.encode_at(frame, std::time::Instant::now(), None)
    }

    /// [`Self::encode_sync`] at `now`, the moment the frame reaches the
    /// encoder: the clock a frame fed again takes its pts from (#3472). The
    /// tests pass a simulated one, so the pump's 60 ms keepalive is 60 ms
    /// however fast the encode runs. FR-148 D51 B4g: `gate` is the time the
    /// pump charges the frame where the in-flight budget acts
    /// (`encode::charge`), `None` elsewhere.
    fn encode_at(
        &mut self,
        frame: &Frame,
        now: std::time::Instant,
        gate: Option<crate::encode::charge::Gate>,
    ) -> Result<Vec<EncodedPacket>> {
        if frame.pixel_format != PixelFormat::Bgra {
            bail!("vp9-444: expected BGRA input, got {:?}", frame.pixel_format);
        }
        self.bgra_to_yuv(frame)?;

        // Build a vpx_image_t pointing at our three plane buffers. We
        // don't use vpx_img_wrap because that requires a single
        // contiguous buffer, and we have three separate Vecs that
        // dcv_color_primitives writes into directly. Manual setup
        // avoids the extra concat step.
        //
        // Chroma-dependent fields:
        //   - fmt: I444 vs I420
        //   - x_chroma_shift / y_chroma_shift: 0 for full chroma,
        //     1 for half-resolution chroma (each shift = ÷2)
        //   - bps: 24 (4:4:4 has 1 luma + 2 chroma samples per pixel)
        //          vs 12 (4:2:0 averages chroma over 4 pixels)
        //   - U/V stride: width for 4:4:4, width/2 for 4:2:0
        let mut img: vpx::vpx_image_t = unsafe { std::mem::zeroed() };
        let (img_fmt, x_shift, y_shift, bps, uv_stride) = match self.chroma {
            Vp9Chroma::Yuv444 => (
                vpx::vpx_img_fmt::VPX_IMG_FMT_I444,
                0u32,
                0u32,
                24,
                self.width as c_int,
            ),
            Vp9Chroma::Yuv420 => (
                vpx::vpx_img_fmt::VPX_IMG_FMT_I420,
                1u32,
                1u32,
                12,
                ((self.width as usize).div_ceil(2)) as c_int,
            ),
        };
        img.fmt = img_fmt;
        // Never reaches the bitstream: the header's colour comes from the
        // FR-130 controls in `apply_screen_content_controls`.
        img.cs = vpx::vpx_color_space::VPX_CS_BT_601;
        img.range = vpx::vpx_color_range::VPX_CR_STUDIO_RANGE;
        img.w = self.width as c_uint;
        img.h = self.height as c_uint;
        img.d_w = self.width as c_uint;
        img.d_h = self.height as c_uint;
        img.r_w = self.width as c_uint;
        img.r_h = self.height as c_uint;
        img.bit_depth = 8;
        img.x_chroma_shift = x_shift;
        img.y_chroma_shift = y_shift;
        img.bps = bps;
        img.planes[vpx::VPX_PLANE_Y as usize] = self.y_plane.as_mut_ptr();
        img.planes[vpx::VPX_PLANE_U as usize] = self.u_plane.as_mut_ptr();
        img.planes[vpx::VPX_PLANE_V as usize] = self.v_plane.as_mut_ptr();
        img.stride[vpx::VPX_PLANE_Y as usize] = self.width as c_int;
        img.stride[vpx::VPX_PLANE_U as usize] = uv_stride;
        img.stride[vpx::VPX_PLANE_V as usize] = uv_stride;

        let pts = frame.monotonic_us as vpx::vpx_codec_pts_t;
        // Advance pts by one frame at the configured target fps when we
        // don't have a real timestamp; libvpx requires monotonic
        // non-zero progression.
        let frame_duration_us: i64 = 1_000_000 / (self.target_fps as i64).max(1);
        let pts = if pts <= 0 {
            (self.frame_idx as i64) * frame_duration_us
        } else {
            pts
        };
        // #3472 — a frame fed again (the pump's idle keepalive) carries its
        // own time, not its first encode's. FR-148 D51 B4g — and where the
        // in-flight budget acts, the gap libvpx grants by is the gap less the
        // time the pump's gate held frames back, never less than its interval
        // (`encode::charge`); else the pts is today's.
        let stamp = crate::encode::charge::charge(self.last_pts, pts, now, gate);
        let pts = stamp.pts;
        let duration: u64 = frame_duration_us as u64;

        // FR-148 P4b-6 step 6d — two temporal layers while the switch is on. A
        // change of the switch lands on a key frame (D5), and error resilience
        // with it; a key frame is TL0 and restarts the pattern, so a TL1 frame
        // is never a key frame. Should libvpx refuse error resilience, this
        // encoder never layers.
        let layered = self.layering.as_ref().is_some_and(|l| l.is_on());
        if layered != self.layered {
            if self.set_error_resilient(layered) || !layered {
                self.layered = layered;
                self.force_keyframe = true;
            } else if let Some(layering) = self.layering.take() {
                // FR-148 P4b-6 step 6e: the switch off from here, and the
                // verdict reads the cell as unable.
                layering.refused();
            }
        }
        let force_kf = self.force_keyframe || self.is_fresh();
        let tl1 = self.layered && self.tl1_next && !force_kf;
        let flags: vpx::vpx_enc_frame_flags_t = if force_kf {
            vpx::VPX_EFLAG_FORCE_KF as vpx::vpx_enc_frame_flags_t
        } else if tl1 {
            TL1_FLAGS
        } else {
            0
        };

        // SAFETY: ctx is initialised + alive; img points at planes
        // owned by &mut self for the duration of this call (libvpx
        // reads the planes synchronously during vpx_codec_encode and
        // does not retain them after return when g_lag_in_frames=0).
        let err = unsafe {
            vpx::vpx_codec_encode(
                &mut self.ctx,
                &img,
                pts,
                duration as std::os::raw::c_ulong,
                flags,
                vpx::VPX_DL_REALTIME as std::os::raw::c_ulong,
            )
        };
        if err != vpx::VPX_CODEC_OK {
            bail!("vp9-444: vpx_codec_encode failed: {err:?}");
        }
        self.last_pts = Some(stamp);

        // P8 Phase 5 (QP telemetry, record-only) — the quantizer libvpx
        // actually used for THIS frame (its native qindex scale, not the
        // H.264-style 0-51). Read once per encode call and stamped on
        // every packet the drain below yields. A control failure is a
        // telemetry gap (None), never an encode error.
        let last_qp: Option<i32> = {
            let mut q: c_int = -1;
            // SAFETY: the GET controls take a *mut int out-param through
            // the same variadic ABI as the SET calls above; ctx is alive.
            let err = unsafe {
                vpx::vpx_codec_control_(
                    &mut self.ctx,
                    vpx::vp8e_enc_control_id::VP8E_GET_LAST_QUANTIZER as c_int,
                    &mut q as *mut c_int,
                )
            };
            (err == vpx::VPX_CODEC_OK && q >= 0).then_some(q)
        };

        let mut out = Vec::new();
        let mut iter: vpx::vpx_codec_iter_t = std::ptr::null();
        loop {
            // SAFETY: get_cx_data is the documented drain pattern; iter
            // is updated by libvpx and the returned packet points at
            // memory owned by the encoder until the next encode call.
            // We copy the payload immediately so the packet's lifetime
            // ends at the bottom of the loop body.
            let pkt = unsafe { vpx::vpx_codec_get_cx_data(&mut self.ctx, &mut iter) };
            if pkt.is_null() {
                break;
            }
            let kind = unsafe { (*pkt).kind };
            if kind != vpx::vpx_codec_cx_pkt_kind::VPX_CODEC_CX_FRAME_PKT {
                continue;
            }
            // SAFETY: the union variant is `frame` for FRAME_PKT.
            let frame_pkt = unsafe { (*pkt).data.frame };
            let buf = frame_pkt.buf as *const u8;
            // `sz` field width varies across env-libvpx-sys's
            // pre-generated bindings (u32 on the 1.12 binding used by
            // the Windows release path; usize on 1.13 + the
            // bindgen-against-system-headers path used on Linux/macOS).
            // Cast through usize unconditionally — the value is a byte
            // count of an encoder packet, no realistic risk of overflow
            // on 64-bit hosts.
            let sz = frame_pkt.sz as usize;
            // SAFETY: libvpx guarantees the buffer is at least `sz`
            // bytes long and stays valid until the next encode() call.
            let slice = unsafe { std::slice::from_raw_parts(buf, sz) };
            let is_keyframe = (frame_pkt.flags & vpx::VPX_FRAME_IS_KEY) != 0;
            #[cfg(test)]
            self.trace.push((flags, frame_pkt.flags));
            if let Some(layering) = &self.layering {
                layering.made(sz as u64, last_qp); // FR-148 P4b-6 step 6e: the line's cost
            }
            out.push(EncodedPacket {
                data: slice.to_vec(),
                is_keyframe,
                duration_us: duration,
                qp: last_qp,
                discardable: tl1 && !is_keyframe,
            });
        }

        if force_kf {
            self.force_keyframe = false;
        }
        self.tl1_next = self.layered && !tl1;
        self.frame_idx += 1;
        Ok(out)
    }

    /// #4513 — no frame taken since the open (libvpx is never adopted or
    /// rebuilt in place), so [`Self::encode_at`] forces the next one as the
    /// key frame ([`crate::encode::thread::EncoderOps::is_fresh`]).
    pub(crate) fn is_fresh(&self) -> bool {
        self.frame_idx == 0
    }
}

/// FR-148 P4b-6 step 6d — a TL1 frame's flags: it updates no reference slot
/// (LAST, GOLDEN, ALTREF) and no probability context, so no later frame
/// predicts from it.
const TL1_FLAGS: vpx::vpx_enc_frame_flags_t = (vpx::VP8_EFLAG_NO_UPD_LAST
    | vpx::VP8_EFLAG_NO_UPD_GF
    | vpx::VP8_EFLAG_NO_UPD_ARF
    | vpx::VP8_EFLAG_NO_UPD_ENTROPY)
    as vpx::vpx_enc_frame_flags_t;

/// FR-70 M1b — what the encoder thread needs from libvpx. No background
/// rebuild exists for this backend, so the rebuild types are uninhabited and
/// `adopt_rebuilt` can never be called; the pump's `set_speed` rides
/// [`crate::encode::thread::EncoderHandle::with`].
impl crate::encode::thread::EncoderOps for Vp9Encoder {
    type Rebuilt = std::convert::Infallible;
    type RebuildSpec = std::convert::Infallible;
    type Stats = ();

    // The VP9-444 pump never wrapped its encode in `block_in_place`; the
    // inline path stays a plain call, verbatim.
    const INLINE_BLOCK_IN_PLACE: bool = false;

    // libvpx encodes on the CPU.
    const HARDWARE: bool = false;

    fn encode_sync(&mut self, frame: &Frame) -> Result<Vec<EncodedPacket>> {
        Vp9Encoder::encode_sync(self, frame)
    }
    // FR-148 D51 B4g — libvpx grants by the pts it is handed, so the pump's
    // charge reaches it with the frame (`encode::charge`).
    fn encode_charged(
        &mut self,
        frame: &Frame,
        gate: Option<crate::encode::charge::Gate>,
    ) -> Result<Vec<EncodedPacket>> {
        self.encode_at(frame, std::time::Instant::now(), gate)
    }
    fn set_bitrate(&mut self, bps: u32) {
        VideoEncoder::set_bitrate(self, bps)
    }
    fn request_keyframe(&mut self) {
        VideoEncoder::request_keyframe(self)
    }
    fn adopt_rebuilt(&mut self, rebuilt: std::convert::Infallible) -> bool {
        match rebuilt {}
    }
    fn rebuild_spec(&self, _bps: u32) -> Option<std::convert::Infallible> {
        None
    }
    fn caps(&self) -> crate::encode::thread::EncoderCaps {
        crate::encode::thread::EncoderCaps {
            name: VideoEncoder::name(self),
            supports_dynamic_bitrate: true,
            reconfig_forces_idr: false,
            chroma444: matches!(self.chroma, Vp9Chroma::Yuv444),
        }
    }
    fn current_maxrate_bps(&self) -> u32 {
        self.target_bitrate
    }
    fn rate_stats(&self) {}
    fn is_fresh(&self) -> bool {
        Vp9Encoder::is_fresh(self)
    }
}

#[async_trait]
impl VideoEncoder for Vp9Encoder {
    async fn encode(&mut self, frame: Arc<Frame>) -> Result<Vec<EncodedPacket>> {
        self.encode_sync(&frame)
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn set_bitrate(&mut self, bps: u32) {
        let kbps = bps / 1000;
        if kbps == 0 || kbps == self.cfg.rc_target_bitrate {
            return;
        }
        self.cfg.rc_target_bitrate = kbps;
        self.target_bitrate = bps;
        // SAFETY: ctx is alive; cfg is consistent (we only mutated
        // rc_target_bitrate, leaving every other field at the value
        // libvpx already accepted in init).
        let err = unsafe { vpx::vpx_codec_enc_config_set(&mut self.ctx, &self.cfg) };
        if err != vpx::VPX_CODEC_OK {
            tracing::warn!(?err, kbps, "vp9-444: vpx_codec_enc_config_set failed");
        }
    }

    fn name(&self) -> &'static str {
        "libvpx-vp9-444"
    }

    fn is_hardware(&self) -> bool {
        // Pure SW. Caps probe treats this specially via the
        // `Vp9_444_Sw` ProbeResult variant — see `caps.rs` — so the
        // generic "drop SW heavy codec" rule doesn't fire on this
        // backend. SW VP9 4:4:4 IS the win, not a regression.
        false
    }
}

/// Pick a sensible thread count for the libvpx encoder. Cap raised
/// from 4 → 8 in rc.33: with the resolution-adaptive tile-columns
/// (log2=4 at 4K → 16 tile columns) plus row-mt, encode now scales
/// usefully past 4 threads. The 8-thread ceiling still protects
/// a busy host from drowning under VP9 work — past 8 threads VP9
/// encode parallelism flatlines on the screen-content path.
fn num_cpus_for_encode() -> c_uint {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    logical.clamp(1, 8) as c_uint
}

/// Read the `ROOMLERD_VP9_CPU_USED` escape hatch. Default 6
/// (RustDesk-aligned, motion-quality optimal). Clamp to 4..=9 — values
/// outside that range are libvpx-internally undefined for VP9. Any
/// unparseable / unset value falls back to the default.
pub(crate) fn cpu_used_from_env() -> c_int {
    const DEFAULT_CPU_USED: i32 = 6;
    let raw = node_env("VP9_CPU_USED")
        .and_then(|v| v.trim().parse::<i32>().ok())
        .unwrap_or(DEFAULT_CPU_USED);
    raw.clamp(4, 9) as c_int
}

/// FR-74 P3 — the worst quality (`rc_max_quantizer`, 0-63) the libvpx pump
/// allows on a DIRECT transport. Default 16 (q-index 64): the sharpest of the
/// caps measured offline (16/20/24 cost the same bytes on a text scroll,
/// 14.0-14.7 Mbps of a 20.7 Mbps target) and the one that holds every
/// wheel-notch frame at a quality a reader can use. Relay/constrained
/// sessions keep libvpx's 63 — there the rate cap is what matters. Env
/// `ROOMLERD_VP9_DIRECT_MAX_Q` overrides in both directions (63 restores the
/// pre-P3 behaviour); clamp [0, 63].
pub(crate) fn vp9_direct_max_q_from_env() -> u32 {
    const DEFAULT_DIRECT_MAX_Q: u32 = 16;
    node_env("VP9_DIRECT_MAX_Q")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map(|v| v.min(63))
        .unwrap_or(DEFAULT_DIRECT_MAX_Q)
}

/// The libvpx default and what constrained (relay) sessions run.
pub(crate) const VP9_MAX_Q_UNCAPPED: u32 = 63;

/// Seconds between periodic keyframes (IDRs) on the reliable-DC VP9 path.
///
/// rc.234 — `None` (the default, env unset) disables periodic IDRs
/// entirely: on the reliable DataChannel keys are on-demand only, and the
/// field proved the old ~3 s default was the "text blurs every ~3 s"
/// pulse the operator reported (each periodic key QP-starves under the
/// rate cap; deltas do the re-sharpening). Setting
/// `ROOMLERD_VP9_KF_SECONDS=<1..60>` restores a periodic cadence.
pub(crate) fn kf_seconds_from_env() -> Option<u32> {
    node_env("VP9_KF_SECONDS")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|s| *s > 0)
        .map(|s| s.clamp(1, 60))
}

/// Read the `ROOMLERD_VP9_RC_MODE` env var. Default `cbr` (pre-
/// rc.42 behaviour). Accepted: `cbr` | `vbr` | `cq`. Any unrecognised
/// value falls back to `cbr` with a debug-log line.
///
/// rc.42 ships this behind an env var (default cbr); rc.43 flips the
/// default to vbr after one field cycle on the field-test host confirms the
/// envelope is acceptable.
/// Resolve the VP9 chroma format for this session. rc.61.
///
/// Env var `ROOMLERD_VP9_CHROMA` values:
///   - `""` / `"yuv444"` / `"444"` → [`Vp9Chroma::Yuv444`] (default).
///   - `"yuv420"` / `"420"` → [`Vp9Chroma::Yuv420`].
///
/// Lowercase + whitespace tolerant; anything else logs at debug and
/// falls back to Yuv444 (the pre-rc.61 default — preserves behaviour
/// for hosts that don't know about the new knob).
pub fn vp9_chroma_from_env() -> Vp9Chroma {
    let raw = node_env("VP9_CHROMA").unwrap_or_default();
    let parsed = match raw.trim().to_ascii_lowercase().as_str() {
        "" | "yuv444" | "444" => Vp9Chroma::Yuv444,
        "yuv420" | "420" => Vp9Chroma::Yuv420,
        other => {
            tracing::debug!(
                value = other,
                "vp9-444: unrecognised ROOMLERD_VP9_CHROMA — falling back to yuv444"
            );
            Vp9Chroma::Yuv444
        }
    };
    tracing::info!(
        chroma = parsed.as_str(),
        env_value = %raw,
        "vp9-444: chroma format selected"
    );
    parsed
}

fn rc_mode_from_env() -> vpx::vpx_rc_mode {
    let raw = node_env("VP9_RC_MODE").unwrap_or_default();
    let parsed = match raw.trim().to_ascii_lowercase().as_str() {
        "" | "cbr" => vpx::vpx_rc_mode::VPX_CBR,
        "vbr" => vpx::vpx_rc_mode::VPX_VBR,
        "cq" => vpx::vpx_rc_mode::VPX_CQ,
        other => {
            tracing::debug!(
                value = other,
                "vp9-444: unrecognised ROOMLERD_VP9_RC_MODE — falling back to cbr"
            );
            vpx::vpx_rc_mode::VPX_CBR
        }
    };
    tracing::info!(
        mode = ?parsed,
        env_value = %raw,
        "vp9-444: rate-control mode selected"
    );
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    // FR-112 P3 — left out of the impl, libvpx would read as hardware, and
    // Windows' request would silently stop reaching its encoder thread.
    const _: () = assert!(!<Vp9Encoder as crate::encode::thread::EncoderOps>::HARDWARE);

    fn synth_bgra(w: u32, h: u32) -> Frame {
        let mut data = vec![0u8; (w * h * 4) as usize];
        for px in data.chunks_exact_mut(4) {
            px[0] = 64; // B
            px[1] = 192; // G
            px[2] = 128; // R
            px[3] = 255; // A
        }
        Frame {
            width: w,
            height: h,
            stride: w * 4,
            pixel_format: PixelFormat::Bgra,
            data: data.into(),
            monotonic_us: 0,
            monitor: 0,
            damage: crate::capture::Damage::Unknown,
            source: None,
        }
    }

    /// #3267 — a denylist that names one chroma form leaves the other. Pure on
    /// purpose: other tests here open both forms unlocked, so this one must
    /// not put either on the process-wide list.
    #[test]
    fn a_denylist_names_one_chroma_form() {
        let deny = vec!["vp9_libvpx:yuv444".to_string()];
        assert!(Vp9Chroma::Yuv444.denied_by(&deny));
        assert!(!Vp9Chroma::Yuv420.denied_by(&deny));
        assert!(!Vp9Chroma::Yuv444.denied_by(&[]));
    }

    /// First-frame keyframe lock. With profile 1 + I444 + lag=0 the
    /// encoder MUST emit at least one packet on the first encode call,
    /// and that packet MUST be flagged `is_keyframe=true`. If this
    /// regresses we'd ship a session that never produces a decodable
    /// frame at the browser.
    #[tokio::test]
    async fn first_frame_is_keyframe() {
        let mut enc = Vp9Encoder::new(320, 240).expect("encoder init");
        let f = Arc::new(synth_bgra(320, 240));
        let packets = enc.encode(f).await.expect("encode ok");
        assert!(!packets.is_empty(), "expected output packets");
        assert!(
            packets.iter().any(|p| p.is_keyframe),
            "first frame must contain a keyframe"
        );
    }

    #[test]
    fn rejects_odd_dims() {
        assert!(Vp9Encoder::new(321, 240).is_err());
        assert!(Vp9Encoder::new(320, 241).is_err());
    }

    /// FR-130 P1 — both VP9 forms' keyframe headers carry
    /// `color_desc::vp9(DESCRIPTION)` with the switch on, and libvpx's
    /// defaults (CS_UNKNOWN at studio range: today's header) with it off.
    /// `img.cs` is set either way, which is why the off case reads unknown.
    #[test]
    fn both_vp9_forms_describe_their_colour() {
        use crate::encode::bitstream_color::{bars, vp9_keyframe};
        use crate::encode::color_desc::{DESCRIPTION, vp9};
        use tunnel_core::env::test_env::{Saved, set};
        let _guard = crate::encode::DENY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _switch = Saved::cleared("COLOR_DESCRIPTION");
        let want = vp9(DESCRIPTION);
        for chroma in [Vp9Chroma::Yuv420, Vp9Chroma::Yuv444] {
            for on in [true, false] {
                // SAFETY: serialised by DENY_ENV_LOCK; the guard restores it.
                unsafe { set("COLOR_DESCRIPTION", if on { "1" } else { "0" }) };
                let mut enc = Vp9Encoder::new_with_fps_chroma(320, 240, 30, chroma).expect("init");
                let packets = enc.encode_sync(&bars(320, 240, 0)).expect("encode");
                let key = packets.iter().find(|p| p.is_keyframe).expect("a keyframe");
                let header = vp9_keyframe(&key.data).expect("a keyframe header");
                eprintln!("FR-130 libvpx {}, switch {on}: {header:?}", chroma.as_str());
                assert_eq!(u32::from(header.profile), chroma.vpx_profile());
                if on {
                    assert_eq!(
                        i32::from(header.color_space),
                        want.color_space,
                        "{chroma:?}"
                    );
                    assert_eq!(i32::from(header.full_range), want.color_range, "{chroma:?}");
                } else {
                    assert_eq!(header.color_space, 0, "{chroma:?}: CS_UNKNOWN");
                    assert!(!header.full_range, "{chroma:?}: studio range");
                }
            }
        }
    }

    /// A padded source must convert to the same picture as a tight one.
    ///
    /// This converter substituted `width * 4` for `frame.stride` until
    /// rc.454, which is half of why macOS rendered a sheared screen (the
    /// other half was the capture backend inventing the stride). Every
    /// synthetic frame in this file happens to be tightly packed, so the
    /// substitution was indistinguishable from correct until a real
    /// IOSurface — which pads — reached it.
    ///
    /// The padding is filled with a value that is NOT the picture colour on
    /// purpose: if the stride is ignored, that filler bleeds into the output
    /// and the planes diverge.
    #[test]
    fn honours_source_stride() {
        let (w, h) = (32u32, 16u32);
        let stride = (w as usize) * 4 + 28; // 28 bytes of row padding
        let mut padded = vec![0xA5u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                padded[off] = 64; // B — must match synth_bgra
                padded[off + 1] = 192; // G
                padded[off + 2] = 128; // R
                padded[off + 3] = 255; // A
            }
        }

        let mut padded_frame = synth_bgra(w, h);
        padded_frame.data = padded.into();
        padded_frame.stride = stride as u32;

        let mut from_padded = Vp9Encoder::new(w, h).expect("encoder init");
        from_padded
            .bgra_to_yuv(&padded_frame)
            .expect("padded convert");

        let mut from_tight = Vp9Encoder::new(w, h).expect("encoder init");
        from_tight
            .bgra_to_yuv(&synth_bgra(w, h))
            .expect("tight convert");

        assert_eq!(from_padded.y_plane, from_tight.y_plane, "Y plane differs");
        assert_eq!(from_padded.u_plane, from_tight.u_plane, "U plane differs");
        assert_eq!(from_padded.v_plane, from_tight.v_plane, "V plane differs");
    }

    /// The size floor must be computed from the ACTUAL stride. The old check
    /// was `width * height * 4`, which a padded buffer one row short still
    /// satisfies — and the converter then reads past the end.
    #[test]
    fn rejects_padded_buffer_that_is_short_a_row() {
        let (w, h) = (32u32, 16u32);
        let stride = (w as usize) * 4 + 28;
        let mut frame = synth_bgra(w, h);
        frame.stride = stride as u32;
        // Big enough for the old `w*h*4` check, too small for the real rows.
        frame.data = vec![0u8; stride * (h as usize - 1)].into();

        let mut enc = Vp9Encoder::new(w, h).expect("encoder init");
        assert!(enc.bgra_to_yuv(&frame).is_err());
    }

    /// FR-74 P3 — the worst-quality cap round-trips through libvpx's config
    /// at runtime (no rebuild), clamps to the 0-63 scale, and never leaves
    /// `rc_min_quantizer` above it.
    #[test]
    fn max_quantizer_cap_round_trips_and_clamps() {
        let mut enc = Vp9Encoder::new(320, 240).expect("encoder init");
        assert_eq!(enc.max_quantizer(), 63, "libvpx default = uncapped");
        enc.set_max_quantizer(16);
        assert_eq!(enc.max_quantizer(), 16);
        enc.set_max_quantizer(99);
        assert_eq!(enc.max_quantizer(), 63, "clamped to the 0-63 scale");
        enc.set_max_quantizer(0);
        assert_eq!(enc.max_quantizer(), 0);
        assert!(enc.cfg.rc_min_quantizer <= enc.cfg.rc_max_quantizer);
        // A capped encoder still encodes, and its packets report q at or
        // under the cap's q-index (16 -> 64).
        enc.set_max_quantizer(16);
        let f = synth_bgra(320, 240);
        let packets = enc.encode_sync(&f).expect("encode ok");
        assert!(!packets.is_empty());
        for p in &packets {
            if let Some(q) = p.qp {
                assert!(q <= 64, "q-index {q} above the cap");
            }
        }
    }

    /// FR-74 P3 — the direct-path default is 16 and the env override clamps.
    #[test]
    fn direct_max_q_default_and_override() {
        let _guard = crate::encode::RELAY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        unsafe { tunnel_core::env::test_env::clear("VP9_DIRECT_MAX_Q") };
        assert_eq!(vp9_direct_max_q_from_env(), 16);
        unsafe { tunnel_core::env::test_env::set_as("ROOMLERD_", "VP9_DIRECT_MAX_Q", "24") };
        assert_eq!(vp9_direct_max_q_from_env(), 24);
        unsafe { tunnel_core::env::test_env::set_as("ROOMLERD_", "VP9_DIRECT_MAX_Q", "200") };
        assert_eq!(vp9_direct_max_q_from_env(), 63);
        unsafe { tunnel_core::env::test_env::set_as("ROOMLERD_", "VP9_DIRECT_MAX_Q", "junk") };
        assert_eq!(vp9_direct_max_q_from_env(), 16);
        unsafe { tunnel_core::env::test_env::clear("VP9_DIRECT_MAX_Q") };
        assert_eq!(VP9_MAX_Q_UNCAPPED, 63);
    }

    /// FR-74 P3 - an OFFLINE measurement of libvpx's rate control on the
    /// pattern the field shows: a long idle (duplicate frames at the 60 ms
    /// keepalive cadence, ~0 bits each), then a text scroll at 30 fps, then a
    /// stop. Per-frame q + bytes per arm, so the mechanism behind "8-13 Mbps
    /// spent of a 20.7 Mbps target at q 170-190" is read from numbers rather
    /// than argued. Ignored: it takes minutes and prints a report.
    /// `FR74_ARMS` picks the arms (comma-separated), default all. An arm name
    /// is a dash-separated list of knobs: `cbr`/`vbr`/`cq` (rc mode), `dups`/
    /// `nodups` (idle frames fed or not), `cpu5`, `x2` (double target),
    /// `tune0` (VP9E_CONTENT_DEFAULT instead of SCREEN), `aq3` (cyclic
    /// refresh), `maxq<N>` (rc_max_quantizer), `os<N>` (rc_overshoot_pct).
    #[test]
    #[ignore]
    fn fr74_p3_offline_scroll_rate_control() {
        use crate::encode::VideoEncoder;
        const W: u32 = 1920;
        const H: u32 = 1200;
        const TARGET_BPS: u32 = 20_736_000;
        const SCROLL_FRAMES: usize = 90;
        const SCROLL_PX: u32 = 24;
        const CHOPPY_NOTCHES: u32 = 12; // wheel notches: 54 px, then 4 repeat frames
        const CHOPPY_PX: u32 = 54;
        const IDLE_FRAMES: usize = 45; // 3 s at the 15/s keepalive cadence
        struct Page {
            w: u32,
            rows: u32,
            px: Vec<u8>, // grey (0 = black ink, 255 = paper), rows x w
        }
        impl Page {
            fn new(w: u32, rows: u32, seed: u64) -> Self {
                let mut s = seed;
                let mut rnd = move || {
                    s ^= s << 13;
                    s ^= s >> 7;
                    s ^= s << 17;
                    s
                };
                let mut px = vec![255u8; (w * rows) as usize];
                let line_h = 18u32;
                let glyph_h = 12u32;
                let cell_w = 8u32;
                let mut y = 6u32;
                let mut line_no = 1u32;
                while y + glyph_h < rows {
                    // line-number gutter: 6 cells, the digits as dense glyphs.
                    let mut x = 4u32;
                    for d in 0..6u32 {
                        let digit = (line_no / 10u32.pow(5 - d)) % 10;
                        Self::glyph(
                            &mut px,
                            w,
                            x,
                            y,
                            cell_w,
                            glyph_h,
                            0x9E37_79B9 ^ (digit as u64 + 1),
                        );
                        x += cell_w;
                    }
                    x += 2 * cell_w;
                    // words of 2..10 cells separated by a blank cell.
                    while x + cell_w * 10 < w {
                        let len = 2 + (rnd() % 9) as u32;
                        for _ in 0..len {
                            Self::glyph(&mut px, w, x, y, cell_w, glyph_h, rnd());
                            x += cell_w;
                        }
                        x += cell_w;
                    }
                    y += line_h;
                    line_no += 1;
                }
                Self { w, rows, px }
            }
            /// A glyph-like cell: a hash-driven mix of 1-2 px strokes, high
            /// contrast, lots of edges - what a ClearType page looks like to
            /// an encoder.
            fn glyph(px: &mut [u8], w: u32, x0: u32, y0: u32, cw: u32, gh: u32, h: u64) {
                for yy in 0..gh {
                    for xx in 1..cw - 1 {
                        let bit = (h >> ((yy * 5 + xx * 3) % 61)) & 1;
                        let stroke =
                            ((h >> ((xx + yy) % 63)) & 1) == 1 && (yy % 3 != 1 || bit == 1);
                        if stroke {
                            let i = ((y0 + yy) * w + x0 + xx) as usize;
                            px[i] = if bit == 1 { 0 } else { 40 };
                        }
                    }
                }
            }
            fn frame(&self, top: u32, h: u32, t_us: i64) -> Frame {
                let mut data = vec![0u8; (self.w * h * 4) as usize];
                for yy in 0..h {
                    let src = ((top + yy) % self.rows) * self.w;
                    for xx in 0..self.w {
                        let g = self.px[(src + xx) as usize];
                        let i = ((yy * self.w + xx) * 4) as usize;
                        data[i] = g;
                        data[i + 1] = g;
                        data[i + 2] = g;
                        data[i + 3] = 255;
                    }
                }
                Frame {
                    width: self.w,
                    height: h,
                    stride: self.w * 4,
                    pixel_format: PixelFormat::Bgra,
                    data: data.into(),
                    monotonic_us: t_us as _,
                    monitor: 0,
                    damage: crate::capture::Damage::Unknown,
                    source: None,
                }
            }
        }
        let page = Page::new(
            W,
            H + SCROLL_FRAMES as u32 * SCROLL_PX + CHOPPY_NOTCHES * CHOPPY_PX + 64,
            0xC0FF_EE11,
        );
        let arms: Vec<String> = std::env::var("FR74_ARMS")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.split(',').map(|a| a.trim().to_string()).collect())
            .unwrap_or_else(|| {
                [
                    "cbr-dups",
                    "cbr-nodups",
                    "vbr-dups",
                    "cq-dups",
                    "cbr-dups-cpu5",
                    "cbr-nodups-x2",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect()
            });
        for arm in arms {
            let knobs: Vec<&str> = arm.split('-').collect();
            let has = |k: &str| knobs.contains(&k);
            let num = |prefix: &str| -> Option<u32> {
                knobs
                    .iter()
                    .find_map(|x| x.strip_prefix(prefix).and_then(|n| n.parse::<u32>().ok()))
            };
            let rc = if has("vbr") {
                "vbr"
            } else if has("cq") {
                "cq"
            } else {
                "cbr"
            };
            let cpu = if has("cpu5") { "5" } else { "6" };
            let dups = !has("nodups");
            let target = if has("x2") {
                TARGET_BPS * 2
            } else {
                TARGET_BPS
            };
            unsafe {
                tunnel_core::env::test_env::set_as("ROOMLERD_", "VP9_RC_MODE", rc);
                tunnel_core::env::test_env::set_as("ROOMLERD_", "VP9_CPU_USED", cpu);
            }
            let mut enc = Vp9Encoder::new_with_fps(W, H, 30).expect("encoder init");
            VideoEncoder::set_bitrate(&mut enc, target);
            if has("tune0") {
                enc.set_ctrl(
                    vpx::vp8e_enc_control_id::VP9E_SET_TUNE_CONTENT as c_int,
                    vpx::vp9e_tune_content::VP9E_CONTENT_DEFAULT as c_int,
                    "VP9E_SET_TUNE_CONTENT (arm)",
                );
            }
            if has("aq3") {
                enc.set_ctrl(
                    vpx::vp8e_enc_control_id::VP9E_SET_AQ_MODE as c_int,
                    3 as c_uint,
                    "VP9E_SET_AQ_MODE (arm)",
                );
            }
            let mut cfg_changed = false;
            if let Some(q) = num("maxq") {
                enc.cfg.rc_max_quantizer = q as c_uint;
                cfg_changed = true;
            }
            if let Some(os) = num("os") {
                enc.cfg.rc_overshoot_pct = os as c_uint;
                cfg_changed = true;
            }
            // `q<N>`: constant-quality mode (VPX_Q) at CQ level N on the
            // 0-63 scale - no rate control at all, bytes follow content.
            let cq_level = num("q");
            if cq_level.is_some() {
                enc.cfg.rc_end_usage = vpx::vpx_rc_mode::VPX_Q;
                cfg_changed = true;
            }
            if cfg_changed {
                let err = unsafe { vpx::vpx_codec_enc_config_set(&mut enc.ctx, &enc.cfg) };
                assert_eq!(err, vpx::VPX_CODEC_OK, "config_set for arm {arm}");
            }
            if let Some(q) = cq_level {
                enc.set_ctrl(
                    vpx::vp8e_enc_control_id::VP8E_SET_CQ_LEVEL as c_int,
                    q as c_uint,
                    "VP8E_SET_CQ_LEVEL (arm)",
                );
            }
            let mut t_us: i64 = 1_000;
            let mut idx = 0usize;
            let arm_name = arm.clone();
            let run = |enc: &mut Vp9Encoder, phase: &str, frame: &Frame, idx: &mut usize| {
                let pkts = enc.encode_sync(frame).expect("encode");
                let bytes: usize = pkts.iter().map(|p| p.data.len()).sum();
                let q = pkts.iter().filter_map(|p| p.qp).max().unwrap_or(-1);
                let kf = pkts.iter().any(|p| p.is_keyframe);
                println!(
                    "F arm={arm_name} phase={phase} idx={} q={q} bytes={bytes} kf={kf}",
                    *idx
                );
                *idx += 1;
                (q, bytes)
            };
            let mut phases: Vec<(&str, Vec<(i32, usize)>)> = Vec::new();
            // warm: the session opening, 20 real frames of the static page.
            let mut acc = Vec::new();
            for _ in 0..20 {
                let f = page.frame(0, H, t_us);
                acc.push(run(&mut enc, "warm", &f, &mut idx));
                t_us += 33_333;
            }
            phases.push(("warm", acc));
            // idle: the keepalive cadence feeds the SAME frame at 15/s, or
            // (nodups) nothing at all while the clock advances the same 3 s.
            let mut acc = Vec::new();
            if dups {
                for _ in 0..IDLE_FRAMES {
                    let f = page.frame(0, H, t_us);
                    acc.push(run(&mut enc, "idle", &f, &mut idx));
                    t_us += 66_667;
                }
            } else {
                t_us += 66_667 * IDLE_FRAMES as i64;
            }
            phases.push(("idle", acc));
            // scroll: 30 fps, 24 px per frame - every frame is new content.
            let mut acc = Vec::new();
            for i in 0..SCROLL_FRAMES as u32 {
                let f = page.frame((i + 1) * SCROLL_PX, H, t_us);
                acc.push(run(&mut enc, "scroll", &f, &mut idx));
                t_us += 33_333;
            }
            phases.push(("scroll", acc));
            // stop: the scrolled page held still, keepalive cadence (refine).
            let mut acc = Vec::new();
            let mut top = SCROLL_FRAMES as u32 * SCROLL_PX;
            for _ in 0..30 {
                let f = page.frame(top, H, t_us);
                acc.push(run(&mut enc, "stop", &f, &mut idx));
                t_us += 66_667;
            }
            phases.push(("stop", acc));
            // choppy: a mouse-wheel scroll - one 54 px notch, then four frames
            // of the same image (the 60 ms keepalive between notches), 12x.
            let mut acc = Vec::new();
            for _ in 0..CHOPPY_NOTCHES {
                top += CHOPPY_PX;
                let f = page.frame(top, H, t_us);
                acc.push(run(&mut enc, "choppy", &f, &mut idx));
                t_us += 33_333;
                for _ in 0..4 {
                    let f = page.frame(top, H, t_us);
                    acc.push(run(&mut enc, "choppy", &f, &mut idx));
                    t_us += 66_667;
                }
            }
            phases.push(("choppy", acc));
            for (name, rows) in &phases {
                if rows.is_empty() {
                    println!("S arm={arm} phase={name} (not fed)");
                    continue;
                }
                let n = rows.len() as f64;
                let mean_q = rows.iter().map(|r| r.0 as f64).sum::<f64>() / n;
                let max_q = rows.iter().map(|r| r.0).max().unwrap_or(-1);
                let total: usize = rows.iter().map(|r| r.1).sum();
                let secs = match *name {
                    "scroll" | "warm" => n / 30.0,
                    "choppy" => (CHOPPY_NOTCHES as f64) * (0.033_333 + 4.0 * 0.066_667),
                    _ => n / 15.0,
                };
                let first: Vec<i32> = rows.iter().take(10).map(|r| r.0).collect();
                let last: Vec<i32> = rows.iter().rev().take(5).map(|r| r.0).collect();
                // choppy: the q of the NOTCH frames only (every 5th) - the
                // frames a viewer sees the moving text on.
                let notch_q: Vec<i32> = if *name == "choppy" {
                    rows.iter().step_by(5).map(|r| r.0).collect()
                } else {
                    Vec::new()
                };
                println!(
                    "S arm={arm} phase={name} n={} mean_q={mean_q:.0} max_q={max_q} mean_kb={:.0} kbps={:.0} first10_q={first:?} last5_q={last:?} notch_q={notch_q:?}",
                    rows.len(),
                    total as f64 / n / 1000.0,
                    total as f64 * 8.0 / secs / 1000.0
                );
            }
        }
    }

    /// #3472 — how the pump's idle keepalive reaches libvpx. The X11 capture
    /// is damage-gated (FR-29), so a screen that changes every `period_ms`
    /// hands the pump one real frame per period and `None` in between, and
    /// 60 ms after each real frame the pump re-encodes it (`IDLE_KEEPALIVE`
    /// in `peer.rs`): the SAME `Arc<Frame>`, so the same `monotonic_us`.
    /// `encode_sync` handed libvpx that pts again until #3472's fix, and now
    /// stamps the frame with the time it is fed (`refed_pts`).
    #[derive(Clone, Copy, PartialEq)]
    enum Ka {
        /// The keepalive is its real frame fed again, as the pump feeds it.
        Repeat,
        /// The keepalive carries the time it is encoded in its own pts.
        Fresh,
        /// No keepalive at all.
        None,
    }

    struct Issue3472Run {
        bps: f64,
        encodes_per_real: f64,
        real_q: f64,
        ka_q: f64,
        real_kb: f64,
        ka_kb: f64,
    }

    /// One run of that pattern, measured after a 2 s warm-up. `target_bps`
    /// `None` skips `set_bitrate`, leaving libvpx at the boot target a
    /// rebuilt encoder keeps (`DEFAULT_BITRATE_BPS`). Each encode is fed at
    /// its simulated time (`encode_at`), so the keepalive lands 60 ms after
    /// its capture, as in the pump, however fast this machine encodes.
    fn issue3472_run(
        w: u32,
        h: u32,
        target_bps: Option<u32>,
        ka: Ka,
        period_ms: u64,
        keepalives: u64,
        secs: u64,
    ) -> Issue3472Run {
        use crate::encode::VideoEncoder;
        fn rnd(s: &mut u64) -> u64 {
            *s ^= *s << 13;
            *s ^= *s >> 7;
            *s ^= *s << 17;
            *s
        }
        // A glyph-like 8x14 cell of 1-2 px strokes, as a terminal draws text.
        fn glyph(buf: &mut [u8], w: u32, x0: u32, y0: u32, bits: u64, ink: u8) {
            for yy in 1..13u32 {
                for xx in 1..7u32 {
                    if (bits >> ((yy * 6 + xx) % 63)) & 1 == 1 {
                        let i = (((y0 + yy) * w + x0 + xx) * 4) as usize;
                        buf[i..i + 3].fill(ink);
                    }
                }
            }
        }
        // A maximized terminal of static grey text, and a smaller window
        // whose text is redrawn at random on every real capture: the shape
        // of the field's stimulus (FR-85 AC1, 2026-11-03 and 11-04).
        let mut seed = 0x3472_5EED_u64;
        let mut base = vec![0u8; (w * h * 4) as usize];
        for px in base.chunks_exact_mut(4) {
            px[3] = 255;
        }
        for y0 in (0..h.saturating_sub(14)).step_by(14) {
            for x0 in (0..w.saturating_sub(8)).step_by(8) {
                if rnd(&mut seed) % 10 < 6 {
                    let bits = rnd(&mut seed);
                    glyph(&mut base, w, x0, y0, bits, 170);
                }
            }
        }
        let (wx, wy, ww, wh) = (w / 2, h / 3, w * 9 / 20, h * 2 / 5);
        let mut window_frame = |t_us: u64| -> Frame {
            let mut buf = base.clone();
            for y in wy..wy + wh {
                let row = ((y * w + wx) * 4) as usize;
                buf[row..row + (ww * 4) as usize]
                    .chunks_exact_mut(4)
                    .for_each(|px| px[..3].fill(0));
            }
            for y0 in (wy..wy + wh - 14).step_by(14) {
                for x0 in (wx..wx + ww - 8).step_by(8) {
                    let bits = rnd(&mut seed);
                    glyph(&mut buf, w, x0, y0, bits, 255);
                }
            }
            Frame {
                width: w,
                height: h,
                stride: w * 4,
                pixel_format: PixelFormat::Bgra,
                data: buf.into(),
                monotonic_us: t_us,
                monitor: 0,
                damage: crate::capture::Damage::Unknown,
                source: None,
            }
        };
        // The pump's encoder: `target_fps` 60 (the software tier), 4:4:4,
        // CBR, a relay's uncapped worst quality.
        let mut enc =
            Vp9Encoder::new_with_fps_chroma(w, h, 60, Vp9Chroma::Yuv444).expect("encoder init");
        if let Some(t) = target_bps {
            VideoEncoder::set_bitrate(&mut enc, t);
        }
        let (warm_us, end_us, period_us) = (2_000_000, secs * 1_000_000, period_ms * 1_000);
        let (mut bytes, mut periods, mut real_n, mut ka_n) = (0usize, 0u64, 0u64, 0u64);
        let (mut real_q, mut ka_q, mut real_b, mut ka_b) = (0f64, 0f64, 0usize, 0usize);
        let mut t_us = 1_000u64;
        let t0 = std::time::Instant::now();
        let at = |us: u64| t0 + std::time::Duration::from_micros(us);
        while t_us < end_us {
            let measured = t_us >= warm_us;
            let frame = window_frame(t_us);
            let pkts = enc.encode_at(&frame, at(t_us), None).expect("encode");
            if measured {
                periods += 1;
                real_n += 1;
                let b: usize = pkts.iter().map(|p| p.data.len()).sum();
                bytes += b;
                real_b += b;
                real_q += pkts.iter().filter_map(|p| p.qp).max().unwrap_or(0) as f64;
            }
            for k in 1..=keepalives {
                let t_ka = t_us + 60_000 * k;
                if ka == Ka::None || t_ka >= t_us + period_us {
                    break;
                }
                let pkts = if ka == Ka::Repeat {
                    enc.encode_at(&frame, at(t_ka), None)
                } else {
                    let mut f = frame.clone();
                    f.monotonic_us = t_ka;
                    enc.encode_at(&f, at(t_ka), None)
                }
                .expect("encode");
                if measured {
                    ka_n += 1;
                    let b: usize = pkts.iter().map(|p| p.data.len()).sum();
                    bytes += b;
                    ka_b += b;
                    ka_q += pkts.iter().filter_map(|p| p.qp).max().unwrap_or(0) as f64;
                }
            }
            t_us += period_us;
        }
        let secs_measured = (periods * period_us) as f64 / 1e6;
        Issue3472Run {
            bps: bytes as f64 * 8.0 / secs_measured,
            encodes_per_real: (real_n + ka_n) as f64 / real_n.max(1) as f64,
            real_q: real_q / real_n.max(1) as f64,
            ka_q: ka_q / ka_n.max(1) as f64,
            real_kb: real_b as f64 / real_n.max(1) as f64 / 1000.0,
            ka_kb: ka_b as f64 / ka_n.max(1) as f64 / 1000.0,
        }
    }

    /// #3472 — the OFFLINE measurement: the same frames through the pump's
    /// encoder with the keepalive fed again as the pump feeds it (`repeat`:
    /// 1.76× the target at 800x600 and 2.05× at 1920x1080 before the fix),
    /// with a pts of its own, or with no keepalive, plus `repeat-boot` (no
    /// `set_bitrate`: a rebuilt encoder).
    /// Knobs: `ISSUE3472_DIMS` (`800x600`), `ISSUE3472_PERIOD_MS` (100),
    /// `ISSUE3472_KEEPALIVES` (1), `ISSUE3472_TARGET` (3000000),
    /// `ISSUE3472_SECS` (30).
    #[test]
    #[ignore = "a measurement: run by name with --ignored --nocapture"]
    fn issue3472_offline_keepalive_pts() {
        let knob = |k: &str, d: u64| -> u64 {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(d)
        };
        let (w, h) = std::env::var("ISSUE3472_DIMS")
            .ok()
            .and_then(|v| {
                let (a, b) = v.trim().split_once('x')?;
                Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?))
            })
            .unwrap_or((800, 600));
        let period = knob("ISSUE3472_PERIOD_MS", 100);
        let kas = knob("ISSUE3472_KEEPALIVES", 1);
        let target = knob("ISSUE3472_TARGET", 3_000_000) as u32;
        let secs = knob("ISSUE3472_SECS", 30);
        for (arm, tgt, ka) in [
            ("repeat", Some(target), Ka::Repeat),
            ("fresh", Some(target), Ka::Fresh),
            ("none", Some(target), Ka::None),
            ("repeat-boot", None, Ka::Repeat),
        ] {
            let r = issue3472_run(w, h, tgt, ka, period, kas, secs);
            println!(
                "S3472 arm={arm} dims={w}x{h} period_ms={period} keepalives={kas} target={} mbps={:.2} x_target={:.2} encodes_per_real={:.2} real_q={:.0} ka_q={:.0} real_kb={:.1} ka_kb={:.1}",
                tgt.unwrap_or(DEFAULT_BITRATE_BPS),
                r.bps / 1e6,
                r.bps / tgt.unwrap_or(DEFAULT_BITRATE_BPS) as f64,
                r.encodes_per_real,
                r.real_q,
                r.ka_q,
                r.real_kb,
                r.ka_kb
            );
        }
    }

    /// #3472 — fed as the pump feeds it on a screen that changes every
    /// 100 ms (a keepalive 60 ms after each real capture: the same frame,
    /// with that capture's pts), libvpx holds its target. It spent about
    /// twice it before the fix: it reads its frame rate off the pts gaps, the
    /// repeated pts added no time, and every encode was still granted
    /// target ÷ that rate. Field, 2026-11-03 and 11-04: 6.1–7.2 Mbps against a
    /// 3 Mbps relay ceiling, with twice as many encodes as captures.
    #[test]
    fn issue3472_repeated_pts_keepalives_hold_the_target() {
        let target = 3_000_000u32;
        let r = issue3472_run(800, 600, Some(target), Ka::Repeat, 100, 1, 12);
        assert!(
            r.bps <= 1.25 * target as f64,
            "spent {:.2} Mbps against a {:.1} Mbps target ({:.2}x), {:.2} encodes per real frame",
            r.bps / 1e6,
            target as f64 / 1e6,
            r.bps / target as f64,
            r.encodes_per_real
        );
    }

    /// FR-148 D51 B4f, B4g — the frames of the two cells below: 640x360, a
    /// window of 200x120 that changes on every capture, stamped `t_us`.
    fn changing_window(seed: &mut u64, t_us: u64) -> Frame {
        let (w, h) = (640u32, 360u32);
        let mut buf = vec![40u8; (w * h * 4) as usize];
        for y in 120..240u32 {
            for x in 220..420u32 {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 7;
                *seed ^= *seed << 17;
                let i = ((y * w + x) * 4) as usize;
                buf[i..i + 3].copy_from_slice(&seed.to_le_bytes()[..3]);
            }
        }
        Frame {
            width: w,
            height: h,
            stride: w * 4,
            pixel_format: PixelFormat::Bgra,
            data: buf.into(),
            monotonic_us: t_us,
            monitor: 0,
            damage: crate::capture::Damage::Unknown,
            source: None,
        }
    }

    /// The pump's charge at 30 fps where the budget acts, `gated` µs gated.
    fn gate_at_30(gated: u64) -> Option<crate::encode::charge::Gate> {
        Some(crate::encode::charge::Gate {
            gated: std::time::Duration::from_micros(gated),
            interval: std::time::Duration::from_micros(33_333),
        })
    }

    /// FR-148 D51 B4f, B4g — libvpx grants by the pts it is handed. At
    /// 3 Mbit/s and 30 fps, on a screen whose window changes on every
    /// capture, after a 500 ms hold: with today's pts the gap is granted, and
    /// the second after the hold spends more than a second on time does. The
    /// grant is spent over the frames that follow, not in the first: libvpx
    /// lowers its quantizer a few steps a frame. With the hold gated
    /// (`encode::charge`), the frame after it is charged the 33 ms interval,
    /// and the second after the hold is a second on time.
    #[test]
    fn a_hold_charged_the_interval_is_not_granted() {
        use crate::encode::VideoEncoder;
        let mut seed = 0x0b4f_5eed_u64;
        let t0 = std::time::Instant::now();
        let at = |us: u64| t0 + std::time::Duration::from_micros(us);
        let size = |pkts: Vec<EncodedPacket>| pkts.iter().map(|p| p.data.len()).sum::<usize>();
        // The third second on time, after a 2 s settle; then the hold, and
        // three seconds on time after it, frame by frame.
        let mut run = |gated: bool| -> (usize, Vec<usize>) {
            let gate = |held: u64| if gated { gate_at_30(held) } else { None };
            let mut enc = Vp9Encoder::new_with_fps_chroma(640, 360, 30, Vp9Chroma::Yuv444)
                .expect("encoder init");
            VideoEncoder::set_bitrate(&mut enc, 3_000_000);
            let (mut t, mut on_time) = (1_000_u64, 0);
            for i in 0..90 {
                let frame = changing_window(&mut seed, t);
                let n = size(enc.encode_at(&frame, at(t), gate(0)).expect("encode"));
                if i >= 60 {
                    on_time += n;
                }
                t += 33_333;
            }
            t += 500_000;
            let mut after = Vec::new();
            for i in 0..90 {
                let frame = changing_window(&mut seed, t);
                let held = if i == 0 { 500_000 } else { 0 };
                after.push(size(
                    enc.encode_at(&frame, at(t), gate(held)).expect("encode"),
                ));
                t += 33_333;
            }
            (on_time, after)
        };
        let second = |v: &[usize], s: usize| v[30 * s..30 * (s + 1)].iter().sum::<usize>();
        let seconds = |v: &[usize]| [second(v, 0), second(v, 1), second(v, 2)];
        let (today_on_time, today_after) = run(false);
        let (on_time, after) = run(true);
        println!(
            "B4g libvpx: a second on time, today {today_on_time} B, the hold gated {on_time} B; \
             the seconds after the hold, today {:?} B (its first frames {:?} B), the hold gated \
             {:?} B (its first frames {:?} B)",
            seconds(&today_after),
            &today_after[..6],
            seconds(&after),
            &after[..6],
        );
        assert!(
            second(&today_after, 0) * 4 >= today_on_time * 5,
            "today the hold is granted: {:?} B after it against {today_on_time} B on time",
            seconds(&today_after)
        );
        assert!(
            second(&after, 0) * 10 <= on_time * 11,
            "the hold gated: {:?} B after it against {on_time} B on time",
            seconds(&after)
        );
    }

    /// FR-148 D51 B4g — a capture slower than the pump's target: 20 fps on a
    /// 30 fps encoder at 3 Mbit/s (375,000 B a second), on the same screen,
    /// with no hold. With today's pts libvpx is granted each 50 ms gap. Where
    /// the budget acts and nothing was gated, the encode is charged its gap
    /// (`encode::charge`), and each of the three seconds after a 2 s settle
    /// carries about a second's target; B4f charged each frame the 33 ms
    /// interval, and libvpx spent about two thirds of it.
    #[test]
    fn a_slow_capture_charged_its_gaps_spends_its_target() {
        use crate::encode::VideoEncoder;
        const TARGET: usize = 3_000_000 / 8;
        let mut seed = 0x0b4f_5eed_u64;
        let t0 = std::time::Instant::now();
        let at = |us: u64| t0 + std::time::Duration::from_micros(us);
        let size = |pkts: Vec<EncodedPacket>| pkts.iter().map(|p| p.data.len()).sum::<usize>();
        // Five seconds at 20 fps, frame by frame.
        let mut run = |gate: Option<crate::encode::charge::Gate>| -> Vec<usize> {
            let mut enc = Vp9Encoder::new_with_fps_chroma(640, 360, 30, Vp9Chroma::Yuv444)
                .expect("encoder init");
            VideoEncoder::set_bitrate(&mut enc, 3_000_000);
            let mut t = 1_000_u64;
            let mut sizes = Vec::new();
            for _ in 0..100 {
                let frame = changing_window(&mut seed, t);
                sizes.push(size(enc.encode_at(&frame, at(t), gate).expect("encode")));
                t += 50_000;
            }
            sizes
        };
        let second = |v: &[usize], s: usize| v[20 * s..20 * (s + 1)].iter().sum::<usize>();
        let seconds = |v: &[usize]| [0, 1, 2, 3, 4].map(|s| second(v, s));
        let of_target =
            |v: &[usize]| seconds(v).map(|b| format!("{:.2}", b as f64 / TARGET as f64));
        let today = run(None);
        let charged = run(gate_at_30(0));
        println!(
            "B4g libvpx, 20 fps on 30: each second against its target ({TARGET} B), today {:?} B {:?}, \
             charged where the budget acts {:?} B {:?}",
            seconds(&today),
            of_target(&today),
            seconds(&charged),
            of_target(&charged),
        );
        for s in 2..5 {
            let b = second(&charged, s);
            assert!(
                (TARGET * 85 / 100..=TARGET * 115 / 100).contains(&b),
                "second {s}: {b} B against {TARGET} B, {:?}",
                of_target(&charged)
            );
        }
    }
}

#[cfg(test)]
mod fr112_bench {
    //! FR-112 P1 — what one VP9 frame costs at the encode box a 4K host sends
    //! (2048×1080), by bitrate, tile columns, speed and chroma, through the
    //! pump's own `encode_sync` (BGRA → YUV included). The thread asks for its
    //! clock first, as the encoder thread does, so the rows are what the CPU
    //! can do and not what a throttled core does (FR-112 §2). Run by name, in
    //! release, on the host it measures:
    //! `cargo test --release -p roomlerd --lib --features full,vp9-444,vp9-444-bindgen -- --ignored vp9_encode_cost_bench --nocapture --test-threads=1`
    use super::*;
    use std::time::Instant;

    const W: u32 = 2048;
    const H: u32 = 1080;

    fn xorshift(s: &mut u64) -> u8 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        (*s >> 24) as u8
    }

    /// Screen-like BGRA: a static text-like desktop, a window dragged 8 px a
    /// frame, and a 256×256 block that changes wholly (worst-case content).
    fn frames(n: usize) -> Vec<Frame> {
        let (w, h) = (W as usize, H as usize);
        let mut base = vec![0u8; w * h * 4];
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        for row in 0..h {
            let text = (row / 18) % 3 != 2 && (row % 18) < 12;
            for col in 0..w {
                let v = if text && (col / 600) % 2 == 0 {
                    if xorshift(&mut s) > 150 { 30 } else { 235 }
                } else {
                    (200 + ((col + row) % 32) as u8).min(250)
                };
                let i = (row * w + col) * 4;
                base[i] = v;
                base[i + 1] = v;
                base[i + 2] = v;
                base[i + 3] = 255;
            }
        }
        (0..n)
            .map(|k| {
                let mut d = base.clone();
                let (wx, wy) = ((k * 8) % (w - 600), 300usize);
                let mut s = 0x1234_5678_9ABC_DEF0u64;
                for r in 0..400 {
                    for c in 0..600 {
                        let v = if r < 24 {
                            70
                        } else if (r / 16) % 2 == 0 && xorshift(&mut s) > 160 {
                            20
                        } else {
                            245
                        };
                        let i = ((wy + r) * w + wx + c) * 4;
                        d[i] = v;
                        d[i + 1] = v.saturating_add(10);
                        d[i + 2] = v;
                    }
                }
                let mut t = (k as u64 + 1).wrapping_mul(0x2545_F491_4F6C_DD1D);
                for r in 0..256 {
                    for c in 0..256 {
                        let i = ((700 + r) * w + 1600 + c) * 4;
                        d[i] = xorshift(&mut t);
                        d[i + 1] = xorshift(&mut t);
                        d[i + 2] = xorshift(&mut t);
                    }
                }
                Frame {
                    width: W,
                    height: H,
                    stride: W * 4,
                    pixel_format: PixelFormat::Bgra,
                    data: d.into(),
                    monotonic_us: (k as u64) * 16_667,
                    monitor: 0,
                    damage: crate::capture::Damage::Unknown,
                    source: None,
                }
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn one(
        label: &str,
        fps: u32,
        chroma: Vp9Chroma,
        bps: u32,
        cpu: c_int,
        tiles_log2: Option<c_int>,
        max_q: u32,
        fr: &[Frame],
    ) {
        let mut enc = Vp9Encoder::new_with_fps_chroma(W, H, fps, chroma).expect("encoder");
        enc.set_max_quantizer(max_q);
        enc.set_speed(cpu);
        if let Some(t) = tiles_log2 {
            enc.set_ctrl(
                vpx::vp8e_enc_control_id::VP9E_SET_TILE_COLUMNS as c_int,
                t,
                "VP9E_SET_TILE_COLUMNS",
            );
        }
        VideoEncoder::set_bitrate(&mut enc, bps);
        for f in fr.iter().take(30) {
            enc.encode_sync(f).expect("warmup");
        }
        let (mut ms, mut bytes, mut qps) = (Vec::new(), 0usize, Vec::new());
        for f in fr.iter().skip(30) {
            let t = Instant::now();
            let p = enc.encode_sync(f).expect("encode");
            ms.push(t.elapsed().as_secs_f64() * 1000.0);
            bytes += p.iter().map(|x| x.data.len()).sum::<usize>();
            qps.extend(p.iter().filter_map(|x| x.qp));
        }
        ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let n = ms.len();
        let mean = ms.iter().sum::<f64>() / n as f64;
        let qp = if qps.is_empty() {
            -1.0
        } else {
            qps.iter().sum::<i32>() as f64 / qps.len() as f64
        };
        println!(
            "{label:<34} mean {mean:6.2} ms  p50 {:6.2}  p95 {:6.2}  max fps {:5.1}  {:7.0} B/frame  avg q {:4.1}",
            ms[n / 2],
            ms[n * 95 / 100],
            1000.0 / mean,
            bytes as f64 / n as f64,
            qp
        );
    }

    #[test]
    #[ignore = "a benchmark: run by name, in release, on the host it measures"]
    fn vp9_encode_cost_bench() {
        let clock = crate::encode::clock::ask_for_this_thread("bench");
        let fr = frames(150);
        println!(
            "{W}x{H}, 120 frames measured per row, {} logical CPUs, encoder threads {}, clock {clock:?}",
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(0),
            num_cpus_for_encode()
        );
        let q = vp9_direct_max_q_from_env();
        let (y444, y420) = (Vp9Chroma::Yuv444, Vp9Chroma::Yuv420);
        one(
            "444 30fps 17.5M cpu6 tiles4 (today)",
            30,
            y444,
            17_500_000,
            6,
            None,
            q,
            &fr,
        );
        one(
            "444 60fps 25M cpu6 tiles4",
            60,
            y444,
            25_000_000,
            6,
            None,
            q,
            &fr,
        );
        one(
            "444 60fps 25M cpu6 tiles8",
            60,
            y444,
            25_000_000,
            6,
            Some(3),
            q,
            &fr,
        );
        one(
            "444 60fps 25M cpu8 tiles8",
            60,
            y444,
            25_000_000,
            8,
            Some(3),
            q,
            &fr,
        );
        one(
            "420 60fps 25M cpu6 tiles4",
            60,
            y420,
            25_000_000,
            6,
            None,
            q,
            &fr,
        );
    }
}

/// FR-148 P4b-6 step 6d — two temporal layers, decoded by libvpx's own VP9
/// decoder through the same bindings: TL0 decodes the same without TL1 (D1),
/// the marks agree with the bitstream, and a change of the switch lands on a
/// key frame. The ignored `fr148_6d_layer_cost` measures what the layers cost
/// at equal quantizer (D3); the ignored `fr148_6d_fixture` writes the layered
/// stream for a later browser cell.
#[cfg(test)]
mod fr148_p4b6 {
    use super::*;
    use crate::encode::layering::{Holder, Layering, record_bytes};
    use crate::peer::{video_bytes_is_discardable, video_bytes_is_keyframe};
    use sha2::{Digest, Sha256};
    use std::time::{Duration, Instant};

    const W: u32 = 640;
    const H: u32 = 360;
    /// R-14's clip: ten seconds at 30 fps.
    const FRAMES: u64 = 300;
    const WIN_W: usize = 240;
    const WIN_H: usize = 150;
    /// The page the clips move over: wide and tall enough for 300 frames of
    /// the pan (4 px right and 3 px down a frame) and of the scroll (6 px down).
    const PW: usize = W as usize + 4 * FRAMES as usize;
    const PH: usize = H as usize + 6 * FRAMES as usize;

    /// What moves in a clip.
    #[derive(Clone, Copy, Debug)]
    enum Clip {
        /// R-14's: text scrolls 6 px a frame while a window is dragged over it.
        Scroll,
        /// A still desktop: the page and the window, unmoving.
        Still,
        /// Every pixel moves: the page pans 4 px right and 3 px down a frame.
        Pan,
        /// The window dragged over a still page.
        Drag,
        /// Scene cuts: every 15 frames the page jumps 400 px, while the window
        /// is dragged over it.
        Cut,
    }

    /// One step of a xorshift, the page's only randomness: every run draws
    /// the same page.
    fn mix(mut x: u64) -> u64 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    }

    /// BGRA text of `w` × `h` on `paper`: 18 px lines of 8 px glyph cells, in
    /// words of 3 to 9 glyphs, one word in seven blue and one in eleven red,
    /// so both chroma planes carry edges.
    fn text(w: usize, h: usize, seed: u64, paper: [u8; 3]) -> Vec<u8> {
        let mut px = [paper[2], paper[1], paper[0], 255].repeat(w * h);
        let cols = w / 8;
        for line in 0..h / 18 {
            let mut s = mix(seed ^ ((line as u64 + 1) << 20));
            let end = cols / 2 + (s % (cols as u64 / 2)) as usize;
            let (mut col, mut word) = (1, 0u64);
            while col + 3 < end {
                s = mix(s);
                let len = 3 + (s % 7) as usize;
                let ink: [u8; 3] = match (word % 7, word % 11) {
                    (3, _) => [40, 90, 200],
                    (_, 5) => [200, 40, 40],
                    _ => [30, 30, 30],
                };
                for c in col..(col + len).min(end) {
                    s = mix(s);
                    for gy in 0..12 {
                        let bits = (s >> (gy * 5)) & 0x3f;
                        for gx in 0..6 {
                            if (bits >> gx) & 1 == 1 {
                                let o = ((line * 18 + 3 + gy) * w + c * 8 + 1 + gx) * 4;
                                px[o..o + 3].copy_from_slice(&[ink[2], ink[1], ink[0]]);
                            }
                        }
                    }
                }
                col += len + 1;
                word += 1;
            }
        }
        px
    }

    /// The dragged window's corner at frame `k`: 8 px right and 4 px down a
    /// frame, bouncing off the frame's edges.
    fn drag(k: u64) -> (usize, usize) {
        let bounce = |t: usize, span: usize| {
            let p = t % (2 * span);
            if p < span { p } else { 2 * span - p }
        };
        let k = k as usize;
        (
            bounce(40 + 8 * k, W as usize - WIN_W),
            bounce(30 + 4 * k, H as usize - WIN_H),
        )
    }

    /// The pictures every clip is cut from, and the clock its frames are
    /// stamped on.
    struct Scene {
        page: Vec<u8>,
        window: Vec<u8>,
        t0: Instant,
    }

    impl Scene {
        fn new() -> Self {
            let page = text(PW, PH, 0x5eed, [236, 236, 236]);
            let mut window = text(WIN_W, WIN_H, 0x0bad_cafe, [255, 255, 255]);
            for (i, px) in window.chunks_exact_mut(4).enumerate() {
                let (x, y) = (i % WIN_W, i / WIN_W);
                if x == 0 || y == 0 || x == WIN_W - 1 || y == WIN_H - 1 {
                    px[..3].copy_from_slice(&[60, 60, 60]);
                } else if y < 20 {
                    px[..3].copy_from_slice(&[180, 100, 50]);
                }
            }
            Self {
                page,
                window,
                t0: Instant::now(),
            }
        }

        /// Frame `k` of `clip`, stamped at 30 fps.
        fn frame(&self, clip: Clip, k: u64) -> Frame {
            let n = k as usize;
            let (dx, dy) = match clip {
                Clip::Scroll => (0, 6 * n),
                Clip::Pan => (4 * n, 3 * n),
                Clip::Still | Clip::Drag => (0, 0),
                Clip::Cut => (0, n / 15 * 400 % (PH - H as usize)),
            };
            let row = W as usize * 4;
            let mut data = Vec::with_capacity(row * H as usize);
            for y in 0..H as usize {
                let at = ((dy + y) * PW + dx) * 4;
                data.extend_from_slice(&self.page[at..at + row]);
            }
            let window = match clip {
                Clip::Scroll | Clip::Drag | Clip::Cut => Some(drag(k)),
                Clip::Still => Some(drag(0)),
                Clip::Pan => None,
            };
            if let Some((wx, wy)) = window {
                let wrow = WIN_W * 4;
                for y in 0..WIN_H {
                    let at = ((wy + y) * W as usize + wx) * 4;
                    data[at..at + wrow].copy_from_slice(&self.window[y * wrow..(y + 1) * wrow]);
                }
            }
            Frame {
                width: W,
                height: H,
                stride: W * 4,
                pixel_format: PixelFormat::Bgra,
                data: data.into(),
                monotonic_us: 1_000 + k * 33_333,
                monitor: 0,
                damage: crate::capture::Damage::Unknown,
                source: None,
            }
        }
    }

    fn encoder(chroma: Vp9Chroma) -> Vp9Encoder {
        Vp9Encoder::new_with_fps_chroma(W, H, 30, chroma).expect("init")
    }

    /// An encoder whose switch is on from its first frame.
    fn layered(chroma: Vp9Chroma) -> Vp9Encoder {
        let switch = Layering::new();
        switch.set(true);
        encoder(chroma).with_layering(switch)
    }

    /// Frame `k` of `clip` through `enc`: one packet a frame, as libvpx gives
    /// with no lag and no drops.
    fn one(enc: &mut Vp9Encoder, scene: &Scene, clip: Clip, k: u64) -> EncodedPacket {
        let frame = scene.frame(clip, k);
        let at = scene.t0 + Duration::from_micros(k * 33_333);
        let mut out = enc.encode_at(&frame, at, None).expect("encode");
        assert_eq!(out.len(), 1, "frame {k}: one packet");
        out.remove(0)
    }

    /// libvpx's VP9 decoder, through the same bindings as the encoder.
    struct Decoder(vpx::vpx_codec_ctx_t);

    /// A decoded frame's Y, U and V planes, each packed to its width.
    type Planes = [Vec<u8>; 3];

    impl Decoder {
        fn new() -> Self {
            let cfg = vpx::vpx_codec_dec_cfg_t {
                threads: 1,
                w: 0,
                h: 0,
            };
            // SAFETY: libvpx fills the zeroed context; the iface lives for the
            // process; the return is checked.
            let mut ctx: vpx::vpx_codec_ctx_t = unsafe { std::mem::zeroed() };
            let err = unsafe {
                vpx::vpx_codec_dec_init_ver(
                    &mut ctx,
                    vpx::vpx_codec_vp9_dx(),
                    &cfg,
                    0,
                    vpx::VPX_DECODER_ABI_VERSION as c_int,
                )
            };
            assert_eq!(err, vpx::VPX_CODEC_OK, "vpx_codec_dec_init_ver");
            Self(ctx)
        }

        /// One frame's planes, or why libvpx refused it.
        fn decode(&mut self, frame: &[u8]) -> Result<Planes, String> {
            // SAFETY: the context is initialised and `frame` outlives the call.
            let err = unsafe {
                vpx::vpx_codec_decode(
                    &mut self.0,
                    frame.as_ptr(),
                    frame.len() as c_uint,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if err != vpx::VPX_CODEC_OK {
                return Err(format!("vpx_codec_decode: {err:?}"));
            }
            let mut iter: vpx::vpx_codec_iter_t = std::ptr::null();
            // SAFETY: the documented drain. The image stays valid until the
            // next decode, and is copied out below.
            let img = unsafe { vpx::vpx_codec_get_frame(&mut self.0, &mut iter) };
            // SAFETY: a non-null pointer from libvpx is a valid image.
            let img = unsafe { img.as_ref() }.ok_or("no picture out")?;
            assert_eq!(img.bit_depth, 8);
            let (w, h) = (img.d_w as usize, img.d_h as usize);
            let (sx, sy) = (img.x_chroma_shift as usize, img.y_chroma_shift as usize);
            let plane = |i: usize, pw: usize, ph: usize| {
                let mut out = Vec::with_capacity(pw * ph);
                for y in 0..ph {
                    // SAFETY: plane `i` holds `ph` rows `stride[i]` bytes apart,
                    // each at least `pw` long.
                    out.extend_from_slice(unsafe {
                        std::slice::from_raw_parts(
                            img.planes[i].add(y * img.stride[i] as usize),
                            pw,
                        )
                    });
                }
                out
            };
            let (cw, ch) = ((w + sx) >> sx, (h + sy) >> sy);
            Ok([plane(0, w, h), plane(1, cw, ch), plane(2, cw, ch)])
        }
    }

    impl Drop for Decoder {
        fn drop(&mut self) {
            // SAFETY: initialised in `new`.
            unsafe {
                vpx::vpx_codec_destroy(&mut self.0);
            }
        }
    }

    /// The Y PSNR of `got` against `want`, in dB.
    fn psnr(got: &[u8], want: &[u8]) -> f64 {
        let se: u64 = got
            .iter()
            .zip(want)
            .map(|(&a, &b)| u64::from(a.abs_diff(b)).pow(2))
            .sum();
        if se == 0 {
            return 99.0;
        }
        10.0 * (255.0 * 255.0 * got.len() as f64 / se as f64).log10()
    }

    fn sha(planes: &Planes) -> [u8; 32] {
        let mut h = Sha256::new();
        for p in planes {
            h.update(p);
        }
        h.finalize().into()
    }

    /// An encoded clip: its packets, the flags each encode asked libvpx for and
    /// its packet's flags, and the Y PSNR of each frame decoded in step against
    /// the encoder's own input.
    struct Run {
        packets: Vec<EncodedPacket>,
        trace: Vec<(vpx::vpx_enc_frame_flags_t, vpx::vpx_codec_frame_flags_t)>,
        psnr: Vec<f64>,
    }

    /// The first `frames` frames of `clip` through `enc`.
    fn run(mut enc: Vp9Encoder, scene: &Scene, clip: Clip, frames: u64) -> Run {
        let mut dec = Decoder::new();
        let (mut packets, mut db) = (Vec::new(), Vec::new());
        for k in 0..frames {
            let p = one(&mut enc, scene, clip, k);
            let got = dec
                .decode(&p.data)
                .unwrap_or_else(|e| panic!("frame {k}: {e}"));
            db.push(psnr(&got[0], &enc.y_plane));
            packets.push(p);
        }
        Run {
            packets,
            trace: std::mem::take(&mut enc.trace),
            psnr: db,
        }
    }

    /// What a frame's uncompressed header (VP9 6.2) says it updates.
    #[derive(Debug)]
    struct Header {
        key: bool,
        /// `error_resilient_mode`.
        resilient: bool,
        /// `refresh_frame_flags`: the slots the frame is stored in, all eight
        /// on a key frame.
        refresh: u8,
        /// The slot the frame reads LAST from; none on a key frame.
        last_slot: Option<u8>,
        /// `refresh_frame_context`: the frame stores its probabilities.
        keeps_context: bool,
    }

    /// A shown frame's header, profile 0 or 1, read as far as
    /// `frame_context_idx`.
    fn header(frame: &[u8]) -> Header {
        let mut pos = 0;
        let mut read = |n: usize| {
            let mut v = 0u32;
            for _ in 0..n {
                v = (v << 1) | u32::from((frame[pos / 8] >> (7 - pos % 8)) & 1);
                pos += 1;
            }
            v
        };
        assert_eq!(read(2), 2, "frame_marker");
        let low = read(1);
        let profile = (read(1) << 1) | low;
        assert!(profile < 2, "profile {profile}");
        assert_eq!(read(1), 0, "show_existing_frame");
        let key = read(1) == 0;
        assert_eq!(read(1), 1, "show_frame");
        let resilient = read(1) == 1;
        let (refresh, last_slot) = if key {
            assert_eq!(read(24), 0x49_83_42, "frame_sync_code");
            let rgb = read(3) == 7;
            if !rgb {
                read(1); // color_range
            }
            if profile == 1 {
                read(if rgb { 1 } else { 3 }); // subsampling_x and _y, reserved_zero
            }
            read(32); // frame_size
            if read(1) == 1 {
                read(32); // render_size
            }
            (0xff, None)
        } else {
            if !resilient {
                read(2); // reset_frame_context
            }
            let refresh = read(8) as u8;
            let last = read(3) as u8;
            read(1 + 2 * 4); // LAST's sign bias, then GOLDEN's and ALTREF's slot and bias
            if (0..3).all(|_| read(1) == 0) {
                read(32); // frame_size, when no reference's size is found
            }
            if read(1) == 1 {
                read(32); // render_size
            }
            read(1); // allow_high_precision_mv
            if read(1) == 0 {
                read(2); // the interpolation filter, when not switchable
            }
            (refresh, Some(last))
        };
        let keeps_context = !resilient && read(1) == 1;
        Header {
            key,
            resilient,
            refresh,
            last_slot,
            keeps_context,
        }
    }

    /// The stream decoded in full by one decoder and, in step, only the frames
    /// `keep` takes by another.
    #[derive(Debug, Default)]
    struct Alone {
        /// Frames the second decoder got.
        kept: usize,
        /// Kept frames whose Y, U and V planes match the full decode's.
        equal: usize,
        /// The first kept frame that did not match.
        first_unequal: Option<usize>,
        /// The first decode error, of either decoder.
        error: Option<String>,
        /// Each kept frame's index and the SHA-256 of its planes (Y, U, V in
        /// turn), in full and alone.
        sha: Vec<(usize, [u8; 32], [u8; 32])>,
    }

    fn alone(packets: &[EncodedPacket], keep: impl Fn(usize) -> bool) -> Alone {
        let (mut full, mut part) = (Decoder::new(), Decoder::new());
        let mut out = Alone::default();
        for (i, p) in packets.iter().enumerate() {
            let whole = match full.decode(&p.data) {
                Ok(planes) => planes,
                Err(e) => {
                    out.error.get_or_insert(format!("full, frame {i}: {e}"));
                    continue;
                }
            };
            if !keep(i) {
                continue;
            }
            out.kept += 1;
            match part.decode(&p.data) {
                Ok(planes) => {
                    if planes == whole {
                        out.equal += 1;
                    } else {
                        out.first_unequal.get_or_insert(i);
                    }
                    out.sha.push((i, sha(&whole), sha(&planes)));
                }
                Err(e) => {
                    out.error.get_or_insert(format!("alone, frame {i}: {e}"));
                }
            }
        }
        out
    }

    /// Cell 1's control: the clip unlayered, with every second frame dropped,
    /// decodes differently from the first frame after a drop, so the cell can
    /// fail.
    #[test]
    fn dropping_every_second_frame_of_an_unlayered_clip_changes_what_follows() {
        let scene = Scene::new();
        for chroma in [Vp9Chroma::Yuv444, Vp9Chroma::Yuv420] {
            let run = run(encoder(chroma), &scene, Clip::Scroll, FRAMES);
            let got = alone(&run.packets, |i| i % 2 == 0);
            let worst = run.psnr.iter().copied().fold(f64::INFINITY, f64::min);
            eprintln!(
                "FR-148 6d control {}: {} of {} kept frames equal, first unequal {:?}, \
                 error {:?}, worst Y PSNR {worst:.1} dB",
                chroma.as_str(),
                got.equal,
                got.kept,
                got.first_unequal,
                got.error
            );
            assert_eq!(got.kept, FRAMES as usize / 2);
            assert!(
                got.error.is_some() || got.first_unequal == Some(2),
                "{}: a dropped frame changes what follows",
                chroma.as_str()
            );
        }
    }

    /// Cell 1 (D1, R-14): with the switch on, the key frame and the TL0 frames
    /// decode to the same Y, U and V planes with every TL1 frame dropped as in
    /// the whole stream, in both chroma forms, and every decode succeeds. It
    /// holds with error resilience on every layered frame, and failed without
    /// (D1's first run: frame 2 decoded differently alone, frame 4 failed). The
    /// whole stream is the picture: each frame's Y PSNR against the encoder's
    /// input clears 25 dB.
    #[test]
    fn tl0_decodes_the_same_without_tl1() {
        let scene = Scene::new();
        for chroma in [Vp9Chroma::Yuv444, Vp9Chroma::Yuv420] {
            let run = run(layered(chroma), &scene, Clip::Scroll, FRAMES);
            let tl1 = run.packets.iter().filter(|p| p.discardable).count();
            let got = alone(&run.packets, |i| !run.packets[i].discardable);
            let worst = run.psnr.iter().copied().fold(f64::INFINITY, f64::min);
            eprintln!(
                "FR-148 6d D1 {}: {} of {} TL0 frames equal alone, first unequal {:?}, \
                 error {:?}, worst Y PSNR {worst:.1} dB",
                chroma.as_str(),
                got.equal,
                got.kept,
                got.first_unequal,
                got.error
            );
            let chroma = chroma.as_str();
            assert_eq!(tl1, FRAMES as usize / 2, "{chroma}: every second frame");
            assert!(
                run.packets.iter().all(|p| header(&p.data).resilient),
                "{chroma}"
            );
            assert_eq!(got.error, None, "{chroma}");
            assert_eq!(got.kept, FRAMES as usize - tl1, "{chroma}");
            assert_eq!(got.equal, got.kept, "{chroma}: TL0 decodes the same alone");
            assert!(worst > 25.0, "{chroma}: worst Y PSNR {worst:.1} dB");
        }
    }

    /// Cell 2: bit 1 on exactly the discardable frames. With the switch on, a
    /// TL1 record reads `0x02`, a TL0 delta's `0x00` and the key frame's `0x01`,
    /// through `video_bytes_is_keyframe` and `video_bytes_is_discardable`. The
    /// mark is the bitstream's: a TL1 frame refreshes no slot and keeps no
    /// context, a TL0 delta refreshes the slot it reads LAST from, and libvpx's
    /// own `VPX_FRAME_IS_DROPPABLE` agrees (it reads TL1 droppable without error
    /// resilience too, where cell 1 showed it was not). With the switch off no
    /// record has bit 1, and no frame is error resilient.
    #[test]
    fn bit_1_is_set_on_exactly_the_discardable_frames() {
        let scene = Scene::new();
        for chroma in [Vp9Chroma::Yuv444, Vp9Chroma::Yuv420] {
            for on in [true, false] {
                let enc = if on { layered(chroma) } else { encoder(chroma) };
                let run = run(enc, &scene, Clip::Scroll, 60);
                for (k, (p, &(_, got))) in run.packets.iter().zip(&run.trace).enumerate() {
                    let tl1 = on && k % 2 == 1;
                    let why = format!("{} on {on}, frame {k}", chroma.as_str());
                    let wire = record_bytes(p, k as u64);
                    let flags = match (k, tl1) {
                        (0, _) => 0x01,
                        (_, true) => 0x02,
                        _ => 0x00,
                    };
                    assert_eq!(wire[4], flags, "{why}");
                    assert_eq!(video_bytes_is_keyframe(&wire), k == 0, "{why}");
                    assert_eq!(video_bytes_is_discardable(&wire), tl1, "{why}");
                    let droppable = (got & vpx::VPX_FRAME_IS_DROPPABLE) != 0;
                    assert_eq!(droppable, tl1, "{why}: VPX_FRAME_IS_DROPPABLE");
                    let h = header(&p.data);
                    assert_eq!(h.key, k == 0, "{why}");
                    assert_eq!(h.resilient, on, "{why}: error resilient");
                    if let Some(last) = h.last_slot {
                        assert_eq!(h.refresh == 0, tl1, "{why}: refreshes no slot");
                        assert_eq!(h.keeps_context, !tl1 && !h.resilient, "{why}");
                        assert!(tl1 || h.refresh & (1 << last) != 0, "{why}: LAST");
                    }
                }
            }
        }
    }

    /// Cell 3: a change of the switch lands on a key frame (D5). Off to on at
    /// frame 60: frame 60 is a key frame, and TL1 starts at 61. On to off at
    /// frame 151, a TL1 slot: frame 151 is a key frame, and no packet after it
    /// is discardable. Error resilience switches at those two key frames, and
    /// the whole stream decodes, across both changes.
    #[test]
    fn a_change_of_the_switch_lands_on_a_key_frame() {
        let scene = Scene::new();
        for chroma in [Vp9Chroma::Yuv444, Vp9Chroma::Yuv420] {
            let switch = Layering::new();
            let mut enc = encoder(chroma).with_layering(switch.clone());
            let mut dec = Decoder::new();
            for k in 0..200 {
                match k {
                    60 => switch.set(true),
                    151 => switch.set(false),
                    _ => {}
                }
                let p = one(&mut enc, &scene, Clip::Scroll, k);
                let why = format!("{} frame {k}", chroma.as_str());
                dec.decode(&p.data).unwrap_or_else(|e| panic!("{why}: {e}"));
                assert_eq!(p.is_keyframe, [0, 60, 151].contains(&k), "{why}");
                assert_eq!(p.discardable, (61..151).contains(&k) && k % 2 == 1, "{why}");
                let resilient = header(&p.data).resilient;
                assert_eq!(resilient, (60..151).contains(&k), "{why}: error resilient");
            }
        }
    }

    /// Cell 4: an encoder built without a switch never layers, and nor does one
    /// whose switch stays off: no packet is discardable, every frame is asked
    /// with master's flags (a forced key frame first, then none), no frame is
    /// error resilient, and every delta refreshes the slot it reads LAST from
    /// and keeps its context.
    #[test]
    fn an_encoder_whose_switch_is_never_on_never_layers() {
        let scene = Scene::new();
        let force = vpx::VPX_EFLAG_FORCE_KF as vpx::vpx_enc_frame_flags_t;
        for chroma in [Vp9Chroma::Yuv444, Vp9Chroma::Yuv420] {
            for enc in [
                encoder(chroma),
                encoder(chroma).with_layering(Layering::new()),
            ] {
                let run = run(enc, &scene, Clip::Scroll, 40);
                for (k, (p, &(asked, got))) in run.packets.iter().zip(&run.trace).enumerate() {
                    let why = format!("{} frame {k}", chroma.as_str());
                    assert!(!p.discardable, "{why}");
                    assert_eq!(asked, if k == 0 { force } else { 0 }, "{why}");
                    assert_eq!(got & vpx::VPX_FRAME_IS_DROPPABLE, 0, "{why}");
                    let h = header(&p.data);
                    assert!(!h.resilient, "{why}");
                    if let Some(last) = h.last_slot {
                        assert_ne!(h.refresh & (1 << last), 0, "{why}");
                        assert!(h.keeps_context, "{why}");
                    }
                }
            }
        }
    }

    /// Cell 6: a key frame is never discardable, also when it is forced with
    /// the switch on at a TL1 slot (frames 7 and 20): it takes the TL0 slot,
    /// asks libvpx for the key frame alone, and TL1 restarts after it.
    #[test]
    fn a_key_frame_is_never_discardable() {
        let scene = Scene::new();
        let force = vpx::VPX_EFLAG_FORCE_KF as vpx::vpx_enc_frame_flags_t;
        for chroma in [Vp9Chroma::Yuv444, Vp9Chroma::Yuv420] {
            let mut enc = layered(chroma);
            let mut dec = Decoder::new();
            let mut key_at = 0;
            for k in 0..30 {
                if k == 7 || k == 20 {
                    enc.request_keyframe();
                    key_at = k;
                }
                let p = one(&mut enc, &scene, Clip::Scroll, k);
                let why = format!("{} frame {k}", chroma.as_str());
                dec.decode(&p.data).unwrap_or_else(|e| panic!("{why}: {e}"));
                assert_eq!(p.is_keyframe, k == key_at, "{why}");
                assert_eq!(p.discardable, (k - key_at) % 2 == 1, "{why}");
                assert_eq!(enc.trace[k as usize].0 == force, k == key_at, "{why}");
                assert!(header(&p.data).resilient, "{why}: still layered");
            }
        }
    }

    /// libvpx's own decisions keep TL0 whole: its key frames (a
    /// `ROOMLERD_VP9_KF_SECONDS` cadence, here every 7 frames, so some land on
    /// a frame asked as TL1) and its scene handling under the screen tune (a
    /// cut every 15 frames, on both layers' slots). No key frame is
    /// discardable, TL0 decodes the same without TL1, and the picture holds.
    #[test]
    fn libvpx_s_own_key_frames_and_scene_cuts_keep_tl0_whole() {
        let scene = Scene::new();
        for chroma in [Vp9Chroma::Yuv444, Vp9Chroma::Yuv420] {
            for (clip, every) in [(Clip::Scroll, Some(7)), (Clip::Cut, None)] {
                let mut enc = layered(chroma);
                if let Some(every) = every {
                    enc.cfg.kf_mode = vpx::vpx_kf_mode::VPX_KF_AUTO;
                    enc.cfg.kf_min_dist = 0;
                    enc.cfg.kf_max_dist = every;
                    // SAFETY: ctx is alive; the key-frame cadence is runtime-settable.
                    let err = unsafe { vpx::vpx_codec_enc_config_set(&mut enc.ctx, &enc.cfg) };
                    assert_eq!(err, vpx::VPX_CODEC_OK);
                }
                let run = run(enc, &scene, clip, 90);
                let keys: Vec<usize> = (0..run.packets.len())
                    .filter(|&i| run.packets[i].is_keyframe)
                    .collect();
                let asked_tl1 = |i: usize| (run.trace[i].0 & TL1_FLAGS) != 0;
                let got = alone(&run.packets, |i| !run.packets[i].discardable);
                let worst = run.psnr.iter().copied().fold(f64::INFINITY, f64::min);
                let why = format!("{} {clip:?}", chroma.as_str());
                eprintln!(
                    "FR-148 6d {why}: key frames at {keys:?}, {} of {} TL0 equal alone, \
                     error {:?}, worst Y PSNR {worst:.1} dB",
                    got.equal, got.kept, got.error
                );
                assert!(
                    run.packets
                        .iter()
                        .all(|p| !(p.is_keyframe && p.discardable))
                );
                if every.is_some() {
                    assert!(
                        keys.iter().any(|&i| asked_tl1(i)),
                        "{why}: a key frame asked TL1"
                    );
                }
                assert_eq!(got.error, None, "{why}");
                assert_eq!(got.equal, got.kept, "{why}: TL0 decodes the same alone");
                assert!(worst > 25.0, "{why}: worst Y PSNR {worst:.1} dB");
            }
        }
    }

    /// FR-148 P4b-6 step 6e, on a refusing stand-in: when libvpx refuses error
    /// resilience, the encoder's cached config keeps the value libvpx holds,
    /// so the next config set (a rate change) does not carry the refused value
    /// to libvpx. The switch is dropped, the holder reads the refusal, the
    /// change lands nowhere, and the refusal turns the switch off where it is
    /// stored, before the next encode.
    #[test]
    fn the_refused_error_resilience_leaves_cfg_as_libvpx_holds_it() {
        let scene = Scene::new();
        for chroma in [Vp9Chroma::Yuv444, Vp9Chroma::Yuv420] {
            let switch = Layering::new();
            let mut enc = encoder(chroma).with_layering(switch.clone());
            for k in 0..3 {
                one(&mut enc, &scene, Clip::Scroll, k);
            }
            enc.refuse_config_set = true;
            switch.set(true);
            let p = one(&mut enc, &scene, Clip::Scroll, 3);
            let why = chroma.as_str();
            assert!(
                !p.is_keyframe && !p.discardable,
                "{why}: the change lands nowhere"
            );
            assert!(!header(&p.data).resilient, "{why}");
            assert_eq!(switch.holder(), Holder::Refused, "{why}");
            assert!(!switch.is_on(), "{why}: the refusal turns the switch off");
            assert_eq!(
                enc.cfg.g_error_resilient, 0,
                "{why}: cfg as libvpx holds it"
            );
            enc.refuse_config_set = false;
            enc.set_bitrate(enc.target_bitrate / 2);
            for k in 4..12 {
                let p = one(&mut enc, &scene, Clip::Scroll, k);
                let resilient = header(&p.data).resilient;
                assert!(
                    !resilient,
                    "{why} frame {k}: error resilient after a rate change"
                );
                assert!(!p.discardable, "{why} frame {k}");
            }
        }
    }

    /// FR-148 P4b-6 step 6e, the build's half: an encoder whose rate control
    /// is not CBR turns the switch off as it takes it, so its first frame and
    /// every one after it are unlayered, though the switch was on. (The cell
    /// sets the cached config as a VBR build reads it; libvpx is untouched.)
    #[test]
    fn an_encoder_built_under_vbr_turns_the_switch_off_before_its_first_frame() {
        let scene = Scene::new();
        for chroma in [Vp9Chroma::Yuv444, Vp9Chroma::Yuv420] {
            let switch = Layering::new();
            switch.set(true);
            let mut enc = encoder(chroma);
            enc.cfg.rc_end_usage = vpx::vpx_rc_mode::VPX_VBR;
            let mut enc = enc.with_layering(switch.clone());
            let why = chroma.as_str();
            assert!(!switch.is_on(), "{why}: off at the build");
            assert_eq!(switch.holder(), Holder::Libvpx { cbr: false }, "{why}");
            for k in 0..6 {
                let p = one(&mut enc, &scene, Clip::Scroll, k);
                assert_eq!(p.is_keyframe, k == 0, "{why} frame {k}");
                assert!(!p.discardable, "{why} frame {k}: unlayered");
                assert!(!header(&p.data).resilient, "{why} frame {k}");
            }
        }
    }

    /// What one encode of a clip cost.
    struct Cost {
        key: usize,
        /// Mean bytes per delta, per TL0 delta and per TL1 frame.
        delta: f64,
        tl0: f64,
        tl1: f64,
        /// Mean encode time per frame, ms.
        ms: f64,
    }

    /// `clip` through `enc` with libvpx's quantizer pinned at `q` (both bounds,
    /// so neither the layers nor the rate target move it). Every frame's
    /// header must say `resilient`.
    fn cost(mut enc: Vp9Encoder, scene: &Scene, clip: Clip, q: u32, resilient: bool) -> Cost {
        enc.cfg.rc_min_quantizer = q;
        enc.cfg.rc_max_quantizer = q;
        // SAFETY: ctx is alive; only the two runtime-settable bounds changed.
        let err = unsafe { vpx::vpx_codec_enc_config_set(&mut enc.ctx, &enc.cfg) };
        assert_eq!(err, vpx::VPX_CODEC_OK, "pin q {q}");
        let (mut spent, mut sizes) = (Duration::ZERO, Vec::new());
        for k in 0..FRAMES {
            let frame = scene.frame(clip, k);
            let at = scene.t0 + Duration::from_micros(k * 33_333);
            let started = Instant::now();
            let out = enc.encode_at(&frame, at, None).expect("encode");
            spent += started.elapsed();
            assert_eq!(out.len(), 1, "frame {k}: one packet");
            assert_eq!(header(&out[0].data).resilient, resilient, "frame {k}");
            sizes.push((out[0].data.len(), out[0].discardable));
        }
        let mean = |take: &dyn Fn(bool) -> bool| {
            let picked: Vec<usize> = sizes[1..]
                .iter()
                .filter(|(_, d)| take(*d))
                .map(|(n, _)| *n)
                .collect();
            picked.iter().sum::<usize>() as f64 / picked.len().max(1) as f64
        };
        Cost {
            key: sizes[0].0,
            delta: mean(&|_| true),
            tl0: mean(&|d| !d),
            tl1: mean(&|d| d),
            ms: spent.as_secs_f64() * 1000.0 / FRAMES as f64,
        }
    }

    /// Cell 7 (D3, R-15), recorded, not gated: what two layers cost at equal
    /// quantizer, and what each part costs. Bytes per delta (the key frame
    /// apart) unlayered, unlayered with error resilience, layered as built
    /// (with it), and layered without it (D1's first run, which TL0 cannot
    /// decode alone); each against unlayered; TL0's and TL1's means as built;
    /// and the mean encode time per frame. Over the R-14 clip, a still desktop,
    /// a pan and the dragged window alone, at three quantizers over libvpx's
    /// 0-63, in both chroma forms.
    #[test]
    #[ignore = "FR-148 D3, a measurement: run by name, in release, with --nocapture"]
    fn fr148_6d_layer_cost() {
        let scene = Scene::new();
        println!(
            "| chroma | clip | q | key B | unlayered B/delta | +ER | layered+ER (built) | \
             layered no ER | built/unlayered | no ER/unlayered | +ER/unlayered | TL0 B | TL1 B | \
             ms unlayered | ms built |"
        );
        println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|");
        for chroma in [Vp9Chroma::Yuv444, Vp9Chroma::Yuv420] {
            for clip in [Clip::Scroll, Clip::Still, Clip::Pan, Clip::Drag] {
                for q in [16, 32, 48] {
                    let plain = cost(encoder(chroma), &scene, clip, q, false);
                    let mut resilient = encoder(chroma);
                    assert!(resilient.set_error_resilient(true));
                    let resilient = cost(resilient, &scene, clip, q, true);
                    let built = cost(layered(chroma), &scene, clip, q, true);
                    // The switch's change already taken, so no resilience is set.
                    let mut bare = layered(chroma);
                    bare.layered = true;
                    let bare = cost(bare, &scene, clip, q, false);
                    println!(
                        "| {} | {clip:?} | {q} | {} | {:.0} | {:.0} | {:.0} | {:.0} | {:.3} | \
                         {:.3} | {:.3} | {:.0} | {:.0} | {:.2} | {:.2} |",
                        chroma.as_str(),
                        plain.key,
                        plain.delta,
                        resilient.delta,
                        built.delta,
                        bare.delta,
                        built.delta / plain.delta,
                        bare.delta / plain.delta,
                        resilient.delta / plain.delta,
                        built.tl0,
                        built.tl1,
                        plain.ms,
                        built.ms
                    );
                }
            }
        }
    }

    /// Cell 8 (R-29): the layered R-14 clip's stream in both chroma forms, for
    /// a later browser cell. Each frame's bytes, and a manifest of each frame's
    /// index, layer, key flag, size and pts, with each TL0 frame's decoded
    /// planes' SHA-256 in full and TL0-only. Written under the temp dir as
    /// `fr148-6d-fixture/<chroma>/`; never committed.
    #[test]
    #[ignore = "FR-148 R-29, writes the 6d fixture: run by name"]
    fn fr148_6d_fixture() {
        use std::fmt::Write as _;
        let scene = Scene::new();
        let root = std::env::temp_dir().join("fr148-6d-fixture");
        for chroma in [Vp9Chroma::Yuv444, Vp9Chroma::Yuv420] {
            let dir = root.join(chroma.as_str());
            std::fs::create_dir_all(&dir).expect("the fixture's folder");
            let run = run(layered(chroma), &scene, Clip::Scroll, FRAMES);
            let got = alone(&run.packets, |i| !run.packets[i].discardable);
            assert_eq!((got.error.as_deref(), got.equal), (None, got.kept));
            let mut manifest =
                String::from("index\tlayer\tkey\tsize\tpts_us\tsha256_full\tsha256_tl0\n");
            for (i, p) in run.packets.iter().enumerate() {
                let name = format!("frame-{i:03}.vp9");
                std::fs::write(dir.join(name), &p.data).expect("a frame");
                let (full, part) = got
                    .sha
                    .iter()
                    .find(|s| s.0 == i)
                    .map(|s| (hex::encode(s.1), hex::encode(s.2)))
                    .unwrap_or_default();
                let layer = if p.discardable { "TL1" } else { "TL0" };
                let pts = 1_000 + i as u64 * 33_333;
                let key = u8::from(p.is_keyframe);
                let size = p.data.len();
                let _ = writeln!(
                    manifest,
                    "{i}\t{layer}\t{key}\t{size}\t{pts}\t{full}\t{part}"
                );
            }
            std::fs::write(dir.join("manifest.tsv"), manifest).expect("the manifest");
            println!("FR-148 6d fixture: {}", dir.display());
        }
    }
}
