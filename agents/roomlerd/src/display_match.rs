// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! rc.191 — match the remote display mode to the viewer ("display match").
//!
//! The field sharpness saga (2026-07-16) proved the only truly crisp remote
//! text chain is 1:1 END-TO-END: the host renders its desktop at (or below)
//! the viewer's stage size, the stream carries those pixels untouched, and
//! the viewer paints them 1:1. Any resample anywhere — the agent's downscale,
//! the browser's contain-scale — smears ClearType. RDP solves this by
//! CHANGING the session resolution; this module is our equivalent (RustDesk
//! calls it "adjust resolution"):
//!
//! * Browser (opt-in toggle) sends `rc:display-match {width, height}` — the
//!   viewer's stage size in physical pixels.
//! * The agent picks the LARGEST supported display mode that FITS WITHIN the
//!   request (so the mode maps ≤1:1 into the stage; combined with the
//!   rc.191 snap-to-native the whole chain then runs 1:1) and switches the
//!   primary display to it.
//! * `{enable: false}` — or the control channel closing, or the agent
//!   process exiting — restores the original mode.
//!
//! Windows-only v1. The switch uses `CDS_FULLSCREEN`, which Windows defines
//! as a TEMPORARY mode change: if the agent process dies without restoring,
//! the OS reverts on its own — crash-safe by construction. The explicit
//! restore (`ChangeDisplaySettingsExW(NULL, NULL, …)`) covers the orderly
//! paths (toggle off, session end).
//!
//! FR-108 — **never on a screen someone is using.** The viewer's toggle is ON
//! by default, so every request is decided by the device ([`request_for`]):
//! the owner's `display_match` (`auto` | `always` | `never`), and under `auto`
//! who is at the screen ([`crate::presence`]). Every request gets one answer,
//! `rc:display-match.state` ([`state_json`]), so the viewer can say what
//! happened instead of guessing.
//!
//! FR-97 P3e-2 — **a person's own X11 display** as well (a per-user install in
//! an X11 session, [`x11_offered`]): the one active output switched to a mode
//! it already lists, with a restore guard that a crash cannot strand, since an
//! X11 mode outlives the process that set it. Who is at that screen comes from
//! the X idle clock (`presence`). Kill switch `ROOMLERD_X11_DISPLAY_MATCH=0`.
//!
//! FR-97 P2d-2b — **a Mac's main display** ([`mac_offered`]): switched to a
//! mode it lists, at the scale it shows (a HiDPI desktop stays HiDPI) and at
//! its refresh rate where offered ([`pick_mac_mode`]), through
//! `CGDisplaySetDisplayMode`. That mode belongs to the process that set it: the
//! window server puts the person's own mode back when the process ends, killed
//! included (measured on a tart Mac, FR-97 §8), so a Mac needs no restore
//! guard, as Windows' `CDS_FULLSCREEN` needs none. One active display only, as
//! on X11. Who is at that screen comes from the HID idle clock (`presence`).
//! Kill switch `ROOMLERD_MAC_DISPLAY_MATCH=0`.

use crate::config::DisplayMatchPolicy;
use crate::presence::{PersonAgo, Presence};

/// Pick the largest mode (by area) that fits entirely within the requested
/// box; ties broken toward the mode closest to the request's aspect. Returns
/// `None` when no mode fits (pathologically small request) — callers should
/// then leave the display alone rather than switch to something tiny.
///
/// Pure + platform-independent so the policy is unit-tested everywhere.
pub fn pick_display_mode(modes: &[(u32, u32)], req_w: u32, req_h: u32) -> Option<(u32, u32)> {
    let mut best: Option<(u32, u32)> = None;
    let mut best_key = (0u64, f64::MAX);
    let req_aspect = if req_h > 0 {
        req_w as f64 / req_h as f64
    } else {
        16.0 / 9.0
    };
    for &(w, h) in modes {
        if w == 0 || h == 0 || w > req_w || h > req_h {
            continue;
        }
        let area = (w as u64) * (h as u64);
        let aspect_gap = (w as f64 / h as f64 - req_aspect).abs();
        // Larger area wins; equal areas prefer the aspect closest to the
        // stage (letterboxes less).
        if area > best_key.0 || (area == best_key.0 && aspect_gap < best_key.1) {
            best_key = (area, aspect_gap);
            best = Some((w, h));
        }
    }
    best
}

/// FR-97 P2d-2b — one mode of a Mac display, as CoreGraphics lists it. Plain
/// data, so the choice in [`pick_mac_mode`] is tested on every platform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MacMode {
    /// `CGDisplayModeGetIODisplayModeID`: which mode this is.
    pub id: i32,
    /// The desktop's size in points, the unit the person's interface is laid
    /// out in.
    pub points: (u32, u32),
    /// Its size in pixels: what the capture carries, and what the viewer's
    /// stage is measured in.
    pub pixels: (u32, u32),
    /// The refresh rate in Hz, `0.0` where the display does not say.
    pub hz: f64,
    /// `CGDisplayModeIsUsableForDesktopGUI`.
    pub usable: bool,
}

impl MacMode {
    /// Pixels per point across, ×100 so two modes compare exactly: 100 is a
    /// 1x desktop, 200 a HiDPI one.
    fn scale(&self) -> u32 {
        match self.points.0 {
            0 => 0,
            pw => self.pixels.0 * 100 / pw,
        }
    }
}

/// FR-97 P2d-2b — the mode a Mac takes for a viewer's `req_w × req_h` pixels:
/// among the usable modes at `start`'s scale, the largest in pixels that fits
/// ([`pick_display_mode`]), so a HiDPI desktop stays HiDPI and its text keeps
/// the size the person reads it at. At that size, `start`'s refresh rate where
/// it is offered (a 120 Hz panel stays at 120 Hz), else the highest. `None`
/// when nothing fits. Pure.
pub fn pick_mac_mode(
    modes: &[MacMode],
    start: &MacMode,
    req_w: u32,
    req_h: u32,
) -> Option<MacMode> {
    let scale = start.scale();
    let candidates = || modes.iter().filter(move |m| m.usable && m.scale() == scale);
    let mut sizes: Vec<(u32, u32)> = Vec::new();
    for m in candidates() {
        if !sizes.contains(&m.pixels) {
            sizes.push(m.pixels);
        }
    }
    let size = pick_display_mode(&sizes, req_w, req_h)?;
    let start_rate = |m: &MacMode| (m.hz - start.hz).abs() < 0.5;
    candidates()
        .filter(|m| m.pixels == size)
        .max_by(|a, b| {
            (start_rate(a), a.hz)
                .partial_cmp(&(start_rate(b), b.hz))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .copied()
}

/// FR-108 P2 — a 60 Hz modeline for exactly `w × h`, named `roomler-WxH`: the
/// name, and the timings as `xrandr --newmode` and an xorg.conf `Modeline`
/// take them. The dummy driver takes any size (spec §8 row 5), so the timings
/// only have to sit inside the virtual desktop's Monitor ranges: fixed reduced
/// blanking (160 px across, 30 lines down) and the clock 60 Hz needs. Pure and
/// platform-independent.
pub fn modeline(w: u32, h: u32) -> (String, String) {
    let (htotal, vtotal) = (u64::from(w) + 160, u64::from(h) + 30);
    let khz = htotal * vtotal * 60 / 1000;
    let timings = format!(
        "{}.{:02} {} {} {} {} {} {} {} {} +hsync +vsync",
        khz / 1000,
        (khz % 1000) / 10,
        w,
        w + 48,
        w + 80,
        htotal,
        h,
        h + 3,
        h + 8,
        vtotal
    );
    (format!("roomler-{w}x{h}"), timings)
}

/// FR-108 P2 — the mode a virtual desktop takes for a viewer's `req_w × req_h`.
/// The request itself, since the dummy driver takes any size, made even on both
/// axes for the encoders. Scaled down, keeping the aspect, until it fits the
/// framebuffer (4 bytes a pixel) and 8192 a side. `None` below 640×480: a
/// pathologically small request leaves the display alone, as on Windows. Pure.
pub fn virtual_mode_for(req_w: u32, req_h: u32, video_ram_kib: u64) -> Option<(u32, u32)> {
    let (mut w, mut h) = (req_w & !1, req_h & !1);
    let cap_px = video_ram_kib * 1024 / 4;
    while u64::from(w) * u64::from(h) > cap_px || w > 8192 || h > 8192 {
        w = (w / 10 * 9) & !1;
        h = (h / 10 * 9) & !1;
    }
    (w >= 640 && h >= 480).then_some((w, h))
}

/// FR-108 P2 — bumped after every switch and every restore, so a capture that
/// sized itself when it opened (X11's) knows to open again at the new size.
static MODE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many times the mode has changed under this daemon.
pub fn mode_generation() -> u64 {
    MODE_GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

/// `xrandr --current`: the first connected output, the name of its current
/// mode (the line marked `*`), and the screen's current size. Pure.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_xrandr_current(s: &str) -> Option<(String, String, (u32, u32))> {
    let mut lines = s.lines();
    let screen = lines.next()?;
    let cur = screen.split("current ").nth(1)?;
    let mut it = cur.split(['x', ',']).map(str::trim);
    let w = it.next()?.parse().ok()?;
    let h = it.next()?.parse().ok()?;
    let mut output = None;
    for line in lines {
        if output.is_none() {
            if line.contains(" connected") {
                output = line.split_whitespace().next().map(str::to_string);
            }
            continue;
        }
        if !line.starts_with(' ') {
            break;
        }
        if line.contains('*') {
            let mode = line.split_whitespace().next()?.to_string();
            return Some((output?, mode, (w, h)));
        }
    }
    None
}

/// FR-108 P2 — the Linux virtual desktop's switch, through `xrandr` on the
/// daemon's own Xorg with the dummy driver: a `roomler-WxH` mode added for the
/// request, then made current, and on restore the start mode made current
/// again and the added modes removed (in that order: X refuses to delete the
/// mode in use). Nobody else drives this display, so the start mode read at
/// the first switch is the desktop's own.
#[cfg(target_os = "linux")]
mod lin {
    use std::process::Command;
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;

    struct State {
        display: String,
        output: String,
        start: String,
        added: Vec<String>,
    }

    /// `None` until the first switch, and again after the restore.
    static STATE: Mutex<Option<State>> = Mutex::new(None);

    fn xrandr(dpy: &str, args: &[&str]) -> Result<String, String> {
        let out = Command::new("xrandr")
            .env("DISPLAY", dpy)
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    /// `(output, current mode, current WxH)`.
    pub fn current(dpy: &str) -> Option<(String, String, (u32, u32))> {
        super::parse_xrandr_current(&xrandr(dpy, &["--current"]).ok()?)
    }

    pub fn apply_mode(dpy: &str, w: u32, h: u32) -> Result<(), i32> {
        let (output, cur_mode, _) = current(dpy).ok_or(-2)?;
        let mut st = super::lock(&STATE);
        let state = st.get_or_insert_with(|| State {
            display: dpy.to_string(),
            output: output.clone(),
            start: cur_mode,
            added: Vec::new(),
        });
        let (name, timings) = super::modeline(w, h);
        let mut newmode = vec!["--newmode", name.as_str()];
        newmode.extend(timings.split_whitespace());
        // A mode of that name left from an earlier switch refuses `--newmode`
        // harmlessly, and `--addmode` then finds it.
        let _ = xrandr(dpy, &newmode);
        let _ = xrandr(dpy, &["--addmode", &output, &name]);
        if name != state.start && !state.added.contains(&name) {
            state.added.push(name.clone());
        }
        let switched = xrandr(dpy, &["--output", &output, "--mode", &name]);
        super::MODE_GENERATION.fetch_add(1, Ordering::AcqRel);
        if let Err(e) = switched {
            // ⚠️ The parameter is `dpy`, never `display`: tracing's macros
            // bring their own `display` helper into scope, and it shadows a
            // variable of that name (items are not hygienic). rustc 1.95 then
            // crashed rendering the type error instead of reporting it.
            tracing::warn!(dpy = %dpy, %name, %e, "display-match: xrandr refused the mode");
            return Err(-3);
        }
        match current(dpy) {
            Some((_, _, wh)) if wh == (w, h) => Ok(()),
            other => {
                tracing::warn!(dpy = %dpy, %name, ?other, "display-match: the screen did not follow the mode");
                Err(-4)
            }
        }
    }

    /// Back to the start mode, then the added modes removed. No-op when no
    /// switch happened.
    pub fn restore() {
        let Some(st) = super::lock(&STATE).take() else {
            return;
        };
        if let Err(e) = xrandr(&st.display, &["--output", &st.output, "--mode", &st.start]) {
            tracing::warn!(display = %st.display, start = %st.start, %e, "display-match: restore failed");
        }
        for name in &st.added {
            let _ = xrandr(&st.display, &["--delmode", &st.output, name]);
            let _ = xrandr(&st.display, &["--rmmode", name]);
        }
        super::MODE_GENERATION.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(any(target_os = "linux", all(target_os = "macos", feature = "enigo-input")))]
fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// FR-97 P3e-2 — kill switch `ROOMLERD_X11_DISPLAY_MATCH=0`.
pub fn x11_enabled() -> bool {
    tunnel_core::env::flag("X11_DISPLAY_MATCH", true)
}

/// FR-97 P3e-2 — display match may switch this process's own X11 display: a
/// per-user install in an X11 session (an X display and no Wayland one), not
/// the daemon's virtual desktop, with the switch on. The `enigo-input` build
/// carries the X idle clock that tells whether someone is at that screen
/// (`presence`); without it nothing would ever read as unattended.
pub fn x11_offered() -> bool {
    cfg!(all(target_os = "linux", feature = "enigo-input"))
        && x11_enabled()
        && std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty())
        && std::env::var_os("WAYLAND_DISPLAY").is_none_or(|w| w.is_empty())
        && !crate::virtual_desktop::active()
}

/// FR-97 P2d-2b — kill switch `ROOMLERD_MAC_DISPLAY_MATCH=0`.
pub fn mac_enabled() -> bool {
    tunnel_core::env::flag("MAC_DISPLAY_MATCH", true)
}

/// FR-97 P2d-2b — display match may switch a Mac's main display: the
/// `enigo-input` build, whose keep-busy host reads the session's lock for
/// `presence`, with the switch on. Asked of the switch and not of this
/// process's session, for P2e-1's reason: on a supervised Mac the root daemon
/// says the hello, and the GUI worker inside the session serves it.
pub fn mac_offered() -> bool {
    cfg!(all(target_os = "macos", feature = "enigo-input")) && mac_enabled()
}

/// FR-97 P3e-2 — one output, as `xrandr --current` lists it.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct XOutput {
    name: String,
    /// The name of the mode it shows (`*`), when it shows one.
    current: Option<String>,
    /// Every mode it lists: name and size.
    modes: Vec<(String, u32, u32)>,
}

/// FR-97 P3e-2 — `xrandr --current`: the connected outputs, each with its
/// modes and the one it shows. A mode's size is read from its name
/// (`1920x1080`, `1920x1080i`, `roomler-1920x1080`). Pure.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_xrandr_outputs(s: &str) -> Vec<XOutput> {
    fn size_of(name: &str) -> Option<(u32, u32)> {
        let start = name.find(|c: char| c.is_ascii_digit())?;
        let rest = &name[start..];
        let (w, rest) = rest.split_once('x')?;
        let h: String = rest.chars().take_while(char::is_ascii_digit).collect();
        Some((w.parse().ok()?, h.parse().ok()?))
    }
    let mut outs: Vec<XOutput> = Vec::new();
    let mut connected = false;
    for line in s.lines() {
        if !line.starts_with(' ') {
            connected = line.contains(" connected");
            if connected && let Some(name) = line.split_whitespace().next() {
                outs.push(XOutput {
                    name: name.to_string(),
                    current: None,
                    modes: Vec::new(),
                });
            }
            continue;
        }
        let (true, Some(out)) = (connected, outs.last_mut()) else {
            continue;
        };
        let Some(name) = line.split_whitespace().next() else {
            continue;
        };
        let Some((w, h)) = size_of(name) else {
            continue;
        };
        if line.contains('*') {
            out.current = Some(name.to_string());
        }
        out.modes.push((name.to_string(), w, h));
    }
    outs
}

/// FR-97 P3e-2 — what a switch leaves behind, so the next start of the daemon
/// can undo it after a crash: the display, the output, the mode it showed
/// before, and the mode display match put on it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct RestoreGuard {
    display: String,
    output: String,
    start: String,
    ours: String,
}

/// FR-97 P3e-2 — undo a switch found at start only while the screen still
/// shows the mode display match put there: a mode a person chose since is
/// theirs. Pure.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn guard_undoes(guard: &RestoreGuard, display: &str, shown: Option<&str>) -> bool {
    guard.display == display && shown == Some(guard.ours.as_str()) && guard.start != guard.ours
}

/// FR-97 P3e-2 — display match on a person's own X11 display (a per-user
/// install in an X11 session): its one active output switched to the largest
/// mode it already lists that fits the viewer's stage, as on Windows. No mode
/// is added: this is someone's monitor, not the daemon's dummy driver.
///
/// - **One output.** Switching one of several moves the others' places, so a
///   host with more than one active output is `unsupported`, as several
///   displays are P4 on Windows.
/// - **The restore guard.** An X11 mode outlives the process that set it,
///   unlike Windows' `CDS_FULLSCREEN`. Before switching, the start mode and
///   ours go to the session's runtime directory; the next start of the daemon
///   puts the start mode back, only while the screen still shows ours
///   ([`guard_undoes`]). No runtime directory, no switch.
/// - GNOME on Xorg keeps a mode set from outside it (measured, FR-97 §8), as
///   it does not an outside XKB group lock.
#[cfg(target_os = "linux")]
mod x11 {
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{ApplyError, RestoreGuard, XOutput};

    /// The guard of the switch in force, `None` when none is.
    static STATE: Mutex<Option<RestoreGuard>> = Mutex::new(None);

    /// The last mode set we made, as `start << 32 | end` on presence's clock
    /// (whose ticks are never 0), 0 before the first. See
    /// [`super::own_switch_explains`].
    static OWN_SWITCH: AtomicU64 = AtomicU64::new(0);

    /// `xrandr --output … --mode …`, with its run recorded in [`OWN_SWITCH`]:
    /// a mode smaller than where the pointer sits makes the X server clamp the
    /// pointer, and the clamp resets the X idle clock as a person's input does.
    fn mode_set(output: &str, mode: &str) -> Result<String, String> {
        let start = crate::presence::os_tick();
        let r = xrandr(&["--output", output, "--mode", mode]);
        let end = crate::presence::os_tick();
        OWN_SWITCH.store((u64::from(start) << 32) | u64::from(end), Ordering::Release);
        r
    }

    /// The last mode set's `(start, end)` on presence's clock.
    pub fn own_switch() -> Option<(u32, u32)> {
        match OWN_SWITCH.load(Ordering::Acquire) {
            0 => None,
            v => Some(((v >> 32) as u32, v as u32)),
        }
    }

    fn xrandr(args: &[&str]) -> Result<String, String> {
        let out = Command::new("xrandr")
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    /// The restore guard's file, in this account's runtime folder. #3866: on
    /// Linux that is its own runtime folder (`appdirs::own_folders`), a
    /// person's `$XDG_RUNTIME_DIR` where it names an absolute folder. A root
    /// process has none, whatever it was started with, so it keeps no guard
    /// and makes no switch.
    fn guard_path() -> Option<PathBuf> {
        let dir = roomler_node_core::appdirs::own_folders()?.runtime?;
        Some(dir.join("roomler-display-match.json"))
    }

    fn outputs() -> Result<Vec<XOutput>, ApplyError> {
        xrandr(&["--current"])
            .map(|s| super::parse_xrandr_outputs(&s))
            .map_err(|e| {
                tracing::info!(%e, "display-match: xrandr could not read this display");
                ApplyError::Unsupported
            })
    }

    /// The one active output, or `unsupported` with none or several.
    fn the_output() -> Result<XOutput, ApplyError> {
        let mut active: Vec<XOutput> = outputs()?
            .into_iter()
            .filter(|o| o.current.is_some())
            .collect();
        if active.len() != 1 {
            tracing::info!(
                active = active.len(),
                "display-match: an X11 display switches only with exactly one active output"
            );
            return Err(ApplyError::Unsupported);
        }
        Ok(active.remove(0))
    }

    pub fn apply(req_w: u32, req_h: u32) -> Result<(u32, u32), ApplyError> {
        let display = std::env::var("DISPLAY").unwrap_or_default();
        let out = the_output()?;
        let sizes: Vec<(u32, u32)> = out.modes.iter().map(|&(_, w, h)| (w, h)).collect();
        let Some((w, h)) = super::pick_display_mode(&sizes, req_w, req_h) else {
            return Err(ApplyError::NoFittingMode {
                req_w,
                req_h,
                modes: sizes.len(),
            });
        };
        let shown = out.current.clone().unwrap_or_default();
        if out
            .modes
            .iter()
            .any(|(n, mw, mh)| *n == shown && (*mw, *mh) == (w, h))
        {
            return Ok((w, h)); // already there: nothing to change or restore
        }
        let Some((ours, _, _)) = out.modes.iter().find(|&&(_, mw, mh)| (mw, mh) == (w, h)) else {
            return Err(ApplyError::SwitchFailed(-100));
        };
        let Some(path) = guard_path() else {
            tracing::warn!(
                "display-match: no runtime directory for the restore guard — not switching"
            );
            return Err(ApplyError::Unsupported);
        };
        let mut st = super::lock(&STATE);
        // A second switch in one hold keeps the FIRST start mode.
        let guard = RestoreGuard {
            display,
            output: out.name.clone(),
            start: st.as_ref().map_or(shown, |g| g.start.clone()),
            ours: ours.clone(),
        };
        let written = serde_json::to_vec(&guard)
            .map_err(|e| e.to_string())
            .and_then(|b| std::fs::write(&path, b).map_err(|e| e.to_string()));
        if let Err(e) = written {
            tracing::warn!(%e, path = %path.display(), "display-match: the restore guard could not be written — not switching");
            return Err(ApplyError::Unsupported);
        }
        let switched = mode_set(&out.name, ours);
        super::MODE_GENERATION.fetch_add(1, Ordering::AcqRel);
        *st = Some(guard);
        if let Err(e) = switched {
            tracing::warn!(output = %out.name, mode = %ours, %e, "display-match: xrandr refused the mode");
            return Err(ApplyError::SwitchFailed(-3));
        }
        match the_output() {
            Ok(now) if now.current.as_deref() == Some(ours.as_str()) => Ok((w, h)),
            other => {
                tracing::warn!(?other, "display-match: the display did not follow the mode");
                Err(ApplyError::SwitchFailed(-4))
            }
        }
    }

    /// Back to the start mode, and the guard removed. No-op when nothing is in
    /// force.
    pub fn restore() {
        let Some(g) = super::lock(&STATE).take() else {
            return;
        };
        put_back(&g);
    }

    fn put_back(g: &RestoreGuard) {
        if let Err(e) = mode_set(&g.output, &g.start) {
            tracing::warn!(output = %g.output, start = %g.start, %e, "display-match: restore failed");
        } else {
            tracing::info!(output = %g.output, start = %g.start, "display-match: the display's own mode is back");
        }
        super::MODE_GENERATION.fetch_add(1, Ordering::AcqRel);
        if let Some(path) = guard_path() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// At the daemon's start: a guard left by a run that did not restore
    /// (killed, crashed) puts the start mode back, only while the screen still
    /// shows the mode it set. Removed either way.
    pub fn recover() {
        let Some(path) = guard_path() else {
            return;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let _ = std::fs::remove_file(&path);
        let Ok(g) = serde_json::from_slice::<RestoreGuard>(&bytes) else {
            return;
        };
        let display = std::env::var("DISPLAY").unwrap_or_default();
        let shown = outputs()
            .ok()
            .and_then(|o| o.into_iter().find(|o| o.name == g.output))
            .and_then(|o| o.current);
        if super::guard_undoes(&g, &display, shown.as_deref()) {
            tracing::info!(output = %g.output, ours = %g.ours, start = %g.start, "display-match: a switch the last run left in force is undone");
            put_back(&g);
        } else {
            tracing::info!(output = %g.output, shown = ?shown, "display-match: a restore guard from the last run, and the screen no longer shows its mode — left as it is");
        }
    }
}

/// FR-97 P3e-2 — at the daemon's start, undo a switch the last run left on a
/// person's X11 display (see `x11::recover`). Does nothing elsewhere.
pub fn recover_after_restart() {
    #[cfg(target_os = "linux")]
    if x11_offered() {
        x11::recover();
    }
}

/// FR-97 P3e-2 — was a move of the idle clock at `input` (presence's clock)
/// our own last mode switch, give or take `slack`? A switch to a mode smaller
/// than where the pointer sits makes the X server clamp the pointer, and the
/// clamp resets the X idle clock as a person's input does (measured with the
/// agent out of the loop on 0.4.148's candidate, FR-97 §8). Read as a person,
/// it handed the screen back 0.2 s after every such switch.
#[cfg(target_os = "linux")]
pub fn own_switch_explains(input: u32, slack: u32) -> bool {
    x11::own_switch().is_some_and(|(start, end)| switch_window_holds(input, start, end, slack))
}

/// Pure: `input` lies within `[start - slack, end + slack]` on the wrapping
/// 32-bit tick clock.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn switch_window_holds(input: u32, start: u32, end: u32, slack: u32) -> bool {
    let delta = |a: u32, b: u32| i64::from(a.wrapping_sub(b) as i32);
    delta(input, start) >= -i64::from(slack) && delta(input, end) <= i64::from(slack)
}

/// FR-97 P2d-2b — display match on a Mac's main display (see the module doc).
///
/// - **No restore guard.** A mode set by `CGDisplaySetDisplayMode` lasts only
///   as long as the process that set it: measured on a tart Mac, the person's
///   mode was back 3 s after a SIGKILL, and after a normal exit. Only a
///   `ForSession` configuration outlives its process, and this never makes one.
/// - **One display.** Switching the main display of several moves the others'
///   places, so a Mac with more than one active display is `unsupported`, as on
///   X11.
/// - **The pointer.** A smaller mode clamps the pointer to its edge, which
///   moves the session's combined idle clock; `presence` reads the HID one,
///   which only input moves (measured), so the switch is never taken for a
///   person.
#[cfg(all(target_os = "macos", feature = "enigo-input"))]
mod mac {
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;

    use super::{ApplyError, MacMode};

    type CFTypeRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CGDisplayModeRef = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
        fn CGDisplayCopyAllDisplayModes(display: u32, options: CFDictionaryRef) -> CFArrayRef;
        fn CGDisplayCopyDisplayMode(display: u32) -> CGDisplayModeRef;
        fn CGDisplayModeGetWidth(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetHeight(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetPixelWidth(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetPixelHeight(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetRefreshRate(mode: CGDisplayModeRef) -> f64;
        fn CGDisplayModeIsUsableForDesktopGUI(mode: CGDisplayModeRef) -> bool;
        fn CGDisplayModeGetIODisplayModeID(mode: CGDisplayModeRef) -> i32;
        fn CGDisplayModeRelease(mode: CGDisplayModeRef);
        fn CGDisplaySetDisplayMode(
            display: u32,
            mode: CGDisplayModeRef,
            options: CFDictionaryRef,
        ) -> i32;
        static kCGDisplayShowDuplicateLowResolutionModes: *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFArrayGetCount(array: CFArrayRef) -> isize;
        fn CFArrayGetValueAtIndex(array: CFArrayRef, index: isize) -> *const c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
        fn CFRelease(cf: CFTypeRef);
        static kCFBooleanTrue: *const c_void;
        // Structs whose addresses are all this code needs.
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;
    }

    /// A CoreFoundation object this code owns, released on drop.
    struct Owned(CFTypeRef);

    impl Drop for Owned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: a Create/Copy result we own, released exactly once.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    /// The display's modes, the duplicate low-resolution ones included: a
    /// person who chose a 1x desktop at a size a HiDPI mode also has must find
    /// their scale in the list.
    struct Modes(Owned);

    impl Modes {
        fn of(display: u32) -> Option<Modes> {
            // SAFETY: the key and value are the frameworks' own constants and
            // the callbacks their own structs, so the dictionary retains them
            // as CoreFoundation types; both results are Create/Copy, ours.
            unsafe {
                let keys = [kCGDisplayShowDuplicateLowResolutionModes];
                let values = [kCFBooleanTrue];
                let options = Owned(CFDictionaryCreate(
                    std::ptr::null(),
                    keys.as_ptr(),
                    values.as_ptr(),
                    1,
                    (&kCFTypeDictionaryKeyCallBacks as *const u8).cast(),
                    (&kCFTypeDictionaryValueCallBacks as *const u8).cast(),
                ));
                let list = CGDisplayCopyAllDisplayModes(display, options.0);
                (!list.is_null()).then(|| Modes(Owned(list)))
            }
        }

        fn refs(&self) -> impl Iterator<Item = CGDisplayModeRef> + '_ {
            // SAFETY: a live array we own; its values are borrowed (Get rule)
            // and used only while it lives.
            let n = unsafe { CFArrayGetCount((self.0).0) };
            (0..n).map(move |i| unsafe { CFArrayGetValueAtIndex((self.0).0, i) })
        }

        fn all(&self) -> Vec<MacMode> {
            self.refs().map(mode_of).collect()
        }

        fn by_id(&self, id: i32) -> Option<CGDisplayModeRef> {
            // SAFETY: a live mode from the array.
            self.refs()
                .find(|&m| unsafe { CGDisplayModeGetIODisplayModeID(m) } == id)
        }
    }

    fn mode_of(m: CGDisplayModeRef) -> MacMode {
        // SAFETY: `m` is a live display mode (from a list we hold, or a copy
        // the caller releases after this returns); these are plain getters.
        unsafe {
            MacMode {
                id: CGDisplayModeGetIODisplayModeID(m),
                points: (
                    CGDisplayModeGetWidth(m) as u32,
                    CGDisplayModeGetHeight(m) as u32,
                ),
                pixels: (
                    CGDisplayModeGetPixelWidth(m) as u32,
                    CGDisplayModeGetPixelHeight(m) as u32,
                ),
                hz: CGDisplayModeGetRefreshRate(m),
                usable: CGDisplayModeIsUsableForDesktopGUI(m),
            }
        }
    }

    /// The mode the display shows now.
    fn current(display: u32) -> Option<MacMode> {
        // SAFETY: a Copy result, released here after it is read.
        unsafe {
            let m = CGDisplayCopyDisplayMode(display);
            if m.is_null() {
                return None;
            }
            let mode = mode_of(m);
            CGDisplayModeRelease(m);
            Some(mode)
        }
    }

    /// The main display, when it is the only active one.
    fn the_display() -> Result<u32, ApplyError> {
        let mut ids = [0u32; 8];
        let mut n = 0u32;
        // SAFETY: a stack buffer of the size passed, and a count to fill.
        let rc = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) };
        if rc != 0 || n != 1 {
            tracing::info!(
                rc,
                displays = n,
                "display-match: a Mac switches only with exactly one active display"
            );
            return Err(ApplyError::Unsupported);
        }
        // SAFETY: no arguments, no failure mode.
        Ok(unsafe { CGMainDisplayID() })
    }

    /// The mode the display showed before this hold's first switch; `None`
    /// while no switch of ours is in force.
    static START: Mutex<Option<MacMode>> = Mutex::new(None);

    fn set(display: u32, modes: &Modes, id: i32) -> Result<(), i32> {
        let Some(mode) = modes.by_id(id) else {
            return Err(-100); // the mode left the list (a display change raced us)
        };
        // SAFETY: a live mode from `modes`, which the caller holds; no options.
        let rc = unsafe { CGDisplaySetDisplayMode(display, mode, std::ptr::null()) };
        if rc != 0 {
            return Err(rc);
        }
        super::MODE_GENERATION.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    pub fn apply(req_w: u32, req_h: u32) -> Result<(u32, u32), ApplyError> {
        let display = the_display()?;
        let (Some(modes), Some(shown)) = (Modes::of(display), current(display)) else {
            tracing::info!("display-match: this Mac's display lists no modes");
            return Err(ApplyError::Unsupported);
        };
        let mut st = super::lock(&START);
        // A second switch in one hold keeps the FIRST start mode.
        let start = st.unwrap_or(shown);
        let all = modes.all();
        let Some(target) = super::pick_mac_mode(&all, &start, req_w, req_h) else {
            return Err(ApplyError::NoFittingMode {
                req_w,
                req_h,
                modes: all.len(),
            });
        };
        if target.id == shown.id {
            return Ok(target.pixels); // already there: nothing to change or restore
        }
        if let Err(rc) = set(display, &modes, target.id) {
            tracing::warn!(
                rc,
                mode = target.id,
                "display-match: CGDisplaySetDisplayMode refused the mode"
            );
            return Err(ApplyError::SwitchFailed(rc));
        }
        *st = Some(start);
        match current(display) {
            Some(now) if now.pixels == target.pixels => Ok(target.pixels),
            other => {
                tracing::warn!(?other, "display-match: the display did not follow the mode");
                Err(ApplyError::SwitchFailed(-4))
            }
        }
    }

    /// Back to the mode the display showed before the first switch. No-op when
    /// nothing is in force. Ending the process would do the same.
    pub fn restore() {
        let Some(start) = super::lock(&START).take() else {
            return;
        };
        // SAFETY: no arguments, no failure mode.
        let display = unsafe { CGMainDisplayID() };
        let Some(modes) = Modes::of(display) else {
            tracing::warn!("display-match: restore failed — the display lists no modes");
            return;
        };
        match set(display, &modes, start.id) {
            Ok(()) => tracing::info!(
                mode = start.id,
                "display-match: the display's own mode is back"
            ),
            Err(rc) => tracing::warn!(rc, mode = start.id, "display-match: restore failed"),
        }
    }
}

#[cfg(target_os = "windows")]
mod win {
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows_sys::Win32::Graphics::Gdi::{
        CDS_FULLSCREEN, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
        ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW,
    };

    /// Whether WE changed the mode (so restore is only attempted when
    /// there's something to undo). Process-global: one primary display,
    /// and concurrent sessions on one host are already serialised by the
    /// hub's single-session policy.
    static CHANGED: AtomicBool = AtomicBool::new(false);

    fn zeroed_devmode() -> DEVMODEW {
        let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        dm
    }

    /// Enumerate the primary display's supported mode list (dedup'd WxH).
    pub fn supported_modes() -> Vec<(u32, u32)> {
        let mut out: Vec<(u32, u32)> = Vec::new();
        let mut i = 0u32;
        loop {
            let mut dm = zeroed_devmode();
            let ok = unsafe { EnumDisplaySettingsW(std::ptr::null(), i, &mut dm) };
            if ok == 0 {
                break;
            }
            let wh = (dm.dmPelsWidth, dm.dmPelsHeight);
            if !out.contains(&wh) {
                out.push(wh);
            }
            i += 1;
            if i > 4096 {
                break; // defensive bound; real lists are < 200 entries
            }
        }
        out
    }

    /// Current primary-display mode.
    pub fn current_mode() -> Option<(u32, u32)> {
        let mut dm = zeroed_devmode();
        let ok = unsafe { EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut dm) };
        if ok == 0 {
            return None;
        }
        Some((dm.dmPelsWidth, dm.dmPelsHeight))
    }

    /// Switch the primary display to `w×h` (temporary — `CDS_FULLSCREEN`).
    pub fn apply_mode(w: u32, h: u32) -> Result<(), i32> {
        // Find a full DEVMODEW for the target (frequency/bpp fields matter
        // to some drivers) — walk the list and use the highest-frequency
        // entry at that size.
        let mut chosen: Option<DEVMODEW> = None;
        let mut i = 0u32;
        loop {
            let mut dm = zeroed_devmode();
            let ok = unsafe { EnumDisplaySettingsW(std::ptr::null(), i, &mut dm) };
            if ok == 0 {
                break;
            }
            if dm.dmPelsWidth == w && dm.dmPelsHeight == h {
                let better = match &chosen {
                    None => true,
                    Some(c) => dm.dmDisplayFrequency > c.dmDisplayFrequency,
                };
                if better {
                    chosen = Some(dm);
                }
            }
            i += 1;
            if i > 4096 {
                break;
            }
        }
        let Some(dm) = chosen else {
            return Err(-100); // no such mode (raced a monitor change)
        };
        let rc = unsafe {
            ChangeDisplaySettingsExW(
                std::ptr::null(),
                &dm,
                std::ptr::null_mut(),
                CDS_FULLSCREEN,
                std::ptr::null(),
            )
        };
        if rc == DISP_CHANGE_SUCCESSFUL {
            CHANGED.store(true, Ordering::SeqCst);
            Ok(())
        } else {
            Err(rc)
        }
    }

    /// Restore the pre-change mode (no-op when we never changed it).
    pub fn restore() {
        if !CHANGED.swap(false, Ordering::SeqCst) {
            return;
        }
        // NULL devmode = "revert to the registry (persisted) mode" — the
        // documented undo for a CDS_FULLSCREEN temporary change.
        let rc = unsafe {
            ChangeDisplaySettingsExW(
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if rc != DISP_CHANGE_SUCCESSFUL {
            tracing::warn!(rc, "display-match: restore ChangeDisplaySettingsExW failed");
        }
    }
}

/// Why a switch did not happen (FR-108: each maps to the word the viewer is
/// told). `Display` keeps rc.191's log texts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyError {
    /// No mode the display offers fits inside the request.
    NoFittingMode {
        req_w: u32,
        req_h: u32,
        modes: usize,
    },
    /// `ChangeDisplaySettingsExW` refused (P0: `-1` on the lock screen).
    SwitchFailed(i32),
    /// Not a platform display match runs on.
    Unsupported,
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoFittingMode {
                req_w,
                req_h,
                modes,
            } => write!(
                f,
                "no supported mode fits within {req_w}x{req_h} ({modes} modes)"
            ),
            // rc.191's text on Windows; FR-108 P2's switch is `xrandr`, and
            // FR-97 P2d-2b's on a Mac `CGDisplaySetDisplayMode`.
            Self::SwitchFailed(rc) if cfg!(target_os = "windows") => {
                write!(f, "ChangeDisplaySettingsExW failed rc={rc}")
            }
            Self::SwitchFailed(rc) if cfg!(target_os = "macos") => {
                write!(f, "CGDisplaySetDisplayMode failed rc={rc}")
            }
            Self::SwitchFailed(rc) => write!(f, "xrandr failed rc={rc}"),
            Self::Unsupported => write!(
                f,
                "display-match runs on Windows, on Linux on a person's own X11 display or the daemon's virtual desktop, and on a Mac with one display"
            ),
        }
    }
}

/// Apply a display-match request: pick the best-fitting mode for the
/// viewer's stage and switch to it. Returns the mode picked (for the log)
/// or why not. Windows; (FR-108 P2) a Linux virtual desktop on Xorg with
/// the dummy driver; (FR-97 P3e-2) a person's own X11 display; and (FR-97
/// P2d-2b) a Mac's main display. Anything else is unsupported.
pub fn apply(req_w: u32, req_h: u32) -> Result<(u32, u32), ApplyError> {
    #[cfg(target_os = "windows")]
    {
        let modes = win::supported_modes();
        let Some((w, h)) = pick_display_mode(&modes, req_w, req_h) else {
            return Err(ApplyError::NoFittingMode {
                req_w,
                req_h,
                modes: modes.len(),
            });
        };
        if win::current_mode() == Some((w, h)) {
            return Ok((w, h)); // already there — nothing to change/restore
        }
        win::apply_mode(w, h)
            .map(|_| (w, h))
            .map_err(ApplyError::SwitchFailed)
    }
    #[cfg(target_os = "linux")]
    {
        let Some(dpy) = crate::virtual_desktop::switchable_display() else {
            // FR-97 P3e-2 — a person's own X11 display.
            if x11_offered() {
                return x11::apply(req_w, req_h);
            }
            return Err(ApplyError::Unsupported);
        };
        let Some((w, h)) =
            virtual_mode_for(req_w, req_h, crate::virtual_desktop::XORG_VIDEO_RAM_KIB)
        else {
            return Err(ApplyError::NoFittingMode {
                req_w,
                req_h,
                modes: 0,
            });
        };
        if lin::current(&dpy).map(|c| c.2) == Some((w, h)) {
            return Ok((w, h)); // already there — nothing to change/restore
        }
        lin::apply_mode(&dpy, w, h)
            .map(|_| (w, h))
            .map_err(ApplyError::SwitchFailed)
    }
    // FR-97 P2d-2b — a Mac's main display.
    #[cfg(all(target_os = "macos", feature = "enigo-input"))]
    {
        if mac_offered() {
            return mac::apply(req_w, req_h);
        }
        Err(ApplyError::Unsupported)
    }
    #[cfg(not(any(
        target_os = "windows",
        target_os = "linux",
        all(target_os = "macos", feature = "enigo-input")
    )))]
    {
        let _ = (req_w, req_h);
        Err(ApplyError::Unsupported)
    }
}

/// Restore the original display mode (safe to call when nothing changed).
pub fn restore() {
    #[cfg(target_os = "windows")]
    win::restore();
    #[cfg(target_os = "linux")]
    {
        lin::restore();
        x11::restore();
    }
    #[cfg(all(target_os = "macos", feature = "enigo-input"))]
    mac::restore();
}

// ── Multi-user P3: per-session ownership ────────────────────────────────────
//
// The host display mode is GLOBAL, but with N concurrent sessions the
// restore must not be: pre-P3, ANY session's control-DC close (or explicit
// `{enable:false}`) called `restore()` — a watcher tab closing reverted the
// mode the driving session was actively using. The owner slot records WHICH
// session last applied a mode; only that session's disable/close restores
// (a new apply by another session is a takeover — last request wins, same
// as the underlying `rc:display-match` semantics). The CDS_FULLSCREEN
// process-exit auto-restore is untouched.

/// The session that last applied a mode, and the request it applied: a
/// recording's start hands the mode back, and the request then waits for the
/// recording's end (#3467).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Owner {
    session: bson::oid::ObjectId,
    req_w: u32,
    req_h: u32,
}

static DM_OWNER: std::sync::Mutex<Option<Owner>> = std::sync::Mutex::new(None);

/// The tests that drive the owner slot, a recording's hold or the owner's
/// policy run one at a time: all three are process-wide.
#[cfg(test)]
static SLOT_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// [`apply`] with ownership: on success the session becomes the owner.
pub fn apply_for(
    session: bson::oid::ObjectId,
    req_w: u32,
    req_h: u32,
) -> Result<(u32, u32), ApplyError> {
    let picked = apply(req_w, req_h)?;
    *DM_OWNER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Owner {
        session,
        req_w,
        req_h,
    });
    Ok(picked)
}

/// [`restore`] gated on ownership: restores (and clears the owner) only when
/// `session` is the current owner. `true` when a restore actually ran.
/// #3467 — one at a time with the decisions and a recording's hold, so a
/// recorder never launches while a restore is still changing the mode.
/// Blocks on OS calls.
pub fn restore_for(session: bson::oid::ObjectId) -> bool {
    let _deciding = DECIDING.lock().unwrap_or_else(|e| e.into_inner());
    restore_owned_by(session)
}

/// [`restore_for`], for a caller that already holds `DECIDING`.
fn restore_owned_by(session: bson::oid::ObjectId) -> bool {
    let mut owner = DM_OWNER.lock().unwrap_or_else(|e| e.into_inner());
    if owner.is_some_and(|o| o.session == session) {
        *owner = None;
        drop(owner);
        restore();
        true
    } else {
        false
    }
}

// ── FR-108: the device decides, and answers ─────────────────────────────────

/// The owner's `display_match`, live (a local `ConfigSet` re-seeds it; the
/// server cannot reach it). 0 = auto, 1 = always, 2 = never.
static DEVICE_POLICY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn policy_byte(p: DisplayMatchPolicy) -> u8 {
    match p {
        DisplayMatchPolicy::Auto => 0,
        DisplayMatchPolicy::Always => 1,
        DisplayMatchPolicy::Never => 2,
    }
}

/// FR-97 P2d-2b — the policy a process keeps: its own, held to the floor a
/// supervised Mac's root handed it (`ROOMLERD_DISPLAY_MATCH`, FR-43's forward)
/// where there is one, whichever is stricter. Pure.
fn with_root_floor(own: DisplayMatchPolicy, floor: Option<&str>) -> DisplayMatchPolicy {
    floor.map_or(own, |word| {
        own.strictest(DisplayMatchPolicy::from_word(word))
    })
}

/// The forwarded floor, from the environment alone: the config fallback is
/// this process's own value as it started, which a live change replaces.
fn root_floor() -> Option<String> {
    tunnel_core::env::PREFIXES
        .iter()
        .find_map(|prefix| std::env::var(format!("{prefix}DISPLAY_MATCH")).ok())
}

/// The owner set `display_match` (at start, and on every local change).
pub fn set_device_policy(p: DisplayMatchPolicy) {
    let p = with_root_floor(p, root_floor().as_deref());
    let was = DEVICE_POLICY.swap(policy_byte(p), std::sync::atomic::Ordering::Relaxed);
    if was != policy_byte(p) {
        tracing::info!(policy = ?p, "display-match: the owner's policy");
    }
}

/// The owner's `display_match` now.
pub fn device_policy() -> DisplayMatchPolicy {
    match DEVICE_POLICY.load(std::sync::atomic::Ordering::Relaxed) {
        1 => DisplayMatchPolicy::Always,
        2 => DisplayMatchPolicy::Never,
        _ => DisplayMatchPolicy::Auto,
    }
}

/// Why a request was not switched, in the word the viewer is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Someone is using this screen.
    Attended,
    /// The screen is locked; the worker cannot switch it (P0).
    Locked,
    /// The owner set `display_match = never`.
    DisabledOnDevice,
    /// No mode the display offers fits the viewer's window.
    NoFittingMode,
    /// The switch itself failed.
    SwitchFailed,
    /// Not a platform display match runs on.
    Unsupported,
    /// #3467 — a recording holds the display: it is recorded at the display's
    /// own mode, and a switch under it would freeze it or end its file.
    Recording,
}

impl Refusal {
    pub fn word(self) -> &'static str {
        match self {
            Self::Attended => "attended",
            Self::Locked => "locked",
            Self::DisabledOnDevice => "disabled_on_device",
            Self::NoFittingMode => "no_fitting_mode",
            Self::SwitchFailed => "switch_failed",
            Self::Unsupported => "unsupported",
            Self::Recording => "recording",
        }
    }
}

impl From<ApplyError> for Refusal {
    fn from(e: ApplyError) -> Self {
        match e {
            ApplyError::NoFittingMode { .. } => Self::NoFittingMode,
            ApplyError::SwitchFailed(_) => Self::SwitchFailed,
            ApplyError::Unsupported => Self::Unsupported,
        }
    }
}

/// What the device answers a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// The display runs at this mode for the session.
    On { w: u32, h: u32 },
    /// Display match is off for this session (its viewer turned it off).
    Off,
    /// Not switched, and why.
    Refused(Refusal),
}

/// May a switch be tried? The owner's policy, a recording that holds the
/// display (#3467), and under `auto` who is at the screen. `presence` is only
/// read under `auto` with no recording, so `never`, `always` and a recording
/// cost no OS call. The owner's `never` answers first: it outlasts any
/// recording.
pub fn may_switch(
    policy: DisplayMatchPolicy,
    recording: bool,
    presence: impl FnOnce() -> Presence,
) -> Result<(), Refusal> {
    match policy {
        DisplayMatchPolicy::Never => Err(Refusal::DisabledOnDevice),
        _ if recording && a_recording_wins(policy) => Err(Refusal::Recording),
        DisplayMatchPolicy::Always => Ok(()),
        DisplayMatchPolicy::Auto => match presence() {
            Presence::Locked => Err(Refusal::Locked),
            Presence::Attended => Err(Refusal::Attended),
            Presence::Unattended => Ok(()),
        },
    }
}

/// #3467 — does a running recording hold the display under `policy`: refuse
/// every request, and hand back a mode switched before it started? Under
/// `auto`, yes. Under `always`, the owner's "switch whenever a controller asks",
/// it does too, which is the operator's call (FR-108 decision 7): a switch
/// under a recording freezes it outside the matched area or ends its file, and
/// the session's end would change the display under it anyway. `Always =>
/// false` gives `always` back its rc.191 meaning, and nothing else changes.
/// Under `never` nothing is switched to begin with.
fn a_recording_wins(policy: DisplayMatchPolicy) -> bool {
    match policy {
        DisplayMatchPolicy::Always => true,
        DisplayMatchPolicy::Auto | DisplayMatchPolicy::Never => true,
    }
}

/// A refusal that hands the screen back: the person is using it, or its owner
/// turned display match off. A mode this session applied earlier is restored.
/// (Not for `locked`: the worker cannot touch the secure desktop, P0. Not for
/// `recording`: the recording's hold handed the screen back before the
/// recorder launched, #3467.)
fn hands_the_screen_back(r: Refusal) -> bool {
    matches!(r, Refusal::Attended | Refusal::DisabledOnDevice)
}

/// FR-108 — a viewer asked to match `req_w × req_h`. Blocks on OS calls: run
/// it off the async threads. A request answered `locked` is kept for the
/// session's unlock (P1b, [`on_unlock`]), and one answered `recording` for the
/// recording's end (#3467, [`on_tick`]); any other answer drops it.
pub fn request_for(session: bson::oid::ObjectId, req_w: u32, req_h: u32) -> Answer {
    let answer = decide_request(session, req_w, req_h);
    match waits_for(answer) {
        // The answer itself tells the viewer why it waits.
        Some(waits) => pending_set(session, req_w, req_h, waits, true),
        None => pending_forget(session),
    }
    answer
}

/// What a request answered `answer` waits for, if anything: the unlock for
/// `locked` (P1b), the recording's end for `recording` (#3467). Every other
/// answer stands until the viewer asks again.
fn waits_for(answer: Answer) -> Option<Waits> {
    match answer {
        Answer::Refused(Refusal::Locked) => Some(Waits::Unlock),
        Answer::Refused(Refusal::Recording) => Some(Waits::RecordingEnd),
        _ => None,
    }
}

fn decide_request(session: bson::oid::ObjectId, req_w: u32, req_h: u32) -> Answer {
    // #3467 — one decision at a time against a recording's hold: a request
    // that read "no recording" has switched before the hold hands the screen
    // back, never after it.
    let _deciding = DECIDING.lock().unwrap_or_else(|e| e.into_inner());
    // FR-108 P2 — a Linux virtual desktop on Xorg with the dummy driver can
    // switch. It is this daemon's own display, so nobody can be at its screen:
    // unattended by construction, and the owner's `never` still holds.
    let virtual_desktop = crate::virtual_desktop::switchable_display().is_some();
    // FR-97 P3e-2 — and a person's own X11 display, where `presence` reads the
    // X idle clock and logind's lock hint, as it reads Windows' on Windows.
    // FR-97 P2d-2b — and a Mac's main display, presence from its HID clock.
    if !cfg!(target_os = "windows") && !virtual_desktop && !x11_offered() && !mac_offered() {
        return Answer::Refused(Refusal::Unsupported);
    }
    // FR-164 — the reading presence decided on, for the decision's line.
    let read = std::cell::Cell::new(None);
    let presence = || {
        if virtual_desktop {
            Presence::Unattended
        } else {
            read_presence(&read)
        }
    };
    if let Err(r) = may_switch(device_policy(), recording_holds(), presence) {
        if hands_the_screen_back(r) && restore_owned_by(session) {
            tracing::info!(%session, why = r.word(), "display-match: restored this session's mode");
        }
        let (lock, source) = lock_words(read.get());
        tracing::info!(req_w, req_h, why = r.word(), lock = %lock, source = %source,
            person_ms_ago = %PersonAgo::of(read.get()), "display-match: not switched");
        return Answer::Refused(r);
    }
    match apply_for(session, req_w, req_h) {
        Ok((w, h)) => {
            let (lock, source) = lock_words(read.get());
            tracing::info!(
                req_w,
                req_h,
                mode_w = w,
                mode_h = h,
                lock = %lock,
                source = %source,
                person_ms_ago = %PersonAgo::of(read.get()),
                "display-match: switched host display mode"
            );
            Answer::On { w, h }
        }
        Err(e) => {
            tracing::warn!(req_w, req_h, %e, "display-match: could not switch mode");
            Answer::Refused(e.into())
        }
    }
}

// ── #3467: a recording holds the display ────────────────────────────────────
//
// A recording is captured at the display's own mode (FR-85), by a capturer of
// its own that opens once. A switch while it runs freezes it outside the
// matched area (measured on X11: the frame keeps its size, and only the
// matched corner changes) or ends its file (`display_changed`, where the
// capturer sees the new size). A recording started in a switched session is
// made at the matched size. So from just before the recorder launches until
// it has stopped, the recording holds the display: a mode a session switched
// goes back first, every request is refused `recording`, and the requests it
// refused are decided again at its end, as a locked host's are at the unlock.
// The recorder records the primary display, the one display match switches
// (FR-108 §7).

/// Recordings that hold the display. Each [`RecordingHold`] adds one and takes
/// it away once, so no path can let go of a hold it does not own (the shape of
/// the recorder's own count, `recording::manager::is_recording`).
static RECORDING_HOLDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// One change of the mode at a time: a decision (and its switch), an owner's
/// restore, and a recording's hold with its hand-back. A request that read
/// "no recording" has switched before the hold hands the screen back, never
/// after it, and no restore is still running when the recorder launches.
static DECIDING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A recording's hold on the display, from [`hold_for_recording`]. Dropping
/// it lets go.
#[must_use = "the display is held only while the hold lives"]
#[derive(Debug)]
pub struct RecordingHold(());

impl Drop for RecordingHold {
    fn drop(&mut self) {
        RECORDING_HOLDS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Does a recording hold the display now?
pub fn recording_holds() -> bool {
    RECORDING_HOLDS.load(std::sync::atomic::Ordering::Acquire) > 0
}

/// A recorder is about to launch. From now until the hold is dropped, every
/// request is refused `recording`, and a mode a session switched goes back
/// first, so the recorder opens at the display's own mode. That session's
/// request then waits for the recording's end, and its watcher tells its
/// viewer why ([`on_tick`]). Blocks on OS calls: run it off the async threads.
pub fn hold_for_recording() -> RecordingHold {
    let _deciding = DECIDING.lock().unwrap_or_else(|e| e.into_inner());
    RECORDING_HOLDS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let hold = RecordingHold(());
    if !a_recording_wins(device_policy()) {
        return hold;
    }
    let displaced = DM_OWNER.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(Owner {
        session,
        req_w,
        req_h,
    }) = displaced
    {
        restore();
        tracing::info!(%session, why = Refusal::Recording.word(), "display-match: the screen is handed back");
        pending_set(session, req_w, req_h, Waits::RecordingEnd, false);
    }
    hold
}

// ── FR-108 P1b: the locked host at the unlock, the person coming back ──────

/// What a waiting request waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waits {
    /// P1b — its session's unlock: it was answered `locked`.
    Unlock,
    /// #3467 — the end of the recording that holds the display: it was
    /// answered `recording`, or the recording's start handed its mode back.
    RecordingEnd,
}

/// A request kept for later, one per session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Waiting {
    session: bson::oid::ObjectId,
    w: u32,
    h: u32,
    waits: Waits,
    /// Its viewer knows why it waits. An answer says so itself; a mode the
    /// recording's start handed back is told by the session's watcher.
    told: bool,
}

/// Requests answered `locked` or `recording`, kept per session.
static PENDING: std::sync::Mutex<Vec<Waiting>> = std::sync::Mutex::new(Vec::new());

fn pending() -> std::sync::MutexGuard<'static, Vec<Waiting>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

fn pending_set(session: bson::oid::ObjectId, w: u32, h: u32, waits: Waits, told: bool) {
    let mut p = pending();
    p.retain(|x| x.session != session);
    p.push(Waiting {
        session,
        w,
        h,
        waits,
        told,
    });
}

/// P1b — the request this session's unlock decides again, taken once.
fn pending_take(session: bson::oid::ObjectId) -> Option<(u32, u32)> {
    let mut p = pending();
    let i = p
        .iter()
        .position(|x| x.session == session && x.waits == Waits::Unlock)?;
    let x = p.remove(i);
    Some((x.w, x.h))
}

fn pending_forget(session: bson::oid::ObjectId) {
    pending().retain(|x| x.session != session);
}

/// #3467 — what a session's watcher owes its viewer about a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordingTurn {
    /// The recording's start handed this session's mode back: say why.
    Tell,
    /// The recording ended: decide the request again, now.
    Decide { w: u32, h: u32 },
}

/// #3467 — the session's request that waits for a recording's end: told once
/// while a recording holds the display, and taken to be decided again once
/// none does. No OS call.
fn recording_turn(session: bson::oid::ObjectId) -> Option<RecordingTurn> {
    let mut p = pending();
    let i = p
        .iter()
        .position(|x| x.session == session && x.waits == Waits::RecordingEnd)?;
    if !recording_holds() {
        let x = p.remove(i);
        return Some(RecordingTurn::Decide { w: x.w, h: x.h });
    }
    if p[i].told {
        return None;
    }
    p[i].told = true;
    Some(RecordingTurn::Tell)
}

/// P1b — the session's screen unlocked: the request it was answered `locked`
/// for is decided again, now. Unlocked by the controller (machine input) with
/// no person since the lock, that switches; unlocked by the person, that is
/// `attended`. `None` when nothing was waiting. Blocks on OS calls.
///
/// FR-164 (D1) — the session calls it at the falling edge of the question
/// that refused the request, as presence reads it: the console locked, or
/// input on a secure desktop (`lock_state::Observed::presence_released_since`).
/// A request refused while a UAC prompt held input is decided again when the
/// prompt is gone; one still held is refused again, and waits again.
pub fn on_unlock(session: bson::oid::ObjectId) -> Option<Answer> {
    let (w, h) = pending_take(session)?;
    Some(request_for(session, w, h))
}

/// P1b — does this session hold the mode it applied?
pub fn owns_mode(session: bson::oid::ObjectId) -> bool {
    DM_OWNER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some_and(|o| o.session == session)
}

/// Has the session's watcher anything to do ([`on_tick`])? It holds a mode
/// (P1b), or its request waits for a recording's end and is owed a word or a
/// decision (#3467). No OS call, so the watcher asks it on the async threads.
pub fn watch_due(session: bson::oid::ObjectId) -> bool {
    owns_mode(session)
        || pending().iter().any(|x| {
            x.session == session
                && x.waits == Waits::RecordingEnd
                && (!x.told || !recording_holds())
        })
}

/// P1b — should a mode this session holds go back now, and why? Pure. The
/// owner turning display match off, or (under `auto`) a person at the screen.
/// Under `always` the owner said to keep it. `presence` is read only under
/// `auto`.
pub fn hand_back(
    owns: bool,
    policy: DisplayMatchPolicy,
    presence: impl FnOnce() -> Presence,
) -> Option<Refusal> {
    if !owns {
        return None;
    }
    match policy {
        DisplayMatchPolicy::Never => Some(Refusal::DisabledOnDevice),
        DisplayMatchPolicy::Always => None,
        DisplayMatchPolicy::Auto => (presence() == Presence::Attended).then_some(Refusal::Attended),
    }
}

/// P1b — the session's watcher, every quarter second while it holds a mode:
/// a person who came back, or the owner's `never`, gets the screen back at
/// once, and the viewer is told. It is not re-applied until the viewer asks
/// again. #3467 — and while its request waits for a recording's end: the
/// viewer is told once why, and the request is decided again when the
/// recording has ended, through the whole guard. Blocks on OS calls.
pub fn on_tick(session: bson::oid::ObjectId) -> Option<Answer> {
    match recording_turn(session) {
        Some(RecordingTurn::Tell) => return Some(Answer::Refused(Refusal::Recording)),
        Some(RecordingTurn::Decide { w, h }) => {
            tracing::info!(%session, req_w = w, req_h = h, "display-match: the recording ended — the request is decided again");
            return Some(request_for(session, w, h));
        }
        None => {}
    }
    // The virtual desktop is the daemon's own: nobody comes back to it.
    let read = std::cell::Cell::new(None);
    let presence = || {
        if crate::virtual_desktop::active() {
            Presence::Unattended
        } else {
            read_presence(&read)
        }
    };
    let why = hand_back(owns_mode(session), device_policy(), presence)?;
    if !restore_for(session) {
        return None;
    }
    let (lock, source) = lock_words(read.get());
    tracing::info!(%session, why = why.word(), lock = %lock, source = %source,
        person_ms_ago = %PersonAgo::of(read.get()), "display-match: the screen is handed back");
    Some(Answer::Refused(why))
}

/// FR-164 — who is at the screen, as presence reads it, keeping the reading
/// for the decision's line. Where presence does not sample, nobody is read as
/// absent: `Attended`, as before.
fn read_presence(read: &std::cell::Cell<Option<crate::presence::Reading>>) -> Presence {
    let r = crate::presence::read();
    read.set(r);
    r.map_or(Presence::Attended, |r| r.presence)
}

/// FR-164 — a decision line's lock words: what presence's reading found
/// (`locked`, `secure_desktop`, `unlocked`, `unknown`) and which reading
/// answered (`wts`, `desktop`, `hint`, `none`); `-` when the decision read
/// none (`always`, `never`, the daemon's own virtual desktop).
fn lock_words(read: Option<crate::presence::Reading>) -> (&'static str, &'static str) {
    read.map_or(("-", "-"), |r| (r.lock.state_word(), r.lock.source_word()))
}

/// P1b — the session ended: drop what it was waiting for.
pub fn forget(session: bson::oid::ObjectId) {
    pending_forget(session);
}

/// The viewer turned display match off (`{enable:false}`): a request it left
/// waiting is dropped, or the unlock (or a recording's end) would switch a
/// screen whose viewer turned the match off, and then [`restore_for`]. `true`
/// when a restore ran. Blocks on OS calls.
pub fn turn_off(session: bson::oid::ObjectId) -> bool {
    pending_forget(session);
    restore_for(session)
}

/// The answer, as it goes to the viewer on the control channel.
pub fn state_json(a: Answer) -> String {
    let v = match a {
        Answer::On { w, h } => serde_json::json!({
            "t": "rc:display-match.state",
            "on": true,
            "mode": { "w": w, "h": h },
        }),
        Answer::Off => serde_json::json!({ "t": "rc:display-match.state", "on": false }),
        Answer::Refused(r) => serde_json::json!({
            "t": "rc:display-match.state",
            "on": false,
            "refused": r.word(),
        }),
    };
    v.to_string()
}

#[cfg(test)]
mod fr108_tests {
    use super::*;

    #[test]
    fn never_refuses_without_asking_who_is_there() {
        let r = may_switch(DisplayMatchPolicy::Never, false, || {
            panic!("presence must not be read under never")
        });
        assert_eq!(r, Err(Refusal::DisabledOnDevice));
    }

    #[test]
    fn always_switches_without_asking_who_is_there() {
        let r = may_switch(DisplayMatchPolicy::Always, false, || {
            panic!("presence must not be read under always")
        });
        assert_eq!(r, Ok(()));
    }

    #[test]
    fn auto_switches_only_an_unattended_screen() {
        assert_eq!(
            may_switch(DisplayMatchPolicy::Auto, false, || Presence::Unattended),
            Ok(())
        );
        assert_eq!(
            may_switch(DisplayMatchPolicy::Auto, false, || Presence::Attended),
            Err(Refusal::Attended)
        );
        assert_eq!(
            may_switch(DisplayMatchPolicy::Auto, false, || Presence::Locked),
            Err(Refusal::Locked)
        );
    }

    /// #3467 — a running recording refuses every switch, an unattended
    /// screen's and an `always` one's alike, before anyone at the screen is
    /// asked about. Only the owner's `never` answers first: it outlasts the
    /// recording.
    #[test]
    fn a_recording_refuses_every_switch_without_asking_who_is_there() {
        let never_read = || -> Presence { panic!("presence must not be read under a recording") };
        assert_eq!(
            may_switch(DisplayMatchPolicy::Auto, true, never_read),
            Err(Refusal::Recording)
        );
        assert_eq!(
            may_switch(DisplayMatchPolicy::Always, true, never_read),
            Err(Refusal::Recording)
        );
        assert_eq!(
            may_switch(DisplayMatchPolicy::Never, true, never_read),
            Err(Refusal::DisabledOnDevice)
        );
    }

    #[test]
    fn only_the_person_and_the_owner_take_the_screen_back() {
        assert!(hands_the_screen_back(Refusal::Attended));
        assert!(hands_the_screen_back(Refusal::DisabledOnDevice));
        for r in [
            Refusal::Locked,
            Refusal::NoFittingMode,
            Refusal::SwitchFailed,
            Refusal::Unsupported,
            // The recording's hold handed the screen back before it started.
            Refusal::Recording,
        ] {
            assert!(!hands_the_screen_back(r), "{r:?}");
        }
    }

    #[test]
    fn every_switch_failure_has_its_word() {
        let cases = [
            (
                ApplyError::NoFittingMode {
                    req_w: 946,
                    req_h: 598,
                    modes: 1,
                },
                "no_fitting_mode",
            ),
            (ApplyError::SwitchFailed(-1), "switch_failed"),
            (ApplyError::Unsupported, "unsupported"),
        ];
        for (e, word) in cases {
            assert_eq!(Refusal::from(e).word(), word, "{e}");
        }
        // rc.191's log text is unchanged: the field logs are grepped for it.
        assert_eq!(
            ApplyError::NoFittingMode {
                req_w: 946,
                req_h: 598,
                modes: 1
            }
            .to_string(),
            "no supported mode fits within 946x598 (1 modes)"
        );
        assert_eq!(
            ApplyError::SwitchFailed(-1).to_string(),
            if cfg!(target_os = "windows") {
                "ChangeDisplaySettingsExW failed rc=-1"
            } else {
                "xrandr failed rc=-1"
            }
        );
    }

    /// FR-108 P2 — the modeline names the exact size, with reduced blanking
    /// and the clock 60 Hz needs. These are the values a 1920x1080 start mode
    /// took on Xorg with the dummy driver.
    #[test]
    fn a_modeline_for_any_size() {
        let (name, t) = modeline(1920, 1080);
        assert_eq!(name, "roomler-1920x1080");
        assert_eq!(
            t,
            "138.52 1920 1968 2000 2080 1080 1083 1088 1110 +hsync +vsync"
        );
        // An odd viewer size keeps its own width: the dummy driver takes it, and
        // `cvt` would have rounded 946 up to 952.
        let (name, t) = modeline(946, 598);
        assert_eq!(name, "roomler-946x598");
        assert_eq!(t, "41.67 946 994 1026 1106 598 601 606 628 +hsync +vsync");
    }

    /// FR-108 P2 — the request itself, even on both axes, inside the
    /// framebuffer and above 640x480.
    #[test]
    fn a_virtual_desktop_takes_the_request_itself() {
        let ram = 256_000;
        assert_eq!(virtual_mode_for(946, 598, ram), Some((946, 598)));
        assert_eq!(virtual_mode_for(1281, 721, ram), Some((1280, 720)));
        assert_eq!(virtual_mode_for(3840, 2160, ram), Some((3840, 2160)));
        // Too small: leave the display alone, as Windows does.
        assert_eq!(virtual_mode_for(320, 240, ram), None);
        assert_eq!(virtual_mode_for(1280, 400, ram), None);
        // Too big for the framebuffer or a side: scaled down, the aspect kept.
        let (w, h) = virtual_mode_for(16384, 9216, ram).unwrap();
        assert!(w <= 8192 && h <= 8192 && u64::from(w) * u64::from(h) <= ram * 1024 / 4);
        assert!(
            (f64::from(w) / f64::from(h) - 16.0 / 9.0).abs() < 0.01,
            "{w}x{h}"
        );
        assert_eq!((w % 2, h % 2), (0, 0));
    }

    /// FR-97 P3e-2 — `xrandr --current` as a GNOME 46 cell on Xorg printed it
    /// (FR-97 §8, trimmed): one connected output, its modes, the one shown.
    #[test]
    fn a_persons_x11_display_is_read_with_every_mode() {
        let s = "Screen 0: minimum 320 x 200, current 1280 x 800, maximum 16384 x 16384\n\
                 Virtual-1 connected primary 1280x800+0+0 0mm x 0mm\n   \
                 1280x800      59.81*+\n   5120x2160     50.00  \n   1920x1080     60.00    59.94  \n   \
                 1280x720      60.00  \n   1024x768i     60.00  \n   800x600       60.32  \n\
                 Virtual-2 disconnected\n   640x480       60.00  \n";
        let outs = parse_xrandr_outputs(s);
        assert_eq!(outs.len(), 1, "a disconnected output is not one: {outs:?}");
        let o = &outs[0];
        assert_eq!(o.name, "Virtual-1");
        assert_eq!(o.current.as_deref(), Some("1280x800"));
        assert_eq!(
            o.modes
                .iter()
                .map(|(n, _, _)| n.as_str())
                .collect::<Vec<_>>(),
            [
                "1280x800",
                "5120x2160",
                "1920x1080",
                "1280x720",
                "1024x768i",
                "800x600"
            ]
        );
        assert_eq!(
            o.modes[4],
            ("1024x768i".into(), 1024, 768),
            "an interlaced name"
        );
        // The pick, as Windows makes it, from the modes the monitor lists.
        let sizes: Vec<(u32, u32)> = o.modes.iter().map(|&(_, w, h)| (w, h)).collect();
        assert_eq!(pick_display_mode(&sizes, 1366, 768), Some((1280, 720)));
        // Two active outputs, and a connected one showing nothing.
        let two = "Screen 0: minimum 8 x 8, current 3840 x 1080, maximum 16384 x 16384\n\
                   HDMI-1 connected 1920x1080+0+0 0mm x 0mm\n   1920x1080     60.00*+\n\
                   DP-1 connected 1920x1080+1920+0 0mm x 0mm\n   1920x1080     60.00*+\n\
                   DP-2 connected (normal left inverted right x axis y axis)\n   1920x1080     60.00 +\n";
        let outs = parse_xrandr_outputs(two);
        assert_eq!(outs.iter().filter(|o| o.current.is_some()).count(), 2);
        assert_eq!(outs[2].current, None);
        assert!(parse_xrandr_outputs("").is_empty());
    }

    /// FR-97 P3e-2 — a switch the last run left goes back at the next start
    /// only while the screen still shows the mode display match set: a mode a
    /// person chose since is theirs.
    #[test]
    fn the_restore_guard_undoes_only_its_own_mode() {
        let g = RestoreGuard {
            display: ":0".into(),
            output: "Virtual-1".into(),
            start: "1920x1080".into(),
            ours: "1280x720".into(),
        };
        assert!(guard_undoes(&g, ":0", Some("1280x720")));
        assert!(
            !guard_undoes(&g, ":0", Some("1600x900")),
            "a person's own choice"
        );
        assert!(!guard_undoes(&g, ":0", Some("1920x1080")), "already back");
        assert!(!guard_undoes(&g, ":1", Some("1280x720")), "another display");
        assert!(!guard_undoes(&g, ":0", None), "the output shows nothing");
        // The guard survives its own round trip through the runtime file.
        let json = serde_json::to_vec(&g).unwrap();
        assert_eq!(serde_json::from_slice::<RestoreGuard>(&json).unwrap(), g);
    }

    /// FR-108 P2 — what `xrandr --current` printed on the dummy driver: the
    /// output, the mode marked `*`, the screen's size.
    #[test]
    fn xrandr_current_is_read() {
        let s = "Screen 0: minimum 64 x 64, current 1920 x 1080, maximum 32767 x 32767\n\
                 DUMMY0 connected primary 1920x1080+0+0 0mm x 0mm\n   \
                 roomler-1920x1080  60.00*+\n   2048x1536     60.00  \n   1920x1440     75.00    60.00  \n";
        assert_eq!(
            parse_xrandr_current(s),
            Some(("DUMMY0".into(), "roomler-1920x1080".into(), (1920, 1080)))
        );
        // The dummy driver's own default, before any roomler mode.
        let d = "Screen 0: minimum 64 x 64, current 2048 x 1536, maximum 32767 x 32767\n\
                 DUMMY0 connected primary 2048x1536+0+0 0mm x 0mm\n   2048x1536     60.00* \n";
        assert_eq!(
            parse_xrandr_current(d),
            Some(("DUMMY0".into(), "2048x1536".into(), (2048, 1536)))
        );
        // A disconnected output first, and no current mode at all.
        let none = "Screen 0: minimum 8 x 8, current 800 x 600, maximum 8192 x 8192\n\
                    VGA-1 disconnected\nDUMMY0 connected\n   800x600   60.00 \n";
        assert_eq!(parse_xrandr_current(none), None);
        assert_eq!(parse_xrandr_current(""), None);
    }

    #[test]
    fn the_answer_on_the_wire() {
        let on: serde_json::Value =
            serde_json::from_str(&state_json(Answer::On { w: 1600, h: 900 })).unwrap();
        assert_eq!(
            on,
            serde_json::json!({"t": "rc:display-match.state", "on": true, "mode": {"w": 1600, "h": 900}})
        );
        let off: serde_json::Value = serde_json::from_str(&state_json(Answer::Off)).unwrap();
        assert_eq!(
            off,
            serde_json::json!({"t": "rc:display-match.state", "on": false})
        );
        let refused: serde_json::Value =
            serde_json::from_str(&state_json(Answer::Refused(Refusal::Attended))).unwrap();
        assert_eq!(
            refused,
            serde_json::json!({"t": "rc:display-match.state", "on": false, "refused": "attended"})
        );
        let recording: serde_json::Value =
            serde_json::from_str(&state_json(Answer::Refused(Refusal::Recording))).unwrap();
        assert_eq!(
            recording,
            serde_json::json!({"t": "rc:display-match.state", "on": false, "refused": "recording"})
        );
    }

    #[test]
    fn the_policy_round_trips_through_the_static() {
        let _serial = slot_tests();
        let was = device_policy();
        for p in [
            DisplayMatchPolicy::Never,
            DisplayMatchPolicy::Always,
            DisplayMatchPolicy::Auto,
        ] {
            set_device_policy(p);
            assert_eq!(device_policy(), p);
        }
        set_device_policy(was);
    }

    /// P1b — the screen goes back only from a session that holds it: to the
    /// owner's `never` at once, to a person under `auto`, never under `always`.
    #[test]
    fn hand_back_follows_the_owner_and_the_person() {
        let never_read = || -> Presence { panic!("presence must not be read here") };
        assert_eq!(hand_back(false, DisplayMatchPolicy::Auto, never_read), None);
        assert_eq!(
            hand_back(false, DisplayMatchPolicy::Never, never_read),
            None
        );
        assert_eq!(
            hand_back(true, DisplayMatchPolicy::Never, never_read),
            Some(Refusal::DisabledOnDevice)
        );
        assert_eq!(
            hand_back(true, DisplayMatchPolicy::Always, never_read),
            None
        );
        assert_eq!(
            hand_back(true, DisplayMatchPolicy::Auto, || Presence::Attended),
            Some(Refusal::Attended)
        );
        assert_eq!(
            hand_back(true, DisplayMatchPolicy::Auto, || Presence::Unattended),
            None
        );
        // A locked screen is not a person who came back (and the worker could
        // not restore through the secure desktop anyway).
        assert_eq!(
            hand_back(true, DisplayMatchPolicy::Auto, || Presence::Locked),
            None
        );
    }

    /// P1b — a request answered `locked` waits for its session's unlock: the
    /// latest one per session, taken once, and dropped when the session ends.
    #[test]
    fn a_locked_request_waits_for_its_session() {
        let a = bson::oid::ObjectId::new();
        let b = bson::oid::ObjectId::new();
        pending_set(a, 946, 598, Waits::Unlock, true);
        pending_set(a, 1600, 900, Waits::Unlock, true);
        pending_set(b, 800, 600, Waits::Unlock, true);
        assert_eq!(pending_take(a), Some((1600, 900)), "the latest request");
        assert_eq!(pending_take(a), None, "taken once");
        forget(b);
        assert_eq!(pending_take(b), None, "the session ended");
        assert_eq!(on_unlock(a), None, "nothing waiting, nothing decided");
    }

    /// A viewer that turns display match off while its request waits for the
    /// unlock is not switched at the unlock: turning it off drops the request.
    #[test]
    fn turning_it_off_drops_the_waiting_request() {
        let a = bson::oid::ObjectId::new();
        pending_set(a, 946, 598, Waits::Unlock, true);
        assert!(!turn_off(a), "it applied nothing, so nothing is restored");
        assert_eq!(pending_take(a), None, "the unlock would switch it anyway");
        assert_eq!(on_unlock(a), None);
    }

    /// The owner slot and a recording's hold are process-wide: the tests that
    /// drive them run one at a time.
    fn slot_tests() -> std::sync::MutexGuard<'static, ()> {
        SLOT_TESTS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The owner slot as a successful `apply_for(session, 946, 634)` leaves it.
    fn seed_owner(session: bson::oid::ObjectId) {
        *DM_OWNER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Owner {
            session,
            req_w: 946,
            req_h: 634,
        });
    }

    /// #3467 — a recording that starts on a switched display hands the mode
    /// back before the recorder launches, and holds the display: the session
    /// no longer owns a mode, its viewer is told why once, and its request
    /// waits for the recording's end, when it is decided again.
    #[test]
    fn a_recording_hands_a_switched_mode_back_before_it_starts() {
        let _serial = slot_tests();
        let a = bson::oid::ObjectId::new();
        seed_owner(a);
        assert!(owns_mode(a));

        let hold = hold_for_recording();
        assert!(recording_holds());
        assert!(
            !owns_mode(a),
            "the mode went back before the recorder launched"
        );
        assert!(watch_due(a), "the watcher owes the viewer a word");
        assert_eq!(
            on_tick(a),
            Some(Answer::Refused(Refusal::Recording)),
            "the viewer is told why"
        );
        assert_eq!(on_tick(a), None, "told once");
        assert!(!watch_due(a), "nothing more to do while the recording runs");
        assert_eq!(pending_take(a), None, "an unlock does not decide it");

        drop(hold);
        assert!(!recording_holds());
        assert!(watch_due(a), "the recording ended: decide again");
        // (`on_tick` would decide it now, through the whole guard: a real
        // switch on the test host, so the turn is read instead.)
        assert_eq!(
            recording_turn(a),
            Some(RecordingTurn::Decide { w: 946, h: 634 }),
            "the request the session applied"
        );
        assert_eq!(recording_turn(a), None, "taken once");
        assert!(!watch_due(a));
    }

    /// #3467 — a session that ends during a recording drops what it waited
    /// for, and its close restores nothing: the hold took the mode back
    /// already, so the display is not changed under the recording. The hold
    /// is the recording's, not the session's, and it stays.
    #[test]
    fn a_session_that_ends_during_a_recording_changes_nothing_under_it() {
        let _serial = slot_tests();
        let a = bson::oid::ObjectId::new();
        seed_owner(a);
        let hold = hold_for_recording();
        // The session ends: the watcher's `forget`, then the close's restore.
        forget(a);
        assert!(!restore_for(a), "no second restore under the recording");
        assert!(recording_holds(), "the recording still holds the display");
        assert!(!watch_due(a));
        drop(hold);
        assert_eq!(
            recording_turn(a),
            None,
            "nothing waits for a session that ended"
        );
        assert!(!watch_due(a));
    }

    /// #3467 — a request a recording refused waits for its end, as one
    /// answered `locked` waits for the unlock; every other answer stands until
    /// the viewer asks again. Told by its own answer, it owes the viewer no
    /// second word, and the unlock leaves it to the recording's end.
    #[test]
    fn a_request_refused_for_a_recording_waits_for_its_end() {
        assert_eq!(
            waits_for(Answer::Refused(Refusal::Recording)),
            Some(Waits::RecordingEnd)
        );
        assert_eq!(
            waits_for(Answer::Refused(Refusal::Locked)),
            Some(Waits::Unlock)
        );
        for a in [
            Answer::On { w: 800, h: 600 },
            Answer::Off,
            Answer::Refused(Refusal::Attended),
            Answer::Refused(Refusal::DisabledOnDevice),
            Answer::Refused(Refusal::NoFittingMode),
            Answer::Refused(Refusal::SwitchFailed),
            Answer::Refused(Refusal::Unsupported),
        ] {
            assert_eq!(waits_for(a), None, "{a:?}");
        }

        let _serial = slot_tests();
        let a = bson::oid::ObjectId::new();
        let hold = hold_for_recording();
        pending_set(a, 1600, 900, Waits::RecordingEnd, true);
        assert!(!watch_due(a));
        assert_eq!(on_tick(a), None, "its answer said why already");
        assert_eq!(
            on_unlock(a),
            None,
            "the unlock leaves it to the recording's end"
        );
        drop(hold);
        assert_eq!(
            recording_turn(a),
            Some(RecordingTurn::Decide { w: 1600, h: 900 })
        );
    }

    /// #3467 — the holds count: one recording's hold letting go while another
    /// holds (the last one's reader ending as the next one starts) leaves the
    /// display held.
    #[test]
    fn the_display_is_held_until_the_last_hold_lets_go() {
        let _serial = slot_tests();
        let first = hold_for_recording();
        let second = hold_for_recording();
        drop(first);
        assert!(recording_holds());
        drop(second);
        assert!(!recording_holds());
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn elsewhere_every_request_is_unsupported() {
        assert_eq!(
            request_for(bson::oid::ObjectId::new(), 1600, 900),
            Answer::Refused(Refusal::Unsupported)
        );
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;

    /// P3 — the owner slot: apply_for records the owner; only the owner's
    /// restore_for runs (and clears the slot); a takeover moves ownership.
    /// Off-Windows `apply` errs, so drive the slot directly where needed.
    #[test]
    fn restore_is_owner_gated_and_takeover_moves_ownership() {
        let _serial = SLOT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let a = bson::oid::ObjectId::new();
        let b = bson::oid::ObjectId::new();
        let owner = |session| Owner {
            session,
            req_w: 946,
            req_h: 598,
        };
        // Seed ownership as a successful apply_for(a) would.
        *DM_OWNER.lock().unwrap() = Some(owner(a));
        assert!(!restore_for(b), "non-owner must not restore");
        assert!(owns_mode(a), "owner unchanged");
        // Takeover: B applies (simulate the post-apply ownership write).
        *DM_OWNER.lock().unwrap() = Some(owner(b));
        assert!(!restore_for(a), "displaced owner must not restore");
        assert!(restore_for(b), "current owner restores");
        assert_eq!(*DM_OWNER.lock().unwrap(), None, "slot cleared");
        assert!(!restore_for(b), "idempotent once cleared");
    }
}

#[cfg(test)]
mod tests {
    use super::pick_display_mode;

    /// FR-97 P3e-2 — an idle-clock move inside our own mode switch, give or
    /// take the slack, is the switch's (the X server's pointer clamp).
    #[test]
    fn our_own_switch_window_holds_its_clamp_and_nothing_else() {
        use super::switch_window_holds as holds;
        let slack = crate::presence::MACHINE_SLACK_MS;
        // A switch that ran from tick 10_000 to 10_006 (xrandr took 6 ms).
        assert!(holds(10_003, 10_000, 10_006, slack), "inside the run");
        assert!(
            holds(10_000 - slack, 10_000, 10_006, slack),
            "the slack before"
        );
        assert!(
            holds(10_006 + slack, 10_000, 10_006, slack),
            "the slack after"
        );
        assert!(
            !holds(10_000 - slack - 1, 10_000, 10_006, slack),
            "before it: a person"
        );
        assert!(
            !holds(10_006 + slack + 1, 10_000, 10_006, slack),
            "after it: a person"
        );
        // A slow run (a loaded host) is covered end to end, not only at its ends.
        assert!(holds(10_900, 10_000, 11_800, slack));
        // Across the 32-bit wrap.
        assert!(holds(5, u32::MAX - 10, 20, slack));
        assert!(!holds(u32::MAX / 2, u32::MAX - 10, 20, slack));
    }

    const MODES: &[(u32, u32)] = &[
        (800, 600),
        (1024, 768),
        (1280, 720),
        (1280, 800),
        (1366, 768),
        (1600, 900),
        (1920, 1080),
        (2560, 1440),
        (3840, 2160),
    ];

    #[test]
    fn picks_largest_mode_fitting_the_stage() {
        // The field case: 1672×818 stage on a 4K panel → 1366×768 is the
        // largest mode that fits (1600×900 is too tall).
        assert_eq!(pick_display_mode(MODES, 1672, 818), Some((1366, 768)));
    }

    #[test]
    fn fullscreen_1200p_stage_gets_1080p_mode() {
        assert_eq!(pick_display_mode(MODES, 1920, 1200), Some((1920, 1080)));
    }

    #[test]
    fn exact_mode_match_is_used_verbatim() {
        assert_eq!(pick_display_mode(MODES, 1920, 1080), Some((1920, 1080)));
    }

    #[test]
    fn nothing_fits_returns_none() {
        assert_eq!(pick_display_mode(MODES, 640, 400), None);
    }

    #[test]
    fn aspect_breaks_area_ties() {
        // Two equal-area modes; the one whose aspect is closest to the
        // stage (1300/1010 ≈ 1.29) wins — 1024/1000 ≈ 1.02 beats
        // 1280/800 = 1.60.
        let modes = [(1280, 800), (1024, 1000)];
        assert_eq!(pick_display_mode(&modes, 1300, 1010), Some((1024, 1000)));
    }

    /// FR-97 P2d-2b — a Mac's modes as a tart Mac's virtual display lists them
    /// (macOS 15.7, FR-97 §8): each HiDPI size beside a 1x twin, plus a mode
    /// the desktop cannot use.
    fn mac(id: i32, points: (u32, u32), pixels: (u32, u32), hz: f64) -> super::MacMode {
        super::MacMode {
            id,
            points,
            pixels,
            hz,
            usable: true,
        }
    }

    fn tart_modes() -> Vec<super::MacMode> {
        let mut m = vec![
            mac(1, (512, 384), (1024, 768), 60.0),
            mac(2, (640, 480), (1280, 960), 60.0),
            mac(3, (672, 504), (1344, 1008), 60.0),
            mac(4, (800, 600), (1600, 1200), 60.0),
            mac(6, (960, 720), (1920, 1440), 60.0),
            mac(7, (1024, 768), (2048, 1536), 60.0),
            mac(8, (1024, 768), (1024, 768), 60.0),
            mac(9, (1280, 960), (1280, 960), 60.0),
            mac(11, (1600, 1200), (1600, 1200), 60.0),
            mac(13, (2048, 1536), (2048, 1536), 60.0),
        ];
        let mut unusable = mac(19, (640, 480), (640, 480), 60.0);
        unusable.usable = false;
        m.push(unusable);
        m
    }

    /// A HiDPI desktop stays HiDPI: the largest HiDPI mode inside the stage,
    /// never the 1x mode of the same pixels, whose text would be half the size.
    #[test]
    fn a_hidpi_mac_stays_hidpi_inside_the_stage() {
        use super::pick_mac_mode;
        let modes = tart_modes();
        let start = modes[5]; // 1024×768 pt at 2048×1536 px
        // A 1920×1080 stage: 1344×1008 px is the largest HiDPI mode inside it;
        // 1x has 1600×1200 and 1280×960, both 1x, so neither is a candidate.
        assert_eq!(
            pick_mac_mode(&modes, &start, 1920, 1080).map(|m| m.id),
            Some(3)
        );
        // A stage as large as the panel keeps the panel's own mode.
        assert_eq!(
            pick_mac_mode(&modes, &start, 2048, 1536).map(|m| m.id),
            Some(7)
        );
        // Smaller than every HiDPI mode: nothing fits, and the display is left alone.
        assert_eq!(pick_mac_mode(&modes, &start, 1000, 700), None);
    }

    /// FR-97 P2d-2b — a supervised Mac's worker keeps the stricter of its own
    /// policy and the root's; with no floor handed down, its own.
    #[test]
    fn a_worker_keeps_the_stricter_of_its_policy_and_the_roots() {
        use super::with_root_floor;
        use crate::config::DisplayMatchPolicy::{Always, Auto, Never};
        assert_eq!(with_root_floor(Always, None), Always);
        assert_eq!(
            with_root_floor(Always, Some("never")),
            Never,
            "the machine's never holds"
        );
        assert_eq!(
            with_root_floor(Never, Some("always")),
            Never,
            "and the person's too"
        );
        assert_eq!(with_root_floor(Auto, Some("always")), Auto);
        assert_eq!(
            with_root_floor(Always, Some("bogus")),
            Never,
            "an unknown word is never"
        );
    }

    /// A person who chose a 1x desktop keeps 1x, and an unusable mode is never picked.
    #[test]
    fn a_1x_mac_stays_1x_and_skips_what_the_desktop_cannot_use() {
        use super::pick_mac_mode;
        let modes = tart_modes();
        let start = modes[9]; // 2048×1536 at 1x
        // A 1920×1080 stage: 1280×960 at 1x, never 1344×1008, which is HiDPI.
        assert_eq!(
            pick_mac_mode(&modes, &start, 1920, 1080).map(|m| m.id),
            Some(9)
        );
        assert_eq!(
            pick_mac_mode(&modes, &start, 1700, 1300).map(|m| m.id),
            Some(11)
        );
        assert_eq!(
            pick_mac_mode(&modes, &start, 1300, 1000).map(|m| m.id),
            Some(9)
        );
        // 640×480 is listed but unusable, so a stage only it fits gets nothing.
        assert_eq!(pick_mac_mode(&modes, &start, 700, 500), None);
    }

    /// At the chosen size the start's refresh rate wins where it is offered (a
    /// 120 Hz panel stays at 120 Hz), else the highest rate.
    #[test]
    fn a_mac_keeps_its_refresh_rate_where_the_size_offers_it() {
        use super::pick_mac_mode;
        let modes = [
            mac(1, (1512, 982), (3024, 1964), 120.0),
            mac(2, (1512, 982), (3024, 1964), 60.0),
            mac(3, (1352, 878), (2704, 1756), 60.0),
            mac(4, (1352, 878), (2704, 1756), 120.0),
            mac(5, (1352, 878), (2704, 1756), 48.0),
            mac(6, (1147, 745), (2294, 1490), 60.0),
            mac(7, (1147, 745), (2294, 1490), 50.0),
        ];
        let at_120 = modes[0];
        assert_eq!(
            pick_mac_mode(&modes, &at_120, 2800, 1800).map(|m| m.id),
            Some(4)
        );
        let at_60 = modes[1];
        assert_eq!(
            pick_mac_mode(&modes, &at_60, 2800, 1800).map(|m| m.id),
            Some(3)
        );
        // 120 Hz is not offered at 2294×1490: the highest there.
        assert_eq!(
            pick_mac_mode(&modes, &at_120, 2400, 1500).map(|m| m.id),
            Some(6)
        );
    }
}
