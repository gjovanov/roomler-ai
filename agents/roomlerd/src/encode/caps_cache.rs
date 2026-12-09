// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-77 P3 — the encoder probe cache.
//!
//! The matrix probe opens every encoder × chroma cell for real (P1): 3.9 s on
//! the dev box, 5.4 s on CORPLAP-3, paid on every daemon start for an answer
//! that changes only when the GPU, its driver, the OS build or the roomlerd
//! build changes. This caches the CHILD PROBE's answer on disk under a key
//! made of exactly those, and re-probes on any mismatch or after
//! [`MAX_AGE_SECS`].
//!
//! Rules, each load-bearing:
//! - **Only a result with at least one HARDWARE cell is cached.** A
//!   no-hardware answer is the cheap case anyway (every open fails fast), and
//!   it is the answer a boot-time driver race produces — a service that starts
//!   before the display driver is up — which must not be frozen for a week.
//! - **Nor one a `444` or `gpu` child left no answer on (#3273), unless a fault
//!   ended it (#3280).** Those forms are missing for want of an answer, and a hit
//!   would not ask again.
//! - **Only the driver-derived fields come from the cache** (`hw_encoders`,
//!   `codecs`, `transports`, `hevc_chroma`, `vp9_chroma`, `video_cells`, the
//!   vp9_qsv IDR verdict). Permissions, the GUI-session state, the file /
//!   clipboard / app verbs and the RPC verbs are recomputed on every start:
//!   they change without any driver changing (`caps::merge_cached`).
//! - **`probe_ms` on a hit is the CACHED probe's duration** and
//!   `probe_cached` says so, so the fleet read of probe cost keeps meaning.
//! - **The key hashes every `ROOMLERD_*` knob** of the process (env + the S2
//!   config fallbacks): a denylist edit, `ROOMLERD_DC_H264=0`, an encoder
//!   preference all change what the probe would answer. Hashed, never stored
//!   in clear — an env block can carry a token.
//! - **`ROOMLERD_CAPS_CACHE=0`** (config `caps_cache = false`) disables the
//!   read AND the write; the `caps-probe` child never touches the file.
//! - **A cell the probe learned to deny (#3267) lives here and nowhere else**,
//!   and only when two faults confirmed it. It goes with the file: a driver
//!   update, a new build, any knob change or a day's age is a miss, the next
//!   probe starts with nothing denied, and the cell is tested again. That is
//!   the whole of the healing: nobody has to act when a vendor ships a fix.

use roomler_ai_remote_control::models::AgentCaps;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A probe older than this is repeated even under an unchanged key: the
/// safety net for a dependency the key does not model.
pub(crate) const MAX_AGE_SECS: u64 = 7 * 24 * 3600;
/// #3267 — how long an answer that learned to deny a cell stands under an
/// unchanged key. Two faults in a row are good evidence and not proof: a GPU
/// reset can land on both. A day bounds what such a pair can cost a host, and
/// a host where the cell really faults pays two child deaths at most once a
/// day, and only if its daemon restarts.
pub(crate) const MAX_AGE_LEARNED_SECS: u64 = 24 * 3600;
pub(crate) const FILE_NAME: &str = "caps-cache.json";
/// Bumped when the file's meaning changes; an older file is a miss, not an
/// error.
const FORMAT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct CacheKey {
    /// `<crate version>/<exe length>/<exe mtime>` — a dev build with the
    /// same version number is a different build.
    pub build: String,
    /// [`super::hwid::fingerprint`]: GPUs, driver versions, OS build.
    pub hardware: String,
    /// SHA-256 over the sorted `ROOMLERD_*` knobs (env + config fallbacks).
    pub knobs: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct CacheFile {
    pub version: u32,
    pub key: CacheKey,
    pub probed_at_unix: u64,
    pub probe_ms: u32,
    pub caps: AgentCaps,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vp9_qsv_idr: Option<(bool, bool)>,
    /// FR-118 P2-3 — the encoders whose GPU-input form the probe opened. Not a
    /// wire capability: it decides whether a session on THIS host may open
    /// that form. A file without it reads as "none proven".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_input: Vec<String>,
    /// #3267 — the cells this probe had to deny to get an answer. `caps` was
    /// computed without them, so a hit that installs this list keeps a session
    /// out of what the matrix already leaves out. A key mismatch throws it away
    /// with the rest of the file, which is what tests the cell again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub learned_deny: Vec<super::cells::LearnedDeny>,
}

impl CacheFile {
    pub(crate) fn new(
        key: CacheKey,
        probed_at_unix: u64,
        probe_ms: u32,
        caps: AgentCaps,
        vp9_qsv_idr: Option<(bool, bool)>,
    ) -> Self {
        Self {
            version: FORMAT_VERSION,
            key,
            probed_at_unix,
            probe_ms,
            caps,
            vp9_qsv_idr,
            gpu_input: Vec::new(),
            learned_deny: Vec::new(),
        }
    }

    /// FR-118 P2-3 — with the GPU-input forms the probe proved.
    pub(crate) fn with_gpu_input(mut self, gpu_input: Vec<String>) -> Self {
        self.gpu_input = gpu_input;
        self
    }

    /// #3267 — with the cells the probe learned to deny.
    pub(crate) fn with_learned_deny(
        mut self,
        learned_deny: Vec<super::cells::LearnedDeny>,
    ) -> Self {
        self.learned_deny = learned_deny;
        self
    }
}

/// Why the cache did not answer. Logged as a reason, never an error: every
/// miss is followed by the probe the cache stands in front of.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Miss {
    NoFile,
    Unreadable(String),
    FormatVersion(u32),
    Build,
    Hardware,
    Knobs,
    Stale {
        age_secs: u64,
    },
    /// #3267 — it carries learned denies and is older than a day.
    StaleLearned {
        age_secs: u64,
    },
}

impl Miss {
    pub(crate) fn reason(&self) -> String {
        match self {
            Miss::NoFile => "no cache file (first start on this build, or it was cleared)".into(),
            Miss::Unreadable(e) => format!("cache file unreadable: {e}"),
            Miss::FormatVersion(v) => {
                format!("cache format {v} (this build writes {FORMAT_VERSION})")
            }
            Miss::Build => "roomlerd build changed".into(),
            Miss::Hardware => "GPU / driver / OS build changed".into(),
            Miss::Knobs => "a ROOMLERD_* knob changed".into(),
            Miss::Stale { age_secs } => {
                format!("cached probe is {age_secs} s old (max {MAX_AGE_SECS})")
            }
            Miss::StaleLearned { age_secs } => format!(
                "cached probe learned to deny a cell and is {age_secs} s old (max \
                 {MAX_AGE_LEARNED_SECS}): testing that cell again"
            ),
        }
    }
}

/// `ROOMLERD_CAPS_CACHE=0` / `caps_cache = false` switches the cache off.
pub(crate) fn enabled() -> bool {
    tunnel_core::env::node_env("CAPS_CACHE")
        .map(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        })
        .unwrap_or(true)
}

/// Next to the daemon's logs: a directory this identity can already write,
/// on every platform and for the SCM service too (`service-logs`).
pub(crate) fn path() -> Option<PathBuf> {
    crate::logging::log_dir()
        .or_else(crate::logging::resolve_log_dir)
        .map(|d| d.join(FILE_NAME))
}

/// `None` when this platform has no hardware fingerprint — no key, no cache.
pub(crate) fn current_key() -> Option<CacheKey> {
    let hardware = super::hwid::fingerprint()?;
    Some(CacheKey {
        build: build_identity(),
        hardware,
        knobs: knobs_hash(),
    })
}

/// The build: the crate version and the binary's length and mtime. FR-135 R17's
/// `gpu-cross.json` keys on it too.
pub(crate) fn build_identity() -> String {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|md| {
            let mtime = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{}/{mtime}", md.len())
        })
        .unwrap_or_default();
    format!("{}/{exe}", env!("CARGO_PKG_VERSION"))
}

/// FR-78 P2 — driver-facing environment that changes what the drivers
/// answer without changing anything the `ROOMLERD_*` knobs or the hardware
/// fingerprint see. Measured on jupiter: RADV lists no video extensions
/// without `RADV_PERFTEST=video_encode` and three with it, and a restart that
/// added the flag replayed the cached no-Vulkan answer until the cache was
/// cleared by hand. The Vulkan loader's ICD selection and libva's driver
/// name / path are the same class of input.
const DRIVER_ENV: &[&str] = &[
    "RADV_PERFTEST",
    "RADV_DEBUG",
    "ANV_DEBUG",
    "MESA_LOADER_DRIVER_OVERRIDE",
    "VK_ICD_FILENAMES",
    "VK_DRIVER_FILES",
    "VK_LOADER_DRIVERS_SELECT",
    "VK_LOADER_DRIVERS_DISABLE",
    "LIBVA_DRIVER_NAME",
    "LIBVA_DRIVERS_PATH",
    "CUDA_VISIBLE_DEVICES",
];

/// Every `ROOMLERD_*` knob the probe child could read, env AND config
/// fallbacks (the child receives both as real env), plus the driver-facing
/// variables in [`DRIVER_ENV`], hashed.
fn knobs_hash() -> String {
    let mut knobs: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for (name, value) in tunnel_core::env::config_fallbacks_for_child() {
        knobs.insert(name, value);
    }
    for (name, value) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if knob_selected(&name) {
            knobs.insert(name.into_owned(), value.to_string_lossy().into_owned());
        }
    }
    hash_knobs(&knobs)
}

/// Which environment variables are part of the key: every `ROOMLERD_*`
/// knob and the driver-facing names in [`DRIVER_ENV`].
fn knob_selected(name: &str) -> bool {
    name.starts_with("ROOMLERD_") || DRIVER_ENV.contains(&name)
}

fn hash_knobs(knobs: &std::collections::BTreeMap<String, String>) -> String {
    let mut h = Sha256::new();
    for (k, v) in knobs {
        h.update(k.as_bytes());
        h.update(b"=");
        h.update(v.as_bytes());
        h.update(b"\n");
    }
    hex(&h.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read the file and accept it only under `key`, fresh enough.
pub(crate) fn load_matching(path: &Path, key: &CacheKey, now_unix: u64) -> Result<CacheFile, Miss> {
    let text = match read_text(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Miss::NoFile),
        Err(e) => return Err(Miss::Unreadable(e.to_string())),
    };
    let file: CacheFile =
        serde_json::from_str(&text).map_err(|e| Miss::Unreadable(e.to_string()))?;
    if file.version != FORMAT_VERSION {
        return Err(Miss::FormatVersion(file.version));
    }
    if file.key.build != key.build {
        return Err(Miss::Build);
    }
    if file.key.hardware != key.hardware {
        return Err(Miss::Hardware);
    }
    if file.key.knobs != key.knobs {
        return Err(Miss::Knobs);
    }
    // A clock that went backwards reads as age 0: the key still gates.
    let age_secs = now_unix.saturating_sub(file.probed_at_unix);
    if age_secs > MAX_AGE_SECS {
        return Err(Miss::Stale { age_secs });
    }
    if !file.learned_deny.is_empty() && age_secs > MAX_AGE_LEARNED_SECS {
        return Err(Miss::StaleLearned { age_secs });
    }
    Ok(file)
}

/// The cache's text, or FR-135 R17's `gpu-cross.json` beside it. FR-145 P2: in
/// a process that holds its `service-logs`, read below the held folder, never
/// through a link nor from a file of more than one name; by path elsewhere.
pub(crate) fn read_text(path: &Path) -> std::io::Result<String> {
    #[cfg(windows)]
    if let Some((held, name)) = crate::logging::held_logs::held_file(path) {
        let bytes = held
            .read_file(name, MAX_HELD_READ)?
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        return String::from_utf8(bytes).map_err(std::io::Error::other);
    }
    std::fs::read_to_string(path)
}

/// The most of the cache a read below the held folder takes: far above any
/// real one.
#[cfg(windows)]
const MAX_HELD_READ: u64 = 4 * 1024 * 1024;

/// Atomic: write a sibling temp file, then rename over the target, so a crash
/// mid-write leaves the previous cache (or none) rather than half a file.
/// FR-145 P2: in a process that holds its `service-logs`, the same by handle:
/// a fresh file below the held folder, renamed onto the name.
pub(crate) fn store(path: &Path, file: &CacheFile) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(file).map_err(std::io::Error::other)?;
    write_atomic(path, &json)
}

/// [`store`]'s write, for the cache or a file beside it (FR-135 R17's
/// `gpu-cross.json`). FR-145 P3b-2: with the switch on, a file under the
/// machine's `ProgramData` that no hold covers, in the machine folder or not,
/// is not written by path, an error its callers take as any failed write
/// (`logging::held_logs::not_by_path`).
pub(crate) fn write_atomic(path: &Path, json: &[u8]) -> std::io::Result<()> {
    #[cfg(windows)]
    if let Some((held, name)) = crate::logging::held_logs::held_file(path) {
        return held.write_file(name, json);
    }
    #[cfg(windows)]
    if crate::logging::held_logs::not_by_path(path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "{}: under ProgramData, and no hold of this process covers it, so it is not \
                 written by path",
                path.display()
            ),
        ));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, json)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// A result worth remembering: at least one hardware cell opened. See the
/// module doc for why a no-hardware answer is never cached.
pub(crate) fn worth_caching(caps: &AgentCaps) -> bool {
    caps.video_cells.iter().any(|c| c.hw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomler_ai_remote_control::models::{ChromaFormat, VideoBackend, VideoCell, VideoCodec};

    /// FR-78 P2 — the driver-facing variables are part of the key: a
    /// `RADV_PERFTEST` edit re-probes, an unrelated variable does not.
    #[test]
    fn driver_env_is_part_of_the_key() {
        assert!(knob_selected("ROOMLERD_ENCODER_CELLS_DENY"));
        assert!(knob_selected("RADV_PERFTEST"));
        assert!(knob_selected("LIBVA_DRIVERS_PATH"));
        assert!(knob_selected("VK_ICD_FILENAMES"));
        assert!(!knob_selected("PATH"));
        assert!(!knob_selected("HOME"));
        let mut a = std::collections::BTreeMap::new();
        a.insert("ROOMLERD_X".to_string(), "1".to_string());
        let mut b = a.clone();
        b.insert("RADV_PERFTEST".to_string(), "video_encode".to_string());
        assert_ne!(hash_knobs(&a), hash_knobs(&b));
    }

    fn key() -> CacheKey {
        CacheKey {
            build: "0.4.84/123/456".into(),
            hardware: "windows;os=26100.1;hw=NVIDIA|32.0.15.7247|PCI\\VEN_10DE".into(),
            knobs: "abc".into(),
        }
    }

    fn hw_caps() -> AgentCaps {
        AgentCaps {
            hw_encoders: vec!["ffmpeg-hevc_nvenc".into()],
            codecs: vec!["h265".into()],
            transports: vec!["data-channel-hevc".into()],
            video_cells: vec![VideoCell::new(
                VideoCodec::Hevc,
                VideoBackend::Nvenc,
                &[ChromaFormat::Yuv420, ChromaFormat::Yuv444],
                true,
            )],
            ..AgentCaps::default()
        }
    }

    fn tmp_path(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("roomler-caps-cache-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(FILE_NAME)
    }

    #[test]
    fn store_then_load_round_trips_under_the_same_key() {
        let path = tmp_path("rt");
        let file = CacheFile::new(key(), 1_000, 3986, hw_caps(), Some((true, false)));
        store(&path, &file).unwrap();
        let back = load_matching(&path, &key(), 1_000 + 60).expect("hit");
        assert_eq!(back.probe_ms, 3986);
        assert_eq!(back.vp9_qsv_idr, Some((true, false)));
        assert_eq!(back.caps.video_cells, hw_caps().video_cells);
        assert!(
            !path.with_extension("json.tmp").exists(),
            "no temp file left behind"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn every_key_part_gates_and_age_gates() {
        let path = tmp_path("gates");
        store(&path, &CacheFile::new(key(), 1_000, 1, hw_caps(), None)).unwrap();
        let mut k = key();
        k.build = "0.4.85/1/1".into();
        assert_eq!(load_matching(&path, &k, 1_001).unwrap_err(), Miss::Build);
        let mut k = key();
        k.hardware = "windows;os=26100.2;hw=x".into();
        assert_eq!(load_matching(&path, &k, 1_001).unwrap_err(), Miss::Hardware);
        let mut k = key();
        k.knobs = "def".into();
        assert_eq!(load_matching(&path, &k, 1_001).unwrap_err(), Miss::Knobs);
        assert_eq!(
            load_matching(&path, &key(), 1_000 + MAX_AGE_SECS + 1).unwrap_err(),
            Miss::Stale {
                age_secs: MAX_AGE_SECS + 1
            }
        );
        assert!(load_matching(&path, &key(), 1_000 + MAX_AGE_SECS).is_ok());
        // A clock that went backwards is not stale.
        assert!(load_matching(&path, &key(), 10).is_ok());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn learned_vulkan() -> Vec<crate::encode::cells::LearnedDeny> {
        vec![crate::encode::cells::LearnedDeny {
            cell: "hevc_vulkan:yuv420".into(),
            why: "exit code: 0xc0000005".into(),
            confirmed: true,
            timed_out: false,
        }]
    }

    /// #3280 — the file a confirmed deny is written to reads the same as before
    /// the flag, for an older agent and for the diff of a host's own file.
    #[test]
    fn a_confirmed_deny_leaves_the_files_bytes_alone() {
        let json = serde_json::to_string(&learned_vulkan()).unwrap();
        assert!(!json.contains("timed_out"), "{json}");
        let older = r#"[{"cell":"hevc_vulkan:yuv420","why":"x","confirmed":true}]"#;
        let read: Vec<crate::encode::cells::LearnedDeny> = serde_json::from_str(older).unwrap();
        assert!(!read[0].timed_out, "a file from before the flag");
    }

    /// #3267 — a learned deny rides the cache with the caps it produced, so a
    /// restart under the same key neither re-pays the deaths nor lets a session
    /// open what the matrix leaves out.
    #[test]
    fn a_learned_deny_round_trips_with_the_caps() {
        let path = tmp_path("learned-rt");
        let file = CacheFile::new(key(), 1_000, 15_000, hw_caps(), None)
            .with_learned_deny(learned_vulkan());
        store(&path, &file).unwrap();
        let back = load_matching(&path, &key(), 1_000 + 60).expect("hit");
        assert_eq!(back.learned_deny, learned_vulkan());
        assert_eq!(back.caps.video_cells, hw_caps().video_cells);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// #3267 — the healing. A driver update, a new build or any knob change is
    /// a miss, and with the file goes the list: the next probe starts with
    /// nothing denied and tests the cell again, with nobody acting. The driver
    /// is the one that matters: AMD ships a fix, this host takes it, and the
    /// cell comes back by itself.
    #[test]
    fn a_learned_deny_does_not_survive_a_changed_key() {
        let path = tmp_path("learned-heal");
        store(
            &path,
            &CacheFile::new(key(), 1_000, 1, hw_caps(), None).with_learned_deny(learned_vulkan()),
        )
        .unwrap();
        assert!(load_matching(&path, &key(), 1_001).is_ok(), "the control");
        let mut k = key();
        k.hardware = "windows;os=26100.1;hw=AMD|32.0.99999.1|PCI\\VEN_1002".into();
        assert_eq!(load_matching(&path, &k, 1_001).unwrap_err(), Miss::Hardware);
        let mut k = key();
        k.build = "0.4.196/1/1".into();
        assert_eq!(load_matching(&path, &k, 1_001).unwrap_err(), Miss::Build);
        let mut k = key();
        k.knobs = "encoder_cells_deny cleared".into();
        assert_eq!(load_matching(&path, &k, 1_001).unwrap_err(), Miss::Knobs);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// #3267 — two faults are good evidence and not proof, so an answer that
    /// learned a deny stands for a day where a clean one stands for a week. A
    /// GPU reset that landed on both runs costs a cell for a day at most.
    #[test]
    fn an_answer_with_a_learned_deny_stands_for_a_day() {
        let path = tmp_path("learned-age");
        store(
            &path,
            &CacheFile::new(key(), 1_000, 1, hw_caps(), None).with_learned_deny(learned_vulkan()),
        )
        .unwrap();
        assert!(load_matching(&path, &key(), 1_000 + MAX_AGE_LEARNED_SECS).is_ok());
        assert_eq!(
            load_matching(&path, &key(), 1_000 + MAX_AGE_LEARNED_SECS + 1).unwrap_err(),
            Miss::StaleLearned {
                age_secs: MAX_AGE_LEARNED_SECS + 1
            }
        );
        // A clean answer keeps its week.
        store(&path, &CacheFile::new(key(), 1_000, 1, hw_caps(), None)).unwrap();
        assert!(load_matching(&path, &key(), 1_000 + MAX_AGE_SECS).is_ok());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// #3267 — a file written before the field existed reads as nothing learned.
    #[test]
    fn a_file_without_the_field_learned_nothing() {
        let path = tmp_path("learned-old");
        store(&path, &CacheFile::new(key(), 1_000, 1, hw_caps(), None)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("learned_deny"),
            "an empty list is not written: {text}"
        );
        let back = load_matching(&path, &key(), 1_001).expect("hit");
        assert!(back.learned_deny.is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_missing_garbled_or_older_format_file_is_a_miss_not_an_error() {
        let path = tmp_path("miss");
        assert_eq!(load_matching(&path, &key(), 1).unwrap_err(), Miss::NoFile);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{not json").unwrap();
        assert!(matches!(
            load_matching(&path, &key(), 1).unwrap_err(),
            Miss::Unreadable(_)
        ));
        let mut file = CacheFile::new(key(), 1, 1, hw_caps(), None);
        file.version = 0;
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        assert_eq!(
            load_matching(&path, &key(), 1).unwrap_err(),
            Miss::FormatVersion(0)
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The boot-time driver race: a probe that found NO hardware is the cheap
    /// case and the suspicious one, and must never be frozen for a week.
    #[test]
    fn only_a_result_with_a_hardware_cell_is_worth_caching() {
        assert!(worth_caching(&hw_caps()));
        let sw_only = AgentCaps {
            video_cells: vec![VideoCell::new(
                VideoCodec::H264,
                VideoBackend::Openh264,
                &[ChromaFormat::Yuv420],
                false,
            )],
            ..AgentCaps::default()
        };
        assert!(!worth_caching(&sw_only));
        assert!(!worth_caching(&AgentCaps::default()));
    }

    #[test]
    fn the_knob_hash_is_order_independent_and_value_sensitive() {
        let mut a = std::collections::BTreeMap::new();
        a.insert("ROOMLERD_DC_H264".to_string(), "0".to_string());
        a.insert(
            "ROOMLERD_ENCODER_CELLS_DENY".to_string(),
            "none".to_string(),
        );
        let mut b = std::collections::BTreeMap::new();
        b.insert(
            "ROOMLERD_ENCODER_CELLS_DENY".to_string(),
            "none".to_string(),
        );
        b.insert("ROOMLERD_DC_H264".to_string(), "0".to_string());
        assert_eq!(hash_knobs(&a), hash_knobs(&b));
        b.insert("ROOMLERD_DC_H264".to_string(), "1".to_string());
        assert_ne!(hash_knobs(&a), hash_knobs(&b));
        assert_eq!(hash_knobs(&a).len(), 64);
    }

    #[test]
    fn the_kill_switch_reads_the_usual_spellings() {
        use tunnel_core::env::test_env::Saved;
        let _saved = Saved::cleared("CAPS_CACHE");
        assert!(enabled(), "default on");
        for off in ["0", "false", "OFF", "no"] {
            unsafe { tunnel_core::env::test_env::set("CAPS_CACHE", off) };
            assert!(!enabled(), "{off} must disable");
        }
        unsafe { tunnel_core::env::test_env::set("CAPS_CACHE", "1") };
        assert!(enabled());
    }

    /// FR-145 P2 (AC3) — a process that holds its `service-logs` writes the
    /// cache and reads it below that folder by handle. With the folder swapped
    /// for a junction, the store lands in a sealed `service-logs` made again
    /// and nothing where the junction leads; a cache where a junction leads is
    /// never read. At its seam the cache goes by path. In a child, elevated.
    #[cfg(windows)]
    #[test]
    fn the_cache_goes_by_handle_below_the_held_folder() {
        use roomler_node_core::logging::held_logs::test_fixture::{
            CHECKED, Case, child, parent, swap_for_junction,
        };
        let Some(Case { dir, elsewhere, .. }) = child(true) else {
            let root = tempfile::tempdir().unwrap();
            let case = "the_cache_goes_by_handle_below_the_held_folder";
            return parent(module_path!(), case, root.path());
        };
        let empty = |d: &Path| std::fs::read_dir(d).unwrap().next().is_none();
        let at = path().expect("the held folder");
        assert_eq!(at, dir.join(FILE_NAME));
        let file = CacheFile::new(key(), 1_000, 3986, hw_caps(), None);
        swap_for_junction(&dir, &elsewhere);
        store(&at, &file).unwrap();
        assert!(empty(&elsewhere), "stored where the junction leads");
        assert!(load_matching(&at, &key(), 1_060).is_ok(), "read back");

        swap_for_junction(&dir, &elsewhere);
        std::fs::write(
            elsewhere.join(FILE_NAME),
            serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
        assert!(
            matches!(load_matching(&at, &key(), 1_060), Err(Miss::NoFile)),
            "read where the junction leads"
        );
        println!("{CHECKED}");
    }

    /// FR-145 P3b-2 — with the switch on, a process that holds no
    /// `service-logs` never writes in the machine folder by path through
    /// the cache's write, which `gpu-cross.json` and the rate-class verdicts
    /// share. Here a process with a service role names the cache in a
    /// stand-in machine folder's `service-logs` and holds none: the write
    /// fails, and makes no folder, writes nothing in one and nothing where a
    /// junction at its name leads; the process says so in one line, once,
    /// naming the cache and that it is under `ProgramData`. A file under
    /// `ProgramData` outside the machine folder is refused the same way. Not
    /// under `ProgramData`, and with the switch at 0, the cache goes by path,
    /// as before. In a child; no elevation.
    #[cfg(windows)]
    #[test]
    fn with_no_hold_the_cache_never_goes_by_path_in_the_machine_folder() {
        use roomler_node_core::logging::held_logs::test_fixture::{
            CHECKED, Case, child, run_in_child, test_path,
        };
        const CASE: &str = "with_no_hold_the_cache_never_goes_by_path_in_the_machine_folder";
        let Some(Case {
            root,
            dir,
            elsewhere,
        }) = child(false)
        else {
            let test = test_path(module_path!(), CASE);
            for env in [&[][..], &[("ROOMLERD_MACHINE_TREE_HELD", "0")][..]] {
                let root = tempfile::tempdir().unwrap();
                run_in_child(root.path(), &test, env);
            }
            return;
        };
        crate::logging::set_service_logging(crate::logging::ServiceLogRole::Worker);
        // The stand-in machine folder's `service-logs`, with no hold. A child
        // with no role would name its profile's folder instead, so this comes
        // before any write.
        let at = path().expect("service-logs in the machine folder");
        assert_eq!(at, dir.join(FILE_NAME));
        let empty = |d: &Path| std::fs::read_dir(d).unwrap().next().is_none();
        // The switch as the code reads it: its alias and its off words too.
        let switch_off = roomler_node_core::machine_tree::held_switch_turned_off_by().is_some();
        let file = CacheFile::new(key(), 1_000, 3986, hw_caps(), None);
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone())
            .with_target(false)
            .without_time()
            .finish();
        // Under `ProgramData`, outside the machine folder, as a by-hand
        // `gpu-cross-smoke --write` may name.
        let other = roomler_node_core::appdirs::machine_program_data()
            .join("other")
            .join(FILE_NAME);
        roomler_log_capture::with_default(subscriber, || {
            if switch_off {
                store(&at, &file).unwrap();
                assert!(at.is_file(), "by path, as before");
                write_atomic(&other, b"{}").unwrap();
                assert!(other.is_file(), "under ProgramData, by path as before");
                return;
            }
            assert!(store(&at, &file).is_err(), "stored by path");
            assert!(
                !dir.exists(),
                "service-logs made by path in the machine folder"
            );
            std::fs::create_dir(&dir).unwrap();
            assert!(write_atomic(&at, b"{}").is_err(), "written by path");
            assert!(empty(&dir), "written by path in the machine folder");
            std::fs::remove_dir(&dir).unwrap();
            roomler_node_core::machine_tree::test_support::junction(&dir, &elsewhere);
            assert!(write_atomic(&at, b"{}").is_err(), "written by path");
            assert!(empty(&elsewhere), "written where the junction leads");
            assert!(
                write_atomic(&other, b"{}").is_err(),
                "written by path under ProgramData"
            );
            assert!(
                !other.parent().unwrap().exists(),
                "made by path under ProgramData"
            );
            let outside = root.join("profile").join(FILE_NAME);
            store(&outside, &file).unwrap();
            assert!(
                outside.is_file(),
                "not under ProgramData, by path as before"
            );
        });
        let text = log.text();
        let warned: Vec<&str> = text.lines().filter(|l| l.contains("WARN")).collect();
        if switch_off {
            assert!(warned.is_empty(), "{text}");
        } else {
            let cache = at.display().to_string();
            assert!(
                matches!(warned[..], [line] if line.contains(&cache) && line.contains(
                    "this file is under ProgramData, and no hold of this process covers it, so \
                     it is not written, renamed or removed by path"
                )),
                "one line, naming the file, once: {text}"
            );
        }
        println!("{CHECKED}");
    }
}
