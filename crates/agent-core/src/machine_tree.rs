// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3609 — the chain a Windows background service loads its machine
//! enrollment from, kept to SYSTEM and Administrators.
//!
//! ```text
//! %ProgramData%\roomler                     the parent
//! ├─ last-system-context-attempt.json       the attempt record (keep-system-context)
//! └─ roomler\                               the machine folder (appdirs::machine_global_dir)
//!    ├─ config.toml, config.toml.prev
//!    └─ peer-auth\<tenant>.json, <tenant>.controllers.json
//! ```
//!
//! The service runs that enrollment as SYSTEM, so it takes it only from files
//! that SYSTEM and Administrators alone may change. Three parts:
//!
//! - **[`repair`]** puts the chain back, in-process and by handle, never
//!   through a junction or a symbolic link and with no `icacls` child (#3291).
//!   An entry for another account on the parent is cut to read and execute
//!   ([`parent_cut`]); outside a save, only once the machine folder holds a
//!   config, or the copy of a missing one, that was the machine's as found
//!   (#4485: with neither, R changes nothing but the attempt record). The
//!   machine folder, once it holds a config that was the
//!   machine's as found or a save is writing one, becomes Administrators' with
//!   SYSTEM and Administrators alone; the config, its `.prev`, the keys folder
//!   and the key files get the same, and the attempt record the same with read for Users
//!   (Setup reads it as the person who started it), not inheriting, so an
//!   entry added to a folder above later does not reach them. An entry owned by a
//!   member of the computer's Administrators group, read from the computer's
//!   own account database (an account of this computer directly or through a
//!   group; a domain's only when the group names it directly), is given to the
//!   group; one owned by any other account is never taken over, and is left
//!   as it is.
//! - **The as-found rule** (#3666): a seal makes the check pass on whatever
//!   an entry holds, so R reads before it seals. A config is the machine's as
//!   found ([`as_found`], [`the_machines`]) only when the parent gave no
//!   account other than an administrator a right to replace the machine
//!   folder ([`REPLACE`]), and the folder and the config gave none a right to
//!   add to or change them ([`PLANT`]), owners included ([`closed_as_found`]).
//!   Outside a save, while the folder holds a config or only its copy (#4176), R leaves
//!   the tree as it found it unless that file, the folder and the keys were the
//!   machine's as found, inherited entries counted, and a copy beside a config
//!   inherited no right for another account to change it ([`holds_the_machines`]).
//!   An elevated writer folds only into a config that was the machine's as found
//!   ([`may_fold`]); `roomlerd re-enroll` and `roomlerd org` load only such a one.
//!   A device whose config was not stays without SYSTEM mode until an elevated
//!   Setup or `roomlerd enroll --machine-global` writes a fresh one.
//! - **[`check`]** then judges the same chain: plain folders and files only,
//!   each owned by SYSTEM or Administrators, none that another account may
//!   change ([`verdict`]); `.prev` where it is loaded. The service host and
//!   the worker's ladder ask it
//!   through one function ([`private_machine_config`]), so they cannot
//!   disagree, and `keep-system-context` reads the record through
//!   [`read_record`].
//! - The writers ([`create_fresh`], [`seal_new_file`]) make every file they
//!   write: a file of that name made before them is never written into.
//! - An elevated save of the machine config (Setup, `roomlerd enroll
//!   --machine-global`) first takes the machine folder and the parent for
//!   Administrators, their owners and nothing else ([`adopt_machine_folder`],
//!   [`adopt_machine_parent`], which derives what the parent inherits again for
//!   its new owner); the repair never takes over an entry another account owns.
//!   Setup then seals the parent through one handle ([`seal_machine_parent`]).
//!   An elevated writer folds a new enrollment only into a config that passes
//!   the check after the repair ([`may_fold`]); any other is replaced by a fresh one.
//!   Each elevated save keeps aside what the machine folder holds that a
//!   reader loads and that was not the machine's as found: the copy, each key
//!   file, and the config when it is refused or the save keeps nothing of it
//!   ([`keep_aside_what_was_not_the_machines`]). One it cannot keep aside stops
//!   the save, and Setup and `roomlerd enroll --machine-global` stop before
//!   they spend the enrollment token.
//!
//! - **[`HeldPath`]** (FR-145, the child module [`held`]) is how a process
//!   running as SYSTEM, or elevated, acts below the machine's folders: every
//!   component opened relative to the handle above it, never through a link,
//!   its final path checked; what it makes sealed from creation; what it
//!   writes made fresh and renamed into place by handle; a removal deleting
//!   what the same walk opened. #3737's readers ([`PrivateFolder`]) walk the
//!   same way. The crash records, the install clean-up (FR-145 P1), the key
//!   files in `peer-auth` (#3956: as R leaves them) and a role process's
//!   `service-logs` (P2) use it. P3a: the machine config's saves, the copy of
//!   a config that does not load, the attempt record, the machine attention
//!   file, the companion's launch marker and the peer-presence lock write
//!   through it; each writer of the machine folder or its parent holds them
//!   with [`HeldPath::machine_owned`], which refuses, before it changes
//!   anything, a parent or machine folder owned by an account other than an
//!   administrator. R, the adoption, Setup's seal of the parent and a save's
//!   close open each entry they change below a walk from `%ProgramData%`
//!   (`open_by_walk`): a link on the way is refused, and what they change
//!   through the handle is as before. P3b-1: a save's close moves what it
//!   keeps aside below the machine folder it holds, by a walk that never
//!   follows a link and that alone holds a machine folder or parent another
//!   account owns, so what such a folder holds is kept aside too
//!   (`close_and_keep_aside`); Setup's probe, take and seal make the
//!   folders they need through a walk; a link that Setup's read finds at
//!   the machine folder or on the way to it, or that its look finds at the
//!   machine folder, stops Setup before the enrollment token, and one it
//!   does not find is refused by the save's own hold once the token is spent,
//!   so nothing goes through it; the service's restart record and its
//!   unattended `recordings` folder are written and made below the held
//!   machine folder. The one-time rename onto the `roomler` segment is gone:
//!   `appdirs::machine_global_dir` names the older one while it alone is
//!   there. P3b-2: the key folder's seal, and the gate (`machine_folder_gate`).
//!
//! Kill switches, read from the process environment only (the service's
//! `Environment` block), never from the config: `ROOMLERD_MACHINE_TREE_REPAIR=0`
//! stops the repair, `ROOMLERD_MACHINE_TREE_CHECK=0` makes the check log only,
//! and `ROOMLERD_MACHINE_TREE_HELD=0` sends the writers that moved onto
//! [`HeldPath`] back to their writes by path, with one WARN ([`Switches::held`]).

#[cfg(windows)]
use std::path::{Path, PathBuf};

/// FR-145 — a path below a known base, reached and acted on by handle only.
#[cfg(windows)]
pub mod held;
#[cfg(windows)]
pub use held::{HeldEntry, HeldPath, Seal, TreeRemoval, Why};

/// `S-1-5-18`, LocalSystem.
pub const SYSTEM: &str = "S-1-5-18";
/// `S-1-5-32-544`, the Administrators group.
pub const ADMINISTRATORS: &str = "S-1-5-32-544";

/// `ACCESS_ALLOWED_ACE_TYPE` and `ACCESS_DENIED_ACE_TYPE`.
pub const ACE_ALLOW: u8 = 0;
pub const ACE_DENY: u8 = 1;
/// `OBJECT_INHERIT_ACE`, `CONTAINER_INHERIT_ACE`, `INHERIT_ONLY_ACE`,
/// `INHERITED_ACE`.
pub const OBJECT_INHERIT: u8 = 0x1;
pub const CONTAINER_INHERIT: u8 = 0x2;
pub const INHERIT_ONLY: u8 = 0x8;
pub const INHERITED: u8 = 0x10;

/// Rights that let a holder change a file's content, its name, its DACL or
/// its owner, or a folder's entries (FR-94's set).
pub const WRITE_LIKE: u32 = 0x2 // FILE_WRITE_DATA / FILE_ADD_FILE
    | 0x4 // FILE_APPEND_DATA / FILE_ADD_SUBDIRECTORY
    | 0x10 // FILE_WRITE_EA
    | 0x40 // FILE_DELETE_CHILD
    | 0x100 // FILE_WRITE_ATTRIBUTES
    | 0x1_0000 // DELETE
    | 0x4_0000 // WRITE_DAC
    | 0x8_0000 // WRITE_OWNER
    | 0x1000_0000 // GENERIC_ALL
    | 0x4000_0000; // GENERIC_WRITE
/// Rights on a folder that let a holder rename or replace what it holds, or
/// take the folder over: `FILE_DELETE_CHILD`, `DELETE`, `WRITE_DAC`,
/// `WRITE_OWNER`, `GENERIC_ALL`.
pub const SWAP: u32 = 0x40 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x1000_0000;
/// `FILE_GENERIC_READ | FILE_GENERIC_EXECUTE`, icacls' `RX`.
pub const READ_EXECUTE: u32 = 0x0012_00a9;
/// `FILE_ALL_ACCESS`, icacls' `F`.
pub const FULL: u32 = 0x001F_01FF;
/// #3666 — rights that let a holder decide what an entry of the machine's
/// holds: add a file or a folder to a folder, or write or append to a file
/// (`0x2`, `0x4`), delete what a folder holds (`FILE_DELETE_CHILD`), and
/// `DELETE`, `WRITE_DAC`, `WRITE_OWNER`. No account other than an
/// administrator may hold one on the machine folder, the keys folder, the
/// config, `.prev` or a key file as found ([`closed_as_found`]).
pub const PLANT: u32 = 0x2 | 0x4 | 0x40 | 0x1_0000 | 0x4_0000 | 0x8_0000;
/// #3666 — rights on `%ProgramData%\roomler` that let a holder replace the
/// machine folder in it (`FILE_DELETE_CHILD`), move the parent itself away
/// (`DELETE`), or take it over (`WRITE_DAC`, `WRITE_OWNER`). Adding a file or a
/// folder does not count: `%ProgramData%` hands that to Users, and it never
/// replaces a machine folder that is there.
pub const REPLACE: u32 = 0x40 | 0x1_0000 | 0x4_0000 | 0x8_0000;
/// `NT SERVICE\TrustedInstaller`: no person signs in as it, so it counts as an
/// administrator of this computer.
pub const TRUSTED_INSTALLER: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// One ACE of a DACL, as read: its type, flags, access mask and SID. A kind
/// that is neither an allow nor a deny is read no further: mask 0, SID empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ace {
    pub kind: u8,
    pub flags: u8,
    pub mask: u32,
    pub sid: String,
}

/// An entry's owner and DACL. `dacl: None` is a NULL DACL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sd {
    pub owner: String,
    pub protected: bool,
    pub dacl: Option<Vec<Ace>>,
}

/// `S-1-3-0`. An inherit-only ACE for it hands what it grants to whoever makes
/// a child, as `%ProgramData%`'s own does; on the parent it is never cut.
const CREATOR_OWNER: &str = "S-1-3-0";
/// `SYNCHRONIZE`: on its own it lets a holder do nothing to the file.
const SYNCHRONIZE: u32 = 0x10_0000;

/// SYSTEM or the Administrators group.
pub fn trusted(sid: &str) -> bool {
    sid == SYSTEM || sid == ADMINISTRATORS
}

/// A mask with its generic bits (`GENERIC_READ`, `_WRITE`, `_EXECUTE`,
/// `_ALL`) replaced by the file rights they stand for.
pub fn map_generic(mask: u32) -> u32 {
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_EXECUTE: u32 = 0x2000_0000;
    const GENERIC_ALL: u32 = 0x1000_0000;
    let mut out = mask & !(GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | GENERIC_ALL);
    if mask & GENERIC_READ != 0 {
        out |= 0x0012_0089;
    }
    if mask & GENERIC_WRITE != 0 {
        out |= 0x0012_0116;
    }
    if mask & GENERIC_EXECUTE != 0 {
        out |= 0x0012_00a0;
    }
    if mask & GENERIC_ALL != 0 {
        out |= FULL;
    }
    out
}

/// B for one entry, over its owner and DACL as read: `Ok` only when it
/// is owned by SYSTEM or Administrators, has a DACL, and no allow-ACE that
/// applies to the entry itself gives anyone else a right in `counts`
/// ([`WRITE_LIKE`] for what SYSTEM loads, [`SWAP`] for the parent, whose
/// `%ProgramData%` entries let Users add files and folders). An inherit-only
/// ACE does not apply to the entry; a deny takes nothing away from SYSTEM or
/// Administrators; an ACE of any other kind is a refusal, because this check
/// fails closed (FR-94's rule). `what` names the entry in the reason.
pub fn verdict(sd: &Sd, counts: u32, what: &str) -> Result<(), String> {
    if !trusted(&sd.owner) {
        return Err(format!(
            "{what} is owned by an account other than SYSTEM or Administrators"
        ));
    }
    let Some(aces) = &sd.dacl else {
        return Err(format!("{what} has no DACL, so everyone may change it"));
    };
    let may = if counts == SWAP {
        "rename or replace what it holds"
    } else {
        "change it"
    };
    for ace in aces {
        if ace.flags & INHERIT_ONLY != 0 {
            continue;
        }
        match ace.kind {
            ACE_DENY => {}
            ACE_ALLOW => {
                if ace.mask & counts != 0 && !trusted(&ace.sid) {
                    return Err(format!(
                        "{what} lets an account other than SYSTEM or Administrators {may}"
                    ));
                }
            }
            other => {
                return Err(format!(
                    "{what} carries an access rule of a kind this check does not read (type {other})"
                ));
            }
        }
    }
    Ok(())
}

/// #3666 — was an entry closed to every account other than an administrator
/// of this computer AS FOUND, before any repair: `Ok` only when its owner is
/// an administrator (any other owner may change the DACL), it has a DACL, and
/// no allow-ACE that applies to it gives an account that is not an
/// administrator a right in `counts` ([`PLANT`] or [`REPLACE`]), generic
/// rights mapped first. An inherit-only ACE does not apply to the entry; an
/// inherited one does. A deny is never credited: an allow counts whatever a
/// deny beside it says, so a wrong answer can only stop a device, never
/// trust a file. An ACE of any other kind is a refusal (this check fails
/// closed). `administrator` answers for a SID; `what` names the entry in the
/// reason.
pub fn closed_as_found(
    sd: &Sd,
    counts: u32,
    what: &str,
    administrator: impl Fn(&str) -> bool,
) -> Result<(), String> {
    if !administrator(&sd.owner) {
        return Err(format!(
            "{what} is owned by an account that is not an administrator of this computer"
        ));
    }
    let Some(aces) = &sd.dacl else {
        return Err(format!("{what} has no DACL, so everyone may change it"));
    };
    let may = if counts == REPLACE {
        "replace what it holds, or take it over"
    } else {
        "add to it or change it"
    };
    for ace in aces {
        if ace.flags & INHERIT_ONLY != 0 {
            continue;
        }
        match ace.kind {
            ACE_DENY => {}
            ACE_ALLOW => {
                if map_generic(ace.mask) & counts != 0 && !administrator(&ace.sid) {
                    return Err(format!(
                        "{what} lets an account that is not an administrator of this computer {may}"
                    ));
                }
            }
            other => {
                return Err(format!(
                    "{what} carries an access rule of a kind this check does not read (type {other})"
                ));
            }
        }
    }
    Ok(())
}

/// #3666 — is the machine config the machine's, as found: the parent closed
/// to [`REPLACE`], and the machine folder and the config closed to [`PLANT`]
/// ([`closed_as_found`]). A config an administrator sealed says nothing about
/// who chose what it holds when it sits in a folder another account could
/// add it to, or in one that account could swap in through the parent. `Err`
/// is the first entry that is not closed, and why.
pub fn the_machines(
    parent: (&Sd, &str),
    folder: (&Sd, &str),
    config: (&Sd, &str),
    administrator: impl Fn(&str) -> bool,
) -> Result<(), String> {
    closed_as_found(parent.0, REPLACE, parent.1, &administrator)?;
    closed_as_found(folder.0, PLANT, folder.1, &administrator)?;
    closed_as_found(config.0, PLANT, config.1, &administrator)
}

/// R's plan for the parent: its explicit ACEs, with each allow-ACE that lets
/// an account other than SYSTEM, Administrators or CREATOR OWNER change
/// anything cut to read and execute (its inheritance flags kept, so what it
/// handed down is cut too), or dropped when nothing is left. Explorer's
/// folder prompt leaves full control, `(OI)(CI)F`, for the account that
/// confirmed it; cut, that account can still read the logs and gets no
/// prompt the next time. Inherited ACEs are not in the plan: the system adds
/// them back from `%ProgramData%`, and the right to add files and folders it
/// hands Users stays, so a person's daemon may still stage below the parent.
/// `None` when there is nothing to cut, or an ACE of a kind the plan cannot
/// write back (the check refuses that one).
///
/// #3666 — an allow-ACE for which `spare` says yes is kept as it is: while the
/// machine folder holds a config (#4176: or the copy of a missing one), R
/// keeps a right to replace it that an account other than an administrator
/// holds, so the check refuses the parent at this tick and every one after.
/// Cut in the same pass, the check that follows would pass a sealed folder
/// moved in through that right.
pub fn parent_cut(sd: &Sd, spare: impl Fn(&Ace) -> bool) -> Option<Vec<Ace>> {
    let aces = sd.dacl.as_ref()?;
    let mut cut = false;
    let mut plan = Vec::new();
    for ace in aces.iter().filter(|a| a.flags & INHERITED == 0) {
        if ace.kind != ACE_ALLOW && ace.kind != ACE_DENY {
            return None;
        }
        let mapped = map_generic(ace.mask);
        if ace.kind == ACE_ALLOW && spare(ace) {
            plan.push(ace.clone());
            continue;
        }
        if ace.kind == ACE_ALLOW
            && !trusted(&ace.sid)
            && ace.sid != CREATOR_OWNER
            && mapped & WRITE_LIKE != 0
        {
            cut = true;
            let mask = mapped & READ_EXECUTE;
            if mask & !SYNCHRONIZE != 0 {
                plan.push(Ace {
                    mask,
                    ..ace.clone()
                });
            }
            continue;
        }
        plan.push(ace.clone());
    }
    cut.then_some(plan)
}

/// #4488 — the DACL Setup's seal writes on the parent ([`seal_machine_parent`]),
/// planned from what it holds before anything is written: the DACL that the
/// two `icacls` runs it replaced left (`/setowner *S-1-5-32-544`, then
/// `/inheritance:r /grant:r *S-1-5-18:(OI)(CI)F /grant:r *S-1-5-32-544:(OI)(CI)F`,
/// measured on 51 parents). Its own entries, in their order; the inherited ones
/// go. For SYSTEM, then Administrators, among its entries that hand down to
/// folders and files and say nothing more (exactly `(OI)(CI)`): each deny up to
/// the first allow is dropped, and that allow becomes full control in place.
/// With no such allow, a full-control `(OI)(CI)` allow goes before the first
/// allow whose flags hold both `OI` and `CI`, or at the end. Then an entry the
/// same as one before it is dropped. A NULL DACL has no entries of its own.
///
/// `Err` for an entry of its own that the writer cannot write back: a kind that
/// is neither an allow nor a deny, or flags other than `OI`, `CI`, `NP` and
/// `IO`. Left as found; the check refuses such a kind on the parent ([`verdict`]).
pub fn parent_seal(sd: &Sd) -> Result<Vec<Ace>, String> {
    const OICI: u8 = OBJECT_INHERIT | CONTAINER_INHERIT;
    /// `NO_PROPAGATE_INHERIT_ACE`.
    const NO_PROPAGATE: u8 = 0x4;
    let mut plan = Vec::new();
    for ace in sd
        .dacl
        .iter()
        .flatten()
        .filter(|a| a.flags & INHERITED == 0)
    {
        if ace.kind != ACE_ALLOW && ace.kind != ACE_DENY {
            return Err(format!(
                "carries an access rule of a kind the seal cannot write back (type {})",
                ace.kind
            ));
        }
        if ace.flags & !(OICI | NO_PROPAGATE | INHERIT_ONLY) != 0 {
            return Err(format!(
                "carries an access rule with flags the seal cannot write back (0x{:02x})",
                ace.flags
            ));
        }
        plan.push(ace.clone());
    }
    Ok(with_full_control(plan))
}

/// [`parent_seal`]'s last two steps on `plan`, a DACL's own entries in their
/// order: for SYSTEM, then Administrators, among the entries that hand down to
/// folders and files and say nothing more (exactly `(OI)(CI)`), each deny up to
/// the first allow is dropped, and that allow becomes full control in place;
/// with no such allow, a full-control `(OI)(CI)` allow goes before the first
/// allow whose flags hold both `OI` and `CI`, or at the end. Then an entry the
/// same as one before it is dropped.
fn with_full_control(mut plan: Vec<Ace>) -> Vec<Ace> {
    const OICI: u8 = OBJECT_INHERIT | CONTAINER_INHERIT;
    for sid in [SYSTEM, ADMINISTRATORS] {
        let full = Ace {
            kind: ACE_ALLOW,
            flags: OICI,
            mask: FULL,
            sid: sid.to_string(),
        };
        let mut at = 0;
        let mut granted = false;
        while at < plan.len() {
            if plan[at].sid == sid && plan[at].flags == OICI {
                if plan[at].kind == ACE_DENY {
                    plan.remove(at);
                    continue;
                }
                plan[at] = full.clone();
                granted = true;
                break;
            }
            at += 1;
        }
        if !granted {
            let before = plan
                .iter()
                .position(|a| a.kind == ACE_ALLOW && a.flags & OICI == OICI)
                .unwrap_or(plan.len());
            plan.insert(before, full);
        }
    }
    let mut kept: Vec<Ace> = Vec::with_capacity(plan.len());
    for ace in plan {
        if !kept.contains(&ace) {
            kept.push(ace);
        }
    }
    kept
}

/// FR-145 P3b-3 — the DACL the take of a folder of the machine tree writes
/// when its owner as found is not an administrator ([`adopt_machine_parent`],
/// [`adopt_machine_folder`]; the owner rule of [`closed_as_found`]): the take
/// is the trust transition, after which the account that owned the folder
/// holds no right in it. Of the folder's own entries (none inherited), only the
/// allows for SYSTEM and Administrators are kept, in their order: every other
/// account's entries go, allows and denies alike, and every deny goes, one that
/// names SYSTEM or Administrators included, since an account that was not an
/// administrator set it. SYSTEM and Administrators are then given full control
/// as [`parent_seal`] gives it, so that no take leaves either without it (a
/// protected DACL that held the former owner's entries alone would otherwise be
/// written empty). A NULL DACL has no entries of its own. Whether it is
/// protected stays as found.
pub fn taken_dacl(sd: &Sd) -> Vec<Ace> {
    with_full_control(
        sd.dacl
            .iter()
            .flatten()
            .filter(|a| a.flags & INHERITED == 0 && a.kind == ACE_ALLOW && trusted(&a.sid))
            .cloned()
            .collect(),
    )
}

/// Whether `sid` is an account of this computer: its account domain
/// (`machine_domain`) and one RID more. Only such an account is looked up in
/// the computer's own account database; a domain or Entra account is never
/// looked up, so its membership is never assumed.
pub fn is_local_account(sid: &str, machine_domain: &str) -> bool {
    sid.strip_prefix(machine_domain)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|rid| !rid.is_empty() && rid.bytes().all(|b| b.is_ascii_digit()))
}

/// The three kill switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Switches {
    pub repair: bool,
    pub check: bool,
    /// FR-145: the writers that moved onto [`HeldPath`] use it. Off, they
    /// write by path as before it, with one WARN naming the switch. The
    /// install clean-up's removals have no switch: a removal that follows a
    /// link has no safe old way to return to.
    pub held: bool,
}

impl Switches {
    /// All on: what a device runs with when nobody switched any off.
    pub const ON: Self = Self {
        repair: true,
        check: true,
        held: true,
    };

    /// `ROOMLERD_MACHINE_TREE_REPAIR=0` stops the repair,
    /// `ROOMLERD_MACHINE_TREE_CHECK=0` makes the check log only and
    /// `ROOMLERD_MACHINE_TREE_HELD=0` sends [`HeldPath`]'s writers back to
    /// their writes by path (`0`, `false`, `no` or `off`; `ROOMLER_NODE_` is
    /// read too, as for every knob). Read from the process environment and
    /// nothing else: the config is what the check is about, so it can never
    /// switch the check off.
    pub fn from_env() -> Self {
        Self {
            repair: !switched_off("MACHINE_TREE_REPAIR"),
            check: !switched_off("MACHINE_TREE_CHECK"),
            held: !switched_off("MACHINE_TREE_HELD"),
        }
    }
}

/// FR-145 — whether the writers that moved onto [`HeldPath`] use it
/// ([`Switches::held`]). Off, `site` says so in one WARN, once per process,
/// naming the variable that turned the switch off and its value
/// ([`turned_off_by`]), and writes by path as before.
#[cfg(windows)]
pub fn held_switch_on(site: &'static str) -> bool {
    static WARNED: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    let Some(by) = held_switch_turned_off_by() else {
        return true;
    };
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    if !warned.contains(&site) {
        warned.push(site);
        tracing::warn!("{site}: {by}: written by path, not by handle");
    }
    false
}

/// FR-145 P3a — [`win::open`] for an entry whose owner or DACL the repair, the
/// adoption, Setup's seal of the parent or a save's close changes through the
/// handle: `base` opened as itself ([`HeldPath::base`]), each folder down to
/// the entry's opened below the one above it, and the entry opened below
/// that handle as itself, its final path checked. A link anywhere on the way
/// is refused, never followed; the entry is judged in [`win::open`]'s own
/// words, so what is left and why reads as before. FR-145 P3b-3 — an entry
/// this process may not open that the folder above lists as a link is a link
/// in those words too. With
/// `ROOMLERD_MACHINE_TREE_HELD=0`, [`win::open`].
#[cfg(windows)]
fn open_by_walk(
    base: &Path,
    path: &Path,
    kind: win::Kind,
    write: bool,
) -> Result<Option<win::Entry>, String> {
    open_walked(
        base,
        path,
        kind,
        if write { Asks::Write } else { Asks::Read },
    )
}

/// FR-145 P3b-3 — the open of every take of the parent and of the machine
/// folder ([`adopt_machine_parent_under`], [`adopt_machine_folder_unless`]:
/// Setup's before the token, and the save's after it), and of the close of a
/// save that takes ([`close_and_keep_aside_for_a_take`]): [`open_by_walk`] for
/// writing, and where the system refuses this process the rights to change
/// the entry's owner and DACL (`ERROR_ACCESS_DENIED`), the same name opened
/// again below the same held folder with backup intent, while the right to
/// restore files and directories is in effect on this thread alone, for that
/// one open alone (`HeldPath::open_any_below_to_take`): an elevated
/// administrator may take an entry whose DACL keeps Administrators out. That
/// open is as the first: as itself, never through a link, its final path
/// checked, and its kind judged here. It is never asked where the first open
/// works, nor for an entry that is not there, a link, or one that ends
/// elsewhere, so a tree that gives Administrators what a take needs never
/// asks it. Where the right cannot be had, the entry is opened to be read, as
/// [`open_by_walk`] opens it, and the take answers as before. With
/// `ROOMLERD_MACHINE_TREE_HELD=0`, [`win::open`]: no folder is held there, and
/// the second open is never tried. The service's own repair and saves never
/// take, and never ask it.
#[cfg(windows)]
fn open_to_take(base: &Path, path: &Path, kind: win::Kind) -> Result<Option<win::Entry>, String> {
    open_walked(base, path, kind, Asks::Take)
}

/// What [`open_walked`] asks of the entry it opens.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asks {
    /// Its owner and DACL, to be read.
    Read,
    /// The rights to change them too, where this process has them.
    Write,
    /// [`Asks::Write`], with the take's second open where the system refuses
    /// them ([`open_to_take`]).
    Take,
}

/// [`open_by_walk`] and [`open_to_take`].
#[cfg(windows)]
fn open_walked(
    base: &Path,
    path: &Path,
    kind: win::Kind,
    asks: Asks,
) -> Result<Option<win::Entry>, String> {
    use held::Below;
    if !held_switch_on("machine tree") {
        return win::open(path, kind, false, asks != Asks::Read);
    }
    // A name that is not valid Unicode refuses the path, as HeldPath's walks do.
    let names: Option<Vec<&str>> = crate::appdirs::names_below(path, base)
        .unwrap_or_default()
        .into_iter()
        .map(std::ffi::OsStr::to_str)
        .collect();
    let Some((last, way)) = names.as_deref().and_then(<[&str]>::split_last) else {
        return Err(match &names {
            None => format!("{} holds a name that is not valid Unicode", path.display()),
            Some(_) => format!("{} is not below {}", path.display(), base.display()),
        });
    };
    let base = HeldPath::base(base).map_err(|r| r.to_string())?;
    let folder = if way.is_empty() {
        base
    } else {
        match base.walk_to(way).map_err(|r| r.to_string())? {
            Some(folder) => folder,
            None => return Ok(None),
        }
    };
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    let open = |access: u32| match folder.open_any_below(last, access) {
        Ok(found) => Ok(found),
        Err(Below::Failed(e)) => Err(failed(e)),
        Err(Below::Elsewhere(final_path)) => Err(format!(
            "{} ends elsewhere ({})",
            path.display(),
            final_path.display()
        )),
        Err(Below::Link) => Err(win::a_link(path, kind)),
    };
    const READ_CONTROL: u32 = 0x2_0000;
    const WRITE_DAC: u32 = 0x4_0000;
    const WRITE_OWNER: u32 = 0x8_0000;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const WRITE: u32 = READ_CONTROL | WRITE_DAC | WRITE_OWNER;
    let written = match asks {
        Asks::Read => None,
        Asks::Write => Some(folder.open_any_below(last, WRITE)),
        Asks::Take => Some(match folder.open_any_below(last, WRITE) {
            Err(Below::Failed(e)) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                folder.open_any_below_to_take(last, WRITE)
            }
            first => first,
        }),
    };
    let (file, writable) = match written {
        Some(Ok(Some(file))) => (file, true),
        _ => match open(READ_CONTROL)? {
            Some(file) => (file, false),
            None => return Ok(None),
        },
    };
    win::judged_kind(path, &file, kind).map_err(|not| match not {
        win::NotOpened::Failed(_, why) | win::NotOpened::NotPlain(why) => why,
    })?;
    Ok(Some(win::Entry { file, writable }))
}

fn switched_off(suffix: &str) -> bool {
    turned_off_by(suffix).is_some()
}

/// FR-145 — the variable that turned [`Switches::held`] off, with its value,
/// as `ROOMLERD_MACHINE_TREE_HELD=0` or `ROOMLER_NODE_MACHINE_TREE_HELD=0`
/// ([`turned_off_by`]); `None` while the switch is on. Each writer that writes
/// by path while it is off names it in its one WARN.
pub fn held_switch_turned_off_by() -> Option<String> {
    turned_off_by("MACHINE_TREE_HELD")
}

/// FR-145 P3b-3 — the variable that turned [`Switches::repair`] off, with its
/// value, as `ROOMLERD_MACHINE_TREE_REPAIR=0` ([`turned_off_by`]); `None` while
/// the repair is on. Setup names it where a folder it would have taken for
/// Administrators stops the install.
pub fn repair_switch_turned_off_by() -> Option<String> {
    turned_off_by("MACHINE_TREE_REPAIR")
}

/// The variable that switched the knob `suffix` off, with its value, as
/// `ROOMLERD_MACHINE_TREE_HELD=0`: the first of `ROOMLERD_<suffix>` and
/// `ROOMLER_NODE_<suffix>` that is set, when it holds an off word
/// ([`off_word`]). `None` while the knob is on.
fn turned_off_by(suffix: &str) -> Option<String> {
    ["ROOMLERD_", "ROOMLER_NODE_"]
        .iter()
        .find_map(|prefix| {
            let name = format!("{prefix}{suffix}");
            std::env::var(&name).ok().map(|value| (name, value))
        })
        .filter(|(_, value)| off_word(value))
        .map(|(name, value)| format!("{name}={}", value.trim()))
}

/// `0`, `false`, `no` or `off`, in any case, with whitespace around: the
/// words that switch a default-on knob off.
fn off_word(value: &str) -> bool {
    let value = value.trim();
    ["0", "false", "no", "off"]
        .iter()
        .any(|word| value.eq_ignore_ascii_case(word))
}

/// W: make `path` a new file, never write into one that is there: a file of
/// that name is removed first (a link of that name is removed, not followed),
/// and `create_new` refuses one that appears in between, so at worst a write
/// fails. Opened for writing, and on Windows for setting its owner and DACL
/// ([`seal_new_file`]); on Unix with mode `0600`.
pub fn create_fresh(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_GENERIC_WRITE | READ_CONTROL | WRITE_DAC | WRITE_OWNER.
        opts.access_mode(0x0012_0116 | 0x2_0000 | 0x4_0000 | 0x8_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Why the machine config is not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// There is no machine config to run.
    Absent,
    /// It is there and fails the check, for the reason given.
    NotPrivate(String),
}

/// The chain under one `%ProgramData%\roomler`.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineTree {
    parent: PathBuf,
    folder: PathBuf,
}

#[cfg(windows)]
impl MachineTree {
    /// This computer's.
    pub fn here() -> Self {
        let folder = crate::appdirs::machine_global_dir();
        let parent = folder
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| folder.clone());
        Self { parent, folder }
    }

    /// The chain under `parent`, its machine folder resolved new-then-old.
    pub fn under(parent: &Path) -> Self {
        Self {
            parent: parent.to_path_buf(),
            folder: crate::appdirs::resolve_machine_global(parent),
        }
    }

    pub fn parent(&self) -> &Path {
        &self.parent
    }

    /// FR-145 P3a — the `%ProgramData%` the chain is under: the base every
    /// walk of it starts from ([`HeldPath::machine_owned`], [`open_by_walk`]).
    pub fn program_data(&self) -> &Path {
        self.parent.parent().unwrap_or(&self.parent)
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn config(&self) -> PathBuf {
        self.folder.join("config.toml")
    }

    pub fn prev(&self) -> PathBuf {
        self.folder.join("config.toml.prev")
    }

    pub fn keys(&self) -> PathBuf {
        self.folder.join("peer-auth")
    }

    pub fn record(&self) -> PathBuf {
        self.parent.join("last-system-context-attempt.json")
    }
}

/// What a [`repair`] did (`changed`) and what it found and left (`left`): an
/// entry another account owns, an entry that is a link, one this process may
/// not change. One line each, naming the entry.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Repairs {
    pub changed: Vec<String>,
    pub left: Vec<String>,
}

/// How R treats an entry.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// `%ProgramData%\roomler`: [`parent_cut`], inheritance as it is. #3666 —
    /// `spare`: the machine folder held a config (#4176: or, with no config,
    /// its copy) when R began and no save is writing one, so a right to
    /// replace the folder that an account other than an administrator holds
    /// is kept, for the check to refuse.
    Parent { spare: bool },
    /// The machine folder: Administrators', SYSTEM and Administrators alone,
    /// `(OI)(CI)`, not inheriting.
    Folder,
    /// The keys folder: SYSTEM and Administrators alone, `(OI)(CI)`, not
    /// inheriting.
    PrivateDir,
    /// The config, `.prev`, a key file: SYSTEM and Administrators alone, not
    /// inheriting.
    Private,
    /// The attempt record: SYSTEM and Administrators, and read for Users, not
    /// inheriting ([`record_aces`]).
    Record,
}

/// `S-1-5-32-545`, the Users group.
#[cfg(windows)]
const USERS_GROUP: &str = "S-1-5-32-545";

/// SYSTEM and Administrators with full control, `flags` on each.
#[cfg(windows)]
fn sealed_aces(flags: u8) -> Vec<Ace> {
    vec![
        Ace {
            kind: ACE_ALLOW,
            flags,
            mask: FULL,
            sid: SYSTEM.into(),
        },
        Ace {
            kind: ACE_ALLOW,
            flags,
            mask: FULL,
            sid: ADMINISTRATORS.into(),
        },
    ]
}

/// The attempt record's entries: SYSTEM and Administrators with full control,
/// and Users read and execute. Setup reads the record as the person who
/// started it, to say which stage of a failed background-service install
/// failed; nothing in it is private, and no other account may change it.
#[cfg(windows)]
fn record_aces() -> Vec<Ace> {
    let mut aces = sealed_aces(0);
    aces.push(Ace {
        kind: ACE_ALLOW,
        flags: 0,
        mask: READ_EXECUTE,
        sid: USERS_GROUP.into(),
    });
    aces
}

/// Exactly [`sealed_aces`], in either order, and not inheriting.
#[cfg(windows)]
fn is_sealed(sd: &Sd, flags: u8) -> bool {
    is_exactly(sd, &sealed_aces(flags))
}

/// Exactly `want`, in any order, and not inheriting.
#[cfg(windows)]
fn is_exactly(sd: &Sd, want: &[Ace]) -> bool {
    let Some(aces) = &sd.dacl else {
        return false;
    };
    sd.protected && aces.len() == want.len() && want.iter().all(|w| aces.contains(w))
}

/// R: put the chain under `tree` back. As SYSTEM, or as an elevated
/// administrator (Setup, `roomlerd enroll --machine-global`); any other
/// process may change nothing and leaves it to [`check`]. `writing`: a save is
/// about to write the machine config, so the machine folder is repaired even
/// before it holds one. Every entry is opened by handle and changed through
/// that handle, never through a junction or a symbolic link: such an entry,
/// and anything below it, is left for [`check`] to refuse. The order keeps
/// SYSTEM in at every step (#3073): each folder gets its final DACL in one
/// write, which never takes anything from SYSTEM or Administrators, and only
/// then its owner; a file gets both in one call (`win::write_sd`). The files
/// go before the folders that hold them.
///
/// #3666 — what R seals, it reads as found first, because a seal makes the
/// check pass on whatever the entry holds:
/// - outside a save, while the folder holds a config, or with none the copy
///   a start restores it from (#4176), R leaves the tree as it found it
///   unless that file, the folder and the keys were the machine's as found,
///   inherited entries counted, and a copy beside a config inherited no right
///   for another account to change it ([`holds_the_machines`]); when they
///   were, R takes the folder for that file;
/// - a `.prev`, and outside a save the keys folder and each key file, only
///   when that entry itself was closed as found;
/// - while the folder holds a config or a copy and no save is writing, the
///   parent's cut spares a right to replace the folder that an account other
///   than an administrator holds (`Role::Parent`).
///
/// #4485 — outside a save, with neither a config nor its copy in the machine
/// folder, R changes nothing but the attempt record: the parent and the
/// machine folder keep their owners and entries until an elevated save of the
/// machine config. When the parent holds an entry [`parent_cut`] would change,
/// or an administrator's own account owns it, `left` says that it is left as
/// it is ([`left_until_a_save`]).
///
/// R repairs the attempt record whatever it leaves, and says once in `left`
/// what it leaves and why (one line for a tree it leaves as found). What was
/// not closed stays refused, at this tick and every one after, until an
/// elevated save writes a closed tree: the config by the check, the copy of a
/// missing config by [`read_machine_copy`], and a copy beside a config where
/// it is read ([`read_checked`]).
#[cfg(windows)]
pub fn repair(tree: &MachineTree, writing: bool) -> Repairs {
    repair_under(tree, writing, &Closed::nothing())
}

/// [`repair`] in a save that holds the parent, the machine folder or
/// `peer-auth\` ([`close_and_keep_aside`]): what it plans for each one it holds
/// comes from its owner and DACL as found (`closed`), and it writes as
/// [`repair`] writes.
#[cfg(windows)]
pub(crate) fn repair_under(tree: &MachineTree, writing: bool, closed: &Closed) -> Repairs {
    let mut out = Repairs::default();
    let base = tree.program_data();
    let parent = match open_by_walk(base, tree.parent(), win::Kind::Dir, true) {
        Ok(Some(entry)) => entry,
        Ok(None) => return out,
        Err(why) => {
            out.left.push(why);
            return out;
        }
    };
    // Read before anything changes. Any answer but "not there" counts as a
    // config: a wrong answer may only keep a right the check then refuses.
    let holds_a_config = there(&tree.config());
    let holds_a_file = holds_a_config || there(&tree.prev());
    // #4485 — outside a save, with neither file, nothing but the record changes.
    if !writing && (!holds_a_file || !holds_the_machines(tree, holds_a_config, &mut out)) {
        if !holds_a_file {
            left_until_a_save(tree, &parent, &mut out);
        }
        repair_path(
            base,
            &tree.record(),
            win::Kind::File,
            Role::Record,
            &mut out,
        );
        return out;
    }
    match open_by_walk(base, tree.folder(), win::Kind::Dir, true) {
        Ok(Some(folder)) => {
            if writing || holds_a_file {
                repair_path(
                    base,
                    &tree.config(),
                    win::Kind::File,
                    Role::Private,
                    &mut out,
                );
                let prev = tree.prev();
                repair_path_if_closed(base, &prev, win::Kind::File, Role::Private, &mut out);
                match open_by_walk(base, &tree.keys(), win::Kind::Dir, true) {
                    Ok(Some(keys)) => {
                        for key in key_files(&tree.keys()) {
                            if writing {
                                repair_path(base, &key, win::Kind::File, Role::Private, &mut out);
                            } else {
                                repair_path_if_closed(
                                    base,
                                    &key,
                                    win::Kind::File,
                                    Role::Private,
                                    &mut out,
                                );
                            }
                        }
                        if writing || closed_entry(&tree.keys(), &keys, &mut out) {
                            let held = Some((closed, Closes::Keys));
                            repair_entry_as(&tree.keys(), &keys, Role::PrivateDir, held, &mut out);
                        }
                    }
                    Ok(None) => {}
                    Err(why) => out.left.push(why),
                }
                let held = Some((closed, Closes::Folder));
                repair_entry_as(tree.folder(), &folder, Role::Folder, held, &mut out);
            }
        }
        Ok(None) => {}
        Err(why) => out.left.push(why),
    }
    repair_path(
        base,
        &tree.record(),
        win::Kind::File,
        Role::Record,
        &mut out,
    );
    let spare = !writing && holds_a_file;
    let held = Some((closed, Closes::Parent));
    repair_entry_as(
        tree.parent(),
        &parent,
        Role::Parent { spare },
        held,
        &mut out,
    );
    out
}

/// #3666, #4176 — outside a save, with a config (`config`) or only its copy in
/// the machine folder: were that file, the folder, the keys and, beside a config,
/// what its copy inherits the machine's AS FOUND ([`found_as_the_machines`],
/// [`keys_as_found`], [`copy_inherits_as_found`])? Only then does R change the tree.
#[cfg(windows)]
fn holds_the_machines(tree: &MachineTree, config: bool, out: &mut Repairs) -> bool {
    let file = if config { tree.config() } else { tree.prev() };
    let what = if config {
        "the config the folder holds, with the folder, its keys and any copy beside it"
    } else {
        "the copy of a missing config the folder holds, with the folder and its keys"
    };
    let mut found = found_as_the_machines(tree, &file).and_then(|()| keys_as_found(tree));
    if config {
        found = found.and_then(|()| copy_inherits_as_found(tree));
    }
    match found {
        Ok(()) => true,
        Err(Refusal::Absent) => false,
        Err(Refusal::NotPrivate(why)) => {
            out.left.push(format!(
                "{} and {} are left as they are: {what}, was not the machine's as found ({why})",
                tree.parent().display(),
                tree.folder().display()
            ));
            false
        }
    }
}

/// #4485 — outside a save, with neither a config nor its copy in the machine
/// folder: one line in `left` when the parent (opened as `parent`) holds an
/// entry [`parent_cut`] would change, or an administrator's own account owns
/// it. Read only: the parent stays as it is until an elevated save of the
/// machine config.
#[cfg(windows)]
fn left_until_a_save(tree: &MachineTree, parent: &win::Entry, out: &mut Repairs) {
    let sd = match win::read_sd(&parent.file) {
        Ok(sd) => sd,
        Err(e) => {
            out.left.push(format!(
                "{}: reading its security: {e}",
                tree.parent().display()
            ));
            return;
        }
    };
    if parent_cut(&sd, |_| false).is_some() || win::classify(&sd.owner) == win::Owner::Admin {
        out.left.push(format!(
            "{} is left as it is until an elevated save of the machine config: the machine \
             folder holds neither a config nor its copy",
            tree.parent().display()
        ));
    }
}

/// #4176, #4453 — what a copy beside the config inherits, as found, at a start and at a save
/// ([`closed_as_found`]; no DACL fails it). Its owner and own entries are judged where it is read.
#[cfg(windows)]
pub(crate) fn copy_inherits_as_found(tree: &MachineTree) -> Result<(), Refusal> {
    let (copy, what) = (tree.prev(), tree.prev().display().to_string());
    let Some(entry) = open_entry(&copy, win::Kind::File, false)? else {
        return Ok(());
    };
    let mut sd = security(&copy, &entry)?;
    sd.owner = SYSTEM.to_string(); // its readers judge the owner
    if let Some(aces) = &mut sd.dacl {
        aces.retain(|a| a.flags & INHERITED != 0);
    }
    closed_as_found(&sd, PLANT, &what, win::is_administrator).map_err(Refusal::NotPrivate)
}

/// #4176 — the keys folder and each key file the daemon loads, as
/// [`check_keys`] opens them, closed to [`PLANT`] as found
/// ([`closed_as_found`]). `Ok` with no keys folder.
#[cfg(windows)]
fn keys_as_found(tree: &MachineTree) -> Result<(), Refusal> {
    let closed = |path: &Path, entry: &win::Entry| {
        closed_as_found(
            &security(path, entry)?,
            PLANT,
            &path.display().to_string(),
            win::is_administrator,
        )
        .map_err(Refusal::NotPrivate)
    };
    if let Some(keys) = open_entry(&tree.keys(), win::Kind::Dir, false)? {
        closed(&tree.keys(), &keys)?;
        for key in key_files(&tree.keys()) {
            if let Some(file) = open_entry(&key, win::Kind::File, false)? {
                closed(&key, &file)?;
            }
        }
    }
    Ok(())
}

/// #3666 — was the entry R opened at `path` closed to [`PLANT`] as found
/// ([`closed_as_found`])? When it was not, why is said once in `left`.
#[cfg(windows)]
fn closed_entry(path: &Path, entry: &win::Entry, out: &mut Repairs) -> bool {
    let sd = match win::read_sd(&entry.file) {
        Ok(sd) => sd,
        Err(e) => {
            out.left
                .push(format!("{}: reading its security: {e}", path.display()));
            return false;
        }
    };
    match closed_as_found(
        &sd,
        PLANT,
        &path.display().to_string(),
        win::is_administrator,
    ) {
        Ok(()) => true,
        Err(why) => {
            out.left.push(format!("{why}; it is left as it is"));
            false
        }
    }
}

/// #3666 — [`repair_path`] for an entry sealed only when it was closed as
/// found ([`closed_entry`]): one another account could have written is left
/// as it is, for the check (or, for `.prev`, [`read_checked`]) to refuse.
#[cfg(windows)]
fn repair_path_if_closed(base: &Path, path: &Path, kind: win::Kind, role: Role, out: &mut Repairs) {
    match open_by_walk(base, path, kind, true) {
        Ok(Some(entry)) => {
            if closed_entry(path, &entry, out) {
                repair_entry(path, &entry, role, out);
            }
        }
        Ok(None) => {}
        Err(why) => out.left.push(why),
    }
}

/// The entry at `path`, opened through the walk from `base` ([`open_by_walk`]),
/// repaired as `role`.
#[cfg(windows)]
fn repair_path(base: &Path, path: &Path, kind: win::Kind, role: Role, out: &mut Repairs) {
    match open_by_walk(base, path, kind, true) {
        Ok(Some(entry)) => repair_entry(path, &entry, role, out),
        Ok(None) => {}
        Err(why) => out.left.push(why),
    }
}

#[cfg(windows)]
fn repair_entry(path: &Path, entry: &win::Entry, role: Role, out: &mut Repairs) {
    repair_entry_as(path, entry, role, None, out);
}

/// [`repair_entry`] for an entry a save may hold (`held`, [`Closed`]): the plan
/// comes from its owner and DACL as found when the save holds it, and what is
/// written is told to `held`.
#[cfg(windows)]
fn repair_entry_as(
    path: &Path,
    entry: &win::Entry,
    role: Role,
    held: Option<(&Closed, Closes)>,
    out: &mut Repairs,
) {
    let found = held
        .and_then(|(closed, which)| closed.found(which))
        .cloned();
    let sd = match found.map_or_else(|| win::read_sd(&entry.file), Ok) {
        Ok(sd) => sd,
        Err(e) => {
            out.left
                .push(format!("{}: reading its security: {e}", path.display()));
            return;
        }
    };
    let owner = win::classify(&sd.owner);
    if owner == win::Owner::Other {
        out.left.push(format!(
            "{} is left as it is: it is owned by an account that is not an administrator \
             of this computer",
            path.display()
        ));
        return;
    }
    // The operator's rule: an administrator's own entry is given to the
    // Administrators group. The machine folder is the group's even when
    // SYSTEM made it, as it always was.
    let take = owner == win::Owner::Admin || (role == Role::Folder && sd.owner == SYSTEM);
    let dacl = match role {
        Role::Parent { spare } => parent_cut(&sd, |ace| {
            spare
                && ace.flags & INHERIT_ONLY == 0
                && map_generic(ace.mask) & REPLACE != 0
                && !win::is_administrator(&ace.sid)
        })
        .map(|aces| (aces, sd.protected)),
        Role::Folder | Role::PrivateDir => {
            let flags = OBJECT_INHERIT | CONTAINER_INHERIT;
            (!is_sealed(&sd, flags)).then(|| (sealed_aces(flags), true))
        }
        Role::Private => (!is_sealed(&sd, 0)).then(|| (sealed_aces(0), true)),
        Role::Record => {
            let want = record_aces();
            (!is_exactly(&sd, &want)).then_some((want, true))
        }
    };
    if !take && dacl.is_none() {
        return;
    }
    if !entry.writable {
        out.left.push(format!(
            "{} is not repaired: this process may not change its owner or DACL",
            path.display()
        ));
        return;
    }
    let what = match (take, &dacl) {
        (true, Some(_)) => "given to Administrators, and its DACL set",
        (true, None) => "given to Administrators",
        (false, _) if matches!(role, Role::Parent { .. }) => {
            "another account's entry cut to read and execute"
        }
        (false, _) if role == Role::Record => {
            "its DACL set to SYSTEM and Administrators, and read for Users"
        }
        (false, _) => "its DACL set to SYSTEM and Administrators alone",
    };
    match win::write_sd(
        &entry.file,
        take,
        dacl.as_ref()
            .map(|(aces, protected)| (aces.as_slice(), *protected)),
    ) {
        Ok(()) => {
            if let Some((closed, which)) = held
                && dacl.is_some()
            {
                closed.wrote(which);
            }
            out.changed.push(format!("{}: {what}", path.display()));
        }
        Err(e) => out
            .left
            .push(format!("{}: the repair failed: {e}", path.display())),
    }
}

/// The key files the daemon loads from `keys`: `<tenant id>.json` and
/// `<tenant id>.controllers.json` (`peer_auth::key_path`, `pins_path`), a
/// tenant id being 24 hex digits. Anything else there (a backup, a temporary
/// file) is never loaded, and neither repaired nor checked.
#[cfg(windows)]
fn key_files(keys: &Path) -> Vec<PathBuf> {
    fn loaded(name: &str) -> bool {
        let id = name
            .strip_suffix(".controllers.json")
            .or_else(|| name.strip_suffix(".json"));
        id.is_some_and(|id| id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    }
    let Ok(dir) = std::fs::read_dir(keys) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = dir
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(loaded))
        .map(|e| e.path())
        .collect();
    files.sort();
    files
}

/// An elevated save of the machine config (Setup's machine write, `roomlerd
/// enroll --machine-global`, through `config::take_machine_folder`) takes the
/// machine folder for Administrators before it writes, so that the save's own
/// [`repair`] then seals it. The repair never takes over a folder another
/// account owns: a person's daemon stages received files below it, and may
/// have made it before the service ever ran, and such a device would wait for
/// its machine enrollment.
///
/// The owner, first, and nothing below the folder changes hands (what another
/// account made there keeps its owner). Its DACL is the repair's to write,
/// except where the owner as found is not an administrator (FR-145 P3b-3):
/// then the take is the trust transition, and it writes the folder's DACL
/// ([`taken_dacl`]) so that the account that owned it holds no right in it. A
/// plain folder only: anything else is an `Err` naming it, and is never taken
/// over. `Ok(true)` when it was taken; `Ok(false)` when it is not there, or
/// SYSTEM or Administrators own it. The daemon never calls this: its own saves
/// and repairs take nothing over. FR-145 P3b-3 — opened as every take opens
/// the entry it takes ([`open_to_take`]), so a folder whose DACL keeps
/// Administrators out is taken too, where the right to restore files and
/// directories may be had.
#[cfg(windows)]
pub fn adopt_machine_folder(tree: &MachineTree) -> Result<bool, String> {
    adopt_machine_folder_under(tree, &Closed::nothing())
}

/// [`adopt_machine_folder`] in a save that may hold the folder ([`Closed`]):
/// whether it is taken, and the DACL a trust transition writes, are decided on
/// its owner and DACL as found. A DACL it writes is the save's to keep: it is
/// told so (`Closed::wrote`), and leaves the folder as the take wrote it.
#[cfg(windows)]
pub(crate) fn adopt_machine_folder_under(
    tree: &MachineTree,
    closed: &Closed,
) -> Result<bool, String> {
    adopt_machine_folder_unless(tree, closed, trusted).map_err(|e| e.to_string())
}

/// FR-145 P3b-3 — Setup's take of an existing machine folder before the
/// enroll spends the token (`config::take_existing_machine_folder`):
/// [`adopt_machine_folder_under`] for a folder whose owner as found is not an
/// administrator of this computer ([`win::is_administrator`]), and for no
/// other, so that this take is always the trust transition. A folder an
/// administrator's own account owns is left to the take after the enroll. It
/// makes nothing: `Ok(false)` when the folder is not there. Why it did not
/// finish, as at the parent ([`NotTaken`]): [`NotTaken::OwnerOnly`] where its
/// DACL write failed after its owner write and the folder as left is refused
/// ([`adopt_machine_folder_unless`]).
#[cfg(windows)]
pub(crate) fn adopt_foreign_machine_folder_under(
    tree: &MachineTree,
    closed: &Closed,
) -> Result<bool, NotTaken> {
    adopt_machine_folder_unless(tree, closed, win::is_administrator)
}

/// The two takes of the machine folder: it is left as it is where `left`
/// holds for its owner as found.
///
/// FR-145 P3b-3 — the owner and the DACL are two writes on the one handle,
/// the owner first. A DACL write that fails after the owner's is judged, as
/// at the parent ([`adopt_machine_parent_under`]), by the folder as Setup
/// leaves it before the token: its owner and DACL as read through that handle
/// after the write, or, where the save's close holds the folder and the write
/// changed nothing, that owner with the DACL the close writes back, as found.
/// The write changed it where the DACL read through that handle before and
/// after it differs: it is then the save's to keep (`Closed::wrote`), as when
/// the take finishes. Where the read before it failed, whether it did cannot
/// be told, and every state the folder may end in is judged
/// ([`as_it_may_end`]). Where a start's check would refuse that folder
/// ([`verdict`] with [`WRITE_LIKE`], as `check_folders` asks it), or the
/// look before the token would be refused its open of it, or it cannot be
/// read ([`as_left`]): [`NotTaken::OwnerOnly`], whose words say what refuses
/// it. No credit is given for the save after the enroll, which seals the
/// folder: until then, an entry the account that owned it holds is its way
/// back in. Otherwise [`NotTaken::Other`], a warning: where the write changed
/// nothing, its words say that Administrators own the folder now and that its
/// permissions were not rewritten, with the error, and that the machine
/// config's save seals it, and the account that owned it then keeps no entry
/// there.
#[cfg(windows)]
fn adopt_machine_folder_unless(
    tree: &MachineTree,
    closed: &Closed,
    left: fn(&str) -> bool,
) -> Result<bool, NotTaken> {
    let folder = tree.folder();
    let Some(entry) =
        open_to_take(tree.program_data(), folder, win::Kind::Dir).map_err(NotTaken::Other)?
    else {
        return Ok(false);
    };
    let sd = match closed.found(Closes::Folder) {
        Some(sd) => sd.clone(),
        None => win::read_sd(&entry.file).map_err(|e| {
            NotTaken::Other(format!("{}: reading its security: {e}", folder.display()))
        })?,
    };
    if left(&sd.owner) {
        return Ok(false);
    }
    if !entry.writable {
        return Err(NotTaken::Other(format!(
            "{} is not taken for Administrators: this process may not change its owner",
            folder.display()
        )));
    }
    let taking =
        |e: std::io::Error| format!("{}: taking it for Administrators: {e}", folder.display());
    win::set_sd(&entry.file, true, None).map_err(|e| NotTaken::Other(taking(e)))?;
    if !win::is_administrator(&sd.owner) {
        let before = read_before_the_dacl_write(&entry.file);
        if let Err(e) = write_the_folders_dacl(&entry.file, &taken_dacl(&sd), sd.protected) {
            let now = win::read_sd(&entry.file);
            let written = changed(before.as_ref(), &now);
            if written == Some(true) {
                closed.wrote(Closes::Folder);
            }
            let left = as_it_may_end(now, closed.found(Closes::Folder), written);
            let what = folder.display().to_string();
            return Err(judged_as_left(&what, e, left, WRITE_LIKE, |e| {
                if written == Some(false) {
                    format!(
                        "{what}: Administrators own it now, but its permissions were not \
                         rewritten ({e}); the machine config's save seals it, and then the \
                         account that owned it keeps no entry there"
                    )
                } else {
                    taking(e)
                }
            }));
        }
        closed.wrote(Closes::Folder);
    }
    Ok(true)
}

/// FR-145 P3b-3 — the read of the DACL of the entry a take writes, through
/// its handle, before its DACL write ([`adopt_machine_parent_under`],
/// [`adopt_machine_folder_unless`]): what tells whether a write that answers
/// an error changed it. `None` where it fails. A test stands in here for such
/// a failure (`test_support::fail_the_read_before_the_dacl_write`).
#[cfg(windows)]
fn read_before_the_dacl_write(file: &std::fs::File) -> Option<Sd> {
    #[cfg(test)]
    if test_support::the_read_before_the_dacl_write_fails() {
        return None;
    }
    win::read_sd(file).ok()
}

/// The DACL write of a take of the machine folder
/// ([`adopt_machine_folder_unless`]), its owner left as it is. FR-145 P3b-3 —
/// a test stands in here for a refusal of this write that the system gives
/// (`test_support::fail_the_folders_dacl_write`).
#[cfg(windows)]
fn write_the_folders_dacl(
    file: &std::fs::File,
    dacl: &[Ace],
    protected: bool,
) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(written) = test_support::the_folders_dacl_write_fails() {
        if written {
            win::set_sd(file, false, Some((dacl, protected)))?;
        }
        // ERROR_ACCESS_DENIED.
        return Err(std::io::Error::from_raw_os_error(5));
    }
    win::set_sd(file, false, Some((dacl, protected)))
}

/// The same for `%ProgramData%\roomler`, the parent, which a person's daemon
/// also makes when it stages a received file before the service ever ran: it
/// is that person's, and the full control `%ProgramData%` hands its creator
/// (its CREATOR OWNER entry) names them. The repair takes over nothing another
/// account owns, so the check refuses such a parent, and an elevated save of
/// the machine config takes it for Administrators first ([`adopt_machine_folder`]
/// beside it, through `config::take_machine_folder`).
///
/// The owner, and what the parent inherits derived again for that owner, so
/// the creator's entry names Administrators: its protection stays as it is,
/// and nothing below it changes hands. Its own entries stay as they are where
/// an administrator owned it (an administrator's own account: an administrator
/// set them). FR-145 P3b-3 — where the owner as found is not an administrator,
/// the take is the trust transition: the DACL it writes keeps, of the parent's
/// own entries, only the allows for SYSTEM and Administrators, with full
/// control for both ([`taken_dacl`]), so that the account that owned it holds
/// no right in it. A plain folder only: anything else is an `Err` naming it,
/// and is never taken over. `Ok(true)` when it was taken; `Ok(false)` when it
/// is not there, or SYSTEM or Administrators own it. The daemon never calls
/// this. FR-145 P3b-3 — opened as every take opens the entry it takes
/// ([`open_to_take`]).
#[cfg(windows)]
pub fn adopt_machine_parent(tree: &MachineTree) -> Result<bool, String> {
    adopt_machine_parent_under(tree, &Closed::nothing()).map_err(|e| e.to_string())
}

/// FR-145 P3b-3 — why a take of the parent ([`adopt_machine_parent_under`]),
/// or Setup's take of the machine folder before the token
/// ([`adopt_foreign_machine_folder_under`]), did not finish. Its text names
/// the entry and why.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotTaken {
    /// Administrators own the entry, but the DACL write that follows the
    /// owner's failed, and the entry as the take leaves it is refused
    /// ([`as_left`]), or could not be read again: the machine tree's check at
    /// a start would refuse it, as an account other than SYSTEM or
    /// Administrators may still change it (the machine folder) or rename or
    /// replace what it holds (the parent), through an entry nothing before
    /// the token takes away; or the look before the token would be refused
    /// its open of it. Its text says what refuses it.
    OwnerOnly(String),
    /// Anything else: nothing was written; or the DACL write failed, and the
    /// entry as the take leaves it is refused by neither. A DACL written
    /// although its write answered an error (as when only a hand-down below
    /// the entry failed) leaves it as a take that finished leaves it.
    Other(String),
}

#[cfg(windows)]
impl std::fmt::Display for NotTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OwnerOnly(why) | Self::Other(why) => f.write_str(why),
        }
    }
}

/// FR-145 P3b-3 — the one judge of the parent ([`adopt_machine_parent_under`],
/// `counts` [`SWAP`]) and of the machine folder
/// ([`adopt_machine_folder_unless`], [`WRITE_LIKE`]) as a take whose DACL
/// write failed after its owner write leaves them before the token (`left`),
/// asked in this order:
/// - would a start's check refuse it ([`verdict`] with those counts, as
///   `check_folders` asks it);
/// - would the look before the token be refused its open of it, judged against
///   `left` itself ([`held::the_look_may_open`]).
///
/// `Err` gives the first refusal, or that the open could not be judged, in
/// words that follow the take's own.
#[cfg(windows)]
fn as_left(left: &Sd, counts: u32, what: &str) -> Result<(), String> {
    verdict(left, counts, what).map_err(|refused| {
        format!("as they stand Roomler would refuse to start with it ({refused})")
    })?;
    match held::the_look_may_open(left) {
        Ok(true) => Ok(()),
        Ok(false) => {
            Err("as they stand this process may not open it to look at what it holds".to_string())
        }
        Err(e) => Err(format!(
            "whether this process may open it as they stand could not be judged ({e})"
        )),
    }
}

/// FR-145 P3b-3 — whether a take's DACL write that answered an error changed
/// the entry's DACL, by the DACL read through its handle before the write
/// (`before`) and after it (`now`). `None` where the read before it failed:
/// that cannot be told. `Some(false)` where the read after it failed, which
/// is judged as such ([`judged_as_left`]).
#[cfg(windows)]
fn changed(before: Option<&Sd>, now: &std::io::Result<Sd>) -> Option<bool> {
    match (before, now) {
        (Some(before), Ok(now)) => {
            Some(before.dacl != now.dacl || before.protected != now.protected)
        }
        (None, Ok(_)) => None,
        (_, Err(_)) => Some(false),
    }
}

/// FR-145 P3b-3 — every state in which an entry whose take's DACL write
/// failed may stand before the token: as the write left it (`now`, as read
/// after it); or, where the save's close holds it (`found`, its owner and
/// DACL as found) and the write changed nothing (`written`, [`changed`]),
/// with the DACL the close writes back, as found. The close writes no owner:
/// the take's, Administrators, stays. Where it cannot be told whether the
/// write changed the DACL, both, since the close then leaves the entry as a
/// write it was not told of left it, or writes it back, as the DACL then
/// reads (`Closed`'s drop). The error of the read, where `now` could not be
/// read.
#[cfg(windows)]
fn as_it_may_end(
    now: std::io::Result<Sd>,
    found: Option<&Sd>,
    written: Option<bool>,
) -> std::io::Result<Vec<Sd>> {
    now.map(|now| {
        let written_back = found.map(|found| Sd {
            protected: found.protected,
            dacl: found.dacl.clone(),
            ..now.clone()
        });
        match (written, written_back) {
            (Some(false), Some(written_back)) => vec![written_back],
            (None, Some(written_back)) => vec![now, written_back],
            _ => vec![now],
        }
    })
}

/// FR-145 P3b-3 — a take whose DACL write failed (`e`) after its owner write,
/// at `what`, judged by [`as_left`] on every state the entry may stand in
/// before the token (`left`, [`as_it_may_end`], or the error of the read
/// after the write): [`NotTaken::OwnerOnly`], in words that say what refuses
/// it, where any is refused or it cannot be read; otherwise
/// [`NotTaken::Other`], with the warning `warned` gives for `e`.
#[cfg(windows)]
fn judged_as_left(
    what: &str,
    e: std::io::Error,
    left: std::io::Result<Vec<Sd>>,
    counts: u32,
    warned: impl FnOnce(std::io::Error) -> String,
) -> NotTaken {
    match left {
        Ok(left) => match left.iter().try_for_each(|left| as_left(left, counts, what)) {
            Ok(()) => NotTaken::Other(warned(e)),
            Err(why) => NotTaken::OwnerOnly(format!(
                "{what}: Administrators own it now, but its permissions could not be rewritten \
                 ({e}), and {why}"
            )),
        },
        Err(read) => NotTaken::OwnerOnly(format!(
            "{what}: Administrators own it now, but its permissions could not be rewritten \
             ({e}), nor read again ({read}): Roomler may refuse to start with it"
        )),
    }
}

/// [`adopt_machine_parent`] in a save that may hold the parent ([`Closed`]):
/// whether it is taken, and the DACL it writes, are decided on its owner and
/// DACL as found. A DACL it writes is the save's to keep: it is told so
/// (`Closed::wrote`), whatever the protection. A seal that follows plans
/// from what the take left, in a close of its own.
///
/// FR-145 P3b-3 — the owner and the DACL are two writes on the one handle,
/// the owner first: a write that inherits derives what the parent inherits
/// for the owner at that moment (`%ProgramData%`'s CREATOR OWNER entry). A
/// DACL write that fails after the owner's is judged, whoever owned the
/// parent, by the parent as Setup leaves it before the token: its owner and
/// DACL as read through that handle after the write, or, where the save's
/// close holds the parent and the write changed nothing, that owner with the
/// DACL the close writes back, as found. Where the read before the write
/// failed, whether the write changed the DACL cannot be told, and every state
/// the parent may end in is judged ([`as_it_may_end`]). Where the machine
/// tree's check at a start would refuse that parent ([`verdict`] with [`SWAP`], as
/// `check_folders` asks it), or the look before the token would be refused
/// its open of it, or it cannot be read ([`as_left`]):
/// [`NotTaken::OwnerOnly`], whose words say what refuses it. Otherwise
/// [`NotTaken::Other`], a warning. A DACL the write changed is the save's to
/// keep (`Closed::wrote`), as when the take finishes.
#[cfg(windows)]
pub(crate) fn adopt_machine_parent_under(
    tree: &MachineTree,
    closed: &Closed,
) -> Result<bool, NotTaken> {
    let parent = tree.parent();
    let Some(entry) =
        open_to_take(tree.program_data(), parent, win::Kind::Dir).map_err(NotTaken::Other)?
    else {
        return Ok(false);
    };
    let sd = match closed.found(Closes::Parent) {
        Some(sd) => sd.clone(),
        None => win::read_sd(&entry.file).map_err(|e| {
            NotTaken::Other(format!("{}: reading its security: {e}", parent.display()))
        })?,
    };
    if trusted(&sd.owner) {
        return Ok(false);
    }
    if !entry.writable {
        return Err(NotTaken::Other(format!(
            "{} is not taken for Administrators: this process may not change its owner",
            parent.display()
        )));
    }
    let taking =
        |e: std::io::Error| format!("{}: taking it for Administrators: {e}", parent.display());
    // The owner first: what is inherited is then derived for Administrators.
    win::set_sd(&entry.file, true, None).map_err(|e| NotTaken::Other(taking(e)))?;
    let dacl: Vec<Ace> = if !win::is_administrator(&sd.owner) {
        taken_dacl(&sd)
    } else if !sd.protected {
        sd.dacl
            .iter()
            .flatten()
            .filter(|ace| ace.flags & INHERITED == 0)
            .cloned()
            .collect()
    } else {
        return Ok(true);
    };
    let before = read_before_the_dacl_write(&entry.file);
    if let Err(e) = write_the_parents_dacl(&entry.file, &dacl, sd.protected) {
        let now = win::read_sd(&entry.file);
        let written = changed(before.as_ref(), &now);
        if written == Some(true) {
            closed.wrote(Closes::Parent);
        }
        let left = as_it_may_end(now, closed.found(Closes::Parent), written);
        let what = parent.display().to_string();
        return Err(judged_as_left(&what, e, left, SWAP, taking));
    }
    closed.wrote(Closes::Parent);
    Ok(true)
}

/// The DACL write of a take of the parent ([`adopt_machine_parent_under`]),
/// its owner left as it is. FR-145 P3b-3 — a test stands in here for a
/// refusal of this write that the system gives
/// (`test_support::fail_the_parents_dacl_write`).
#[cfg(windows)]
fn write_the_parents_dacl(
    file: &std::fs::File,
    dacl: &[Ace],
    protected: bool,
) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(written) = test_support::the_parents_dacl_write_fails() {
        if written {
            win::set_sd(file, false, Some((dacl, protected)))?;
        }
        // ERROR_ACCESS_DENIED.
        return Err(std::io::Error::from_raw_os_error(5));
    }
    win::set_sd(file, false, Some((dacl, protected)))
}

/// #4488 — Setup's seal of the parent, `%ProgramData%\roomler`, after its take
/// ([`adopt_machine_parent`]): through one handle to it, opened without
/// following a link, on which it is judged a plain folder. Its DACL is read
/// and the seal planned ([`parent_seal`]) before anything is written; then
/// Administrators become its owner, and then the planned DACL, protected, is
/// written in one call (#3073: the owner first). No step after the check names
/// the folder by path: a privileged process acts on the machine's folders
/// through a handle it holds (FR-145). The folder and what it holds end as the
/// two `icacls` runs this replaced left them. SYSTEM and Administrators are
/// written as their well-known SIDs, never by name: Windows localises the
/// names (`Administratoren`).
///
/// `Err` names the parent and why. Nothing is written when it is not there, is
/// not a plain folder, holds an entry the seal cannot write back, or when this
/// process may not change its owner and DACL (no privilege is turned on for
/// it). The daemon never calls this.
#[cfg(windows)]
pub fn seal_machine_parent(parent: &Path) -> Result<(), String> {
    seal_machine_parent_under(parent, &Closed::nothing())
}

/// [`seal_machine_parent`] in a save that may hold the parent ([`Closed`]):
/// the seal is planned from its DACL as found.
#[cfg(windows)]
pub(crate) fn seal_machine_parent_under(parent: &Path, closed: &Closed) -> Result<(), String> {
    let base = parent.parent().unwrap_or(parent);
    let Some(entry) = open_by_walk(base, parent, win::Kind::Dir, true)? else {
        return Err(format!("{} is not there", parent.display()));
    };
    let sd = match closed.found(Closes::Parent) {
        Some(sd) => sd.clone(),
        None => win::read_sd(&entry.file)
            .map_err(|e| format!("{}: reading its security: {e}", parent.display()))?,
    };
    let dacl = parent_seal(&sd)
        .map_err(|why| format!("{} {why}, so it keeps its permissions", parent.display()))?;
    win::can_write(&dacl, true).map_err(|e| {
        format!(
            "{}: its DACL cannot be written ({e}), so it keeps its permissions",
            parent.display()
        )
    })?;
    if !entry.writable {
        return Err(format!(
            "{} is not sealed: this process may not change its owner and permissions",
            parent.display()
        ));
    }
    let sealing = |e: std::io::Error| format!("{}: sealing it: {e}", parent.display());
    win::set_sd(&entry.file, true, None).map_err(sealing)?;
    win::set_sd(&entry.file, false, Some((&dacl, true))).map_err(sealing)?;
    closed.wrote(Closes::Parent);
    Ok(())
}

/// W for the attempt record: [`seal_new_file`] with [`record_aces`], so Users
/// may still read it.
#[cfg(windows)]
pub fn seal_new_record(file: &std::fs::File) -> std::io::Result<()> {
    win::set_sd(file, true, Some((&record_aces(), true)))
}

/// B: may SYSTEM run the machine config under `tree`? `Ok` when the parent, the
/// machine folder, the config, the keys folder and each key file the daemon
/// loads are plain folders and files, owned by SYSTEM or Administrators, and no
/// other account may change any of them (the parent: may rename or replace
/// what it holds). The config is opened for reading, as the worker will open
/// it (#3096). Its `.prev` is checked where it is loaded instead
/// ([`read_checked`], from `config::load`), and #4176 — the copy of a config
/// that is not there as the config itself would be ([`read_machine_copy`]).
/// `Err` names the entry and the reason; with no config at all it says so.
#[cfg(windows)]
pub fn check(tree: &MachineTree) -> Result<(), String> {
    check_chain(tree).map_err(|refusal| match refusal {
        Refusal::Absent => format!("there is no machine config at {}", tree.config().display()),
        Refusal::NotPrivate(why) => why,
    })
}

#[cfg(windows)]
fn check_chain(tree: &MachineTree) -> Result<(), Refusal> {
    check_config(tree)?;
    // `.prev` is not part of it: it is loaded only to recover a config that
    // does not parse, and checked there (`config::load_prev`). An old copy
    // another account made is replaced by the next save, never a reason the
    // device stops. #4176 — the copy of a config that is not there is read
    // through this chain's checks instead ([`read_machine_copy`]).
    check_keys(tree)
}

/// The keys folder and each key file the daemon loads, as [`check_chain`]
/// checks them: what a config, or the copy a start restores, runs with.
#[cfg(windows)]
fn check_keys(tree: &MachineTree) -> Result<(), Refusal> {
    if let Some(keys) = open_entry(&tree.keys(), win::Kind::Dir, false)? {
        judge(&tree.keys(), &keys, WRITE_LIKE)?;
        for key in key_files(&tree.keys()) {
            if let Some(file) = open_entry(&key, win::Kind::File, false)? {
                judge(&key, &file, WRITE_LIKE)?;
            }
        }
    }
    Ok(())
}

/// [`check_chain`] as far as the config: the entries that decide who could
/// have written it (the parent, the machine folder, the file), not the keys.
/// An elevated writer asks the same of the config it opened, through that
/// file's handle ([`config_checked`]), before it folds into it ([`may_fold`]).
#[cfg(windows)]
fn check_config(tree: &MachineTree) -> Result<(), Refusal> {
    // No config, no question: a waiting or attended host, whatever its folder
    // looks like, is quietly one with no machine enrollment.
    match std::fs::symlink_metadata(tree.config()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Refusal::Absent),
        _ => {}
    }
    path_checked(tree, &tree.config())
}

/// [`check_config`] for the file at `path` in the machine folder, in the
/// config's place: the parent and the machine folder as it checks them, then
/// the file, opened by its path and judged.
#[cfg(windows)]
fn path_checked(tree: &MachineTree, path: &Path) -> Result<(), Refusal> {
    check_folders(tree)?;
    let Some(file) = open_entry(path, win::Kind::File, true)? else {
        return Err(Refusal::Absent);
    };
    judge(path, &file, WRITE_LIKE)
}

/// The parent and the machine folder as [`check_config`] checks them, each
/// opened by path and judged before the next is opened.
#[cfg(windows)]
fn check_folders(tree: &MachineTree) -> Result<(), Refusal> {
    let Some(parent) = open_entry(tree.parent(), win::Kind::Dir, false)? else {
        return Err(Refusal::Absent);
    };
    judge(tree.parent(), &parent, SWAP)?;
    let Some(folder) = open_entry(tree.folder(), win::Kind::Dir, false)? else {
        return Err(Refusal::Absent);
    };
    judge(tree.folder(), &folder, WRITE_LIKE)
}

/// [`check_config`] for the file [`open_config`] opened, in the config's
/// place: the parent and the machine folder checked as it checks them, and
/// the file's owner and DACL read through `config`'s handle.
#[cfg(windows)]
fn config_checked(tree: &MachineTree, config: &HeldFile) -> Result<(), Refusal> {
    check_folders(tree)?;
    let sd = config.security().map_err(Refusal::NotPrivate)?;
    verdict(&sd, WRITE_LIKE, &config.path.display().to_string()).map_err(Refusal::NotPrivate)
}

/// #3666 — is the machine config under `tree` the machine's AS FOUND, before
/// any repair ([`the_machines`]): what R asks first, before it changes the tree
/// ([`holds_the_machines`]), what an elevated writer asks before it folds into the config
/// ([`may_fold`], through the handle it opened: [`config_as_found`]), and what
/// `roomlerd re-enroll` and `roomlerd org` ask of the config they load
/// ([`may_load`], the same way). [`Refusal::Absent`] with no config; an entry that is a link,
/// or one this process may not open or read, is [`Refusal::NotPrivate`].
#[cfg(windows)]
pub fn as_found(tree: &MachineTree) -> Result<(), Refusal> {
    found_as_the_machines(tree, &tree.config())
}

/// [`as_found`] for `file` in the machine folder: the config, or #4176 — the
/// copy a start would restore a missing config from.
#[cfg(windows)]
fn found_as_the_machines(tree: &MachineTree, file: &Path) -> Result<(), Refusal> {
    if !there(file) {
        return Err(Refusal::Absent);
    }
    the_machines_with(tree, || read_as_found(file, win::Kind::File))
}

/// [`as_found`] for the file [`open_config`] opened, in the config's place:
/// the parent and the machine folder read as [`found_as_the_machines`] reads
/// them, and the file's owner and DACL read through `config`'s handle.
#[cfg(windows)]
fn config_as_found(tree: &MachineTree, config: &HeldFile) -> Result<(), Refusal> {
    the_machines_with(tree, || {
        let sd = config.security().map_err(Refusal::NotPrivate)?;
        Ok((sd, config.path.display().to_string()))
    })
}

/// [`the_machines`] on the parent and the machine folder, each opened by path
/// and read in that order, and on the file `file` reads after them.
#[cfg(windows)]
fn the_machines_with(
    tree: &MachineTree,
    file: impl FnOnce() -> Result<(Sd, String), Refusal>,
) -> Result<(), Refusal> {
    let parent = read_as_found(tree.parent(), win::Kind::Dir)?;
    let folder = read_as_found(tree.folder(), win::Kind::Dir)?;
    let file = file()?;
    the_machines(
        (&parent.0, &parent.1),
        (&folder.0, &folder.1),
        (&file.0, &file.1),
        win::is_administrator,
    )
    .map_err(Refusal::NotPrivate)
}

/// The owner and DACL of the entry at `path`, opened as [`open_entry`] opens
/// it, with its name. [`Refusal::Absent`] when it is not there.
#[cfg(windows)]
fn read_as_found(path: &Path, kind: win::Kind) -> Result<(Sd, String), Refusal> {
    let Some(entry) = open_entry(path, kind, false)? else {
        return Err(Refusal::Absent);
    };
    Ok((security(path, &entry)?, path.display().to_string()))
}

/// Is anything at `path`? Any answer but "not there" counts: a wrong answer
/// may only keep a right the check then refuses, or ask a check that refuses.
#[cfg(windows)]
fn there(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

/// #4176 — the copy (`.prev`) of a machine config that is not there, for a
/// start to restore the config from, read only when it passes what the
/// config itself would: the parent, the machine folder and the copy were the
/// machine's as found ([`the_machines`], #3666), and they and the keys pass
/// [`check_chain`]'s check (the parent: no account other than SYSTEM or
/// Administrators may rename or replace what it holds; the folder, the copy,
/// the keys folder and each key file: no such account may change them). The
/// parent, the folder and the copy are opened by path, all three, and then
/// judged ([`check_config`] judges each entry before it opens the next); the
/// copy is opened for reading, and its bytes are read through the handle its
/// owner and DACL were judged on. `Ok(None)`: there is no copy. `Err` names the
/// entry and the reason.
///
/// The service host (after the machine config and the SYSTEM profile's), the
/// SYSTEM worker's start and the restore (`config::load`) read the copy through
/// this one function (`config::machine_previous_copy`), and the restore runs on
/// these bytes, so they cannot disagree. It repairs nothing: while only a copy
/// is there, the [`repair`] before it leaves the tree as it found it unless the
/// copy, the folder and the keys were the machine's as found. The check's
/// switch does not relax it: no copy of a missing config was ever run without
/// it.
#[cfg(windows)]
pub fn read_machine_copy(tree: &MachineTree) -> Result<Option<Vec<u8>>, String> {
    match machine_copy(tree) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(Refusal::Absent) => Ok(None),
        Err(Refusal::NotPrivate(why)) => Err(why),
    }
}

#[cfg(windows)]
fn machine_copy(tree: &MachineTree) -> Result<Vec<u8>, Refusal> {
    let copy = tree.prev();
    // No copy, no question: the common waiting host, asked at every tick.
    if !there(&copy) {
        return Err(Refusal::Absent);
    }
    let Some(parent) = open_entry(tree.parent(), win::Kind::Dir, false)? else {
        return Err(Refusal::Absent);
    };
    let Some(folder) = open_entry(tree.folder(), win::Kind::Dir, false)? else {
        return Err(Refusal::Absent);
    };
    let Some(file) = open_entry(&copy, win::Kind::File, true)? else {
        return Err(Refusal::Absent);
    };
    let parent_sd = security(tree.parent(), &parent)?;
    let folder_sd = security(tree.folder(), &folder)?;
    let file_sd = security(&copy, &file)?;
    let (parent_name, folder_name, file_name) = (
        tree.parent().display().to_string(),
        tree.folder().display().to_string(),
        copy.display().to_string(),
    );
    the_machines(
        (&parent_sd, &parent_name),
        (&folder_sd, &folder_name),
        (&file_sd, &file_name),
        win::is_administrator,
    )
    .map_err(Refusal::NotPrivate)?;
    verdict(&parent_sd, SWAP, &parent_name).map_err(Refusal::NotPrivate)?;
    verdict(&folder_sd, WRITE_LIKE, &folder_name).map_err(Refusal::NotPrivate)?;
    verdict(&file_sd, WRITE_LIKE, &file_name).map_err(Refusal::NotPrivate)?;
    check_keys(tree)?;
    win::read_to_end(&file.file, &copy, 1 << 20).map_err(Refusal::NotPrivate)
}

/// [`win::open`] for the check: read only, and a failure is a refusal.
#[cfg(windows)]
fn open_entry(
    path: &Path,
    kind: win::Kind,
    read_data: bool,
) -> Result<Option<win::Entry>, Refusal> {
    win::open(path, kind, read_data, false).map_err(Refusal::NotPrivate)
}

#[cfg(windows)]
fn judge(path: &Path, entry: &win::Entry, counts: u32) -> Result<(), Refusal> {
    let sd = security(path, entry)?;
    verdict(&sd, counts, &path.display().to_string()).map_err(Refusal::NotPrivate)
}

/// The owner and DACL of the entry opened at `path`, read through its handle;
/// a read that fails is a refusal.
#[cfg(windows)]
fn security(path: &Path, entry: &win::Entry) -> Result<Sd, Refusal> {
    win::read_sd(&entry.file)
        .map_err(|e| Refusal::NotPrivate(format!("{}: reading its security: {e}", path.display())))
}

/// R (unless switched off), then B: the question the service host asks at its
/// start and at each tick with no SYSTEM worker, and the worker's ladder at
/// its start (`roomlerd`'s `win_service::supervisor::rung_opens`, one function
/// for both). With the check switched off a refusal is logged and the
/// config's read open decides, as before #3609. A refusal is logged once per
/// reason, not once per tick. #4176 — with no config it is `Absent`; the host
/// then asks, after the SYSTEM profile's config, the copy a start would
/// restore ([`read_machine_copy`]), after this repair.
#[cfg(windows)]
pub fn private_machine_config(tree: &MachineTree, switches: Switches) -> Result<(), Refusal> {
    if switches.repair {
        log_repairs(&repair(tree, false));
    }
    let verdict = check_chain(tree);
    note_verdict(&verdict, switches.check);
    match verdict {
        Err(Refusal::NotPrivate(_)) if !switches.check => std::fs::File::open(tree.config())
            .map(|_| ())
            .map_err(|_| Refusal::Absent),
        other => other,
    }
}

/// [`private_machine_config`] as a yes or no.
#[cfg(windows)]
pub fn machine_config_opens(tree: &MachineTree, switches: Switches) -> bool {
    private_machine_config(tree, switches).is_ok()
}

/// What [`open_config`] found at the path an elevated writer is about to fold
/// an enrollment into, or `roomlerd re-enroll` and `roomlerd org` are about to
/// load.
#[cfg(windows)]
pub enum ConfigOpen {
    /// Nothing is there.
    Absent,
    /// This process may not open it to read (#3116). The reason names it.
    Denied(String),
    /// It could not be opened for another reason, which names it. The writer
    /// still judges it, by its path ([`may_recover`]); a load refuses it.
    Failed(String),
    /// It is not a plain file of the machine folder itself: a link, a folder,
    /// or a path in a folder below the machine folder. The reason says which.
    NotAFile(String),
    /// The file, open to read: [`may_fold`] or [`may_load`] judges it, and the
    /// writer reads what it folds, or the load what it loads
    /// ([`HeldFile::read_bytes`]), through this one handle.
    File(HeldFile),
}

/// Open the file at `path` that an elevated writer (Setup's machine write,
/// `roomlerd enroll --machine-global`, `roomlerd adopt-enrollment`) is about
/// to fold a new enrollment into, or that `roomlerd re-enroll` and `roomlerd
/// org` are about to load: once, to read, never through a link
/// ([`win::open`]). `path` is the machine config, or another file of `tree`'s
/// machine folder itself, which is judged in the config's place. A path in a
/// folder below the machine folder, or outside it, is
/// [`ConfigOpen::NotAFile`], and nothing is opened.
#[cfg(windows)]
pub fn open_config(tree: &MachineTree, path: &Path) -> ConfigOpen {
    let of_the_folder = path
        .strip_prefix(tree.folder())
        .is_ok_and(|name| name.components().count() <= 1);
    if !of_the_folder {
        return ConfigOpen::NotAFile("it is not a file of the machine folder itself".to_string());
    }
    match win::open_as(path, win::Kind::File, true, false) {
        Ok(None) => ConfigOpen::Absent,
        Ok(Some(entry)) => ConfigOpen::File(HeldFile {
            file: entry.file,
            path: path.to_path_buf(),
        }),
        Err(win::NotOpened::Failed(std::io::ErrorKind::PermissionDenied, why)) => {
            ConfigOpen::Denied(why)
        }
        Err(win::NotOpened::Failed(_, why)) => ConfigOpen::Failed(why),
        Err(win::NotOpened::NotPlain(why)) => ConfigOpen::NotAFile(why),
    }
}

/// May an elevated writer (Setup's machine write, `roomlerd enroll
/// --machine-global`, `roomlerd adopt-enrollment`) fold a new enrollment into
/// `config`, the file [`open_config`] opened in the machine folder under
/// `tree`? R first (unless switched off), as the save
/// that follows will run it, then B as far as the config ([`check_config`]):
/// the parent, the machine folder and the file, not the keys. A config that
/// fails is never folded into, whoever owns it: whoever else could change it
/// may have chosen what it holds, so the writer writes a fresh one in its
/// place (`config::MergeBase::NotPrivate`). With the
/// check switched off a refusal is logged and the config folded into, as
/// before #3609.
///
/// #3666 — and first of all, before the repair changes anything, the config
/// must have been the machine's as found ([`as_found`]): the repair seals
/// what it is given, so after it the check alone cannot tell a config an
/// administrator chose from one another account moved into an open folder.
/// A config that was not is refused with no repair; with the check switched
/// off that is logged, and the fold goes on as before.
///
/// Whatever that judgment says, what the machine folder holds that was not the
/// machine's as found is kept aside ([`keep_aside_what_was_not_the_machines`]),
/// the config too when it was refused. When something cannot be kept aside,
/// the writer stops ([`NotFolded::Stopped`]).
///
/// Both judgments read `config`'s owner and DACL through its handle
/// ([`config_as_found`], [`config_checked`]), and the writer reads what it
/// folds through the same handle: it folds only into the file they judged.
/// When the file could not be judged as the machine's, the fold is refused,
/// whatever the check's switch says ([`fold_on`]).
#[cfg(windows)]
pub fn may_fold(
    tree: &MachineTree,
    config: &HeldFile,
    switches: Switches,
) -> Result<(), NotFolded> {
    let as_found = config_as_found(tree, config);
    let closed = keep_aside_beside(tree, &config.path, &as_found, switches)?;
    fold_on(as_found, switches.check, Stage::AsFound).map_err(NotFolded::Refused)?;
    if switches.repair {
        log_repairs(&repair_under(tree, true, &closed));
    }
    drop(closed);
    fold_on(config_checked(tree, config), switches.check, Stage::Checked)
        .map_err(NotFolded::Refused)
}

/// [`may_fold`]'s judgments for a file [`open_config`] could not open
/// ([`ConfigOpen::Failed`]): the file at `path` judged by its path, in the
/// config's place, each verdict through [`fold_on`]: as found
/// ([`found_as_the_machines`]), with what was not the machine's kept aside as
/// [`may_fold`] keeps it, then R (unless switched off), then the check
/// ([`path_checked`]). When they pass, the writer goes on as for a config
/// that does not load: nothing of the file is read, and only the copy beside
/// it may be recovered from.
#[cfg(windows)]
pub fn may_recover(tree: &MachineTree, path: &Path, switches: Switches) -> Result<(), NotFolded> {
    let as_found = found_as_the_machines(tree, path);
    let closed = keep_aside_beside(tree, path, &as_found, switches)?;
    fold_on(as_found, switches.check, Stage::AsFound).map_err(NotFolded::Refused)?;
    if switches.repair {
        log_repairs(&repair_under(tree, true, &closed));
    }
    drop(closed);
    fold_on(path_checked(tree, path), switches.check, Stage::Checked).map_err(NotFolded::Refused)
}

/// Why [`may_fold`] or [`may_recover`] does not let an elevated writer fold an
/// enrollment into the machine config.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotFolded {
    /// The config was not the machine's, for this reason: the writer writes a
    /// fresh one in its place (`config::MergeBase::NotPrivate`).
    Refused(String),
    /// What the machine folder holds that was not the machine's as found could
    /// not be kept aside: the text names it and what to do, and the writer
    /// stops (`config::MergeBase::Stopped`).
    Stopped(String),
}

/// [`keep_aside_what_was_not_the_machines`] for [`may_fold`] and
/// [`may_recover`], with the file at `path` as their judgment of it as found
/// (`as_found`) left it: kept, or refused.
#[cfg(windows)]
fn keep_aside_beside(
    tree: &MachineTree,
    path: &Path,
    as_found: &Result<(), Refusal>,
    switches: Switches,
) -> Result<Closed, NotFolded> {
    let outgoing = match as_found {
        Ok(()) => Outgoing::Kept,
        Err(Refusal::NotPrivate(why)) => Outgoing::Refused(path, why),
        Err(Refusal::Absent) => Outgoing::Refused(path, "it could not be judged as the machine's"),
    };
    close_and_keep_aside(tree, outgoing, switches).map_err(NotFolded::Stopped)
}

/// May `roomlerd re-enroll` or `roomlerd org` load `config`, the file
/// [`open_config`] opened in the machine folder under `tree`? The as-found rule
/// only, with the file's owner and DACL read through that handle
/// ([`config_as_found`]), and no repair: a verb that saves repairs in its save.
/// The verb reads what it loads through the same handle
/// ([`HeldFile::read_bytes`]), so it loads only the file judged. When the file
/// could not be judged as the machine's, the load is refused, whatever the
/// check's switch says ([`fold_on`]); with the check switched off, a verdict
/// that the file was not the machine's is logged, and the load goes on.
#[cfg(windows)]
pub fn may_load(tree: &MachineTree, config: &HeldFile, switches: Switches) -> Result<(), String> {
    fold_on(config_as_found(tree, config), switches.check, Stage::Load)
}

/// Which judgment of the machine config a verdict is on: [`may_fold`]'s and
/// [`may_recover`]'s as found or after the repair, or [`may_load`]'s.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    AsFound,
    Checked,
    Load,
}

/// What [`may_fold`], [`may_recover`] and [`may_load`] make of one judgment of
/// the machine config: `Ok` lets the writer, or the load, go on, `Err` is the
/// reason it is refused. A judgment that could not judge the file as the
/// machine's ([`Refusal::Absent`]) refuses it, whatever the check's switch
/// says. With the check switched off, a verdict that the file is not the
/// machine's is logged and the writer, or the load, goes on.
#[cfg(windows)]
fn fold_on(judged: Result<(), Refusal>, check: bool, stage: Stage) -> Result<(), String> {
    match judged {
        Ok(()) => Ok(()),
        Err(Refusal::Absent) => Err("it could not be judged as the machine's".to_string()),
        Err(Refusal::NotPrivate(why)) if !check => {
            match stage {
                Stage::AsFound => tracing::warn!(
                    reason = %why,
                    "machine tree: the machine config was not the machine's as found; \
                     ROOMLERD_MACHINE_TREE_CHECK=0, so an enrollment is folded into it anyway"
                ),
                Stage::Checked => tracing::warn!(
                    reason = %why,
                    "machine tree: the machine config is not private; \
                     ROOMLERD_MACHINE_TREE_CHECK=0, so an enrollment is folded into it anyway"
                ),
                Stage::Load => tracing::warn!(
                    reason = %why,
                    "machine tree: the machine config was not the machine's as found; \
                     ROOMLERD_MACHINE_TREE_CHECK=0, so it is loaded anyway"
                ),
            }
            Ok(())
        }
        Err(Refusal::NotPrivate(why)) => Err(why),
    }
}

/// Log what a repair changed, once per change, and what it left, once until
/// that changes: the host repairs at every tick while it waits. A change is a
/// WARN, so the daemon's default filter keeps it: a repair changes something
/// only when an entry drifted, and that is worth finding in the log.
#[cfg(windows)]
pub fn log_repairs(repairs: &Repairs) {
    static LEFT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    for line in &repairs.changed {
        tracing::warn!(%line, "machine tree: repaired");
    }
    let mut last = LEFT.lock().unwrap_or_else(|e| e.into_inner());
    for line in repairs.left.iter().filter(|l| !last.contains(l)) {
        tracing::warn!(%line, "machine tree: not repaired");
    }
    *last = repairs.left.clone();
}

#[cfg(windows)]
fn note_verdict(verdict: &Result<(), Refusal>, enforced: bool) {
    static LAST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    match verdict {
        Err(Refusal::NotPrivate(why)) => {
            if last.as_deref() != Some(why.as_str()) {
                if enforced {
                    tracing::warn!(
                        reason = %why,
                        "machine tree: the machine enrollment is not private, so the service does \
                         not run it as SYSTEM; the device runs as one with no machine enrollment"
                    );
                } else {
                    tracing::warn!(
                        reason = %why,
                        "machine tree: the machine enrollment is not private; \
                         ROOMLERD_MACHINE_TREE_CHECK=0, so it runs anyway"
                    );
                }
                *last = Some(why.clone());
            }
        }
        Ok(()) => {
            if last.take().is_some() {
                tracing::info!("machine tree: the machine enrollment is private again");
            }
        }
        Err(Refusal::Absent) => {
            *last = None;
        }
    }
}

/// `keep-system-context`'s read of the attempt record: R first (unless
/// switched off), then the record only when the parent gives no other account
/// a right to replace what it holds and the record is a plain file owned by
/// SYSTEM or Administrators that no other account may change. Read through the
/// handle it was checked on. `Ok(None)`: there is none. `Err` names the
/// reason, and the caller reads it as no record, which is off. With the check
/// switched off a refusal is logged and the record read as before.
#[cfg(windows)]
pub fn read_record(tree: &MachineTree, switches: Switches) -> Result<Option<Vec<u8>>, String> {
    if switches.repair {
        log_repairs(&repair(tree, false));
    }
    match read_record_checked(tree) {
        Err(why) if !switches.check => {
            tracing::warn!(
                reason = %why,
                "machine tree: the attempt record is not private; \
                 ROOMLERD_MACHINE_TREE_CHECK=0, so it is read anyway"
            );
            match std::fs::read(tree.record()) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(format!("{}: {e}", tree.record().display())),
            }
        }
        other => other,
    }
}

#[cfg(windows)]
fn read_record_checked(tree: &MachineTree) -> Result<Option<Vec<u8>>, String> {
    let Some(parent) = win::open(tree.parent(), win::Kind::Dir, false, false)? else {
        return Ok(None);
    };
    judge_text(tree.parent(), &parent, SWAP)?;
    let record = tree.record();
    let Some(file) = win::open(&record, win::Kind::File, true, false)? else {
        return Ok(None);
    };
    judge_text(&record, &file, WRITE_LIKE)?;
    win::read_to_end(&file.file, &record, 64 * 1024).map(Some)
}

#[cfg(windows)]
fn judge_text(path: &Path, entry: &win::Entry, counts: u32) -> Result<(), String> {
    judge(path, entry, counts).map_err(|refusal| match refusal {
        Refusal::NotPrivate(why) => why,
        Refusal::Absent => format!("{} is not there", path.display()),
    })
}

/// Read `path` whole (at most `max_len` bytes) when it is a plain file owned by
/// SYSTEM or Administrators that no other account may change, through the
/// handle it was checked on: the source of a save's `.prev` rotation.
/// `Ok(None)` when it is not there.
#[cfg(windows)]
pub fn read_checked(path: &Path, max_len: u64) -> Result<Option<Vec<u8>>, String> {
    let Some(file) = win::open(path, win::Kind::File, true, false)? else {
        return Ok(None);
    };
    judge_text(path, &file, WRITE_LIKE)?;
    win::read_to_end(&file.file, path, max_len).map(Some)
}

/// W: give a file this process just made ([`create_fresh`]) Administrators as
/// its owner and a protected DACL of SYSTEM and Administrators alone, through
/// its handle, before it takes its name. One call, so the two land together or
/// not at all (a file has nothing below it to hand a DACL down to). `Err` when
/// this process may not (it is not SYSTEM or an elevated administrator): the
/// file then keeps what its folder hands down, its writer can still rename it
/// into place, and the next [`repair`] does the rest.
#[cfg(windows)]
pub fn seal_new_file(file: &std::fs::File) -> std::io::Result<()> {
    win::set_sd(file, true, Some((&sealed_aces(0), true)))
}

/// #3737 — a folder held open by its own handle, never through a link at its
/// name, and the files in it opened below that handle: what was checked on the
/// folder holds for every file opened in it, whatever happens to the folder's
/// name meanwhile (a move, a junction in its place). Closed on drop.
#[cfg(windows)]
pub struct HeldFolder {
    entry: win::Entry,
    path: PathBuf,
}

/// What a file of a [`HeldFolder`] is opened for. Either way its owner, DACL
/// and attributes can be read through the handle.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenFor {
    /// Its content.
    Read,
    /// Deleting it, through this handle.
    Delete,
}

/// A file of a [`HeldFolder`], opened below the folder's handle, or the
/// machine config an elevated writer folds an enrollment into, opened by its
/// path and never through a link ([`open_config`]). Closed on drop.
#[cfg(windows)]
pub struct HeldFile {
    file: std::fs::File,
    path: PathBuf,
}

#[cfg(windows)]
impl HeldFolder {
    /// Open `dir` itself (`FILE_FLAG_OPEN_REPARSE_POINT`, with
    /// `FILE_FLAG_BACKUP_SEMANTICS` to open a folder at all). `Ok(None)`: it is
    /// not there. `Err`: it is a link (a junction or a symbolic link), or not a
    /// folder, or it could not be opened.
    pub fn open(dir: &Path) -> Result<Option<Self>, String> {
        Ok(
            win::open(dir, win::Kind::Dir, false, false)?.map(|entry| Self {
                entry,
                path: dir.to_path_buf(),
            }),
        )
    }

    /// The folder's owner and DACL, read through its handle.
    pub fn security(&self) -> Result<Sd, String> {
        win::read_sd(&self.entry.file)
            .map_err(|e| format!("{}: reading its security: {e}", self.path.display()))
    }

    /// The file `name` in this folder, opened below the folder's handle, so
    /// the folder's name is not looked up again, and never through a link: a
    /// file that is a junction or a symbolic link, or is a folder, is an
    /// `Err`. `Ok(None)`: there is no such file.
    pub fn file(&self, name: &str, open_for: OpenFor) -> Result<Option<HeldFile>, String> {
        #[cfg(any(test, feature = "test-fixtures"))]
        test_support::run_between();
        let path = self.path.join(name);
        Ok(
            win::open_below(&self.entry.file, name, &path, open_for == OpenFor::Delete)?
                .map(|file| HeldFile { file, path }),
        )
    }
}

#[cfg(windows)]
impl HeldFile {
    /// The file's owner and DACL, read through its handle.
    pub fn security(&self) -> Result<Sd, String> {
        win::read_sd(&self.file)
            .map_err(|e| format!("{}: reading its security: {e}", self.path.display()))
    }

    /// The file's content as text, through this handle, when it is at most
    /// `max_len` bytes. Opened [`OpenFor::Read`]. `what` names it in errors.
    pub fn read_text(&self, what: &str, max_len: u64) -> Result<String, String> {
        let len = self
            .file
            .metadata()
            .map_err(|e| format!("{}: {e}", self.path.display()))?
            .len();
        if len > max_len {
            return Err(format!("{what} is too large to be one"));
        }
        let bytes = win::read_to_end(&self.file, &self.path, max_len)?;
        String::from_utf8(bytes).map_err(|e| format!("reading {what}: {e}"))
    }

    /// The file's content, through this handle. `Ok(None)` when it is larger
    /// than `max_len` bytes, and nothing is read. Opened [`OpenFor::Read`].
    pub fn read_bytes(&self, max_len: u64) -> Result<Option<Vec<u8>>, String> {
        let len = self
            .file
            .metadata()
            .map_err(|e| format!("{}: {e}", self.path.display()))?
            .len();
        if len > max_len {
            return Ok(None);
        }
        win::read_to_end(&self.file, &self.path, max_len).map(Some)
    }

    /// FR-145 P3a — when the file was last written, read through this handle.
    pub fn modified(&self) -> Result<std::time::SystemTime, String> {
        self.file
            .metadata()
            .and_then(|meta| meta.modified())
            .map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// Delete the file through this handle (`FileDispositionInfo`), never by
    /// its name. Opened [`OpenFor::Delete`].
    pub fn delete(self) -> Result<(), String> {
        win::delete_by_handle(&self.file).map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

/// FR-94's reader, shared (it moved here from `roomlerd`'s `exec_service`),
/// by handle: a folder with no link on the way to it, owned by SYSTEM or
/// Administrators with no write-like ACE for anyone else, judged once on the
/// handle it is held by, and its files read below that handle under the same
/// rule. #3737 — the SYSTEM service's one-time copy of an anchor from its
/// first home takes only the exact owner and DACL `roomlerd anchor create` gave
/// the folder and each file, so both are kept for it.
#[cfg(windows)]
pub struct PrivateFolder {
    held: HeldFolder,
    sd: Sd,
}

/// A file [`PrivateFolder::read`] took: its text, and the owner and DACL it was
/// judged by, read through the handle the text came through.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivateFile {
    pub text: String,
    pub sd: Sd,
}

#[cfg(windows)]
impl PrivateFolder {
    /// `dir`, held open and judged. `Ok(None)`: it is not there. `Err`: a link
    /// on the way, or an owner or DACL that says nobody should act on what it
    /// holds. FR-145 (D6): reached from the machine's `ProgramData` by handle,
    /// each folder on the way opened below the one above it
    /// ([`HeldPath::walk`]), so no name is looked up twice.
    pub fn open(dir: &Path) -> Result<Option<Self>, String> {
        Self::open_under(&crate::appdirs::machine_program_data(), dir)
    }

    /// [`PrivateFolder::open`], with `dir` reached from `base` (a test names a
    /// base of its own). `Err` when `dir` is not below `base`.
    pub fn open_under(base: &Path, dir: &Path) -> Result<Option<Self>, String> {
        let Some(held) = held_below(base, dir)? else {
            return Ok(None);
        };
        let sd = win::read_sd(&held.entry.file)
            .map_err(|e| format!("the anchor's directory: reading its security: {e}"))?;
        verdict(&sd, WRITE_LIKE, "the anchor's directory")?;
        Ok(Some(Self { held, sd }))
    }

    /// The folder's owner and DACL, as judged.
    pub fn sd(&self) -> &Sd {
        &self.sd
    }

    /// The file `name` in this folder, read below the folder's handle when it
    /// is at most `max_len` bytes and is owned by SYSTEM or Administrators
    /// with no write-like ACE for anyone else. `Ok(None)`: it is not there.
    /// `what` names it in errors.
    pub fn read(
        &self,
        name: &str,
        what: &str,
        max_len: u64,
    ) -> Result<Option<PrivateFile>, String> {
        let Some(file) = self.held.file(name, OpenFor::Read)? else {
            return Ok(None);
        };
        let sd =
            win::read_sd(&file.file).map_err(|e| format!("{what}: reading its security: {e}"))?;
        verdict(&sd, WRITE_LIKE, what)?;
        let text = file.read_text(what, max_len)?;
        Ok(Some(PrivateFile { text, sd }))
    }
}

/// [`PrivateFolder`] in one call: the text of the file `name` in `dir`.
/// `Ok(None)` = the folder or the file is not there.
#[cfg(windows)]
pub fn read_private(
    dir: &Path,
    name: &str,
    what: &str,
    max_len: u64,
) -> Result<Option<String>, String> {
    let Some(folder) = PrivateFolder::open(dir)? else {
        return Ok(None);
    };
    Ok(folder.read(name, what, max_len)?.map(|file| file.text))
}

/// FR-145 (D6) — the folder `dir`, held by its own handle at the end of a
/// walk from `base` ([`HeldPath::base`], then [`HeldPath::walk`]): every
/// folder on the way opened below the one above it, never through a link, its
/// final path checked. `Ok(None)`: a folder on the way, or `dir`, is not
/// there. `Err` names a link, a folder that ends elsewhere, or a `dir` not
/// below `base`.
#[cfg(windows)]
pub fn held_below(base: &Path, dir: &Path) -> Result<Option<HeldFolder>, String> {
    HeldPath::below(base, dir)
        .map(|held| held.map(HeldPath::into_folder))
        .map_err(|refused| refused.to_string())
}

/// #3737 — the owner and DACL of the object behind `handle` (`object`: its
/// kind, such as `SE_REGISTRY_KEY`), read through it, for
/// [`crate::machine_key`]. The handle must carry `READ_CONTROL`.
#[cfg(windows)]
pub(crate) fn security_of(
    handle: windows_sys::Win32::Foundation::HANDLE,
    object: windows_sys::Win32::Security::Authorization::SE_OBJECT_TYPE,
) -> std::io::Result<Sd> {
    win::read_sd_of(handle, object)
}

/// The handle-level Windows calls: open an entry itself, read and write its
/// owner and DACL, and look up whether an owner is an administrator.
#[cfg(windows)]
mod win {
    use std::collections::HashMap;
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::os::windows::io::AsRawHandle as _;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{GENERIC_READ, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authentication::Identity::{
        LSA_OBJECT_ATTRIBUTES, LsaClose, LsaFreeMemory, LsaOpenPolicy, LsaQueryInformationPolicy,
        POLICY_ACCOUNT_DOMAIN_INFO, POLICY_VIEW_LOCAL_INFORMATION, PolicyAccountDomainInformation,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
        ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
        GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SE_OBJECT_TYPE, SetSecurityInfo,
    };
    use windows_sys::Win32::Security::{
        ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION,
        GetAce, GetAclInformation, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
        GetSecurityDescriptorOwner, LookupAccountNameW, LookupAccountSidW,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, SE_DACL_AUTO_INHERIT_REQ, SE_DACL_AUTO_INHERITED, SE_DACL_PROTECTED, SID_NAME_USE,
        SetKernelObjectSecurity, SetSecurityDescriptorControl, SidTypeUser,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        READ_CONTROL,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };

    use super::{ACE_ALLOW, ACE_DENY, Ace, INHERIT_ONLY, Sd, map_generic};

    const WRITE_DAC: u32 = 0x4_0000;
    const WRITE_OWNER: u32 = 0x8_0000;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Kind {
        Dir,
        File,
    }

    /// An entry opened by [`open`]. `writable`: the handle may change its
    /// owner and DACL.
    pub(super) struct Entry {
        pub(super) file: std::fs::File,
        pub(super) writable: bool,
    }

    /// Open `path` itself, never what a junction or a symbolic link leads to
    /// (`FILE_FLAG_OPEN_REPARSE_POINT`). `Ok(None)`: it is not there. A link,
    /// or an entry of the other kind, is an `Err` naming it. `read_data` adds
    /// the right to read its content through this handle; `write` asks for
    /// `WRITE_DAC` and `WRITE_OWNER` too, and does without them when this
    /// process may not have them. `FILE_FLAG_BACKUP_SEMANTICS` opens a folder
    /// at all; the daemon never enables the privilege that would let it
    /// override a DACL with it.
    pub(super) fn open(
        path: &Path,
        kind: Kind,
        read_data: bool,
        write: bool,
    ) -> Result<Option<Entry>, String> {
        open_as(path, kind, read_data, write).map_err(|not| match not {
            NotOpened::Failed(_, why) | NotOpened::NotPlain(why) => why,
        })
    }

    /// Why [`open_as`] opened nothing. Each reason names the path, in the
    /// words [`open`] gives it.
    pub(super) enum NotOpened {
        /// The open failed, with the kind of the OS error.
        Failed(std::io::ErrorKind, String),
        /// It opened a link (a junction or a symbolic link), or an entry of the
        /// other kind.
        NotPlain(String),
    }

    /// [`open`], with an OS error's kind kept apart from the refusal of a
    /// link or of an entry of the other kind ([`NotOpened`]).
    pub(super) fn open_as(
        path: &Path,
        kind: Kind,
        read_data: bool,
        write: bool,
    ) -> Result<Option<Entry>, NotOpened> {
        #[cfg(test)]
        super::test_support::count_open(path, write);
        let base = READ_CONTROL | if read_data { GENERIC_READ } else { 0 };
        let attempt = |access: u32| {
            std::fs::OpenOptions::new()
                .access_mode(access)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
        };
        let failed =
            |e: std::io::Error| NotOpened::Failed(e.kind(), format!("{}: {e}", path.display()));
        let (file, writable) = match write.then(|| attempt(base | WRITE_DAC | WRITE_OWNER)) {
            Some(Ok(file)) => (file, true),
            _ => match attempt(base) {
                Ok(file) => (file, false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(failed(e)),
            },
        };
        judged_kind(path, &file, kind)?;
        Ok(Some(Entry { file, writable }))
    }

    /// The entry behind `file`, opened as itself, is a plain `kind` and not a
    /// link: in [`open`]'s words, naming `path`.
    pub(super) fn judged_kind(
        path: &Path,
        file: &std::fs::File,
        kind: Kind,
    ) -> Result<(), NotOpened> {
        let meta = file
            .metadata()
            .map_err(|e| NotOpened::Failed(e.kind(), format!("{}: {e}", path.display())))?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(NotOpened::NotPlain(a_link(path, kind)));
        }
        if meta.is_dir() != (kind == Kind::Dir) {
            return Err(NotOpened::NotPlain(format!(
                "{} is not a plain {}",
                path.display(),
                noun(kind)
            )));
        }
        Ok(())
    }

    /// `path` is a link (a junction or a symbolic link) where a plain `kind`
    /// was asked for, in [`open`]'s words.
    pub(super) fn a_link(path: &Path, kind: Kind) -> String {
        format!(
            "{} is a link (a junction or a symbolic link), not a plain {}",
            path.display(),
            noun(kind)
        )
    }

    fn noun(kind: Kind) -> &'static str {
        match kind {
            Kind::Dir => "folder",
            Kind::File => "file",
        }
    }

    /// Read at most `max_len` bytes of `file`, opened with `read_data`.
    pub(super) fn read_to_end(
        file: &std::fs::File,
        path: &Path,
        max_len: u64,
    ) -> Result<Vec<u8>, String> {
        use std::io::Read as _;
        let len = file
            .metadata()
            .map_err(|e| format!("{}: {e}", path.display()))?
            .len();
        if len > max_len {
            return Err(format!("{} is too large", path.display()));
        }
        let mut bytes = Vec::new();
        file.take(max_len)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        Ok(bytes)
    }

    /// #3737 — the file `name` in the folder behind `dir`, opened below that
    /// handle (`NtOpenFile` with the folder as its root, so the folder's name
    /// is never looked up again), never through a link
    /// (`FILE_OPEN_REPARSE_POINT`, and a reparse point is refused) and never a
    /// folder (`FILE_NON_DIRECTORY_FILE`). `delete`: with `DELETE`, to delete
    /// it through this handle; otherwise with the right to read its content.
    /// Either way with its owner, DACL and attributes. `Ok(None)`: there is no
    /// such file. `path` names it in errors.
    pub(super) fn open_below(
        dir: &std::fs::File,
        name: &str,
        path: &Path,
        delete: bool,
    ) -> Result<Option<std::fs::File>, String> {
        use std::os::windows::io::{FromRawHandle as _, RawHandle};
        use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
        use windows_sys::Wdk::Storage::FileSystem::{
            FILE_NON_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
            NtOpenFile,
        };
        use windows_sys::Win32::Foundation::{
            RtlNtStatusToDosError, STATUS_FILE_IS_A_DIRECTORY, STATUS_OBJECT_NAME_NOT_FOUND,
            UNICODE_STRING,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, SYNCHRONIZE,
        };
        use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
        /// Names are matched as Windows matches a path: without regard to case.
        const OBJ_CASE_INSENSITIVE: u32 = 0x40;

        if name.is_empty() || name == "." || name == ".." || name.contains(['\\', '/', ':']) {
            return Err(format!("{name:?} is not the name of a file in a folder"));
        }
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        let bytes = u16::try_from(wide.len() * 2)
            .map_err(|_| format!("{name:?} is too long to be a file name"))?;
        let object_name = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: wide.as_mut_ptr(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: dir.as_raw_handle() as HANDLE,
            ObjectName: &object_name,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: std::ptr::null(),
            SecurityQualityOfService: std::ptr::null(),
        };
        let access = READ_CONTROL
            | FILE_READ_ATTRIBUTES
            | SYNCHRONIZE
            | if delete { DELETE } else { FILE_READ_DATA };
        let mut handle: HANDLE = std::ptr::null_mut();
        // SAFETY: a plain-data struct the call fills in; all zeroes is a valid
        // value of it.
        let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        // SAFETY: `attributes` points at `object_name`, which points into
        // `wide`; both outlive the call. `dir` is a live folder handle. The
        // handle written to `handle` is owned by the `File` made below.
        let status = unsafe {
            NtOpenFile(
                &mut handle,
                access,
                &attributes,
                &mut io,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            )
        };
        if status == STATUS_OBJECT_NAME_NOT_FOUND {
            return Ok(None);
        }
        if status == STATUS_FILE_IS_A_DIRECTORY {
            return Err(format!("{} is a folder, not a plain file", path.display()));
        }
        if status < 0 {
            // SAFETY: a pure conversion of a status code.
            let code = unsafe { RtlNtStatusToDosError(status) };
            return Err(format!(
                "{}: {}",
                path.display(),
                std::io::Error::from_raw_os_error(code as i32)
            ));
        }
        // SAFETY: the handle NtOpenFile just gave this process, opened for
        // synchronous I/O; the `File` closes it, once.
        let file = unsafe { std::fs::File::from_raw_handle(handle as RawHandle) };
        let meta = file
            .metadata()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!(
                "{} is a link (a junction or a symbolic link), not a plain file",
                path.display()
            ));
        }
        if meta.is_dir() {
            return Err(format!("{} is a folder, not a plain file", path.display()));
        }
        Ok(Some(file))
    }

    /// #3737 — delete the file behind `file`, opened with `DELETE`, through its
    /// handle (`FileDispositionInfo`): the name it goes from is the one the
    /// handle was opened by, never one looked up again.
    pub(super) fn delete_by_handle(file: &std::fs::File) -> std::io::Result<()> {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        };
        let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        // SAFETY: a live handle opened with DELETE; `info` is the struct the
        // class names, alive across the call.
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle() as HANDLE,
                FileDispositionInfo,
                (&raw const info).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn sid_string(sid: PSID) -> std::io::Result<String> {
        let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: a SID inside a descriptor or buffer that outlives the call;
        // on success `text` is LocalAlloc'd, freed here.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the NUL-terminated string the call above wrote.
        let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        // SAFETY: `len` units were just read from `text`.
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
        // SAFETY: allocated by ConvertSidToStringSidW, freed once.
        unsafe { LocalFree(text as _) };
        Ok(s)
    }

    /// FR-145 P3b-3 — the SID `text` names, in full (`S-1-…`): `text` is a SID
    /// string or one of SDDL's aliases for one (`BA`, `SY`, `LA`, …), each
    /// turned by the system (`ConvertStringSidToSidW`, then
    /// `ConvertSidToStringSidW`). `None` for text that names no SID. The
    /// tests' helpers (`test_support::sid`) read accounts through it.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub(super) fn sid_in_full(text: &str) -> Option<String> {
        let wide_sid = wide(text);
        let mut psid: PSID = std::ptr::null_mut();
        // SAFETY: a NUL-terminated string; on success `psid` is LocalAlloc'd,
        // freed below.
        if unsafe { ConvertStringSidToSidW(wide_sid.as_ptr(), &mut psid) } == 0 {
            return None;
        }
        let full = sid_string(psid).ok();
        // SAFETY: allocated by ConvertStringSidToSidW, freed once.
        unsafe { LocalFree(psid as _) };
        full
    }

    /// FR-145 P3b-3 — whether `a` and `b`, each a SID string or an SDDL alias,
    /// name one SID: compared as SIDs, never as spellings. `false` where
    /// either names none.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub(super) fn same_sid(a: &str, b: &str) -> bool {
        matches!((sid_in_full(a), sid_in_full(b)), (Some(a), Some(b)) if a == b)
    }

    /// The owner and DACL of the entry behind `file`, read through its handle.
    pub(super) fn read_sd(file: &std::fs::File) -> std::io::Result<Sd> {
        read_sd_of(file.as_raw_handle() as HANDLE, SE_FILE_OBJECT)
    }

    /// The owner and DACL of the object behind `handle`, read through it:
    /// `object` names its kind (a file's, or #3737's registry key's,
    /// `SE_REGISTRY_KEY`). The handle must carry `READ_CONTROL`.
    pub(super) fn read_sd_of(handle: HANDLE, object: SE_OBJECT_TYPE) -> std::io::Result<Sd> {
        read_sd_with(handle, object, |_| Ok(())).map(|(sd, ())| sd)
    }

    /// [`read_sd`], with the DACL in SDDL as the system gives it (each
    /// inherited entry marked, and its protection), from the same read: what
    /// [`set_own`] writes back.
    pub(super) fn read_found(file: &std::fs::File) -> std::io::Result<(Sd, String)> {
        read_sd_with(file.as_raw_handle() as HANDLE, SE_FILE_OBJECT, |sd| {
            sddl_of(sd, DACL_SECURITY_INFORMATION)
        })
    }

    /// `info` of the descriptor `sd`, in SDDL.
    fn sddl_of(sd: PSECURITY_DESCRIPTOR, info: u32) -> std::io::Result<String> {
        let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: a valid descriptor; `text` receives a LocalAlloc'd string,
        // freed below; the length out-param is optional.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                info,
                &mut text,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the NUL-terminated string the call above wrote.
        let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        // SAFETY: `len` units were just read from `text`.
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
        // SAFETY: LocalAlloc'd by the call above, freed once.
        unsafe { LocalFree(text as _) };
        Ok(s)
    }

    /// [`read_sd_of`], and what `also` makes of the same descriptor before it
    /// is freed.
    fn read_sd_with<T>(
        handle: HANDLE,
        object: SE_OBJECT_TYPE,
        also: impl FnOnce(PSECURITY_DESCRIPTOR) -> std::io::Result<T>,
    ) -> std::io::Result<(Sd, T)> {
        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: a live handle opened with READ_CONTROL; `owner` and `dacl`
        // point into `sd`, a LocalAlloc'd descriptor freed below.
        let rc = unsafe {
            GetSecurityInfo(
                handle,
                object,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        let read = (|| {
            let owner = sid_string(owner)?;
            let mut control = 0u16;
            let mut revision = 0u32;
            // SAFETY: the descriptor read above.
            if unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let protected = control & SE_DACL_PROTECTED != 0;
            if dacl.is_null() {
                return Ok(Sd {
                    owner,
                    protected,
                    dacl: None,
                });
            }
            let mut info = ACL_SIZE_INFORMATION {
                AceCount: 0,
                AclBytesInUse: 0,
                AclBytesFree: 0,
            };
            // SAFETY: `dacl` is an ACL inside `sd`; `info` is sized for the class.
            let ok = unsafe {
                GetAclInformation(
                    dacl,
                    (&raw mut info).cast(),
                    std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut aces = Vec::with_capacity(info.AceCount as usize);
            for i in 0..info.AceCount {
                let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
                // SAFETY: `i` < AceCount; `ace` points into the ACL.
                if unsafe { GetAce(dacl, i, &mut ace) } == 0 || ace.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                // SAFETY: every ACE starts with an ACE_HEADER.
                let header = unsafe { std::ptr::read_unaligned(ace as *const ACE_HEADER) };
                // An allow or a deny ACE is the header (4 bytes), the mask (4),
                // then the SID. Any other kind is told apart by its type alone.
                let (mask, sid) = if header.AceType == ACE_ALLOW || header.AceType == ACE_DENY {
                    // SAFETY: the type says this is the layout, and GetAce hands
                    // back an ACE that lies whole inside the ACL.
                    let mask = unsafe {
                        std::ptr::read_unaligned((ace as *const u8).add(4) as *const u32)
                    };
                    // SAFETY: the SID starts 8 bytes in, inside the ACE.
                    (
                        mask,
                        sid_string(unsafe { (ace as *mut u8).add(8) } as PSID)?,
                    )
                } else {
                    (0, String::new())
                };
                aces.push(Ace {
                    kind: header.AceType,
                    flags: header.AceFlags,
                    mask,
                    sid,
                });
            }
            Ok(Sd {
                owner,
                protected,
                dacl: Some(aces),
            })
        })()
        .and_then(|read| also(sd).map(|more| (read, more)));
        // SAFETY: the descriptor GetSecurityInfo allocated, freed once.
        unsafe { LocalFree(sd as _) };
        read
    }

    /// A security descriptor made from SDDL, freed on drop.
    pub(super) struct Descriptor(pub(super) PSECURITY_DESCRIPTOR);

    impl Descriptor {
        pub(super) fn from_sddl(sddl: &str) -> std::io::Result<Self> {
            let wide: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: a NUL-terminated string; `sd` receives a LocalAlloc'd
            // descriptor, freed in Drop; the size out-param is optional.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self(sd))
        }
    }

    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: the one descriptor ConvertStringSecurityDescriptor… made.
            unsafe { LocalFree(self.0 as _) };
        }
    }

    /// FR-145 P3b-3 — a descriptor for an access check of an entry whose
    /// owner is `owner` and whose DACL is `aces` (`held::the_look_may_open`):
    /// that owner, the same SID as its group (the check needs one, and reads
    /// none for a file), and, in their order, the DACL's allows and denies
    /// that apply to the entry itself, each with its generic rights mapped to
    /// the file rights they stand for ([`super::map_generic`]). An
    /// inherit-only entry is left out: it does not apply to the entry. An
    /// entry of any other kind is an `Err`.
    pub(super) fn descriptor_of(
        owner: &str,
        protected: bool,
        aces: &[Ace],
    ) -> std::io::Result<Descriptor> {
        let mut sddl = format!("O:{owner}G:{owner}D:{}", if protected { "P" } else { "" });
        for ace in aces.iter().filter(|ace| ace.flags & INHERIT_ONLY == 0) {
            sddl.push_str(&ace_sddl(&Ace {
                mask: map_generic(ace.mask),
                ..ace.clone()
            })?);
        }
        Descriptor::from_sddl(&sddl)
    }

    /// One explicit ACE in SDDL. An inherited ACE is never written: the
    /// system adds those back from the parent.
    fn ace_sddl(ace: &Ace) -> std::io::Result<String> {
        let kind = match ace.kind {
            ACE_ALLOW => "A",
            ACE_DENY => "D",
            other => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("an ACE of type {other} cannot be written back"),
                ));
            }
        };
        let mut flags = String::new();
        for (bit, word) in [(0x1, "OI"), (0x2, "CI"), (0x4, "NP"), (0x8, "IO")] {
            if ace.flags & bit != 0 {
                flags.push_str(word);
            }
        }
        Ok(format!("({kind};{flags};0x{:x};;;{})", ace.mask, ace.sid))
    }

    /// Write the entry behind `file`, through its handle: `dacl` (protected
    /// or inheriting, the second half) when given, then Administrators as its
    /// owner when `take`. On a folder the system hands the new inheritable
    /// ACEs down to what it holds, and never follows a link below it.
    ///
    /// ⚠️ On a folder, two calls, the DACL first. With the owner in the same
    /// call, the hand-down stopped at each entry below that another account
    /// owns, when the process held the privileges that override a DACL
    /// disabled, as the service does (measured: such a child kept every ACE it
    /// had inherited before). The DACL alone reaches them. The DACL never
    /// leaves SYSTEM or Administrators out, so taking the owner after it is
    /// still allowed. A file has nothing below it: one call, both or neither.
    pub(super) fn write_sd(
        file: &std::fs::File,
        take: bool,
        dacl: Option<(&[Ace], bool)>,
    ) -> std::io::Result<()> {
        if take && dacl.is_some() && file.metadata()?.is_dir() {
            set_sd(file, false, dacl)?;
            return set_sd(file, true, None);
        }
        set_sd(file, take, dacl)
    }

    /// [`set_sd`]'s descriptor in SDDL: Administrators as the owner when
    /// `take`, and `dacl`.
    fn sd_sddl(take: bool, dacl: Option<(&[Ace], bool)>) -> std::io::Result<String> {
        let mut sddl = String::new();
        if take {
            sddl.push_str("O:BA");
        }
        if let Some((aces, protected)) = dacl {
            sddl.push_str(if protected { "D:P" } else { "D:" });
            for ace in aces {
                sddl.push_str(&ace_sddl(ace)?);
            }
        }
        Ok(sddl)
    }

    /// #4488 — whether [`set_sd`] can write `dacl`: its descriptor is made as
    /// that call makes it, and nothing is written.
    pub(super) fn can_write(dacl: &[Ace], protected: bool) -> std::io::Result<()> {
        Descriptor::from_sddl(&sd_sddl(false, Some((dacl, protected)))?).map(drop)
    }

    /// [`write_sd`]'s one call: the owner (when `take`) and `dacl` together,
    /// both or neither.
    pub(super) fn set_sd(
        file: &std::fs::File,
        take: bool,
        dacl: Option<(&[Ace], bool)>,
    ) -> std::io::Result<()> {
        let sd = Descriptor::from_sddl(&sd_sddl(take, dacl)?)?;
        let mut info = 0;
        let mut owner: PSID = std::ptr::null_mut();
        let mut acl: *mut ACL = std::ptr::null_mut();
        let mut present = 0;
        let mut defaulted = 0;
        if take {
            // SAFETY: the descriptor made above; `owner` points into it.
            if unsafe { GetSecurityDescriptorOwner(sd.0, &mut owner, &mut defaulted) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            info |= OWNER_SECURITY_INFORMATION;
        }
        if let Some((_, protected)) = dacl {
            // SAFETY: the descriptor made above; `acl` points into it.
            if unsafe { GetSecurityDescriptorDacl(sd.0, &mut present, &mut acl, &mut defaulted) }
                == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            info |= DACL_SECURITY_INFORMATION
                | if protected {
                    PROTECTED_DACL_SECURITY_INFORMATION
                } else {
                    UNPROTECTED_DACL_SECURITY_INFORMATION
                };
        }
        // SAFETY: a live handle opened with WRITE_DAC and WRITE_OWNER; `owner`
        // and `acl` point into `sd`, alive until the end of this function.
        let rc = unsafe {
            SetSecurityInfo(
                file.as_raw_handle() as HANDLE,
                SE_FILE_OBJECT,
                info,
                owner,
                std::ptr::null_mut(),
                acl,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        Ok(())
    }

    /// Set the DACL in `dacl` (SDDL, `D:…`; `protected` or inheriting) on the
    /// entry behind `file`, through its handle and on that entry alone
    /// (`SetKernelObjectSecurity`): every entry is kept as given, inherited
    /// marks included, and so is a DACL's mark that it is auto-inherited
    /// (`AI`); nothing below it changes. The owner is never written. A DACL
    /// that is not protected is set exactly as given on an entry whose DACL is
    /// still the protected one this save set.
    pub(super) fn set_own(
        file: &std::fs::File,
        dacl: &str,
        protected: bool,
    ) -> std::io::Result<()> {
        let sd = Descriptor::from_sddl(dacl)?;
        // The `AI` mark is kept only when the write asks for it.
        let (mut control, mut revision) = (0u16, 0u32);
        // SAFETY: a valid descriptor; both out-params are live.
        if unsafe { GetSecurityDescriptorControl(sd.0, &mut control, &mut revision) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if control & SE_DACL_AUTO_INHERITED != 0
            // SAFETY: a valid descriptor this function owns.
            && unsafe {
                SetSecurityDescriptorControl(
                    sd.0,
                    SE_DACL_AUTO_INHERIT_REQ,
                    SE_DACL_AUTO_INHERIT_REQ,
                )
            } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let info = DACL_SECURITY_INFORMATION
            | if protected {
                PROTECTED_DACL_SECURITY_INFORMATION
            } else {
                UNPROTECTED_DACL_SECURITY_INFORMATION
            };
        // SAFETY: a live handle opened with WRITE_DAC; `sd` is a valid
        // descriptor, alive across the call.
        if unsafe { SetKernelObjectSecurity(file.as_raw_handle() as HANDLE, info, sd.0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Who owns an entry, as R treats it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Owner {
        /// SYSTEM or the Administrators group.
        Trusted,
        /// A member of the computer's Administrators group, as its own account
        /// database reads (`look_up`).
        Admin,
        /// Anyone else, and any account whose membership cannot be read.
        Other,
    }

    /// #3666 — TrustedInstaller is an administrator, with no lookup: no
    /// person signs in as it.
    pub(super) fn classify(sid: &str) -> Owner {
        if super::trusted(sid) {
            Owner::Trusted
        } else if sid == super::TRUSTED_INSTALLER || is_admin(sid) {
            Owner::Admin
        } else {
            Owner::Other
        }
    }

    /// #3666 — the `administrator` question of [`super::closed_as_found`]:
    /// SYSTEM, the Administrators group, TrustedInstaller, or a member of the
    /// group as this computer's own account database reads it.
    pub(super) fn is_administrator(sid: &str) -> bool {
        classify(sid) != Owner::Other
    }

    /// Whether `sid` is an account of this computer in its Administrators
    /// group. Kept a minute per SID: the host asks at every tick while it
    /// waits, and a membership changes rarely.
    fn is_admin(sid: &str) -> bool {
        static SEEN: OnceLock<Mutex<HashMap<String, (Instant, bool)>>> = OnceLock::new();
        const KEEP: Duration = Duration::from_secs(60);
        let seen = SEEN.get_or_init(Default::default);
        if let Some((at, yes)) = seen.lock().unwrap_or_else(|e| e.into_inner()).get(sid)
            && at.elapsed() < KEEP
        {
            return *yes;
        }
        let yes = look_up(sid).unwrap_or(false);
        seen.lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(sid.to_string(), (Instant::now(), yes));
        yes
    }

    /// `Some(true)` only when the computer's own account database says so,
    /// read locally and never from a domain controller:
    /// - an account of this computer is a member of the Administrators group,
    ///   directly or through another group (`NetUserGetLocalGroups`,
    ///   `LG_INCLUDE_INDIRECT`);
    /// - any other account (a domain's) only when the group names its SID
    ///   directly (`NetLocalGroupGetMembers`, level 0). Its membership through
    ///   the domain's own groups is never looked up, so such an account reads
    ///   as no administrator here.
    fn look_up(sid: &str) -> Option<bool> {
        if machine_domain().is_some_and(|domain| super::is_local_account(sid, domain))
            && let Some(account) = account_name(sid)
            && let Some(groups) = local_groups(&account)
            && groups
                .iter()
                .any(|group| sid_of(group).as_deref() == Some(super::ADMINISTRATORS))
        {
            return Some(true);
        }
        administrators().map(|members| members.iter().any(|member| member == sid))
    }

    /// The SIDs the Administrators group names directly, from this computer's
    /// account database. Level 0 answers SIDs only, so nothing is translated
    /// through a domain controller.
    pub(super) fn administrators() -> Option<Vec<String>> {
        const MAX_PREFERRED_LENGTH: u32 = u32::MAX;
        let api = net_api()?;
        let group = wide(&group_name(super::ADMINISTRATORS)?);
        let mut buf: *mut u8 = std::ptr::null_mut();
        let mut read = 0u32;
        let mut total = 0u32;
        // SAFETY: NULL names this computer; level 0 fills `buf` with an array
        // of LOCALGROUP_MEMBERS_INFO_0 (one SID pointer each), freed below;
        // no resume handle, so one call answers all of them.
        let rc = unsafe {
            (api.members)(
                std::ptr::null(),
                group.as_ptr(),
                0,
                &mut buf,
                MAX_PREFERRED_LENGTH,
                &mut read,
                &mut total,
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            if !buf.is_null() {
                // SAFETY: allocated by the call above.
                unsafe { (api.free)(buf.cast()) };
            }
            return None;
        }
        let mut members = Vec::with_capacity(read as usize);
        for i in 0..read as usize {
            // SAFETY: `read` entries of one SID pointer each.
            let sid = unsafe { *(buf as *const PSID).add(i) };
            if let Ok(text) = sid_string(sid) {
                members.push(text);
            }
        }
        if !buf.is_null() {
            // SAFETY: allocated by the call above, freed once.
            unsafe { (api.free)(buf.cast()) };
        }
        Some(members)
    }

    /// The name of a well-known group on this computer (localized: German
    /// Windows calls the Administrators group "Administratoren").
    fn group_name(sid: &str) -> Option<String> {
        let wide_sid = wide(sid);
        let mut psid: PSID = std::ptr::null_mut();
        // SAFETY: a NUL-terminated string; `psid` is LocalAlloc'd, freed below.
        if unsafe { ConvertStringSidToSidW(wide_sid.as_ptr(), &mut psid) } == 0 {
            return None;
        }
        let mut name = vec![0u16; 256];
        let mut domain = vec![0u16; 256];
        let mut name_len = name.len() as u32;
        let mut domain_len = domain.len() as u32;
        let mut kind: SID_NAME_USE = 0;
        // SAFETY: a valid SID; both buffers hold the lengths given.
        let ok = unsafe {
            LookupAccountSidW(
                std::ptr::null(),
                psid,
                name.as_mut_ptr(),
                &mut name_len,
                domain.as_mut_ptr(),
                &mut domain_len,
                &mut kind,
            )
        };
        // SAFETY: allocated by ConvertStringSidToSidW, freed once.
        unsafe { LocalFree(psid as _) };
        (ok != 0).then(|| from_wide(&name))
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    fn from_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    /// This computer's account domain SID, from the local security policy.
    fn machine_domain() -> Option<&'static str> {
        static DOMAIN: OnceLock<Option<String>> = OnceLock::new();
        DOMAIN
            .get_or_init(|| {
                // SAFETY: a zeroed LSA_OBJECT_ATTRIBUTES is what LsaOpenPolicy
                // documents for the local system.
                let attributes = LSA_OBJECT_ATTRIBUTES {
                    Length: std::mem::size_of::<LSA_OBJECT_ATTRIBUTES>() as u32,
                    ..unsafe { std::mem::zeroed() }
                };
                let mut policy = 0isize;
                // SAFETY: NULL names the local system; the out-param is written
                // on success, closed below.
                let status = unsafe {
                    LsaOpenPolicy(
                        std::ptr::null(),
                        &attributes,
                        POLICY_VIEW_LOCAL_INFORMATION as u32,
                        &mut policy,
                    )
                };
                if status != 0 {
                    return None;
                }
                let mut info: *mut core::ffi::c_void = std::ptr::null_mut();
                // SAFETY: a policy handle opened above; `info` receives an
                // LSA-allocated POLICY_ACCOUNT_DOMAIN_INFO, freed below.
                let status = unsafe {
                    LsaQueryInformationPolicy(policy, PolicyAccountDomainInformation, &mut info)
                };
                let sid = if status == 0 && !info.is_null() {
                    // SAFETY: the class asked for says this is the layout.
                    let domain = unsafe { &*(info as *const POLICY_ACCOUNT_DOMAIN_INFO) };
                    let sid = sid_string(domain.DomainSid).ok();
                    // SAFETY: allocated by LsaQueryInformationPolicy, freed once.
                    unsafe { LsaFreeMemory(info) };
                    sid
                } else {
                    None
                };
                // SAFETY: opened above, closed once.
                unsafe { LsaClose(policy) };
                sid
            })
            .as_deref()
    }

    /// `DOMAIN\name` of a user account, from this computer.
    fn account_name(sid: &str) -> Option<String> {
        let wide_sid = wide(sid);
        let mut psid: PSID = std::ptr::null_mut();
        // SAFETY: a NUL-terminated string; `psid` is LocalAlloc'd, freed below.
        if unsafe { ConvertStringSidToSidW(wide_sid.as_ptr(), &mut psid) } == 0 {
            return None;
        }
        let mut name = vec![0u16; 256];
        let mut domain = vec![0u16; 256];
        let mut name_len = name.len() as u32;
        let mut domain_len = domain.len() as u32;
        let mut kind: SID_NAME_USE = 0;
        // SAFETY: a valid SID; both buffers hold the lengths given.
        let ok = unsafe {
            LookupAccountSidW(
                std::ptr::null(),
                psid,
                name.as_mut_ptr(),
                &mut name_len,
                domain.as_mut_ptr(),
                &mut domain_len,
                &mut kind,
            )
        };
        // SAFETY: allocated by ConvertStringSidToSidW, freed once.
        unsafe { LocalFree(psid as _) };
        if ok == 0 || kind != SidTypeUser {
            return None;
        }
        Some(format!("{}\\{}", from_wide(&domain), from_wide(&name)))
    }

    /// The SID of an account or group name, from this computer.
    fn sid_of(name: &str) -> Option<String> {
        let wide_name = wide(name);
        let mut sid = vec![0u8; 256];
        let mut sid_len = sid.len() as u32;
        let mut domain = vec![0u16; 256];
        let mut domain_len = domain.len() as u32;
        let mut kind: SID_NAME_USE = 0;
        // SAFETY: a NUL-terminated name; both buffers hold the lengths given.
        let ok = unsafe {
            LookupAccountNameW(
                std::ptr::null(),
                wide_name.as_ptr(),
                sid.as_mut_ptr().cast(),
                &mut sid_len,
                domain.as_mut_ptr(),
                &mut domain_len,
                &mut kind,
            )
        };
        if ok == 0 {
            return None;
        }
        sid_string(sid.as_mut_ptr().cast()).ok()
    }

    /// `NetUserGetLocalGroups`, `NetLocalGroupGetMembers` and
    /// `NetApiBufferFree`, from System32's
    /// netapi32 loaded at run time: the setup wizard links this crate and runs
    /// from a folder anyone may write, so a static import would let a DLL
    /// beside it answer in netapi32's place (`.claude/rules/installers.md`).
    struct NetApi {
        groups: unsafe extern "system" fn(
            *const u16,
            *const u16,
            u32,
            u32,
            *mut *mut u8,
            u32,
            *mut u32,
            *mut u32,
        ) -> u32,
        members: unsafe extern "system" fn(
            *const u16,
            *const u16,
            u32,
            *mut *mut u8,
            u32,
            *mut u32,
            *mut u32,
            *mut usize,
        ) -> u32,
        free: unsafe extern "system" fn(*const core::ffi::c_void) -> u32,
    }

    fn net_api() -> Option<&'static NetApi> {
        static API: OnceLock<Option<NetApi>> = OnceLock::new();
        API.get_or_init(|| {
            let name = wide("netapi32.dll");
            // SAFETY: a NUL-terminated name, loaded from System32 with its
            // own dependencies from there too; never freed.
            let lib = unsafe {
                LoadLibraryExW(
                    name.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if lib.is_null() {
                return None;
            }
            // SAFETY: NUL-terminated export names of the module just loaded.
            let groups = unsafe { GetProcAddress(lib, c"NetUserGetLocalGroups".as_ptr().cast()) }?;
            // SAFETY: as above.
            let members =
                unsafe { GetProcAddress(lib, c"NetLocalGroupGetMembers".as_ptr().cast()) }?;
            // SAFETY: as above.
            let free = unsafe { GetProcAddress(lib, c"NetApiBufferFree".as_ptr().cast()) }?;
            // SAFETY: the documented signatures of these three exports.
            Some(unsafe {
                NetApi {
                    groups: std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn(
                            *const u16,
                            *const u16,
                            u32,
                            u32,
                            *mut *mut u8,
                            u32,
                            *mut u32,
                            *mut u32,
                        ) -> u32,
                    >(groups),
                    members: std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn(
                            *const u16,
                            *const u16,
                            u32,
                            *mut *mut u8,
                            u32,
                            *mut u32,
                            *mut u32,
                            *mut usize,
                        ) -> u32,
                    >(members),
                    free: std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn(*const core::ffi::c_void) -> u32,
                    >(free),
                }
            })
        })
        .as_ref()
    }

    /// The names of the local groups `account` is a member of, directly or
    /// through a group (`LG_INCLUDE_INDIRECT`), from this computer's account
    /// database.
    fn local_groups(account: &str) -> Option<Vec<String>> {
        const LG_INCLUDE_INDIRECT: u32 = 1;
        const MAX_PREFERRED_LENGTH: u32 = u32::MAX;
        let api = net_api()?;
        let wide_account = wide(account);
        let mut buf: *mut u8 = std::ptr::null_mut();
        let mut read = 0u32;
        let mut total = 0u32;
        // SAFETY: NULL names this computer; level 0 fills `buf` with an array
        // of LOCALGROUP_USERS_INFO_0 (one name pointer each), freed below.
        let rc = unsafe {
            (api.groups)(
                std::ptr::null(),
                wide_account.as_ptr(),
                0,
                LG_INCLUDE_INDIRECT,
                &mut buf,
                MAX_PREFERRED_LENGTH,
                &mut read,
                &mut total,
            )
        };
        if rc != 0 {
            if !buf.is_null() {
                // SAFETY: allocated by the call above.
                unsafe { (api.free)(buf.cast()) };
            }
            return None;
        }
        let mut names = Vec::with_capacity(read as usize);
        for i in 0..read as usize {
            // SAFETY: `read` entries of one pointer each.
            let name = unsafe { *(buf as *const *const u16).add(i) };
            if name.is_null() {
                continue;
            }
            // SAFETY: a NUL-terminated name inside the buffer.
            let len = (0..).take_while(|&j| unsafe { *name.add(j) } != 0).count();
            // SAFETY: `len` units were just read.
            names.push(String::from_utf16_lossy(unsafe {
                std::slice::from_raw_parts(name, len)
            }));
        }
        if !buf.is_null() {
            // SAFETY: allocated by the call above, freed once.
            unsafe { (api.free)(buf.cast()) };
        }
        Some(names)
    }
}

/// Helpers for the tests here and in `roomlerd`: an independent read of what
/// is on disk (SDDL through `GetNamedSecurityInfoW`), `icacls`, and a tree
/// shaped like the field's.
#[cfg(all(windows, any(test, feature = "test-fixtures")))]
#[doc(hidden)]
pub mod test_support {
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};

    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };

    /// BUILTIN\Guests: an account that is neither SYSTEM nor an
    /// administrator, which `icacls` can name on every Windows.
    pub const GUESTS: &str = "S-1-5-32-546";
    /// BUILTIN\Users.
    pub const USERS: &str = "S-1-5-32-545";

    /// `path`'s owner and DACL in SDDL (`O:…D:…`), read by name.
    pub fn sddl(path: &Path) -> String {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: a NUL-terminated path; `sd` receives a LocalAlloc'd
        // descriptor, freed below; the other out-params are optional.
        let rc = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        assert_eq!(rc, 0, "reading {}'s security", path.display());
        let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: the descriptor read above; `text` is LocalAlloc'd, freed
        // below.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut text,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0, "SDDL of {}", path.display());
        // SAFETY: the NUL-terminated string the call above wrote.
        let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        // SAFETY: `len` units were just read from `text`.
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
        // SAFETY: both were LocalAlloc'd by the calls above, freed once.
        unsafe {
            LocalFree(text as _);
            LocalFree(sd as _);
        }
        s
    }

    /// The owner of an SDDL string, `BA`, `SY` or a SID.
    pub fn owner(sddl: &str) -> String {
        sddl.strip_prefix("O:")
            .and_then(|rest| rest.split("D:").next())
            .unwrap_or("")
            .to_string()
    }

    /// Whether an SDDL string's DACL is protected (`D:P…`).
    pub fn protected(sddl: &str) -> bool {
        sddl.split("D:")
            .nth(1)
            .is_some_and(|dacl| dacl.split('(').next().unwrap_or("").contains('P'))
    }

    /// The ACE strings of an SDDL string's DACL, `A;OICI;FA;;;SY` each.
    pub fn aces(sddl: &str) -> Vec<String> {
        let dacl = sddl.split("D:").nth(1).unwrap_or("");
        dacl.split('(')
            .skip(1)
            .map(|a| a.trim_end_matches(')').to_string())
            .collect()
    }

    /// FR-145 P3b-3 — the SID `text` names, in full (`S-1-…`): `text` is a
    /// SID string or one of SDDL's aliases for one (`BA`, `SY`, `LA`, `LG`,
    /// …). `None` for text that names no SID. SDDL text spells some
    /// accounts with an alias where `whoami` and a SID read through the
    /// system spell them in full, so a test compares accounts through this
    /// ([`same_account`]), never spellings.
    pub fn sid(text: &str) -> Option<String> {
        super::win::sid_in_full(text)
    }

    /// Whether `a` and `b`, each a SID string or an SDDL alias, are one
    /// account ([`sid`]).
    pub fn same_account(a: &str, b: &str) -> bool {
        super::win::same_sid(a, b)
    }

    /// Whether any ACE of `sddl` names `sid`: the account, whichever way
    /// either spells it ([`same_account`]).
    pub fn names(sddl: &str, sid: &str) -> bool {
        aces(sddl).iter().any(|a| {
            a.rsplit(';')
                .next()
                .is_some_and(|named| same_account(named, sid))
        })
    }

    /// Run `icacls <path> <args>`; whether it succeeded.
    pub fn icacls(path: &Path, args: &[&str]) -> bool {
        std::process::Command::new(crate::appdirs::system32_tool("icacls.exe"))
            .arg(path)
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    /// FR-145 P3b-3 — `path`'s own owner and DACL (`O:<sid>D:…`), read
    /// through a handle to the entry itself: a link as the link, never where
    /// it leads, as [`sddl`] reads it.
    pub fn own_sddl(path: &Path) -> String {
        use std::os::windows::fs::OpenOptionsExt as _;
        const READ_CONTROL: u32 = 0x2_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let file = std::fs::OpenOptions::new()
            .access_mode(READ_CONTROL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap_or_else(|e| panic!("opening {} itself: {e}", path.display()));
        let (sd, dacl) = super::win::read_found(&file)
            .unwrap_or_else(|e| panic!("reading {}'s own security: {e}", path.display()));
        format!("O:{}{dacl}", sd.owner)
    }

    /// Make `link` a junction to `target` (`mklink /J`, no privilege needed).
    pub fn junction(link: &Path, target: &Path) {
        let made = std::process::Command::new(crate::appdirs::system32_tool("cmd.exe"))
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("cmd runs");
        assert!(made.status.success(), "mklink /J: {made:?}");
    }

    /// This process's account SID, from `whoami`.
    pub fn me() -> String {
        let out = std::process::Command::new(crate::appdirs::system32_tool("whoami.exe"))
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .expect("whoami runs");
        let text = String::from_utf8_lossy(&out.stdout);
        text.trim()
            .rsplit(',')
            .next()
            .unwrap_or("")
            .trim_matches('"')
            .to_string()
    }

    /// The built-in Guest account of this computer (RID 501): a local
    /// account that is not an administrator. `None` when this process does
    /// not run as an account of this computer.
    pub fn local_guest() -> Option<String> {
        let me = me();
        let (domain, _rid) = me.rsplit_once('-')?;
        domain
            .starts_with("S-1-5-21-")
            .then(|| format!("{domain}-501"))
    }

    /// Whether this token may set an owner it is not (SeRestorePrivilege,
    /// which `icacls /setowner` enables for itself): an elevated one. When it
    /// may not, a test that needs it says so and stops, except in the CI lane
    /// that runs elevated on purpose, where stopping would prove nothing.
    pub fn elevated_or_skip(case: &str) -> bool {
        let probe = tempfile_dir();
        let file = probe.join("probe");
        std::fs::write(&file, b"x").expect("a probe file");
        // A few tries: many cases ask at once, each starting `icacls`, and an
        // unelevated token fails every time anyway.
        let ok = (0..3).any(|_| icacls(&file, &["/setowner", "*S-1-5-18"]));
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&probe);
        if !ok {
            assert!(
                std::env::var_os("ROOMLERD_TEST_REQUIRE_ELEVATED").is_none(),
                "this lane must run elevated for {case}"
            );
            // Loud, so a local run cannot pass for a run of the case: the
            // elevated CI lane sets ROOMLERD_TEST_REQUIRE_ELEVATED and runs it.
            eprintln!(
                "SKIPPED {case}: not elevated (this token cannot set an owner), so this \
                 test proved nothing here; run it elevated, as CI's elevated lane does"
            );
        }
        ok
    }

    /// A probe folder of this call's own: the process, the time, and a count,
    /// so two cases asking in the same instant never share (and delete) one.
    fn tempfile_dir() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "roomler-machine-tree-probe-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).expect("a probe folder");
        dir
    }

    /// A stand-in for `%ProgramData%` under `root`: not inheriting, with the
    /// entries `%ProgramData%` has (SYSTEM and Administrators full control,
    /// Users read and execute, and Users' right to add files and folders),
    /// so a folder made below it inherits as one below `%ProgramData%` does.
    pub fn program_data(root: &Path) -> PathBuf {
        let pd = root.join("ProgramData");
        std::fs::create_dir(&pd).expect("the ProgramData stand-in");
        // Set whole, not through `icacls /grant`: on CI's runner a new temp
        // folder comes with a full-control `(OI)(CI)` entry of its own for the
        // runner's account, which `/inheritance:r` keeps, and the parent made
        // below would inherit it.
        set_dacl(
            &pd,
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)(A;CI;0x116;;;BU)",
        );
        pd
    }

    /// Give `path` exactly the DACL `sddl` (`D:…`), by name.
    pub fn set_dacl(path: &Path, sddl: &str) {
        write_dacl(path, sddl, true);
    }

    /// #4488 — give `path` the entries of its own in `sddl` (`D:…`), by name,
    /// and what the folder above it hands down after them.
    pub fn set_own_entries(path: &Path, sddl: &str) {
        write_dacl(path, sddl, false);
    }

    /// FR-145 P3b-3 — give the folder `path` exactly the protected DACL
    /// `sddl` (`D:P…`), by name, on that folder alone: nothing is handed down
    /// to what it holds (`SetFileSecurityW` hands nothing down), which keeps
    /// what it inherited before. A test's stand-in for a folder above an
    /// entry whose inheritable entries changed after that entry last
    /// inherited.
    #[cfg(test)]
    pub fn set_dacl_here_alone(path: &Path, sddl: &str) {
        use windows_sys::Win32::Security::{PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW};
        let sd =
            super::win::Descriptor::from_sddl(sddl).unwrap_or_else(|e| panic!("SDDL {sddl}: {e}"));
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: a NUL-terminated path, and the descriptor made above, freed
        // when `sd` drops.
        let ok = unsafe {
            SetFileSecurityW(
                wide.as_ptr(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                sd.0,
            )
        };
        assert_ne!(
            ok,
            0,
            "{} alone: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }

    fn write_dacl(path: &Path, sddl: &str, protected: bool) {
        use windows_sys::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
        };
        use windows_sys::Win32::Security::{
            ACL, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
            UNPROTECTED_DACL_SECURITY_INFORMATION,
        };
        let wide_sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: a NUL-terminated string; `sd` is LocalAlloc'd, freed below.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide_sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0, "SDDL {sddl}");
        let mut present = 0;
        let mut defaulted = 0;
        let mut acl: *mut ACL = std::ptr::null_mut();
        // SAFETY: the descriptor made above; `acl` points into it.
        let ok = unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut acl, &mut defaulted) };
        assert_ne!(ok, 0, "the DACL of {sddl}");
        let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let protection = if protected {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        // SAFETY: a NUL-terminated path; `acl` lives in `sd` until it is freed.
        let rc = unsafe {
            SetNamedSecurityInfoW(
                wide_path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | protection,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                acl,
                std::ptr::null(),
            )
        };
        // SAFETY: allocated by ConvertStringSecurityDescriptor…, freed once.
        unsafe { LocalFree(sd as _) };
        assert_eq!(rc, 0, "setting {}'s DACL", path.display());
    }

    /// `%ProgramData%\roomler` and its machine folder, as a host with the
    /// service and no machine enrollment has them: both made below the
    /// stand-in, inheriting all they hold. The parent is given to
    /// Administrators, as Setup or the service's own start leaves it.
    pub fn waiting_tree(root: &Path) -> super::MachineTree {
        let parent = program_data(root).join("roomler");
        std::fs::create_dir(&parent).expect("the parent");
        let folder = parent.join("roomler");
        std::fs::create_dir(&folder).expect("the machine folder");
        // Inherited entries only, whatever entry of its own a new folder may
        // come with on the machine running this (CI's runner adds one).
        for dir in [&parent, &folder] {
            assert!(icacls(dir, &["/reset"]), "{} inherits", dir.display());
        }
        assert!(
            icacls(&parent, &["/setowner", "*S-1-5-32-544"]),
            "the parent to Administrators"
        );
        super::MachineTree::under(&parent)
    }

    /// #3666 — [`unsealed_tree`] as an elevated save leaves it (Setup,
    /// `roomlerd enroll --machine-global`): repaired as one is writing, so
    /// its config is the machine's as found.
    pub fn enrolled_tree(root: &Path) -> super::MachineTree {
        let tree = unsealed_tree(root);
        super::repair(&tree, true);
        tree
    }

    /// [`waiting_tree`] with a machine config, a previous copy, and a key
    /// file, made by this process, and nothing repaired: the machine folder
    /// still lets Users add to it, so its config is not the machine's as found.
    pub fn unsealed_tree(root: &Path) -> super::MachineTree {
        let tree = waiting_tree(root);
        std::fs::write(tree.config(), "agent_token = \"t\"\n").expect("the config");
        std::fs::write(tree.prev(), "agent_token = \"p\"\n").expect("its previous copy");
        std::fs::create_dir(tree.keys()).expect("the keys folder");
        std::fs::write(
            tree.keys().join("66f0c0ffee00000000000a01.json"),
            br#"{"version":1}"#,
        )
        .expect("a key file");
        tree
    }

    /// #4176 — what a machine config that went missing can leave beside it:
    /// the cases the service host, the SYSTEM worker's ladder and its start
    /// must answer alike ([`missing_config`]).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MissingConfig {
        /// No copy either.
        NoCopy,
        /// A copy holding an enrollment, in a tree an elevated save left: the
        /// one case that is restored.
        Restorable,
        /// A sealed copy in a machine folder `%ProgramData%` still lets Users
        /// add to: not the machine's as found.
        CopyInAnOpenFolder,
        /// The sealed tree under a parent another account owns (a person made
        /// it): that account could have moved the folder in.
        CopyUnderAnotherAccountsParent,
        /// A replace right Users hold on the parent: not the machine's as
        /// found, and kept for the check to refuse.
        ReplaceRightOnTheParent,
        /// A copy another account owns.
        CopyAnotherAccountOwns,
        /// A keys folder another account may change.
        KeysAnotherAccountMayChange,
        /// A copy that passes, and does not load.
        CopyThatDoesNotLoad,
        /// A copy that passes, and holds no enrollment.
        CopyWithNoEnrollment,
        /// A machine folder and a copy that inherit, from a parent that does
        /// not inherit, an inherit-only entry giving Users full control:
        /// both were open as found, and the parent was closed.
        InheritOnlyFullControlOnTheParent,
        /// The same with an entry giving Users write, on the parent and
        /// handed down, without the right to replace.
        WriteOnTheParentWithoutReplace,
        /// A key file that inherits, from the keys folder, an entry giving
        /// Users write.
        KeyFileInheritsWrite,
        /// A copy that holds a write entry of an administrator's own account
        /// (this elevated process's): answered as a config that holds one.
        CopyAnAdministratorMayChange,
    }

    impl MissingConfig {
        pub const ALL: [MissingConfig; 13] = [
            MissingConfig::NoCopy,
            MissingConfig::Restorable,
            MissingConfig::CopyInAnOpenFolder,
            MissingConfig::CopyUnderAnotherAccountsParent,
            MissingConfig::ReplaceRightOnTheParent,
            MissingConfig::CopyAnotherAccountOwns,
            MissingConfig::KeysAnotherAccountMayChange,
            MissingConfig::CopyThatDoesNotLoad,
            MissingConfig::CopyWithNoEnrollment,
            MissingConfig::InheritOnlyFullControlOnTheParent,
            MissingConfig::WriteOnTheParentWithoutReplace,
            MissingConfig::KeyFileInheritsWrite,
            MissingConfig::CopyAnAdministratorMayChange,
        ];

        /// Whether a start restores the copy, after the host's ticks: the
        /// sealed tree, and the copy an administrator's own entry is on.
        pub fn restorable(self) -> bool {
            matches!(
                self,
                MissingConfig::Restorable | MissingConfig::CopyAnAdministratorMayChange
            )
        }
    }

    /// An account that is neither SYSTEM nor an administrator, for an owner
    /// or an entry another account holds.
    pub fn another_account() -> String {
        local_guest().unwrap_or_else(|| USERS.to_string())
    }

    /// #4176 — a machine tree under `root` with no machine config, shaped as
    /// `case` says. Each starts from what an elevated save leaves
    /// ([`enrolled_tree`]) or from a waiting host's ([`waiting_tree`]), and
    /// the copy's text is written into the file the save sealed, so it keeps
    /// that owner and DACL.
    pub fn missing_config(root: &Path, case: MissingConfig) -> super::MachineTree {
        let enrolled = toml::to_string(&crate::config::test_fixture()).expect("an enrolled config");
        if case == MissingConfig::CopyInAnOpenFolder {
            // The copy itself as a save seals one, so only the folder fails.
            let tree = waiting_tree(root);
            std::fs::write(tree.prev(), &enrolled).expect("the copy");
            set_dacl(&tree.prev(), "D:P(A;;FA;;;SY)(A;;FA;;;BA)");
            assert!(icacls(&tree.prev(), &["/setowner", "*S-1-5-32-544"]));
            return tree;
        }
        let tree = enrolled_tree(root);
        std::fs::remove_file(tree.config()).expect("the config goes");
        let text = match case {
            MissingConfig::CopyThatDoesNotLoad => "agent_token = \"broken\n".to_string(),
            MissingConfig::CopyWithNoEnrollment => toml::to_string(
                &crate::config::AgentConfig::for_person_with_no_enrollment("host")
                    .expect("a config with no enrollment"),
            )
            .expect("its text"),
            _ => enrolled,
        };
        std::fs::write(tree.prev(), text).expect("the copy");
        let other = another_account();
        match case {
            MissingConfig::NoCopy => std::fs::remove_file(tree.prev()).expect("the copy goes"),
            MissingConfig::CopyUnderAnotherAccountsParent => {
                assert!(icacls(tree.parent(), &["/setowner", &format!("*{other}")]))
            }
            MissingConfig::ReplaceRightOnTheParent => {
                assert!(icacls(tree.parent(), &["/grant", "*S-1-5-32-545:(DC)"]))
            }
            MissingConfig::CopyAnotherAccountOwns => {
                assert!(icacls(&tree.prev(), &["/setowner", &format!("*{other}")]))
            }
            MissingConfig::KeysAnotherAccountMayChange => {
                assert!(icacls(&tree.keys(), &["/grant", "*S-1-5-32-546:(M)"]))
            }
            MissingConfig::InheritOnlyFullControlOnTheParent => {
                inheriting_copy(&tree, "(A;OICIIO;FA;;;BU)")
            }
            MissingConfig::WriteOnTheParentWithoutReplace => {
                inheriting_copy(&tree, "(A;OICI;0x120116;;;BU)")
            }
            MissingConfig::KeyFileInheritsWrite => {
                assert!(icacls(
                    &tree.keys(),
                    &["/grant", "*S-1-5-32-545:(OI)(IO)(W)"]
                ));
                let key = tree.keys().join("66f0c0ffee00000000000a01.json");
                assert!(icacls(&key, &["/reset"]), "the key file inherits");
            }
            MissingConfig::CopyAnAdministratorMayChange => {
                assert!(icacls(&tree.prev(), &["/grant", &format!("*{}:(M)", me())]))
            }
            _ => {}
        }
        tree
    }

    /// The parent with `%ProgramData%`'s entries for SYSTEM, Administrators
    /// and Users' read, and `entry`, not inheriting; the machine folder and
    /// the copy set to inherit all they hold.
    fn inheriting_copy(tree: &super::MachineTree, entry: &str) {
        set_dacl(
            tree.parent(),
            &format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU){entry}"),
        );
        for path in [tree.folder().to_path_buf(), tree.prev()] {
            assert!(icacls(&path, &["/reset"]), "{} inherits", path.display());
        }
    }

    /// #3737 — what runs once, the next time a reader or a deleter of the
    /// SYSTEM service's former anchor folder has checked the folder and not
    /// yet opened a file in it.
    type Between = Box<dyn FnOnce() + Send>;
    static BETWEEN: std::sync::Mutex<Option<Between>> = std::sync::Mutex::new(None);

    /// #3737 — run `f` once, between a folder's check and the first open of a
    /// file in it, as something else changing the folder at that moment
    /// would: a test's stand-in for a swap it cannot time.
    pub fn between_check_and_use(f: impl FnOnce() + Send + 'static) {
        *BETWEEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
    }

    /// Run what [`between_check_and_use`] left, once; nothing when it left
    /// nothing.
    pub fn run_between() {
        let f = BETWEEN.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(f) = f {
            f();
        }
    }

    #[cfg(test)]
    thread_local! {
        /// What [`fail_the_parents_dacl_write`] left on this thread.
        static PARENTS_DACL_WRITE: std::cell::Cell<Option<bool>> =
            const { std::cell::Cell::new(None) };
    }

    /// FR-145 P3b-3 — the next DACL write of a take of the machine folder's
    /// parent on this thread (`adopt_machine_parent_under`, after its owner
    /// write) answers `ERROR_ACCESS_DENIED`, once: having written the DACL
    /// when `written`, having written nothing otherwise. A test's stand-in for
    /// a refusal it cannot make the system give on a handle that holds
    /// `WRITE_DAC`, right after the owner write on it succeeded.
    #[cfg(test)]
    pub fn fail_the_parents_dacl_write(written: bool) {
        PARENTS_DACL_WRITE.with(|it| it.set(Some(written)));
    }

    /// What [`fail_the_parents_dacl_write`] left for this write, once.
    #[cfg(test)]
    pub fn the_parents_dacl_write_fails() -> Option<bool> {
        PARENTS_DACL_WRITE.with(|it| it.take())
    }

    #[cfg(test)]
    thread_local! {
        /// What [`fail_the_folders_dacl_write`] left on this thread.
        static FOLDERS_DACL_WRITE: std::cell::Cell<Option<bool>> =
            const { std::cell::Cell::new(None) };
    }

    /// FR-145 P3b-3 — the next DACL write of a take of the machine folder on
    /// this thread (`adopt_machine_folder_unless`, after its owner write)
    /// answers `ERROR_ACCESS_DENIED`, once: having written the DACL when
    /// `written`, having written nothing otherwise. The folder's stand-in for
    /// what [`fail_the_parents_dacl_write`] stands in for at the parent.
    #[cfg(test)]
    pub fn fail_the_folders_dacl_write(written: bool) {
        FOLDERS_DACL_WRITE.with(|it| it.set(Some(written)));
    }

    /// What [`fail_the_folders_dacl_write`] left for this write, once.
    #[cfg(test)]
    pub fn the_folders_dacl_write_fails() -> Option<bool> {
        FOLDERS_DACL_WRITE.with(|it| it.take())
    }

    #[cfg(test)]
    thread_local! {
        /// Whether [`fail_the_read_before_the_dacl_write`] left a failure on
        /// this thread.
        static READ_BEFORE_THE_DACL_WRITE: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    /// FR-145 P3b-3 — the next read of an entry's DACL that a take of the
    /// parent or of the machine folder makes before its DACL write, on this
    /// thread (`read_before_the_dacl_write`), fails, once: the take cannot
    /// tell whether a DACL write that answers an error changed the DACL. A
    /// test's stand-in for a read the system refuses on a handle that holds
    /// `READ_CONTROL`.
    #[cfg(test)]
    pub fn fail_the_read_before_the_dacl_write() {
        READ_BEFORE_THE_DACL_WRITE.with(|it| it.set(true));
    }

    /// Whether [`fail_the_read_before_the_dacl_write`] left a failure for
    /// this read, once.
    #[cfg(test)]
    pub fn the_read_before_the_dacl_write_fails() -> bool {
        READ_BEFORE_THE_DACL_WRITE.with(|it| it.replace(false))
    }

    #[cfg(test)]
    thread_local! {
        /// Whether a [`refuse_the_restore`] answer lives on this thread.
        static RESTORE_REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// FR-145 P3b-3 — while the answer lives, a take on this thread may not
    /// turn on the right to restore files, as where a policy takes "Restore
    /// files and directories" from Administrators: a test's stand-in, on its
    /// own thread, for a token that does not hold the privilege. The process
    /// token, which the tests beside it share, is never changed.
    #[cfg(test)]
    pub fn refuse_the_restore() -> RestoreRefused {
        RESTORE_REFUSED.with(|it| it.set(true));
        RestoreRefused(())
    }

    /// [`refuse_the_restore`]'s answer: the refusal ends when it is dropped.
    #[cfg(test)]
    pub struct RestoreRefused(());

    #[cfg(test)]
    impl Drop for RestoreRefused {
        fn drop(&mut self) {
            RESTORE_REFUSED.with(|it| it.set(false));
        }
    }

    /// Whether a [`refuse_the_restore`] answer lives on this thread: the
    /// take's privileged open (`held::restoring`) is refused there.
    #[cfg(test)]
    pub(crate) fn the_restore_is_refused() -> bool {
        RESTORE_REFUSED.with(std::cell::Cell::get)
    }

    #[cfg(test)]
    thread_local! {
        /// How many times a take on this thread asked for the right to
        /// restore files and directories ([`restores_asked`]).
        static RESTORES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// FR-145 P3b-3 — what `f` returns, and how many times a take on this
    /// thread asked for the right to restore files and directories while `f`
    /// ran (`held::restoring`, refused or not).
    #[cfg(test)]
    pub fn restores_asked<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let before = RESTORES.with(std::cell::Cell::get);
        let out = f();
        (out, RESTORES.with(std::cell::Cell::get) - before)
    }

    /// One ask, for [`restores_asked`].
    #[cfg(test)]
    pub(crate) fn count_a_restore() {
        RESTORES.with(|it| it.set(it.get() + 1));
    }

    #[cfg(test)]
    thread_local! {
        /// The path [`opens_of`] counts the opens of on this thread, and its count.
        static COUNTED: std::cell::RefCell<Option<(PathBuf, usize)>> =
            const { std::cell::RefCell::new(None) };
    }

    /// What `f` returns, and how many times it opened `path` on this thread:
    /// through [`super::win::open`] without the rights to change its owner and
    /// DACL, and through the config loader's read by name.
    #[cfg(test)]
    pub fn opens_of<T>(path: &Path, f: impl FnOnce() -> T) -> (T, usize) {
        COUNTED.with(|counted| *counted.borrow_mut() = Some((path.to_path_buf(), 0)));
        let out = f();
        let opens = COUNTED.with(|counted| counted.borrow_mut().take());
        (out, opens.map_or(0, |(_, n)| n))
    }

    /// One open of `path`, for [`opens_of`]; one with `write` (the rights to
    /// change its owner and DACL) is not counted.
    #[cfg(test)]
    pub fn count_open(path: &Path, write: bool) {
        COUNTED.with(|counted| match counted.borrow_mut().as_mut() {
            Some((at, n)) if !write && at.as_path() == path => *n += 1,
            _ => {}
        });
    }

    /// A protected DACL of SYSTEM and Administrators alone, `(OI)(CI)` on a
    /// folder: what the repair leaves on the machine folder.
    pub fn sealed(sddl: &str, folder: bool) -> bool {
        let mut want: Vec<String> = if folder {
            vec!["A;OICI;FA;;;SY".into(), "A;OICI;FA;;;BA".into()]
        } else {
            vec!["A;;FA;;;SY".into(), "A;;FA;;;BA".into()]
        };
        want.sort();
        let mut got = aces(sddl);
        got.sort();
        protected(sddl) && got == want
    }

    /// #3956 — `path`, read through a handle as [`super::repair`] reads it,
    /// has what the repair leaves on a key file, or on the keys folder
    /// (`folder`): an owner it never takes over (SYSTEM or Administrators) and
    /// exactly the seal, not inheriting ([`super::is_sealed`], the repair's
    /// own predicate).
    pub fn as_the_repair_leaves(path: &Path, folder: bool) -> bool {
        let (kind, flags) = if folder {
            (
                super::win::Kind::Dir,
                super::OBJECT_INHERIT | super::CONTAINER_INHERIT,
            )
        } else {
            (super::win::Kind::File, 0)
        };
        let entry = super::win::open(path, kind, false, false)
            .unwrap_or_else(|why| panic!("{why}"))
            .unwrap_or_else(|| panic!("{} is not there", path.display()));
        let sd = super::win::read_sd(&entry.file)
            .unwrap_or_else(|e| panic!("{}: reading its security: {e}", path.display()));
        super::trusted(&sd.owner) && super::is_sealed(&sd, flags)
    }

    /// What a machine tree that holds a machine config can be found as: the
    /// cases the repair and the check, the service host, the SYSTEM worker's
    /// ladder and its start must answer alike ([`config_present`]).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ConfigPresent {
        /// The tree an elevated save leaves.
        Sealed,
        /// A machine folder and a config that inherit, from a parent that does
        /// not inherit, an inherit-only entry giving Users full control: both
        /// were open as found, and the parent was closed.
        InheritOnlyFullControlOnTheParent,
        /// The same with an entry giving Users write, on the parent and handed
        /// down, without the right to replace.
        WriteOnTheParentWithoutReplace,
        /// A key file that inherits, from the keys folder, an entry giving
        /// Users write.
        KeyFileInheritsWrite,
        /// A copy beside the config that inherits, from the parent through the
        /// folder, an entry giving Users write that applies to neither of
        /// them: the parent, the folder, the config and the keys were closed
        /// as found.
        CopyInheritsWrite,
        /// A config that holds a write entry of an administrator's own account
        /// (this elevated process's).
        ConfigAnAdministratorMayChange,
        /// A replace right Users hold on the parent.
        ReplaceRightOnTheParent,
    }

    impl ConfigPresent {
        pub const ALL: [ConfigPresent; 7] = [
            ConfigPresent::Sealed,
            ConfigPresent::InheritOnlyFullControlOnTheParent,
            ConfigPresent::WriteOnTheParentWithoutReplace,
            ConfigPresent::KeyFileInheritsWrite,
            ConfigPresent::CopyInheritsWrite,
            ConfigPresent::ConfigAnAdministratorMayChange,
            ConfigPresent::ReplaceRightOnTheParent,
        ];

        /// Whether the machine config runs at every tick: the sealed tree, the
        /// config an administrator's own entry is on, and the config beside a
        /// copy that inherits write (that copy is refused where it is read).
        pub fn runs(self) -> bool {
            matches!(
                self,
                ConfigPresent::Sealed
                    | ConfigPresent::ConfigAnAdministratorMayChange
                    | ConfigPresent::CopyInheritsWrite
            )
        }
    }

    /// A machine tree under `root` with a machine config that holds an
    /// enrollment, shaped as `case` says. Each starts from what an elevated
    /// save leaves ([`enrolled_tree`]), and the config's text is written into
    /// the file the save sealed, so it keeps that owner and DACL.
    pub fn config_present(root: &Path, case: ConfigPresent) -> super::MachineTree {
        let tree = enrolled_tree(root);
        let enrolled = toml::to_string(&crate::config::test_fixture()).expect("an enrolled config");
        std::fs::write(tree.config(), enrolled).expect("the config");
        let (folder, config) = (tree.folder().to_path_buf(), tree.config());
        match case {
            ConfigPresent::Sealed => {}
            ConfigPresent::InheritOnlyFullControlOnTheParent => {
                inheriting_below(&tree, "(A;OICIIO;FA;;;BU)", &[folder, config])
            }
            ConfigPresent::WriteOnTheParentWithoutReplace => {
                inheriting_below(&tree, "(A;OICI;0x120116;;;BU)", &[folder, config])
            }
            ConfigPresent::KeyFileInheritsWrite => {
                assert!(icacls(
                    &tree.keys(),
                    &["/grant", "*S-1-5-32-545:(OI)(IO)(W)"]
                ));
                let key = tree.keys().join("66f0c0ffee00000000000a01.json");
                assert!(icacls(&key, &["/reset"]), "the key file inherits");
            }
            ConfigPresent::CopyInheritsWrite => {
                inheriting_below(&tree, "(A;OIIO;0x120116;;;BU)", &[folder, tree.prev()])
            }
            ConfigPresent::ConfigAnAdministratorMayChange => {
                assert!(icacls(&config, &["/grant", &format!("*{}:(M)", me())]))
            }
            ConfigPresent::ReplaceRightOnTheParent => {
                assert!(icacls(tree.parent(), &["/grant", "*S-1-5-32-545:(DC)"]))
            }
        }
        tree
    }

    /// The parent with `%ProgramData%`'s entries for SYSTEM, Administrators
    /// and Users' read, and `entry`, not inheriting; each of `below`, in that
    /// order, set to inherit all it holds.
    fn inheriting_below(tree: &super::MachineTree, entry: &str, below: &[PathBuf]) {
        set_dacl(
            tree.parent(),
            &format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU){entry}"),
        );
        for path in below {
            assert!(icacls(path, &["/reset"]), "{} inherits", path.display());
        }
    }
}

/// What an elevated save of the machine config does with the file at the
/// save's own path, for [`keep_aside_what_was_not_the_machines`].
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum Outgoing<'a> {
    /// It stays where it is: the save keeps it as its copy, or the writer
    /// judged it and folds into it.
    Kept,
    /// The save keeps nothing of the file at this path in the machine folder:
    /// it is judged here, as found.
    Fresh(&'a Path),
    /// The writer's own judgment of the file at this path, as found, refused
    /// it, for this reason.
    Refused(&'a Path, &'a str),
}

/// An elevated save of the machine config (its merge base, its write, and the
/// taking of the machine folder and its parent) keeps aside each file in the
/// machine folder that a reader loads and that was not the machine's as found:
/// the copy `config.toml.prev`, each key file the daemon loads from
/// `peer-auth\` (`peer-auth\` whole when it is not a plain folder, or its owner
/// is not an administrator of this computer), and the file at the save's own
/// path as `outgoing` says. The rule is the one the tree is judged by outside a
/// save ([`the_machines`]): the parent closed to [`REPLACE`], and the machine
/// folder, `peer-auth\` and the file closed to [`PLANT`], each owner an
/// administrator ([`closed_as_found`]). A tree that passes the check passes
/// it, so on such a tree nothing is kept aside. Every file is judged before
/// the first is moved.
///
/// Each is moved, never deleted, to a name in the machine folder that no
/// reader loads: `config.toml.prev.set-aside`, `peer-auth.<name>.set-aside`,
/// `peer-auth.set-aside` or `config.toml.set-aside` (`-1` to `-9` when that
/// name is taken: an entry with the name is never written over). A link at a
/// name is moved as itself, never followed. A copy whose own owner or entries
/// were open, and which cannot be moved, stays at its name, keeping the
/// entries it was found with as its own ([`keep_as_found`]). Anything else
/// that cannot be moved is an `Err` that names it and what to do, and the save
/// stops there. One line says what is kept aside, and why. It writes no owner
/// and no DACL.
///
/// Off with `ROOMLERD_MACHINE_TREE_REPAIR=0`, as every change the machine tree
/// makes, and where the parent or the machine folder is not a plain folder, or
/// this process may not change the folder's owner and DACL. With
/// `ROOMLERD_MACHINE_TREE_CHECK=0` the copy is judged as a start judges a copy
/// beside its config ([`copy_inherits_as_found`]), and a key file,
/// `peer-auth\` or a config that was not the machine's is said in one line and
/// left where it is.
#[cfg(windows)]
pub(crate) fn keep_aside_what_was_not_the_machines(
    tree: &MachineTree,
    outgoing: Outgoing<'_>,
    switches: Switches,
) -> Result<(), String> {
    close_and_keep_aside(tree, outgoing, switches).map(drop)
}

/// The three folders an elevated save of the machine config holds while it
/// judges what they hold ([`close_and_keep_aside`]).
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Closes {
    /// `%ProgramData%\roomler`.
    Parent,
    /// The machine folder.
    Folder,
    /// `peer-auth\`.
    Keys,
}

#[cfg(windows)]
impl Closes {
    /// From the top down.
    const ALL: [Self; 3] = [Self::Parent, Self::Folder, Self::Keys];

    fn at(self) -> usize {
        match self {
            Self::Parent => 0,
            Self::Folder => 1,
            Self::Keys => 2,
        }
    }
}

/// The DACL a folder is closed with while a save judges what it holds:
/// SYSTEM and Administrators alone, written on that folder only.
#[cfg(windows)]
const CLOSED: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// [`CLOSED`] for a folder whose owner is not an administrator: an `OWNER
/// RIGHTS` entry of [`SYNCHRONIZE`] alone withholds what an owner may do to
/// a DACL, so the owner stays as it was found and still cannot change it.
#[cfg(windows)]
const CLOSED_TO_ITS_OWNER: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;0x100000;;;OW)";

/// [`CLOSED_TO_ITS_OWNER`]'s `OWNER RIGHTS` entry, as the system gives it
/// back.
#[cfg(windows)]
const OWNER_ENTRY: &str = "(A;;0x100000;;;OW)";

/// [`OWNER_ENTRY`] as a take of the folder's owner leaves it: inherit-only,
/// with nothing else in the DACL changed.
#[cfg(windows)]
const OWNER_ENTRY_TAKEN: &str = "(A;IO;0x100000;;;OW)";

/// What [`close_and_keep_aside`] holds for the writes that follow it in the
/// same save ([`repair_under`], [`adopt_machine_parent_under`],
/// [`adopt_machine_folder_under`], [`seal_machine_parent_under`]): each folder
/// it closed, through the handle that closed it, with its owner and DACL as
/// found, which those writes plan from. Dropped, it writes back each one whose
/// DACL no write set.
#[cfg(windows)]
#[must_use]
pub(crate) struct Closed {
    held: Vec<Held>,
    /// For the parent, the folder and `peer-auth\`: whether its DACL was
    /// found inheriting (not protected).
    inherits: [bool; 3],
    /// For each of them: whether a write that follows set its DACL, held or
    /// not.
    wrote: std::cell::Cell<[bool; 3]>,
}

/// One folder [`Closed`] holds.
#[cfg(windows)]
struct Held {
    which: Closes,
    path: PathBuf,
    entry: win::Entry,
    /// Its owner and DACL as found.
    found: Sd,
    /// Its DACL as found, in SDDL as the system gives it.
    found_dacl: String,
    /// Its DACL as the close left it, read back through the same handle, in
    /// SDDL as the system gives it; `None` when that read failed.
    closed_dacl: Option<String>,
    /// Whether the close wrote [`CLOSED_TO_ITS_OWNER`].
    to_its_owner: bool,
}

#[cfg(windows)]
impl Held {
    /// Whether `now`, its DACL read again, is still the one the close left
    /// (`closed`): that string, or, after a close that wrote
    /// [`CLOSED_TO_ITS_OWNER`], that string with [`OWNER_ENTRY`] read as
    /// [`OWNER_ENTRY_TAKEN`] and nothing else different.
    fn still_closed(&self, closed: &str, now: &str) -> bool {
        now == closed
            || (self.to_its_owner
                && closed
                    .split_once(OWNER_ENTRY)
                    .is_some_and(|(head, tail)| now == format!("{head}{OWNER_ENTRY_TAKEN}{tail}")))
    }
}

#[cfg(windows)]
impl Closed {
    /// Nothing held: each write plans from what it reads.
    pub(crate) fn nothing() -> Self {
        Self {
            held: Vec::new(),
            inherits: [false; 3],
            wrote: std::cell::Cell::new([false; 3]),
        }
    }

    /// The owner and DACL `which` had as found, when this holds it.
    fn found(&self, which: Closes) -> Option<&Sd> {
        self.held
            .iter()
            .find(|held| held.which == which)
            .map(|held| &held.found)
    }

    /// A write that follows set `which`'s DACL.
    fn wrote(&self, which: Closes) {
        let mut wrote = self.wrote.get();
        wrote[which.at()] = true;
        self.wrote.set(wrote);
    }

    /// Close `entry` (`which`, at `path`), found as `found` (its owner and
    /// DACL, and that DACL in SDDL), through its handle.
    fn close(
        &mut self,
        which: Closes,
        path: &Path,
        entry: win::Entry,
        (found, found_dacl): (Sd, String),
    ) -> Result<(), String> {
        let not_closed = |why: String| {
            format!(
                "{} could not be closed while the save judges what it holds ({why}). \
                 The save stops: run it again as SYSTEM or from an elevated prompt",
                path.display()
            )
        };
        if !entry.writable {
            return Err(not_closed(
                "this process may not change its DACL".to_string(),
            ));
        }
        let to_its_owner = !win::is_administrator(&found.owner);
        let dacl = if to_its_owner {
            CLOSED_TO_ITS_OWNER
        } else {
            CLOSED
        };
        win::set_own(&entry.file, dacl, true).map_err(|e| not_closed(e.to_string()))?;
        tracing::debug!(
            path = %path.display(),
            "machine tree: closed to every other account while the save judges what it holds"
        );
        let closed_dacl = win::read_found(&entry.file).ok().map(|(_, dacl)| dacl);
        self.held.push(Held {
            which,
            path: path.to_path_buf(),
            entry,
            found,
            found_dacl,
            closed_dacl,
            to_its_owner,
        });
        Ok(())
    }
}

/// Written back as it was found, through the same handle, when no write
/// follows; from the parent down. A folder found inheriting is set as the
/// system sets one, with its own entries as found, when a write above it set
/// a DACL while it was held: what that write would have changed in it, and
/// below it, is then changed as it would have been. A folder whose DACL no
/// longer reads as the close left it was set by a write this guard was not
/// told of: it is left as that write set it, as with nothing held, and counts
/// as a write for the folders below it. A take of its owner is no such write
/// ([`Held::still_closed`]). A write-back that fails leaves the folder closed,
/// and says so.
#[cfg(windows)]
impl Drop for Closed {
    fn drop(&mut self) {
        let wrote = self.wrote.get();
        // Whether a DACL set above reaches this level, as it would have with
        // nothing held.
        let mut reaching = false;
        for which in Closes::ALL {
            if wrote[which.at()] {
                reaching = true;
                continue;
            }
            let Some(held) = self.held.iter().find(|held| held.which == which) else {
                reaching = reaching && self.inherits[which.at()];
                continue;
            };
            // Written back only while it reads as the close left it. A read
            // that fails at either end leaves it to the write-back.
            let now = win::read_found(&held.entry.file).ok().map(|(_, dacl)| dacl);
            if let (Some(closed), Some(now)) = (&held.closed_dacl, &now)
                && !held.still_closed(closed, now)
            {
                tracing::debug!(
                    path = %held.path.display(),
                    "machine tree: left as a write set it while the save held it"
                );
                reaching = true;
                continue;
            }
            let derive = reaching && !held.found.protected;
            let written = if derive {
                let own: Vec<Ace> = held
                    .found
                    .dacl
                    .iter()
                    .flatten()
                    .filter(|ace| ace.flags & INHERITED == 0)
                    .cloned()
                    .collect();
                win::set_sd(&held.entry.file, false, Some((&own, false)))
            } else {
                win::set_own(&held.entry.file, &held.found_dacl, held.found.protected)
            };
            reaching = derive && written.is_ok();
            match written {
                Ok(()) => tracing::debug!(
                    path = %held.path.display(),
                    "machine tree: written back as it was found"
                ),
                Err(e) => tracing::warn!(
                    path = %held.path.display(), %e,
                    "machine tree: a folder closed while the save judged what it holds could not \
                     be written back as it was found; it stays closed to every account but SYSTEM \
                     and Administrators"
                ),
            }
        }
    }
}

/// [`keep_aside_what_was_not_the_machines`], answering what it holds for the
/// writes that follow ([`Closed`]).
///
/// The parent, the machine folder and `peer-auth\` (an administrator's) are
/// read once each, through their handles, and each one that was not closed as
/// found ([`closed_as_found`]: the parent to [`REPLACE`], the others to
/// [`PLANT`]) is closed to every other account ([`Closed::close`]) before
/// anything they hold is judged. The judgments read those three as found. The
/// save stops, with every one closed before it written back, where the parent
/// or `peer-auth\` must be closed and this process may not change its DACL, or
/// where the write that closes any of the three fails. Where this process may
/// not change the machine folder's owner and DACL, nothing is closed and
/// nothing is kept aside.
///
/// FR-145 P3b — what is kept aside is moved below the machine folder held by
/// a walk from the base that never follows a link and makes nothing
/// ([`kept_by`]). That walk holds the machine folder whoever owns it or its
/// parent, so under a machine folder or a parent owned by an account that is
/// not an administrator, what was not the machine's is kept aside too, as the
/// keep-aside by path did before P3b: every close is written back as found
/// when the answer is dropped, and the check refuses such a tree. When the
/// walk is refused, nothing is moved and the save stops.
#[cfg(windows)]
pub(crate) fn close_and_keep_aside(
    tree: &MachineTree,
    outgoing: Outgoing<'_>,
    switches: Switches,
) -> Result<Closed, String> {
    close_and_keep_aside_with(tree, outgoing, switches, Asks::Write)
}

/// FR-145 P3b-3 — [`close_and_keep_aside`] in a save that takes the parent or
/// the machine folder (Setup's takes before the token, and the take of the
/// save after it): the two are opened as the take opens them
/// ([`open_to_take`]), so that one whose DACL keeps Administrators out is
/// closed, and what it holds judged as found, before the take gives it to
/// Administrators: no take skips the keep-aside that a folder Administrators
/// may open gets. Where the walk to the machine folder is refused, as below a
/// parent that keeps Administrators out, the parent is closed first, as
/// found, and the walk tried once more, so that what the machine folder
/// holds is judged against the parent as found. `peer-auth\` is opened as
/// before. The service's own saves, and Setup's seal of the parent, never
/// take, and open as before.
#[cfg(windows)]
pub(crate) fn close_and_keep_aside_for_a_take(
    tree: &MachineTree,
    outgoing: Outgoing<'_>,
    switches: Switches,
) -> Result<Closed, String> {
    close_and_keep_aside_with(tree, outgoing, switches, Asks::Take)
}

/// [`close_and_keep_aside`] and [`close_and_keep_aside_for_a_take`]: `opens`
/// is how the parent and the machine folder are opened.
#[cfg(windows)]
fn close_and_keep_aside_with(
    tree: &MachineTree,
    outgoing: Outgoing<'_>,
    switches: Switches,
    opens: Asks,
) -> Result<Closed, String> {
    if !switches.repair {
        return Ok(Closed::nothing());
    }
    let base = tree.program_data();
    let Ok(Some(parent)) = open_walked(base, tree.parent(), win::Kind::Dir, opens) else {
        return Ok(Closed::nothing());
    };
    let read = |path: &Path, entry: &win::Entry| {
        win::read_found(&entry.file)
            .map_err(|e| format!("{}: reading its security: {e}", path.display()))
    };
    let parent_found = read(tree.parent(), &parent);
    // An entry whose security could not be read is not closed: the judgment
    // below refuses it, and what it holds is kept aside.
    let open_as_found = |found: &Result<(Sd, String), String>, path: &Path, counts: u32| {
        found.as_ref().is_ok_and(|(sd, _)| {
            closed_as_found(
                sd,
                counts,
                &path.display().to_string(),
                win::is_administrator,
            )
            .is_err()
        })
    };
    let mut closed = Closed::nothing();
    // Dropped on every way out below that answers nothing closed, `closed`
    // writes back what it holds as found.
    let (parent, folder) = match open_walked(base, tree.folder(), win::Kind::Dir, opens) {
        Ok(Some(folder)) => (Some(parent), folder),
        // FR-145 P3b-3 — a take's close where the walk to the machine folder
        // is refused, as below a parent whose DACL keeps Administrators out,
        // which the take's open opened: the parent is closed first, from its
        // owner and DACL as found, and the walk tried once more. The parent's
        // judgment, and so the chain from it to what the machine folder
        // holds, is never skipped because Administrators could not walk
        // through it before its take.
        Err(_)
            if opens == Asks::Take
                && parent.writable
                && open_as_found(&parent_found, tree.parent(), REPLACE) =>
        {
            let Ok(found) = parent_found.clone() else {
                return Ok(Closed::nothing());
            };
            closed.close(Closes::Parent, tree.parent(), parent, found)?;
            match open_walked(base, tree.folder(), win::Kind::Dir, opens) {
                Ok(Some(folder)) => (None, folder),
                _ => return Ok(Closed::nothing()),
            }
        }
        _ => return Ok(Closed::nothing()),
    };
    if !folder.writable {
        return Ok(Closed::nothing());
    }
    let keys_path = tree.keys();
    let folder_found = read(tree.folder(), &folder);
    let (keys_found, keys) = match open_by_walk(base, &keys_path, win::Kind::Dir, true) {
        Ok(None) => (KeysFound::Absent, None),
        Err(why) => (KeysFound::Refused(why), None),
        Ok(Some(entry)) => (KeysFound::Found(read(&keys_path, &entry)), Some(entry)),
    };
    let sd_of = |found: &Result<(Sd, String), String>| -> Result<Sd, String> {
        found
            .as_ref()
            .map(|(sd, _)| sd.clone())
            .map_err(Clone::clone)
    };
    let (parent_sd, folder_sd) = (sd_of(&parent_found), sd_of(&folder_found));
    let keys_sd = match &keys_found {
        KeysFound::Found(found) => Some(sd_of(found)),
        KeysFound::Absent | KeysFound::Refused(_) => None,
    };
    let inherits = |sd: Option<&Sd>| sd.is_some_and(|sd| !sd.protected);
    closed.inherits = [
        inherits(parent_sd.as_ref().ok()),
        inherits(folder_sd.as_ref().ok()),
        inherits(keys_sd.as_ref().and_then(|sd| sd.as_ref().ok())),
    ];
    // Closed here unless the take's close closed it above.
    if let Some(parent) = parent
        && open_as_found(&parent_found, tree.parent(), REPLACE)
        && let Ok(found) = parent_found
    {
        closed.close(Closes::Parent, tree.parent(), parent, found)?;
    }
    if open_as_found(&folder_found, tree.folder(), PLANT)
        && let Ok(found) = folder_found
    {
        closed.close(Closes::Folder, tree.folder(), folder, found)?;
    }
    // `peer-auth\` owned by an account that is not an administrator is kept
    // aside whole below, never closed.
    if let (Some(entry), KeysFound::Found(found)) = (keys, &keys_found)
        && open_as_found(found, &keys_path, PLANT)
        && let Ok((sd, dacl)) = found
        && win::is_administrator(&sd.owner)
    {
        closed.close(Closes::Keys, &keys_path, entry, (sd.clone(), dacl.clone()))?;
    }
    let found = not_the_machines(
        tree,
        &parent_sd,
        &folder_sd,
        &keys_found,
        outgoing,
        switches.check,
    );
    let check = switches.check;
    let moves = found.copy.is_some()
        || (check
            && (found.config.is_some() || found.keys.is_some() || !found.key_files.is_empty()));
    // FR-145 P3b — moved below the machine folder held by a walk, whoever owns
    // it or its parent.
    let by = if moves {
        match kept_by(tree) {
            Some(by) => by,
            None => return Ok(closed),
        }
    } else {
        // Nothing below is moved.
        KeptBy::Path
    };
    if let Some((path, why)) = &found.config {
        if check {
            let aside = aside_name(tree, path, "");
            keep_aside(tree, &by, path, &aside, why, Aside::Config, false)?;
        } else {
            tracing::warn!(
                path = %path.display(), reason = %why,
                "machine tree: the machine config was not the machine's as found; \
                 ROOMLERD_MACHINE_TREE_CHECK=0, so it is left where it is"
            );
        }
    }
    if let Some((why, own)) = &found.copy {
        let copy = tree.prev();
        let aside = aside_name(tree, &copy, "");
        keep_aside(tree, &by, &copy, &aside, why, Aside::Copy, *own)?;
    }
    if let Some(why) = &found.keys {
        let keys = tree.keys();
        if check {
            let aside = tree.folder().join("peer-auth.set-aside");
            keep_aside(tree, &by, &keys, &aside, why, Aside::Keys, false)?;
        } else {
            tracing::warn!(
                path = %keys.display(), reason = %why,
                "machine tree: peer-auth was not the machine's as found; \
                 ROOMLERD_MACHINE_TREE_CHECK=0, so it is left where it is"
            );
        }
    }
    for (key, why) in &found.key_files {
        if check {
            let aside = aside_name(tree, key, "peer-auth.");
            keep_aside(tree, &by, key, &aside, why, Aside::KeyFile, false)?;
        } else {
            tracing::warn!(
                path = %key.display(), reason = %why,
                "machine tree: a key file was not the machine's as found; \
                 ROOMLERD_MACHINE_TREE_CHECK=0, so it is left where it is"
            );
        }
    }
    Ok(closed)
}

/// `peer-auth\` as [`close_and_keep_aside`] found it.
#[cfg(windows)]
enum KeysFound {
    /// It is not there.
    Absent,
    /// It did not open (a link, an entry of the other kind, or a failed open):
    /// why.
    Refused(String),
    /// Its owner and DACL as found, and that DACL in SDDL; or why they could
    /// not be read.
    Found(Result<(Sd, String), String>),
}

/// What [`keep_aside_what_was_not_the_machines`] found was not the machine's
/// as found, each with why.
#[cfg(windows)]
struct NotTheMachines {
    /// The file at the save's own path ([`Outgoing`]).
    config: Option<(PathBuf, String)>,
    /// The copy, and whether its own owner or entries were open.
    copy: Option<(String, bool)>,
    /// `peer-auth\` itself: not a plain folder, or not an administrator's.
    keys: Option<String>,
    /// Each key file the daemon loads, while `peer-auth\` itself is not.
    key_files: Vec<(PathBuf, String)>,
}

/// [`keep_aside_what_was_not_the_machines`]'s judgments, all of them: the
/// parent, the machine folder and `peer-auth\` as [`close_and_keep_aside`]
/// read them, once each through its handle, before it closed any (`parent`,
/// `folder`, `keys`), and each file opened by path, never through a link.
#[cfg(windows)]
fn not_the_machines(
    tree: &MachineTree,
    parent: &Result<Sd, String>,
    folder: &Result<Sd, String>,
    keys_found: &KeysFound,
    outgoing: Outgoing<'_>,
    check: bool,
) -> NotTheMachines {
    let closed = |path: &Path, sd: &Result<Sd, String>, counts: u32| {
        sd.clone().and_then(|sd| {
            closed_as_found(
                &sd,
                counts,
                &path.display().to_string(),
                win::is_administrator,
            )
        })
    };
    let chain =
        closed(tree.parent(), parent, REPLACE).and_then(|()| closed(tree.folder(), folder, PLANT));
    let config = match outgoing {
        Outgoing::Kept => None,
        Outgoing::Fresh(path) => {
            judged_file(path, &chain).map(|(why, _)| (path.to_path_buf(), why))
        }
        Outgoing::Refused(path, why) => there(path).then(|| (path.to_path_buf(), why.to_string())),
    };
    let copy = if check {
        judged_file(&tree.prev(), &chain)
    } else {
        match copy_inherits_as_found(tree) {
            Ok(()) | Err(Refusal::Absent) => None,
            Err(Refusal::NotPrivate(why)) => Some((why, true)),
        }
    };
    let (mut keys, mut files) = (None, Vec::new());
    let path = tree.keys();
    match keys_found {
        KeysFound::Absent => {}
        KeysFound::Refused(why) | KeysFound::Found(Err(why)) => keys = Some(why.clone()),
        KeysFound::Found(Ok((sd, _))) if !win::is_administrator(&sd.owner) => {
            keys = closed_as_found(
                sd,
                PLANT,
                &path.display().to_string(),
                win::is_administrator,
            )
            .err();
        }
        KeysFound::Found(Ok((sd, _))) => {
            let chain = chain
                .clone()
                .and_then(|()| closed(&path, &Ok(sd.clone()), PLANT));
            files = key_files(&path)
                .into_iter()
                .filter_map(|key| judged_file(&key, &chain).map(|(why, _)| (key, why)))
                .collect();
        }
    }
    NotTheMachines {
        config,
        copy,
        keys,
        key_files: files,
    }
}

/// The file at `path`, opened as [`open_entry`] opens it, judged as found
/// below `chain` (the folders above it, as found): its owner and entries closed
/// to [`PLANT`] ([`closed_as_found`]). `None` when nothing is there, or it and
/// `chain` were closed; otherwise why, and whether its own owner or entries
/// were open (a link, a folder, or a file that does not open, counted so).
#[cfg(windows)]
fn judged_file(path: &Path, chain: &Result<(), String>) -> Option<(String, bool)> {
    let own = match win::open(path, win::Kind::File, false, false) {
        Ok(None) => return None,
        Ok(Some(entry)) => win::read_sd(&entry.file)
            .map_err(|e| format!("{}: reading its security: {e}", path.display()))
            .and_then(|sd| {
                closed_as_found(
                    &sd,
                    PLANT,
                    &path.display().to_string(),
                    win::is_administrator,
                )
            }),
        Err(why) => Err(why),
    };
    match (chain, own) {
        (Ok(()), Ok(())) => None,
        (Err(why), own) => Some((why.clone(), own.is_err())),
        (Ok(()), Err(why)) => Some((why, true)),
    }
}

/// The first name `path` is kept aside under, in the machine folder:
/// `<prefix><its name>.set-aside`.
#[cfg(windows)]
fn aside_name(tree: &MachineTree, path: &Path, prefix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    tree.folder().join(format!("{prefix}{name}.set-aside"))
}

/// What [`keep_aside`] keeps aside, for its line.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Aside {
    Config,
    Copy,
    Keys,
    KeyFile,
}

/// `path`, which was not the machine's as found (`why`), moved to the first
/// free name of `first` and `first-1` to `first-9`, as `by` moves it
/// ([`rename_below`], or [`rename_where_none_is`] by path), and one line
/// saying so. Nothing at `path` is nothing to keep aside. A copy whose own
/// owner or entries were open (`own`), and which is not moved, is kept as
/// found ([`keep_as_found`]). `Err` names anything else that is not moved, and
/// what to do.
#[cfg(windows)]
fn keep_aside(
    tree: &MachineTree,
    by: &KeptBy,
    path: &Path,
    first: &Path,
    why: &str,
    what: Aside,
    own: bool,
) -> Result<(), String> {
    let mut not_moved = "every name it is set aside under is taken".to_string();
    for n in 0..10 {
        let aside = match n {
            0 => first.to_path_buf(),
            n => {
                let mut name = first.as_os_str().to_os_string();
                name.push(format!("-{n}"));
                PathBuf::from(name)
            }
        };
        let moved = match by {
            KeptBy::Path => rename_where_none_is(path, &aside),
            KeptBy::Handle(folder) => rename_below(folder, path, &aside),
            KeptBy::Refused(refusal) => Err(std::io::Error::other(refusal.clone())),
        };
        match moved {
            Ok(()) => {
                said_kept_aside(&aside, why, what);
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                not_moved = e.to_string();
                break;
            }
        }
    }
    if what == Aside::Copy && own {
        return keep_the_copy_as_found(tree, path, why, &not_moved);
    }
    tracing::warn!(
        path = %path.display(), reason = %why, %not_moved,
        "machine tree: a file that was not the machine's as found is not moved; the save stops"
    );
    Err(format!(
        "{} was not the machine's as found ({why}), and it is not moved ({not_moved}). The \
         save stops: from an elevated prompt, move it out of {}, then run the save again",
        path.display(),
        path.parent().unwrap_or(path).display()
    ))
}

/// The line for what [`keep_aside`] moved to `aside`.
#[cfg(windows)]
fn said_kept_aside(aside: &Path, why: &str, what: Aside) {
    match what {
        Aside::Copy => tracing::warn!(
            path = %aside.display(), reason = %why,
            "machine tree: a config.toml.prev that a start would not take is set aside"
        ),
        Aside::Config => tracing::warn!(
            path = %aside.display(), reason = %why,
            "machine tree: the machine config that was not the machine's as found is kept aside"
        ),
        Aside::Keys => tracing::warn!(
            path = %aside.display(), reason = %why,
            "machine tree: peer-auth that was not the machine's as found is kept aside whole"
        ),
        Aside::KeyFile => tracing::warn!(
            path = %aside.display(), reason = %why,
            "machine tree: a key file that was not the machine's as found is kept aside"
        ),
    }
}

/// #4453 — a copy whose own owner or entries were open, which [`keep_aside`]
/// did not move: it stays at its name, keeping the entries it was found with
/// as its own ([`keep_as_found`]). `Err` when it is neither moved nor kept: it
/// names the file and what to do, and the save stops there.
#[cfg(windows)]
fn keep_the_copy_as_found(
    tree: &MachineTree,
    copy: &Path,
    why: &str,
    not_moved: &str,
) -> Result<(), String> {
    match keep_as_found(tree, copy) {
        Ok(()) => {
            tracing::warn!(
                path = %copy.display(), reason = %why, %not_moved,
                "machine tree: a config.toml.prev that a start would not take is not moved; it \
                 stays at its name, keeping the entries it was found with as its own"
            );
            Ok(())
        }
        Err(not_kept) => {
            tracing::warn!(
                path = %copy.display(), reason = %why, %not_moved, %not_kept,
                "machine tree: a config.toml.prev that a start would not take is neither moved \
                 nor kept as found; the save stops"
            );
            Err(format!(
                "{} is a copy a start would not take ({why}): it is not moved ({not_moved}), and \
                 it does not keep the entries it was found with ({not_kept}). The save stops: \
                 from an elevated prompt, move it out of {}, then run the save again",
                copy.display(),
                copy.parent().unwrap_or(copy).display()
            ))
        }
    }
}

/// #4453 — the entries `path` was found with, kept as its own: the same
/// entries, as they were listed, none inherited, written through its handle
/// (FR-145 P3b: opened by a walk from the base, [`open_by_walk`]). A link, a
/// folder, a file this process may not change, one with no DACL, or one with
/// an entry that is neither an allow nor a deny is an `Err`. So is a file of
/// more than one link (FR-145 P3b-2): its entries are every link's, so it is
/// kept only as a plain file of one link, as every other entry SYSTEM
/// rewrites there (`held::plain_and_ours`).
#[cfg(windows)]
fn keep_as_found(tree: &MachineTree, path: &Path) -> Result<(), String> {
    let Some(entry) = open_by_walk(tree.program_data(), path, win::Kind::File, true)? else {
        return Err(format!("{} is not there", path.display()));
    };
    match held::links_of(&entry.file) {
        Ok(1) => {}
        Ok(_) => {
            return Err(format!(
                "{} has more than one name (a hard link)",
                path.display()
            ));
        }
        Err(e) => return Err(format!("{}: reading its links: {e}", path.display())),
    }
    if !entry.writable {
        return Err(format!(
            "{}: this process may not change its entries",
            path.display()
        ));
    }
    let sd = win::read_sd(&entry.file)
        .map_err(|e| format!("{}: reading its security: {e}", path.display()))?;
    let Some(aces) = sd.dacl else {
        return Err(format!("{} has no DACL", path.display()));
    };
    win::set_sd(&entry.file, false, Some((&aces, true)))
        .map_err(|e| format!("{}: keeping its entries: {e}", path.display()))
}

/// How [`keep_aside`] moves an entry ([`kept_by`]).
#[cfg(windows)]
enum KeptBy {
    /// `ROOMLERD_MACHINE_TREE_HELD=0`: by path ([`rename_where_none_is`]).
    Path,
    /// FR-145 P3b — below this machine folder, held by a walk from the base
    /// ([`rename_below`]).
    Handle(HeldPath),
    /// The machine folder could not be held, for this reason: nothing is
    /// moved, and the save stops as for a move that failed.
    Refused(String),
}

/// FR-145 P3b — how [`close_and_keep_aside`] moves what it keeps aside: below
/// the machine folder held by the keep-aside's own walk from the tree's base
/// ([`HeldPath::machine_for_the_keep_aside`]: never through a link, nothing
/// made). That walk alone holds a parent or a machine folder another account
/// owns, so what such a folder holds that was not the machine's is kept aside
/// as the keep-aside by path kept it; every other writer refuses such a
/// folder. A refusal on the way is [`KeptBy::Refused`], and the save stops.
/// `None` when nothing is moved and nothing else changes: the machine folder
/// is not there (one INFO line). With `ROOMLERD_MACHINE_TREE_HELD=0`, by path.
#[cfg(windows)]
fn kept_by(tree: &MachineTree) -> Option<KeptBy> {
    if !held_switch_on("machine tree") {
        return Some(KeptBy::Path);
    }
    match HeldPath::machine_for_the_keep_aside(tree.program_data(), tree.folder()) {
        Ok(Some(folder)) => Some(KeptBy::Handle(folder)),
        Ok(None) => {
            tracing::info!(
                path = %tree.folder().display(),
                "machine tree: the machine folder is not there, so there is nothing in it to keep \
                 aside"
            );
            None
        }
        Err(refusal) => Some(KeptBy::Refused(refusal.to_string())),
    }
}

/// FR-145 P3b — [`rename_where_none_is`] below the machine folder `folder`
/// holds: `from`, an entry below it, opened as itself below its own folder
/// (reached by a walk from `folder`, never through a link), and renamed to
/// `to`, an entry of the machine folder, through its handle, never over an
/// entry already there (`AlreadyExists`). `NotFound` when nothing is at `from`.
#[cfg(windows)]
fn rename_below(folder: &HeldPath, from: &Path, to: &Path) -> std::io::Result<()> {
    let not_below = |path: &Path| {
        std::io::Error::other(format!(
            "{} is not below {}",
            path.display(),
            folder.path().display()
        ))
    };
    let to_name = match utf8_names_below(to, folder.path()).as_deref() {
        Some([name]) => *name,
        _ => return Err(not_below(to)),
    };
    let names = utf8_names_below(from, folder.path());
    let Some((last, way)) = names.as_deref().and_then(<[&str]>::split_last) else {
        return Err(not_below(from));
    };
    let below;
    let holder = if way.is_empty() {
        folder
    } else {
        below = folder
            .walk_to(way)?
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        &below
    };
    if holder.rename_entry_where_none_is(last, folder, to_name)? {
        Ok(())
    } else {
        Err(std::io::ErrorKind::NotFound.into())
    }
}

/// The names from `folder` down to `path` ([`crate::appdirs::names_below`]),
/// each valid Unicode. `None` when `path` is not below `folder`, or when a
/// name is not.
#[cfg(windows)]
fn utf8_names_below<'a>(path: &'a Path, folder: &Path) -> Option<Vec<&'a str>> {
    crate::appdirs::names_below(path, folder)?
        .into_iter()
        .map(std::ffi::OsStr::to_str)
        .collect()
}

/// `from` renamed to `to` only while no entry has that name (`MoveFileExW`
/// without `MOVEFILE_REPLACE_EXISTING`): `AlreadyExists` when one has. A link
/// at `from` is renamed itself. FR-145 P3b: by path only with
/// `ROOMLERD_MACHINE_TREE_HELD=0` ([`KeptBy::Path`]); [`rename_below`]
/// otherwise.
#[cfg(windows)]
fn rename_where_none_is(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain(Some(0)).collect() };
    let (from, to) = (wide(from), wide(to));
    // SAFETY: two NUL-terminated paths that live across the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn ace(kind: u8, flags: u8, mask: u32, sid: &str) -> Ace {
        Ace {
            kind,
            flags,
            mask,
            sid: sid.into(),
        }
    }

    fn sd(owner: &str, protected: bool, aces: Vec<Ace>) -> Sd {
        Sd {
            owner: owner.into(),
            protected,
            dacl: Some(aces),
        }
    }

    const ACCOUNT: &str = "S-1-5-21-1-2-3-1001";
    const USERS: &str = "S-1-5-32-545";
    const CREATOR_OWNER: &str = "S-1-3-0";

    /// SYSTEM and Administrators with full control, as Setup and the repair
    /// leave a folder.
    fn sealed_aces(flags: u8) -> Vec<Ace> {
        vec![
            ace(ACE_ALLOW, flags, FULL, SYSTEM),
            ace(ACE_ALLOW, flags, FULL, ADMINISTRATORS),
        ]
    }

    /// B, the entries SYSTEM loads from: an account's write, inherited or
    /// not, an owner other than SYSTEM or Administrators, a NULL DACL and an
    /// ACE of a kind the check does not read are refusals.
    #[test]
    fn machine_chain_verdict_refuses_what_another_account_may_change() {
        let config = |extra: Ace| {
            let mut aces = sealed_aces(INHERITED);
            aces.push(extra);
            sd(ADMINISTRATORS, false, aces)
        };
        let refused = [
            (
                "an account's inherited full control",
                config(ace(ACE_ALLOW, INHERITED, FULL, ACCOUNT)),
            ),
            (
                "an account's own write",
                config(ace(ACE_ALLOW, 0, 0x2, ACCOUNT)),
            ),
            (
                "Users may append",
                config(ace(ACE_ALLOW, INHERITED, 0x4, USERS)),
            ),
            (
                "GENERIC_WRITE for an account",
                config(ace(ACE_ALLOW, 0, 0x4000_0000, ACCOUNT)),
            ),
            ("an object ACE", config(ace(5, 0, 0, ""))),
            ("owned by an account", sd(ACCOUNT, true, sealed_aces(0))),
            (
                "a NULL DACL",
                Sd {
                    owner: SYSTEM.into(),
                    protected: true,
                    dacl: None,
                },
            ),
        ];
        for (case, entry) in refused {
            assert!(
                verdict(&entry, WRITE_LIKE, "the machine config").is_err(),
                "{case} must refuse: {entry:?}"
            );
        }
    }

    /// B, the parent: only a right to rename or replace what it holds
    /// refuses. The right to add files and folders that `%ProgramData%`
    /// hands Users passes, so a person's daemon may still stage below it.
    #[test]
    fn machine_chain_verdict_on_the_parent_refuses_only_a_right_to_replace() {
        let parent = |extra: Ace| {
            let mut aces = sealed_aces(OBJECT_INHERIT | CONTAINER_INHERIT | INHERITED);
            aces.push(extra);
            sd(SYSTEM, false, aces)
        };
        let delete_child = parent(ace(ACE_ALLOW, 0, 0x40, ACCOUNT));
        assert!(
            verdict(&delete_child, SWAP, "the parent").is_err(),
            "an account's explicit FILE_DELETE_CHILD"
        );
        let full = parent(ace(
            ACE_ALLOW,
            OBJECT_INHERIT | CONTAINER_INHERIT,
            FULL,
            ACCOUNT,
        ));
        assert!(
            verdict(&full, SWAP, "the parent").is_err(),
            "Explorer's full control"
        );
        let owned = Sd {
            owner: ACCOUNT.into(),
            ..parent(ace(ACE_ALLOW, INHERITED, READ_EXECUTE, USERS))
        };
        assert!(
            verdict(&owned, SWAP, "the parent").is_err(),
            "an owner other than SYSTEM or Administrators"
        );
    }

    /// The other side of the two tests above: what passes.
    #[test]
    fn machine_chain_verdict_passes_what_only_system_and_administrators_may_change() {
        let users_create = ace(ACE_ALLOW, CONTAINER_INHERIT | INHERITED, 0x116, USERS);
        let creator_owner = ace(
            ACE_ALLOW,
            OBJECT_INHERIT | CONTAINER_INHERIT | INHERIT_ONLY | INHERITED,
            FULL,
            CREATOR_OWNER,
        );
        let mut aces = sealed_aces(OBJECT_INHERIT | CONTAINER_INHERIT | INHERITED);
        aces.extend([
            users_create,
            creator_owner,
            ace(ACE_ALLOW, INHERITED, READ_EXECUTE, USERS),
            ace(ACE_DENY, 0, FULL, ACCOUNT),
        ]);
        assert_eq!(
            verdict(&sd(SYSTEM, false, aces), SWAP, "the parent"),
            Ok(())
        );
        assert_eq!(
            verdict(
                &sd(ADMINISTRATORS, true, sealed_aces(0)),
                WRITE_LIKE,
                "a file"
            ),
            Ok(())
        );
    }

    /// R, the parent: an account's own entry that lets it change anything
    /// is cut to read and execute, keeping its inheritance flags; one that
    /// only writes loses the ACE. SYSTEM, Administrators, CREATOR OWNER and
    /// every inherited ACE are left out of the plan (the system adds the
    /// inherited ones back), and a parent with nothing to cut has no plan.
    #[test]
    fn parent_cut_takes_an_accounts_entry_down_to_read_and_execute() {
        let oici = OBJECT_INHERIT | CONTAINER_INHERIT;
        let mut aces = sealed_aces(oici);
        aces.extend([
            ace(ACE_ALLOW, oici, FULL, ACCOUNT),
            ace(ACE_ALLOW, CONTAINER_INHERIT, 0x116, USERS),
            ace(ACE_ALLOW, oici | INHERIT_ONLY, FULL, CREATOR_OWNER),
            ace(ACE_ALLOW, oici | INHERITED, FULL, "S-1-5-21-9-9-9-500"),
        ]);
        let plan = parent_cut(&sd(SYSTEM, true, aces), |_| false).expect("an entry to cut");
        assert_eq!(
            plan,
            vec![
                ace(ACE_ALLOW, oici, FULL, SYSTEM),
                ace(ACE_ALLOW, oici, FULL, ADMINISTRATORS),
                ace(ACE_ALLOW, oici, READ_EXECUTE, ACCOUNT),
                ace(ACE_ALLOW, oici | INHERIT_ONLY, FULL, CREATOR_OWNER),
            ]
        );
        assert_eq!(
            parent_cut(&sd(SYSTEM, true, sealed_aces(oici)), |_| false),
            None
        );
    }

    /// Only an account of this computer is looked up in its account
    /// database: its SID is the computer's domain and one RID more.
    #[test]
    fn only_an_account_of_this_computer_is_looked_up() {
        let machine = "S-1-5-21-11-22-33";
        assert!(is_local_account("S-1-5-21-11-22-33-1001", machine));
        assert!(is_local_account("S-1-5-21-11-22-33-500", machine));
        for other in [
            "S-1-5-21-11-22-33",
            "S-1-5-21-11-22-334-1001",
            "S-1-5-21-11-22-33-1001-7",
            "S-1-5-21-44-55-66-1001",
            "S-1-12-1-1-2-3-4",
            "S-1-5-32-544",
            "S-1-5-18",
        ] {
            assert!(!is_local_account(other, machine), "{other}");
        }
    }

    /// The kill switches take the words every default-on knob takes; anything
    /// else, unset included, keeps the repair and the check on.
    #[test]
    fn only_an_off_word_switches_the_machine_tree_off() {
        for off in ["0", "false", "FALSE", "No", "off", " off ", "\tfalse\n"] {
            assert!(off_word(off), "{off:?}");
        }
        for on in ["1", "true", "yes", "on", "", "disable", "00"] {
            assert!(!off_word(on), "{on:?}");
        }
    }

    /// An elevated save folds an enrollment into the machine config only on a
    /// judgment of a file: one judged the machine's goes on, one that could not
    /// be judged as the machine's is refused whatever the check's switch says,
    /// and one judged not the machine's is refused unless the check is off.
    #[cfg(windows)]
    #[test]
    fn a_fold_goes_on_only_on_a_judgment_of_a_file() {
        let mut wrong = Vec::new();
        for stage in [Stage::AsFound, Stage::Checked] {
            for check in [true, false] {
                let refused = |why: &str| Err::<(), String>(why.to_string());
                for (judged, want) in [
                    (Ok(()), Ok(())),
                    (
                        Err(Refusal::Absent),
                        refused("it could not be judged as the machine's"),
                    ),
                    (
                        Err(Refusal::NotPrivate("its reason".into())),
                        if check { refused("its reason") } else { Ok(()) },
                    ),
                ] {
                    let got = fold_on(judged.clone(), check, stage);
                    if got != want {
                        wrong.push(format!(
                            "{stage:?}, check {check}: {judged:?} gives {got:?}, want {want:?}"
                        ));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// `map_generic` turns each generic bit into the file rights it stands
    /// for, so a cut never leaves a write hidden in one.
    #[test]
    fn generic_rights_are_mapped_before_a_cut() {
        assert_eq!(map_generic(0x1000_0000), FULL);
        assert_eq!(map_generic(0x8000_0000 | 0x2000_0000), READ_EXECUTE);
        assert_ne!(map_generic(0x4000_0000) & WRITE_LIKE, 0);
        assert_eq!(
            map_generic(0x4000_0000) & READ_EXECUTE & !SYNCHRONIZE,
            0x2_0000
        );
    }

    /// An administrator's own account, beside [`ACCOUNT`], which is not one.
    const ADMIN: &str = "S-1-5-21-1-2-3-500";
    const OICI: u8 = OBJECT_INHERIT | CONTAINER_INHERIT;

    /// The `administrator` question as the tests answer it.
    fn admin(sid: &str) -> bool {
        trusted(sid) || sid == ADMIN
    }

    /// A folder made below `%ProgramData%`, as it inherits its DACL there:
    /// Users read, and add files and folders (`(CI)`, which applies to the
    /// folder itself); CREATOR OWNER's entry is inherit-only.
    fn under_program_data(owner: &str) -> Sd {
        let inherited = |flags: u8| flags | INHERITED;
        sd(
            owner,
            false,
            vec![
                ace(ACE_ALLOW, inherited(OICI), FULL, SYSTEM),
                ace(ACE_ALLOW, inherited(OICI), FULL, ADMINISTRATORS),
                ace(ACE_ALLOW, inherited(OICI), READ_EXECUTE, USERS),
                ace(ACE_ALLOW, inherited(CONTAINER_INHERIT), 0x116, USERS),
                ace(
                    ACE_ALLOW,
                    inherited(OICI | INHERIT_ONLY),
                    0x1000_0000,
                    CREATOR_OWNER,
                ),
            ],
        )
    }

    /// What an elevated save leaves on the machine folder and on the config.
    fn sealed_folder() -> Sd {
        sd(ADMINISTRATORS, true, sealed_aces(OICI))
    }

    fn sealed_file() -> Sd {
        sd(ADMINISTRATORS, true, sealed_aces(0))
    }

    fn machines(parent: &Sd, folder: &Sd, config: &Sd) -> Result<(), String> {
        the_machines(
            (parent, "the parent"),
            (folder, "the machine folder"),
            (config, "the config"),
            admin,
        )
    }

    /// #3666 — the field's shape: an administrator's file, sealed, moved
    /// into a machine folder that still inherits `%ProgramData%`'s right for
    /// Users to add files. Its owner and its own DACL say nothing about who
    /// chose what it holds, so it is not the machine's.
    #[test]
    fn a_config_moved_into_an_open_machine_folder_is_not_the_machines() {
        let parent = under_program_data(ADMINISTRATORS);
        let why = machines(&parent, &under_program_data(SYSTEM), &sealed_file())
            .expect_err("Users may add to the folder");
        assert!(
            why.contains("the machine folder lets an account that is not an administrator"),
            "{why}"
        );
        assert_eq!(machines(&parent, &sealed_folder(), &sealed_file()), Ok(()));
    }

    /// #3666 — `%ProgramData%`'s inherited `(CI)` entry for Users opens a
    /// folder for [`PLANT`], and not the parent for [`REPLACE`]: adding a
    /// folder never replaces the machine folder that is there.
    #[test]
    fn program_datas_entry_for_users_opens_a_folder_and_not_the_parent() {
        let inherited = under_program_data(SYSTEM);
        assert!(closed_as_found(&inherited, PLANT, "f", admin).is_err());
        assert_eq!(closed_as_found(&inherited, REPLACE, "p", admin), Ok(()));
    }

    /// #3666 — a parent that does not protect its DACL, where Users may only
    /// add files and folders (inherited, or an entry of its own), passes.
    /// One where they may delete a child, delete the parent or take it over
    /// does not, generic rights mapped first.
    #[test]
    fn a_parent_counts_only_a_right_to_replace() {
        let (folder, config) = (sealed_folder(), sealed_file());
        let mut parent = under_program_data(ADMINISTRATORS);
        parent
            .dacl
            .as_mut()
            .unwrap()
            .push(ace(ACE_ALLOW, 0, 0x6, USERS));
        assert_eq!(machines(&parent, &folder, &config), Ok(()));
        parent
            .dacl
            .as_mut()
            .unwrap()
            .push(ace(ACE_ALLOW, 0, 0x4000_0000, ACCOUNT));
        assert_eq!(
            machines(&parent, &folder, &config),
            Ok(()),
            "GENERIC_WRITE adds and writes, it does not replace"
        );
        for mask in [0x40, 0x1_0000, 0x4_0000, 0x8_0000, 0x1000_0000] {
            let mut open = under_program_data(ADMINISTRATORS);
            open.dacl
                .as_mut()
                .unwrap()
                .push(ace(ACE_ALLOW, CONTAINER_INHERIT, mask, USERS));
            let why = machines(&open, &folder, &config).expect_err("a right to replace");
            assert!(why.starts_with("the parent lets"), "{mask:#x}: {why}");
        }
    }

    /// #3666 — what an elevated save leaves (Setup, `roomlerd enroll
    /// --machine-global`) is the machine's, whether the folder belongs to
    /// the group or to an administrator's own account, and an
    /// administrator's own entry opens nothing.
    #[test]
    fn what_an_elevated_save_leaves_is_the_machines() {
        let parent = under_program_data(ADMINISTRATORS);
        assert_eq!(machines(&parent, &sealed_folder(), &sealed_file()), Ok(()));
        let mut folder = sealed_folder();
        folder.owner = ADMIN.into();
        folder
            .dacl
            .as_mut()
            .unwrap()
            .push(ace(ACE_ALLOW, OICI, FULL, ADMIN));
        assert_eq!(machines(&parent, &folder, &sealed_file()), Ok(()));
    }

    /// #3666 — a deny is never credited: an allow for an account that is
    /// not an administrator counts whatever a deny beside it says. A wrong
    /// answer may only stop a device, never trust a file.
    #[test]
    fn a_deny_is_never_credited() {
        let mut config = sealed_file();
        config.dacl.as_mut().unwrap().splice(
            0..0,
            [ace(ACE_DENY, 0, 0x2, USERS), ace(ACE_ALLOW, 0, 0x2, USERS)],
        );
        assert!(closed_as_found(&config, PLANT, "c", admin).is_err());
    }

    /// #3666 — generic rights are mapped before they are read: `GENERIC_WRITE`
    /// writes a file, `GENERIC_ALL` replaces what a folder holds.
    #[test]
    fn generic_rights_are_mapped_before_the_as_found_check() {
        let mut config = sealed_file();
        config
            .dacl
            .as_mut()
            .unwrap()
            .push(ace(ACE_ALLOW, 0, 0x4000_0000, ACCOUNT));
        assert!(closed_as_found(&config, PLANT, "c", admin).is_err());
        let mut parent = under_program_data(ADMINISTRATORS);
        parent
            .dacl
            .as_mut()
            .unwrap()
            .push(ace(ACE_ALLOW, 0, 0x1000_0000, ACCOUNT));
        assert!(closed_as_found(&parent, REPLACE, "p", admin).is_err());
    }

    /// #3666 — an inherit-only entry does not apply to the entry it is on;
    /// an owner that is not an administrator may always change the DACL.
    #[test]
    fn an_inherit_only_entry_does_not_count_and_an_owner_does() {
        let mut folder = sealed_folder();
        folder
            .dacl
            .as_mut()
            .unwrap()
            .push(ace(ACE_ALLOW, OICI | INHERIT_ONLY, FULL, USERS));
        assert_eq!(closed_as_found(&folder, PLANT, "f", admin), Ok(()));
        let mut owned = sealed_folder();
        owned.owner = ACCOUNT.into();
        let why = closed_as_found(&owned, PLANT, "f", admin).expect_err("its owner's");
        assert!(why.contains("f is owned by"), "{why}");
    }

    /// #3666 — the check fails closed: a NULL DACL, and an entry of a kind
    /// it does not read, are not closed.
    #[test]
    fn a_null_dacl_and_an_unknown_entry_are_not_closed() {
        let mut null = sealed_file();
        null.dacl = None;
        assert!(closed_as_found(&null, PLANT, "c", admin).is_err());
        let mut odd = sealed_file();
        odd.dacl.as_mut().unwrap().push(ace(9, 0, 0, ""));
        let why = closed_as_found(&odd, PLANT, "c", admin).expect_err("unknown");
        assert!(why.contains("type 9"), "{why}");
    }

    /// #3666 — `.prev` is read by the same rule, on its own: a copy that an
    /// account other than an administrator may write is not sealed by R.
    #[test]
    fn a_previous_copy_another_account_may_write_is_not_closed() {
        let mut prev = sealed_file();
        prev.dacl
            .as_mut()
            .unwrap()
            .push(ace(ACE_ALLOW, 0, 0x0012_019f, ACCOUNT));
        assert!(closed_as_found(&prev, PLANT, ".prev", admin).is_err());
    }

    /// #3666 — while the machine folder holds a config, the parent's cut
    /// keeps a replace right that an account other than an administrator
    /// holds, as found: cut in the same pass, the check that follows would
    /// pass a folder moved in through it. An administrator's own entry, and
    /// a right that only adds, are cut as before.
    #[test]
    fn the_parent_cut_spares_a_replace_right_while_a_config_is_there() {
        let delete_child = ace(ACE_ALLOW, CONTAINER_INHERIT, 0x40, USERS);
        let aces = vec![
            ace(ACE_ALLOW, OICI, FULL, SYSTEM),
            delete_child.clone(),
            ace(ACE_ALLOW, 0, 0x6, ACCOUNT),
            ace(ACE_ALLOW, OICI, FULL, ADMIN),
        ];
        let spare = |a: &Ace| map_generic(a.mask) & REPLACE != 0 && !admin(&a.sid);
        let plan = parent_cut(&sd(ADMINISTRATORS, true, aces.clone()), spare).expect("a cut");
        assert_eq!(
            plan,
            vec![
                ace(ACE_ALLOW, OICI, FULL, SYSTEM),
                delete_child.clone(),
                ace(ACE_ALLOW, OICI, READ_EXECUTE, ADMIN),
            ]
        );
        let plan = parent_cut(&sd(ADMINISTRATORS, true, aces), |_| false).expect("a cut");
        assert!(!plan.contains(&delete_child), "{plan:?}");
    }

    /// #4488 — the parents measured against the two `icacls` runs Setup's seal
    /// replaced: each parent's entries of its own as read before, and the DACL
    /// `icacls` left (`None`: a NULL DACL). In SDDL, `XA` a conditional allow.
    /// Y1 was R6 measured again; the four parents of the seal's end-shape cell
    /// in `roomler-setup` are C1, C2, C8 and C1 again.
    const SEAL_SHAPES: [(&str, Option<&str>, &str); 50] = [
        ("C1", Some(""), "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"),
        (
            "C2",
            Some("(A;OICI;FA;;;BG)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)",
        ),
        (
            "C3",
            Some("(A;;FA;;;SY)(A;OICI;0x1200a9;;;BA)"),
            "(A;;FA;;;SY)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
        ),
        (
            "C4",
            Some("(D;OICI;0x40000;;;BG)(D;;0x2;;;SY)(A;OICI;FA;;;BG)"),
            "(D;OICI;0x40000;;;BG)(D;;0x2;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)",
        ),
        (
            "C5",
            Some("(A;OICI;FA;;;BG)(A;OICI;0x1200a9;;;BU)(A;OICI;FA;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;BG)(A;OICI;0x1200a9;;;BU)(A;OICI;FA;;;SY)",
        ),
        (
            "C6",
            Some("(A;;FA;;;BG)(A;OICIIO;GA;;;BG)(A;;FA;;;SY)(A;OICIIO;GA;;;SY)"),
            "(A;;FA;;;BG)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICIIO;GA;;;BG)(A;;FA;;;SY)(A;OICIIO;GA;;;SY)",
        ),
        (
            "C7",
            Some("(A;OICIIO;FA;;;CO)(A;OICI;0x1200a9;;;BU)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICIIO;FA;;;CO)(A;OICI;0x1200a9;;;BU)",
        ),
        (
            "C8",
            Some("(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"),
            "(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
        ),
        (
            "C9",
            Some("(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BG)"),
            "(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BG)",
        ),
        (
            "C10",
            Some("(A;OICI;FA;;;SY)(A;OICI;FA;;;BU)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BU)",
        ),
        (
            "R1",
            Some("(A;OI;FA;;;BG)(A;CI;FA;;;BU)"),
            "(A;OI;FA;;;BG)(A;CI;FA;;;BU)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        ),
        (
            "R2",
            Some("(A;OICINP;FA;;;BG)(A;OIIO;FA;;;BU)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICINP;FA;;;BG)(A;OIIO;FA;;;BU)",
        ),
        (
            "R3",
            Some("(A;;FA;;;BG)(A;OICI;FA;;;BU)"),
            "(A;;FA;;;BG)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BU)",
        ),
        (
            "R4",
            Some("(A;OICI;FA;;;BG)(D;OICI;0x40000;;;BU)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)(D;OICI;0x40000;;;BU)",
        ),
        (
            "R5",
            Some("(D;OICI;0x40000;;;SY)(A;OICI;FA;;;BG)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)",
        ),
        (
            "R6",
            Some("(A;OICI;0x1200a9;;;SY)(A;OICI;FA;;;BG)(A;OICI;0x120116;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)(A;OICI;0x120116;;;SY)",
        ),
        (
            "R7",
            Some("(A;CI;FA;;;BG)(A;OI;FA;;;BU)(A;OICI;FA;;;BG)"),
            "(A;CI;FA;;;BG)(A;OI;FA;;;BU)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)",
        ),
        (
            "R8",
            Some("(A;CI;FA;;;SY)(A;OI;FA;;;BA)"),
            "(A;CI;FA;;;SY)(A;OI;FA;;;BA)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        ),
        (
            "R9",
            Some("(D;OICI;0x40000;;;BG)"),
            "(D;OICI;0x40000;;;BG)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        ),
        (
            "R10",
            Some("(A;OICI;FA;;;BA)(A;OICI;FA;;;BG)(A;;FA;;;SY)"),
            "(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BG)(A;;FA;;;SY)",
        ),
        (
            "X1",
            Some("(A;OICI;FA;;;BU)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BU)",
        ),
        (
            "X2",
            Some("(A;;FA;;;BG)(A;OICI;FA;;;BU)"),
            "(A;;FA;;;BG)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BU)",
        ),
        (
            "X3",
            Some("(A;CIIO;FA;;;BG)(A;OICI;FA;;;BU)"),
            "(A;CIIO;FA;;;BG)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BU)",
        ),
        (
            "X4",
            Some("(A;OIIO;FA;;;BG)(A;OICI;FA;;;BU)"),
            "(A;OIIO;FA;;;BG)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BU)",
        ),
        (
            "X5",
            Some("(A;CINP;FA;;;BG)(A;OICI;FA;;;BU)"),
            "(A;CINP;FA;;;BG)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BU)",
        ),
        ("X6", None, "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"),
        ("X7", Some("(XA;OICI;FA;;;WD)"), "refused"),
        ("X8", Some("(A;OICI;FA;;;BG)(XA;OICI;FA;;;WD)"), "refused"),
        (
            "X9",
            Some("(D;OICI;0x40000;;;SY)(A;OICI;FA;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        ),
        ("X10", Some(""), "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"),
        (
            "Y2",
            Some("(A;OICI;FA;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        ),
        (
            "Y3",
            Some("(A;OICI;0x1200a9;;;SY)(A;OICI;0x120116;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;0x120116;;;SY)",
        ),
        (
            "Y4",
            Some("(D;OICI;0x40000;;;SY)(A;OICI;FA;;;BG)(A;OICI;FA;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;BG)(A;OICI;FA;;;SY)",
        ),
        (
            "Y5",
            Some("(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)",
        ),
        (
            "Y6",
            Some("(D;OICI;0x40000;;;SY)(A;OICI;0x1200a9;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        ),
        (
            "Y7",
            Some("(A;OICI;0x1200a9;;;SY)(D;OICI;0x40000;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(D;OICI;0x40000;;;SY)",
        ),
        (
            "Y8",
            Some("(D;OICI;0x40000;;;SY)(D;OICI;0x2;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        ),
        (
            "Y9",
            Some("(A;OI;FA;;;SY)(A;OICI;0x1200a9;;;SY)"),
            "(A;OI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        ),
        (
            "Y11",
            Some("(A;OICI;0x1200a9;;;BA)(A;OICI;0x1200a9;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        ),
        (
            "Y12",
            Some("(A;OICI;0x120116;;;SY)(A;OICI;FA;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        ),
        (
            "Y13",
            Some("(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)(A;OICI;0x1200a9;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)(A;OICI;0x1200a9;;;SY)",
        ),
        (
            "Y14",
            Some("(A;OICI;0x1200a9;;;SY)(A;OICI;FA;;;BG)(A;OICI;FA;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)",
        ),
        (
            "Y15",
            Some("(D;OICI;0x1200a9;;;SY)(A;OICI;FA;;;BG)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)",
        ),
        (
            "Y16",
            Some("(D;OICI;FA;;;SY)(A;OICI;FA;;;BG)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)",
        ),
        (
            "Z1",
            Some("(A;CIIO;FA;;;BG)(A;OICIIO;FA;;;BU)"),
            "(A;CIIO;FA;;;BG)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICIIO;FA;;;BU)",
        ),
        (
            "Z3",
            Some("(A;OICINPIO;FA;;;BG)(A;OICI;FA;;;BU)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICINPIO;FA;;;BG)(A;OICI;FA;;;BU)",
        ),
        (
            "Z4",
            Some("(A;OICI;FA;;;WD)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;WD)",
        ),
        (
            "Z6",
            Some("(D;OICI;0x40000;;;SY)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        ),
        (
            "Z7",
            Some("(A;OICINP;FA;;;SY)(A;OICI;FA;;;BU)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICINP;FA;;;SY)(A;OICI;FA;;;BU)",
        ),
        (
            "Z8",
            Some("(A;OICIIO;FA;;;SY)(A;OICI;FA;;;BU)"),
            "(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICIIO;FA;;;SY)(A;OICI;FA;;;BU)",
        ),
    ];

    /// The ACEs of an SDDL DACL body, `(A;OICI;FA;;;SY)` each, as `read_sd`
    /// reads them: `XA` by its type alone, as an entry of a kind it does not
    /// read further.
    fn sddl_aces(text: &str) -> Vec<Ace> {
        text.split_terminator(')')
            .map(|one| {
                let f: Vec<&str> = one.strip_prefix('(').expect(one).split(';').collect();
                let kind = match f[0] {
                    "A" => ACE_ALLOW,
                    "D" => ACE_DENY,
                    "XA" => return ace(9, OICI, 0, ""),
                    other => panic!("{other}"),
                };
                let flags = f[1].as_bytes().chunks(2).fold(0, |flags, word| {
                    flags
                        | match word {
                            b"OI" => OBJECT_INHERIT,
                            b"CI" => CONTAINER_INHERIT,
                            b"NP" => 0x4,
                            b"IO" => INHERIT_ONLY,
                            other => panic!("{other:?}"),
                        }
                });
                let mask = match f[2] {
                    "FA" => FULL,
                    "GA" => 0x1000_0000,
                    hex => u32::from_str_radix(hex.trim_start_matches("0x"), 16).expect(hex),
                };
                let sid = match f[5] {
                    "SY" => SYSTEM,
                    "BA" => ADMINISTRATORS,
                    "BG" => "S-1-5-32-546",
                    "BU" => USERS,
                    "WD" => "S-1-1-0",
                    "CO" => CREATOR_OWNER,
                    other => panic!("{other}"),
                };
                ace(kind, flags, mask, sid)
            })
            .collect()
    }

    /// #4488 — the DACL Setup's seal plans for the parent is the one the two
    /// `icacls` runs it replaced left, on every parent measured: the parent's
    /// own entries, read as found, with what it inherits from `%ProgramData%`
    /// after them, which goes. An entry of its own that the writer cannot write
    /// back is a refusal that names it, an inherited one is not.
    #[test]
    fn the_parents_seal_plans_what_the_two_icacls_runs_left() {
        let inherited: Vec<Ace> = [
            ace(ACE_ALLOW, OICI, FULL, SYSTEM),
            ace(ACE_ALLOW, OICI, FULL, ADMINISTRATORS),
            ace(ACE_ALLOW, OICI | INHERIT_ONLY, FULL, CREATOR_OWNER),
            ace(ACE_ALLOW, OICI, READ_EXECUTE, USERS),
            ace(ACE_ALLOW, CONTAINER_INHERIT, 0x116, USERS),
        ]
        .into_iter()
        .map(|a| Ace {
            flags: a.flags | INHERITED,
            ..a
        })
        .collect();
        for (name, own, sealed) in SEAL_SHAPES {
            // C8, C9 and X10 were found protected, inheriting nothing.
            let found = match own {
                None => Sd {
                    owner: ADMINISTRATORS.into(),
                    protected: true,
                    dacl: None,
                },
                Some(own) if ["C8", "C9", "X10"].contains(&name) => {
                    sd(ADMINISTRATORS, true, sddl_aces(own))
                }
                Some(own) => {
                    let mut aces = sddl_aces(own);
                    aces.extend(inherited.iter().cloned());
                    sd(ADMINISTRATORS, false, aces)
                }
            };
            let plan = parent_seal(&found);
            if sealed == "refused" {
                let why = plan.expect_err(name);
                assert!(why.contains("(type 9)"), "{name}: {why}");
            } else {
                assert_eq!(plan, Ok(sddl_aces(sealed)), "{name}");
            }
        }

        let mut odd = sd(ADMINISTRATORS, false, sealed_aces(OICI));
        odd.dacl.as_mut().unwrap()[1].flags |= 0x40;
        let why = parent_seal(&odd).expect_err("an audit flag on an allow");
        assert!(why.contains("flags"), "{why}");
        let mut object = sd(ADMINISTRATORS, false, sealed_aces(OICI));
        object.dacl.as_mut().unwrap().push(ace(5, OICI, 0, ""));
        let why = parent_seal(&object).expect_err("an object allow");
        assert!(why.contains("(type 5)"), "{why}");
        let mut handed_down = sd(ADMINISTRATORS, false, inherited.clone());
        handed_down
            .dacl
            .as_mut()
            .unwrap()
            .push(ace(9, OICI | INHERITED, 0, ""));
        assert_eq!(
            parent_seal(&handed_down),
            Ok(sddl_aces("(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)")),
            "an inherited entry goes, whatever its kind"
        );
    }

    /// FR-145 P3b-3 — the take's trust transition keeps, of a folder's own
    /// entries, only the allows for SYSTEM and Administrators, in their
    /// order: another account's allows and denies go, so does a deny that
    /// names Administrators, and so does every inherited entry. SYSTEM and
    /// Administrators then hold full control as the seal gives it, so the
    /// former owner's entries alone are never written as an empty DACL.
    #[test]
    fn the_takes_dacl_keeps_only_system_and_administrators_allows_with_full_control() {
        let found = |protected: bool, own: &str| {
            let mut aces = sddl_aces(own);
            aces.push(ace(ACE_ALLOW, OICI | INHERITED, READ_EXECUTE, USERS));
            sd(ACCOUNT, protected, aces)
        };
        assert_eq!(
            taken_dacl(&found(
                false,
                "(A;OICI;FA;;;BG)(D;OICI;0x40;;;BA)(A;;0x1200a9;;;BA)(D;;FA;;;WD)"
            )),
            sddl_aces("(A;;0x1200a9;;;BA)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"),
            "another account's entries, every deny and what is inherited go"
        );
        assert_eq!(
            taken_dacl(&found(true, "(A;OICI;FA;;;BG)")),
            sddl_aces("(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"),
            "the former owner's entry alone: SYSTEM and Administrators with full control"
        );
        assert_eq!(
            taken_dacl(&found(
                false,
                "(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BG)"
            )),
            sddl_aces("(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"),
            "full control already: kept in its order"
        );
        let null = Sd {
            owner: ACCOUNT.into(),
            protected: false,
            dacl: None,
        };
        assert_eq!(
            taken_dacl(&null),
            sddl_aces("(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"),
            "a NULL DACL"
        );
    }

    /// FR-145 — the switch's WARN names the variable that turned the switch
    /// off: `ROOMLER_NODE_MACHINE_TREE_HELD=0` when that alias did, never the
    /// `ROOMLERD_` name nobody set. A child process runs it: the switch is read
    /// from the process environment, and a site warns once a process.
    #[cfg(windows)]
    #[test]
    fn the_switch_warn_names_the_variable_that_turned_it_off() {
        const CHILD: &str = "ROOMLER_NODE_TEST_SWITCH_WARN";
        const CHECKED: &str = "switch warn case: checked";
        if std::env::var_os(CHILD).is_some() {
            let log = roomler_log_capture::Captured::default();
            let subscriber = roomler_log_capture::fmt(log.clone())
                .with_target(false)
                .finish();
            let on =
                roomler_log_capture::with_default(subscriber, || held_switch_on("machine tree"));
            assert!(!on, "the alias turned the switch off");
            let text = log.text();
            let warned: Vec<&str> = text.lines().filter(|l| l.contains("WARN")).collect();
            assert!(
                matches!(
                    warned[..],
                    [line] if line.contains("machine tree: ROOMLER_NODE_MACHINE_TREE_HELD=0")
                        && !line.contains("ROOMLERD_")
                ),
                "{text}"
            );
            println!("{CHECKED}");
            return;
        }
        let module = module_path!();
        let test = format!(
            "{}::the_switch_warn_names_the_variable_that_turned_it_off",
            module.split_once("::").map_or(module, |(_, rest)| rest)
        );
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("ROOMLER_NODE_MACHINE_TREE_HELD", "0")
            .env_remove("ROOMLERD_MACHINE_TREE_HELD")
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{said}");
        assert!(said.contains(CHECKED), "the child ran the case: {said}");
    }

    /// FR-145 P3b-3 — the tests compare accounts, never spellings. SDDL text
    /// spells some accounts with a two-letter alias (`LG` for this computer's
    /// built-in Guest, `LA` for its built-in Administrator, `BG`, `BA`, `SY`,
    /// …), where `whoami` and a SID read through the system spell them in
    /// full: an entry names an account whichever way either side spells it.
    #[cfg(windows)]
    #[test]
    fn an_entry_names_its_account_whatever_the_spelling() {
        use super::test_support::{GUESTS, local_guest, names, same_account};
        let Some(guest) = local_guest() else {
            panic!("this test needs an account of this computer: this process runs as none");
        };
        for spelled in ["LG", guest.as_str()] {
            let found = format!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;{spelled})");
            assert!(names(&found, &guest), "{found} names {guest}");
            assert!(!names(&found, GUESTS), "{found} names no entry for Guests");
        }
        assert!(names("D:(A;;FA;;;BG)", GUESTS), "BG is Guests");
        assert!(
            names(&format!("D:(A;;FA;;;{GUESTS})"), "BG"),
            "Guests in full is BG"
        );
        // A runner that runs as this computer's built-in Administrator owns
        // what it makes as `LA` in SDDL, and as its SID in `whoami`.
        let (domain, _) = guest.rsplit_once('-').unwrap();
        assert!(
            same_account("LA", &format!("{domain}-500")),
            "LA is RID 500"
        );
        assert!(!same_account("LA", &guest), "and not the Guest account");
    }

    #[cfg(windows)]
    pub(crate) mod on_ntfs {
        use super::super::test_support::*;
        use super::super::*;

        /// A waiting host's tree holding what no reader loads: a file in the
        /// machine folder and `staging\` with a file in it, each made by this
        /// process. The tree, and those entries with the folder and the parent.
        fn waiting_tree_holding_files(root: &Path) -> (MachineTree, Vec<PathBuf>) {
            let tree = waiting_tree(root);
            let staging = tree.folder().join("staging");
            std::fs::create_dir(&staging).unwrap();
            std::fs::write(staging.join("received.bin"), b"r").unwrap();
            std::fs::write(tree.folder().join("notes.txt"), b"n").unwrap();
            let entries = vec![
                tree.parent().to_path_buf(),
                tree.folder().to_path_buf(),
                staging.clone(),
                staging.join("received.bin"),
                tree.folder().join("notes.txt"),
            ];
            (tree, entries)
        }

        /// Each entry's owner and DACL in SDDL, printed for the measurements.
        fn sddls(cell: &str, entries: &[PathBuf]) -> Vec<String> {
            entries
                .iter()
                .map(|entry| {
                    let got = sddl(entry);
                    println!("SDDL {cell} {} {got}", entry.display());
                    got
                })
                .collect()
        }

        /// A save that must close `%ProgramData%\roomler` or `peer-auth\`, and
        /// may not change that folder's DACL, stops with that folder's path
        /// and the reason, keeps nothing aside and leaves every entry as
        /// found. Once that folder is given to Administrators and its DACL is
        /// reset (`takeown /a`, then `icacls /reset`, as the smoke doc says),
        /// the same save goes through.
        #[test]
        fn a_save_that_cannot_close_the_parent_or_peer_auth_stops_with_every_entry_as_found() {
            if !elevated_or_skip("a save that cannot close a folder it must") {
                return;
            }
            let Some(guest) = local_guest() else {
                assert!(
                    std::env::var_os("ROOMLERD_TEST_REQUIRE_ELEVATED").is_none(),
                    "this lane must run as an account of this computer"
                );
                eprintln!(
                    "SKIPPED a save that cannot close a folder it must: this process does not \
                     run as an account of this computer, so this test proved nothing here"
                );
                return;
            };
            // Only what each entry's owner and DACL grant: never a privilege.
            disable_dacl_override_privileges();
            // The remedy the smoke doc gives, from an elevated shell: the
            // folder to Administrators (`takeown /a`), then `icacls /reset`.
            fn remedy(path: &Path) -> bool {
                let taken =
                    std::process::Command::new(crate::appdirs::system32_tool("takeown.exe"))
                        .arg("/f")
                        .arg(path)
                        .arg("/a")
                        .output()
                        .is_ok_and(|o| o.status.success());
                taken && icacls(path, &["/reset"])
            }
            // The same, as the cleanup when an assertion fails first.
            struct Reset(PathBuf);
            impl Drop for Reset {
                fn drop(&mut self) {
                    remedy(&self.0);
                }
            }
            let stops = |tree: &MachineTree, refused: &Path, cell: &str| {
                let key = tree.keys().join("66f0c0ffee00000000000a01.json");
                let entries = vec![
                    tree.parent().to_path_buf(),
                    tree.folder().to_path_buf(),
                    tree.keys(),
                    key.clone(),
                    tree.prev(),
                ];
                let found = sddls(&format!("{cell}-before"), &entries);
                let why = keep_aside_what_was_not_the_machines(tree, Outgoing::Kept, Switches::ON)
                    .expect_err("the save stops");
                assert!(
                    why.contains(&refused.display().to_string())
                        && why.contains(
                            "could not be closed while the save judges what it holds \
                             (this process may not change its DACL)"
                        ),
                    "{why}"
                );
                assert_eq!(sddls(&format!("{cell}-after"), &entries), found, "as found");
                let aside: Vec<_> = std::fs::read_dir(tree.folder())
                    .unwrap()
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|name| name.ends_with(".set-aside"))
                    .collect();
                assert!(aside.is_empty(), "nothing kept aside: {aside:?}");
                assert_eq!(std::fs::read(&key).unwrap(), b"k");
                assert_eq!(std::fs::read(tree.prev()).unwrap(), b"c");
                assert!(
                    remedy(refused),
                    "{} is given to Administrators and reset",
                    refused.display()
                );
                assert_eq!(
                    keep_aside_what_was_not_the_machines(tree, Outgoing::Kept, Switches::ON),
                    Ok(()),
                    "the same save, once {} is given to Administrators and reset",
                    refused.display()
                );
            };
            let holding_a_key_and_a_copy = |root: &Path| {
                let tree = waiting_tree(root);
                std::fs::create_dir(tree.keys()).unwrap();
                std::fs::write(tree.keys().join("66f0c0ffee00000000000a01.json"), b"k").unwrap();
                std::fs::write(tree.prev(), b"c").unwrap();
                tree
            };

            // `%ProgramData%\roomler`, the first to close: the local Guest owns
            // it, and it gives this process no right to change its DACL. The
            // folder keeps its entries as they are, so that its own open stays
            // as it was.
            let root = tempfile::tempdir().unwrap();
            let tree = holding_a_key_and_a_copy(root.path());
            assert!(icacls(tree.folder(), &["/inheritance:d"]));
            let _reset = Reset(tree.parent().to_path_buf());
            assert!(icacls(tree.parent(), &["/setowner", &format!("*{guest}")]));
            assert!(icacls(
                tree.parent(),
                &[
                    "/inheritance:r",
                    "/grant:r",
                    "*S-1-5-18:(RX)",
                    "*S-1-5-32-544:(RX)",
                    "*S-1-5-32-545:(RX)",
                ],
            ));
            stops(&tree, tree.parent(), "S-p");

            // `peer-auth\`, the last to close, once the parent and the folder
            // are held: Administrators own it, its owner may only read its
            // DACL, and Users may add to it.
            let root = tempfile::tempdir().unwrap();
            let tree = holding_a_key_and_a_copy(root.path());
            set_own_entries(tree.parent(), "D:(A;;0x40;;;BG)");
            let _reset = Reset(tree.keys());
            assert!(icacls(&tree.keys(), &["/reset"]));
            assert!(icacls(&tree.keys(), &["/setowner", "*S-1-5-32-544"]));
            assert!(icacls(
                &tree.keys(),
                &[
                    "/inheritance:r",
                    "/grant:r",
                    "*S-1-3-4:(RC)",
                    "*S-1-5-32-545:(OI)(CI)(M)",
                ],
            ));
            stops(&tree, &tree.keys(), "S-k");
        }

        /// What a save's keep-aside pass holds of the machine folder changes
        /// nothing in it, and the folder and its parent end as they were.
        #[test]
        fn closing_the_machine_folder_for_a_save_changes_nothing_it_holds() {
            if !elevated_or_skip("the machine folder held for a save") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let (tree, entries) = waiting_tree_holding_files(root.path());
            let found = sddls("K4-before", &entries);
            assert_eq!(
                keep_aside_what_was_not_the_machines(&tree, Outgoing::Kept, Switches::ON),
                Ok(())
            );
            assert_eq!(sddls("K4-after", &entries), found);
        }

        /// While a save holds the machine folder, it is SYSTEM's and
        /// Administrators' alone, and nothing it holds changes; once the save
        /// lets go, the folder is as it was.
        #[test]
        fn the_machine_folder_is_closed_while_a_save_holds_it() {
            if !elevated_or_skip("the machine folder while a save holds it") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let (tree, entries) = waiting_tree_holding_files(root.path());
            let found = sddls("K5-before", &entries);
            let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).unwrap();
            let held = sddls("K5-held", &entries);
            assert!(
                sealed(&held[1], true),
                "the folder is closed while a save holds it: {}",
                held[1]
            );
            assert_eq!(
                held[0], found[0],
                "the parent, closed as found, is as it was"
            );
            assert_eq!(held[2..], found[2..], "what it holds is unchanged");
            drop(closed);
            assert_eq!(sddls("K5-after", &entries), found);
        }

        /// A DACL written through a folder's handle is kept as given, its
        /// inherited entries and its protection included, and nothing the
        /// folder holds changes.
        #[test]
        fn a_dacl_written_through_a_folders_handle_is_kept_as_given_and_unprotected() {
            if !elevated_or_skip("a DACL written through a folder's handle") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let (tree, entries) = waiting_tree_holding_files(root.path());
            let found = sddls("M-d-before", &entries);
            let folder = win::open(tree.folder(), win::Kind::Dir, false, true)
                .unwrap()
                .unwrap();
            let (_, as_found) = win::read_found(&folder.file).unwrap();
            println!("SDDL M-d-dacl {} {as_found}", tree.folder().display());
            assert!(as_found.starts_with("D:AI("), "{as_found}");
            win::set_own(&folder.file, CLOSED, true).unwrap();
            let closed = sddls("M-d-closed", &entries);
            assert!(sealed(&closed[1], true), "{}", closed[1]);
            assert_eq!(closed[2..], found[2..], "nothing the folder holds changes");
            win::set_own(&folder.file, &as_found, false).unwrap();
            assert_eq!(sddls("M-d-after", &entries), found);
        }

        /// Whether the account `sid` may read and change the DACL of the entry
        /// at `path` (`READ_CONTROL | WRITE_DAC`), and all it may do there,
        /// as the system's own access check answers for that SID alone, with
        /// no logon: what its ownership and the entries naming it give it.
        fn may_change_dacl(path: &Path, sid: &str) -> (bool, u32) {
            use windows_sys::Win32::Foundation::{LUID, LocalFree};
            use windows_sys::Win32::Security::Authorization::{
                AUTHZ_ACCESS_REPLY, AUTHZ_ACCESS_REQUEST, AUTHZ_RM_FLAG_NO_AUDIT,
                AUTHZ_SKIP_TOKEN_GROUPS, AuthzAccessCheck, AuthzFreeContext,
                AuthzFreeResourceManager, AuthzInitializeContextFromSid,
                AuthzInitializeResourceManager,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
                SDDL_REVISION_1,
            };
            use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, PSID};
            const READ_CONTROL: u32 = 0x2_0000;
            const WRITE_DAC: u32 = 0x4_0000;
            const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
            let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() };
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: a NUL-terminated string; `sd` is LocalAlloc'd, freed below.
            let made = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide(&sddl(path)).as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                )
            };
            assert_ne!(made, 0, "{}'s descriptor", path.display());
            let mut who: PSID = std::ptr::null_mut();
            // SAFETY: a NUL-terminated string; `who` is LocalAlloc'd, freed below.
            assert_ne!(
                unsafe { ConvertStringSidToSidW(wide(sid).as_ptr(), &mut who) },
                0,
                "{sid}"
            );
            let mut rm = std::ptr::null_mut();
            // SAFETY: no callbacks and no name; `rm` is freed below.
            let ok = unsafe {
                AuthzInitializeResourceManager(
                    AUTHZ_RM_FLAG_NO_AUDIT,
                    None,
                    None,
                    None,
                    std::ptr::null(),
                    &mut rm,
                )
            };
            assert_ne!(ok, 0, "a resource manager");
            let mut context = std::ptr::null_mut();
            // SAFETY: `who` is a valid SID and `rm` a live resource manager;
            // `context` is freed below.
            let ok = unsafe {
                AuthzInitializeContextFromSid(
                    AUTHZ_SKIP_TOKEN_GROUPS,
                    who,
                    rm,
                    std::ptr::null(),
                    LUID {
                        LowPart: 0,
                        HighPart: 0,
                    },
                    std::ptr::null(),
                    &mut context,
                )
            };
            assert_ne!(ok, 0, "a context for {sid}");
            let check = |desired: u32| -> (u32, u32) {
                let request = AUTHZ_ACCESS_REQUEST {
                    DesiredAccess: desired,
                    PrincipalSelfSid: std::ptr::null_mut(),
                    ObjectTypeList: std::ptr::null_mut(),
                    ObjectTypeListLength: 0,
                    OptionalArguments: std::ptr::null_mut(),
                };
                let (mut granted, mut error) = (0u32, 0u32);
                let mut reply = AUTHZ_ACCESS_REPLY {
                    ResultListLength: 1,
                    GrantedAccessMask: &mut granted,
                    SaclEvaluationResults: std::ptr::null_mut(),
                    Error: &mut error,
                };
                // SAFETY: a live context, a request and a reply for one
                // result, and the descriptor made above.
                let ok = unsafe {
                    AuthzAccessCheck(
                        0,
                        context,
                        &request,
                        std::ptr::null_mut(),
                        sd,
                        std::ptr::null(),
                        0,
                        &mut reply,
                        std::ptr::null_mut(),
                    )
                };
                assert_ne!(ok, 0, "the access check on {}", path.display());
                (error, granted)
            };
            let (error, _) = check(READ_CONTROL | WRITE_DAC);
            let (_, all) = check(MAXIMUM_ALLOWED);
            // SAFETY: each was made above and is freed once.
            unsafe {
                AuthzFreeContext(context);
                AuthzFreeResourceManager(rm);
                LocalFree(who as _);
                LocalFree(sd as _);
            }
            (error == 0, all)
        }

        /// A machine folder whose owner is not an administrator keeps that
        /// owner while a save holds it, and the owner may not change its DACL
        /// then; once the save lets go, the owner may again. Held with SYSTEM
        /// and Administrators alone instead, the owner may.
        #[test]
        fn the_close_withholds_the_owners_rights_until_the_write_back() {
            if !elevated_or_skip("the owner's rights on a folder a save holds") {
                return;
            }
            let Some(guest) = local_guest() else {
                assert!(
                    std::env::var_os("ROOMLERD_TEST_REQUIRE_ELEVATED").is_none(),
                    "this lane must run as an account of this computer"
                );
                eprintln!(
                    "SKIPPED the owner's rights on a folder a save holds: this process does not \
                     run as an account of this computer, so this test proved nothing here"
                );
                return;
            };
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            assert!(icacls(tree.folder(), &["/setowner", &format!("*{guest}")]));
            let found = sddls("M-e-before", &[tree.folder().to_path_buf()]).remove(0);
            let as_found = may_change_dacl(tree.folder(), &guest);
            let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).unwrap();
            let held = sddls("M-e-held", &[tree.folder().to_path_buf()]).remove(0);
            let while_held = may_change_dacl(tree.folder(), &guest);
            drop(closed);
            let after = may_change_dacl(tree.folder(), &guest);
            let written_back = sddls("M-e-after", &[tree.folder().to_path_buf()]).remove(0);
            set_dacl(tree.folder(), CLOSED);
            let without = may_change_dacl(tree.folder(), &guest);
            println!(
                "AUTHZ M-e as-found={as_found:?} held={while_held:?} after={after:?} \
                 held-without-owner-rights={without:?}"
            );
            assert_eq!(written_back, found, "written back as it was found");
            assert_eq!(owner(&held), owner(&found), "the owner is kept: {held}");
            assert!(as_found.0, "as found, the owner may change the DACL");
            assert!(
                !while_held.0,
                "held, the owner may not change the DACL: {held}"
            );
            assert!(after.0, "written back, the owner may again");
            assert!(
                without.0,
                "held with SYSTEM and Administrators alone, the owner may"
            );
        }

        /// The names in `dir`, sorted.
        fn entry_names(dir: &Path) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        /// FR-145 P3b — a save's close, where the machine folder or its
        /// parent is owned by an account that is not an administrator and the
        /// folder holds a config, its copy and a key file that were not the
        /// machine's as found: each is kept aside below the machine folder, as
        /// before P3b, under the name no reader loads, keeping its owner, its
        /// DACL and what it holds. The parent, the machine folder and
        /// `peer-auth\` are written back as found. The check still refuses the
        /// tree, and a writer's walk ([`HeldPath::machine_owned_if_there`])
        /// still refuses the folder another account owns: only the keep-aside
        /// holds it.
        #[test]
        fn a_saves_close_keeps_aside_by_handle_under_a_folder_or_parent_another_account_owns() {
            if !elevated_or_skip("a save's close in a tree another account owns") {
                return;
            }
            let other = another_account();
            for (cell, theirs) in [
                ("P3b-A2-f", "the machine folder"),
                ("P3b-A2-p", "the parent"),
            ] {
                let root = tempfile::tempdir().unwrap();
                let tree = unsealed_tree(root.path());
                let name = "66f0c0ffee00000000000a01.json";
                let key = tree.keys().join(name);
                let entries = vec![
                    tree.parent().to_path_buf(),
                    tree.folder().to_path_buf(),
                    tree.config(),
                    tree.prev(),
                    tree.keys(),
                    key.clone(),
                ];
                let dir = match theirs {
                    "the parent" => tree.parent(),
                    _ => tree.folder(),
                };
                assert!(
                    icacls(dir, &["/setowner", &format!("*{other}")]),
                    "{theirs} to {other}"
                );
                let found = sddls(&format!("{cell}-before"), &entries);
                assert_eq!(
                    keep_aside_what_was_not_the_machines(
                        &tree,
                        Outgoing::Fresh(&tree.config()),
                        Switches::ON
                    ),
                    Ok(()),
                    "{theirs}"
                );
                let key_name = format!("peer-auth.{name}.set-aside");
                let aside = |file: &str| tree.folder().join(file);
                let (config, copy, key_aside) = (
                    aside("config.toml.set-aside"),
                    aside("config.toml.prev.set-aside"),
                    aside(&key_name),
                );
                assert_eq!(
                    entry_names(tree.folder()),
                    [
                        "config.toml.prev.set-aside",
                        "config.toml.set-aside",
                        "peer-auth",
                        key_name.as_str(),
                    ],
                    "{theirs}: what was not the machine's is kept aside"
                );
                assert!(
                    entry_names(&tree.keys()).is_empty(),
                    "{theirs}: no key file is left to load"
                );
                let moved = vec![
                    tree.parent().to_path_buf(),
                    tree.folder().to_path_buf(),
                    config.clone(),
                    copy.clone(),
                    tree.keys(),
                    key_aside.clone(),
                ];
                assert_eq!(
                    sddls(&format!("{cell}-after"), &moved),
                    found,
                    "{theirs}: every owner and DACL as found, under the names kept aside"
                );
                assert_eq!(std::fs::read(&config).unwrap(), b"agent_token = \"t\"\n");
                assert_eq!(std::fs::read(&copy).unwrap(), b"agent_token = \"p\"\n");
                assert_eq!(std::fs::read(&key_aside).unwrap(), br#"{"version":1}"#);
                assert!(check(&tree).is_err(), "{theirs}: still refused");
                assert!(
                    matches!(
                        HeldPath::machine_owned_if_there(tree.program_data(), tree.folder()),
                        Err(held::Refusal {
                            why: Why::Foreign { .. },
                            ..
                        })
                    ),
                    "{theirs}: a writer's walk still refuses it"
                );
            }
        }

        /// FR-145 P3b-2 — a save's close where `peer-auth\` is owned by an
        /// account that is not an administrator, below a sealed machine folder
        /// and below one another account owns: `peer-auth\` is kept aside
        /// whole, by handle, as `peer-auth.set-aside`, holding what it held,
        /// with its owner and DACL and the key file's as found. No `peer-auth\`
        /// is left for the daemon to load, and the parent and the machine
        /// folder end as found.
        #[test]
        fn a_keys_folder_another_account_owns_is_kept_aside_whole_by_handle() {
            if !elevated_or_skip("peer-auth another account owns, kept aside whole") {
                return;
            }
            let other = another_account();
            for (cell, folder_theirs) in [("P3b2-F5a-s", false), ("P3b2-F5a-f", true)] {
                let root = tempfile::tempdir().unwrap();
                let tree = enrolled_tree(root.path());
                let name = "66f0c0ffee00000000000a01.json";
                let keys = tree.keys();
                assert!(
                    icacls(&keys, &["/setowner", &format!("*{other}")])
                        && icacls(&keys, &["/grant", &format!("*{other}:(OI)(CI)F")]),
                    "{cell}: peer-auth to {other}"
                );
                if folder_theirs {
                    assert!(
                        icacls(tree.folder(), &["/setowner", &format!("*{other}")]),
                        "{cell}: the machine folder to {other}"
                    );
                }
                let found = sddls(
                    &format!("{cell}-before"),
                    &[
                        tree.parent().to_path_buf(),
                        tree.folder().to_path_buf(),
                        keys.clone(),
                        keys.join(name),
                    ],
                );
                assert_eq!(
                    keep_aside_what_was_not_the_machines(&tree, Outgoing::Kept, Switches::ON),
                    Ok(()),
                    "{cell}"
                );
                let aside = tree.folder().join("peer-auth.set-aside");
                assert!(
                    keys.symlink_metadata().is_err(),
                    "{cell}: no peer-auth is left to load"
                );
                // Below a machine folder another account owns, the copy was
                // not the machine's as found either.
                let copy = if folder_theirs {
                    "config.toml.prev.set-aside"
                } else {
                    "config.toml.prev"
                };
                assert_eq!(
                    entry_names(tree.folder()),
                    ["config.toml", copy, "peer-auth.set-aside"],
                    "{cell}: peer-auth is kept aside whole"
                );
                assert_eq!(entry_names(&aside), [name], "{cell}: with what it held");
                assert_eq!(
                    std::fs::read(aside.join(name)).unwrap(),
                    br#"{"version":1}"#
                );
                assert_eq!(
                    sddls(
                        &format!("{cell}-after"),
                        &[
                            tree.parent().to_path_buf(),
                            tree.folder().to_path_buf(),
                            aside.clone(),
                            aside.join(name),
                        ],
                    ),
                    found,
                    "{cell}: every owner and DACL as found, under the name kept aside"
                );
            }
        }

        /// FR-145 P3b-2 — a save whose keep-aside cannot hold the machine
        /// folder (`KeptBy::Refused`): here the sealed machine folder denies
        /// Administrators the right to list it, which the keep-aside's walk
        /// asks for and the close's opens do not. `peer-auth\` does not open,
        /// so it was not the machine's as found, and it is not moved: the save
        /// stops, naming it, why it is not moved and what to do. Every entry
        /// is as found, and nothing is moved.
        #[test]
        fn a_keep_aside_that_cannot_hold_the_machine_folder_stops_the_save() {
            /// Lifts the folder's deny whatever the test says, so that it can
            /// be listed and removed.
            struct Lifted<'a>(&'a Path);
            impl Drop for Lifted<'_> {
                fn drop(&mut self) {
                    let _ = icacls(self.0, &["/remove:d", "*S-1-5-32-544"]);
                }
            }
            if !elevated_or_skip("a keep-aside that cannot hold the machine folder") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            set_dacl(
                tree.folder(),
                "D:P(D;;0x1;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            );
            let lifted = Lifted(tree.folder());
            let entries = [tree.parent().to_path_buf(), tree.folder().to_path_buf()];
            let found = sddls("P3b2-F5c-before", &entries);
            let why = keep_aside_what_was_not_the_machines(&tree, Outgoing::Kept, Switches::ON)
                .expect_err("the save stops");
            assert_eq!(sddls("P3b2-F5c-after", &entries), found, "as found");
            drop(lifted);
            assert!(
                why.contains(&format!(
                    "{} was not the machine's as found",
                    tree.keys().display()
                )),
                "it names peer-auth: {why}"
            );
            assert!(
                why.contains(&format!(
                    "it is not moved ({} could not be used",
                    tree.folder().display()
                )),
                "why: the keep-aside could not hold the machine folder: {why}"
            );
            assert!(why.contains("elevated prompt"), "and what to do: {why}");
            assert_eq!(
                entry_names(tree.folder()),
                ["config.toml", "config.toml.prev", "peer-auth"],
                "nothing is moved"
            );
        }

        /// FR-145 P3b-2 — an I/O error while a save keeps aside what was not
        /// the machine's as found: a key file that another account may
        /// change, held open by a handle that shares no delete, is not moved.
        /// The save stops, naming it and what to do, and the key file stays
        /// where it is, holding what it held.
        #[test]
        fn a_key_file_that_cannot_be_moved_stops_the_save() {
            if !elevated_or_skip("a key file that cannot be moved") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            let key = tree.keys().join("66f0c0ffee00000000000a01.json");
            assert!(icacls(
                &key,
                &["/grant", &format!("*{}:(M)", another_account())]
            ));
            let held = held_open(&key);
            let why = keep_aside_what_was_not_the_machines(&tree, Outgoing::Kept, Switches::ON)
                .expect_err("the save stops");
            drop(held);
            assert!(
                why.contains(&format!("{} was not the machine's as found", key.display())),
                "it names the key file: {why}"
            );
            assert!(why.contains("it is not moved ("), "and why: {why}");
            assert!(why.contains("elevated prompt"), "and what to do: {why}");
            assert_eq!(std::fs::read(&key).unwrap(), br#"{"version":1}"#);
            assert_eq!(
                entry_names(tree.folder()),
                ["config.toml", "config.toml.prev", "peer-auth"],
                "nothing is moved"
            );
        }

        /// A waiting host's tree whose parent has entries of its own that let
        /// Guests change and delete what it holds, with a file and a folder
        /// holding a file beside the machine folder, and a file in the machine
        /// folder. The tree, and those entries with the folder and the parent.
        fn open_parent_tree_holding_files(root: &Path) -> (MachineTree, Vec<PathBuf>) {
            let tree = waiting_tree(root);
            set_own_entries(tree.parent(), "D:(A;;0x40;;;BG)(A;OICI;0x1301bf;;;BG)");
            let beside = tree.parent().join("beside");
            std::fs::create_dir(&beside).unwrap();
            std::fs::write(beside.join("kept.txt"), b"k").unwrap();
            std::fs::write(tree.parent().join("other.txt"), b"o").unwrap();
            std::fs::write(tree.folder().join("notes.txt"), b"n").unwrap();
            let entries = vec![
                tree.parent().to_path_buf(),
                tree.folder().to_path_buf(),
                beside.clone(),
                beside.join("kept.txt"),
                tree.parent().join("other.txt"),
                tree.folder().join("notes.txt"),
            ];
            (tree, entries)
        }

        /// Set the DACL of the folder at `path` as R sets one ([`win::set_sd`]),
        /// through a handle of this call's own, telling no [`Closed`] of it.
        fn set_through_its_own_handle(path: &Path, aces: &[Ace], protected: bool) {
            let entry = win::open(path, win::Kind::Dir, false, true)
                .unwrap()
                .unwrap();
            win::set_sd(&entry.file, false, Some((aces, protected))).unwrap();
        }

        /// A write that sets the DACL of the parent a save holds and then
        /// fails, so the save is not told of it, leaves the parent and every
        /// entry below it as the same write leaves a tree nothing holds.
        #[test]
        fn a_write_that_then_fails_leaves_a_held_parent_as_it_leaves_one_not_held() {
            if !elevated_or_skip("a write to a held parent that then fails") {
                return;
            }
            let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (a, entries_a) = open_parent_tree_holding_files(root_a.path());
            let (b, entries_b) = open_parent_tree_holding_files(root_b.path());
            let cut = |tree: &MachineTree| {
                parent_cut(&read(tree.parent(), win::Kind::Dir), |_| false).expect("a cut")
            };
            let (cut_a, cut_b) = (cut(&a), cut(&b));
            let closed = close_and_keep_aside(&a, Outgoing::Kept, Switches::ON).unwrap();
            let held = sddls("W-p-held", &entries_a);
            assert!(sealed(&held[0], true), "the parent is held: {}", held[0]);
            set_through_its_own_handle(a.parent(), &cut_a, false);
            drop(closed);
            set_through_its_own_handle(b.parent(), &cut_b, false);
            assert_eq!(sddls("W-p-a", &entries_a), sddls("W-p-b", &entries_b));
        }

        /// A write that seals the machine folder a save holds and then fails,
        /// so the save is not told of it, leaves the folder and what it holds
        /// as the same write leaves a tree nothing holds.
        #[test]
        fn a_write_that_then_fails_leaves_a_held_folder_as_it_leaves_one_not_held() {
            if !elevated_or_skip("a write to a held folder that then fails") {
                return;
            }
            let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (a, entries_a) = waiting_tree_holding_files(root_a.path());
            let (b, entries_b) = waiting_tree_holding_files(root_b.path());
            let seal = sealed_aces(OBJECT_INHERIT | CONTAINER_INHERIT);
            let closed = close_and_keep_aside(&a, Outgoing::Kept, Switches::ON).unwrap();
            let held = sddls("W-f-held", &entries_a);
            assert!(sealed(&held[1], true), "the folder is held: {}", held[1]);
            set_through_its_own_handle(a.folder(), &seal, true);
            drop(closed);
            set_through_its_own_handle(b.folder(), &seal, true);
            assert_eq!(sddls("W-f-a", &entries_a), sddls("W-f-b", &entries_b));
        }

        /// An entry's owner and DACL, read as R and the check read them.
        fn read(path: &Path, kind: win::Kind) -> Sd {
            let entry = win::open(path, kind, false, false).unwrap().unwrap();
            win::read_sd(&entry.file).unwrap()
        }

        /// #3666 — TrustedInstaller counts as an administrator, with no
        /// lookup.
        #[test]
        fn trusted_installer_is_an_administrator() {
            use super::super::win::{Owner, classify};
            assert_eq!(classify(TRUSTED_INSTALLER), Owner::Admin);
        }

        /// #3666 — the field's shape on a waiting host: an administrator's
        /// file, sealed, moved into the machine folder that `%ProgramData%`
        /// still lets Users add to. R leaves the folder as it is, and the
        /// check refuses it: the config is not the machine's.
        #[test]
        fn a_config_moved_into_a_waiting_folder_is_never_taken() {
            if !elevated_or_skip("a config moved into a waiting folder") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            std::fs::write(tree.config(), "agent_token = \"t\"\n").unwrap();
            set_dacl(&tree.config(), "D:P(A;;FA;;;SY)(A;;FA;;;BA)");
            let folder = sddl(tree.folder());
            repair(&tree, false);
            assert_eq!(sddl(tree.folder()), folder, "never taken");
            let why = check(&tree).expect_err("Users may add to the folder");
            assert!(
                why.contains(&tree.folder().display().to_string()),
                "the reason names the folder: {why}"
            );
            assert!(matches!(
                private_machine_config(&tree, Switches::ON),
                Err(Refusal::NotPrivate(_))
            ));
        }

        /// #3666 — while the folder holds a config, R keeps a replace right
        /// Users hold on the parent (here `FILE_DELETE_CHILD`), so the check
        /// refuses the parent at this tick and every one after: cut in the
        /// same pass, the check would pass a sealed folder moved in through
        /// it.
        #[test]
        fn a_replace_right_on_the_parent_is_kept_while_a_config_is_there() {
            if !elevated_or_skip("a replace right on the parent") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            std::fs::write(tree.config(), "agent_token = \"t\"\n").unwrap();
            set_dacl(tree.folder(), "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
            set_dacl(&tree.config(), "D:P(A;;FA;;;SY)(A;;FA;;;BA)");
            assert!(icacls(tree.parent(), &["/grant", "*S-1-5-32-545:(DC)"]));
            for tick in 0..2 {
                assert!(
                    matches!(
                        private_machine_config(&tree, Switches::ON),
                        Err(Refusal::NotPrivate(_))
                    ),
                    "tick {tick}"
                );
            }
            let kept = read(tree.parent(), win::Kind::Dir).dacl.unwrap();
            assert!(
                kept.iter()
                    .any(|a| a.sid == USERS && a.mask & 0x40 != 0 && a.flags & INHERITED == 0),
                "kept: {kept:?}"
            );
        }

        /// #4176 — the same while the folder holds only a copy a start would
        /// restore: R keeps the replace right, so the copy is refused at this
        /// tick and every one after. Cut, a later tick would read the parent
        /// as closed and pass a folder moved in through it.
        #[test]
        fn a_replace_right_on_the_parent_is_kept_while_only_a_copy_is_there() {
            if !elevated_or_skip("a replace right on the parent, a copy") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = missing_config(root.path(), MissingConfig::ReplaceRightOnTheParent);
            for tick in 0..2 {
                repair(&tree, false);
                let kept = read(tree.parent(), win::Kind::Dir).dacl.unwrap();
                assert!(
                    kept.iter()
                        .any(|a| a.sid == USERS && a.mask & 0x40 != 0 && a.flags & INHERITED == 0),
                    "tick {tick}: {kept:?}"
                );
            }
        }

        /// #4176 — while only a copy is there, R leaves the tree as it found
        /// it unless the copy, the folder and the keys were the machine's as
        /// found, inherited entries counted, and the check refuses the copy at
        /// this tick and the next: the parent, the folder, the copy, the keys
        /// folder and a key file each read as they were found.
        #[test]
        fn while_only_a_copy_is_there_a_tree_that_was_not_the_machines_is_left_as_found() {
            if !elevated_or_skip("a copy in a tree that was not the machine's") {
                return;
            }
            let mut wrong = Vec::new();
            for case in [
                MissingConfig::InheritOnlyFullControlOnTheParent,
                MissingConfig::WriteOnTheParentWithoutReplace,
                MissingConfig::KeyFileInheritsWrite,
            ] {
                let root = tempfile::tempdir().unwrap();
                let tree = missing_config(root.path(), case);
                let entries = [
                    tree.parent().to_path_buf(),
                    tree.folder().to_path_buf(),
                    tree.prev(),
                    tree.keys(),
                    tree.keys().join("66f0c0ffee00000000000a01.json"),
                ];
                let found: Vec<String> = entries.iter().map(|p| sddl(p)).collect();
                for tick in 0..2 {
                    repair(&tree, false);
                    let now: Vec<String> = entries.iter().map(|p| sddl(p)).collect();
                    if now != found {
                        wrong.push(format!("{case:?}, tick {tick}: {now:?}, found {found:?}"));
                    }
                    if read_machine_copy(&tree).is_ok() {
                        wrong.push(format!("{case:?}, tick {tick}: the copy passed"));
                    }
                }
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// While a config is there, R leaves the tree as it found it unless
        /// the config, the folder and the keys were the machine's as found,
        /// inherited entries counted, and a copy beside the config inherited
        /// no right for another account to change it: at this tick and the
        /// next (R, then the host's question), the parent, the folder, the
        /// config, the copy, the keys folder and a key file each read as they
        /// were found, `left` says why in one line, the same at both ticks
        /// (logged once), and the config is refused (beside a copy that
        /// inherits write, the copy's reader refuses the copy). The sealed
        /// tree, and an administrator's own entry on the config, pass at both
        /// ticks.
        #[test]
        fn while_a_config_is_there_a_tree_that_was_not_the_machines_is_left_as_found() {
            if !elevated_or_skip("a config in a tree that was not the machine's") {
                return;
            }
            let mut wrong = Vec::new();
            for case in ConfigPresent::ALL {
                let root = tempfile::tempdir().unwrap();
                let tree = config_present(root.path(), case);
                let entries = [
                    ("the parent", tree.parent().to_path_buf()),
                    ("the folder", tree.folder().to_path_buf()),
                    ("the config", tree.config()),
                    ("the copy", tree.prev()),
                    ("the keys folder", tree.keys()),
                    (
                        "a key file",
                        tree.keys().join("66f0c0ffee00000000000a01.json"),
                    ),
                ];
                let found: Vec<String> = entries.iter().map(|(_, p)| sddl(p)).collect();
                let mut said: Option<Vec<String>> = None;
                for tick in 0..2 {
                    let repairs = repair(&tree, false);
                    let passes = private_machine_config(&tree, Switches::ON).is_ok();
                    if case == ConfigPresent::ConfigAnAdministratorMayChange {
                        let taken_off = sealed(&sddl(&tree.config()), false);
                        if !passes || !taken_off {
                            wrong.push(format!(
                                "{case:?}, tick {tick}: the check passed: {passes}, \
                                 the entry taken off: {taken_off}"
                            ));
                        }
                        continue;
                    }
                    for ((name, path), was) in entries.iter().zip(&found) {
                        if sddl(path) != *was {
                            wrong.push(format!("{case:?}, tick {tick}: {name} changed"));
                        }
                    }
                    if passes != case.runs() {
                        wrong.push(format!("{case:?}, tick {tick}: the check passed: {passes}"));
                    }
                    let copy = read_checked(&tree.prev(), 1 << 20).is_ok();
                    if copy == (case == ConfigPresent::CopyInheritsWrite) {
                        wrong.push(format!("{case:?}, tick {tick}: the copy read: {copy}"));
                    }
                    let lines = usize::from(case != ConfigPresent::Sealed);
                    if repairs.left.len() != lines {
                        let left = repairs.left.len();
                        wrong.push(format!("{case:?}, tick {tick}: {left} lines left"));
                    }
                    if said.as_ref().is_some_and(|before| *before != repairs.left) {
                        wrong.push(format!("{case:?}, tick {tick}: not the line of tick 0"));
                    }
                    said = Some(repairs.left);
                }
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// #4176 — an administrator's own write entry gets the same answer on
        /// the copy of a missing config as on the config: with the repair on,
        /// the entry is taken off and the check passes; with it off, the check
        /// refuses it.
        #[test]
        fn an_administrators_entry_is_answered_alike_on_the_copy_and_on_the_config() {
            if !elevated_or_skip("an administrator's entry on the copy") {
                return;
            }
            for repair_on in [true, false] {
                let switches = Switches {
                    repair: repair_on,
                    ..Switches::ON
                };
                let root = tempfile::tempdir().unwrap();
                let tree = enrolled_tree(root.path());
                assert!(icacls(
                    &tree.config(),
                    &["/grant", &format!("*{}:(M)", me())]
                ));
                let config = private_machine_config(&tree, switches).is_ok();
                let root = tempfile::tempdir().unwrap();
                let tree = missing_config(root.path(), MissingConfig::CopyAnAdministratorMayChange);
                assert_eq!(
                    private_machine_config(&tree, switches),
                    Err(Refusal::Absent)
                );
                let copy = matches!(read_machine_copy(&tree), Ok(Some(_)));
                assert_eq!((copy, config), (repair_on, repair_on), "repair {repair_on}");
            }
        }

        /// #4176 — with no config, R takes the machine folder for a copy that
        /// was the machine's as found, as it does for a config: an
        /// administrator's own entry on the folder (Explorer's prompt) is taken
        /// off. A copy in a folder another account could add to leaves the
        /// folder as it was.
        #[test]
        fn the_repair_takes_the_folder_of_a_copy_that_was_the_machines() {
            if !elevated_or_skip("the folder of a copy") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = missing_config(root.path(), MissingConfig::Restorable);
            let me = me();
            assert!(icacls(
                tree.folder(),
                &["/grant", &format!("*{me}:(OI)(CI)F")]
            ));
            assert!(grants(tree.folder(), win::Kind::Dir, &me));
            repair(&tree, false);
            assert!(!grants(tree.folder(), win::Kind::Dir, &me), "taken off");
            assert!(
                sealed(&sddl(tree.folder()), true),
                "{}",
                sddl(tree.folder())
            );

            let root = tempfile::tempdir().unwrap();
            let tree = missing_config(root.path(), MissingConfig::CopyInAnOpenFolder);
            let folder = sddl(tree.folder());
            repair(&tree, false);
            assert_eq!(sddl(tree.folder()), folder, "left as it was");
        }

        /// #3666 — R seals a `.prev` only when it was closed as found: a copy
        /// an account other than an administrator may write is left as it
        /// is, and never read back.
        #[test]
        fn a_previous_copy_another_account_may_write_is_left_and_never_read() {
            if !elevated_or_skip("a previous copy another account may write") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            repair(&tree, true);
            assert!(icacls(&tree.prev(), &["/grant", "*S-1-5-32-546:(M)"]));
            let prev = sddl(&tree.prev());
            repair(&tree, false);
            assert_eq!(sddl(&tree.prev()), prev, "left as it is");
            assert_eq!(check(&tree), Ok(()));
            assert!(read_checked(&tree.prev(), 1 << 20).is_err());
        }

        /// Whether `path`'s DACL holds an entry for `sid`, read as R reads it:
        /// by SID, whatever alias SDDL would print for it.
        fn grants(path: &Path, kind: win::Kind, sid: &str) -> bool {
            read(path, kind).dacl.unwrap().iter().any(|a| a.sid == sid)
        }

        /// An account's entry on the machine folder (Explorer's prompt leaves
        /// `(OI)(CI)F`) makes the check refuse. #3666 — an administrator's own
        /// entry, the prompt's usual case, the repair takes off: the folder is
        /// Administrators', protected, SYSTEM and Administrators alone, and
        /// the check passes again. Another account's it leaves until an
        /// elevated save, since that account could have chosen what the
        /// config holds.
        #[test]
        fn an_entry_for_another_account_on_the_machine_folder_is_refused_until_repaired() {
            if !elevated_or_skip("the machine folder's repair") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            repair(&tree, false);
            assert_eq!(check(&tree), Ok(()), "a repaired tree passes");
            for (account, an_administrator) in [(me(), true), (GUESTS.to_string(), false)] {
                assert!(icacls(
                    tree.folder(),
                    &["/grant", &format!("*{account}:(OI)(CI)F")]
                ));
                let why = check(&tree).expect_err("another account may change the machine folder");
                assert!(
                    why.contains(&tree.folder().display().to_string()),
                    "the reason names the entry: {why}"
                );
                repair(&tree, false);
                if !an_administrator {
                    assert!(check(&tree).is_err(), "left until an elevated save");
                    assert!(grants(tree.folder(), win::Kind::Dir, &account));
                    repair(&tree, true);
                }
                let folder = sddl(tree.folder());
                assert_eq!(owner(&folder), "BA", "{account}: {folder}");
                assert!(sealed(&folder, true), "{account}: {folder}");
                assert_eq!(check(&tree), Ok(()), "{account}");
            }
        }

        /// The design's R cell, with the owner rule the operator chose: on the
        /// parent an administrator's own entry is cut to read and execute
        /// (#3666: another account's replace right is kept while a config is
        /// there, `a_replace_right_on_the_parent_is_kept_while_a_config_is_there`),
        /// below it the account is gone, an entry an administrator's own
        /// account owns is given to Administrators, and SYSTEM keeps the
        /// record it owns.
        #[test]
        fn repair_cuts_an_accounts_entry_and_keeps_every_other_owner() {
            if !elevated_or_skip("the parent's repair") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            let me = me();
            std::fs::write(tree.record(), b"{}").unwrap();
            assert!(icacls(&tree.record(), &["/setowner", "*S-1-5-18"]));
            assert!(icacls(
                tree.parent(),
                &["/grant", &format!("*{me}:(OI)(CI)F")]
            ));
            assert!(icacls(
                tree.folder(),
                &["/grant", &format!("*{me}:(OI)(CI)F")]
            ));
            repair(&tree, false);
            let parent = read(tree.parent(), win::Kind::Dir).dacl.unwrap();
            assert!(
                parent.iter().any(|a| a.sid == me
                    && a.mask == READ_EXECUTE
                    && a.flags == OBJECT_INHERIT | CONTAINER_INHERIT),
                "cut to read and execute on the parent: {parent:?}"
            );
            for (entry, kind) in [
                (tree.folder().to_path_buf(), win::Kind::Dir),
                (tree.config(), win::Kind::File),
                (tree.prev(), win::Kind::File),
                (tree.keys(), win::Kind::Dir),
                (tree.record(), win::Kind::File),
            ] {
                let got = sddl(&entry);
                assert!(!grants(&entry, kind, &me), "{}: {got}", entry.display());
                assert!(protected(&got), "{}: {got}", entry.display());
            }
            assert_eq!(
                owner(&sddl(&tree.record())),
                "SY",
                "SYSTEM keeps its record"
            );
            assert_eq!(
                owner(&sddl(&tree.config())),
                "BA",
                "an administrator's file"
            );
            assert_eq!(check(&tree), Ok(()));
        }

        /// The design's cell: once repaired, an entry added to the machine
        /// folder again (the prompt, a second time) does not reach the config.
        #[test]
        fn an_entry_on_the_folder_never_reaches_the_config_after_repair() {
            if !elevated_or_skip("the config's own protection") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            repair(&tree, false);
            let before = sddl(&tree.config());
            assert!(icacls(
                tree.folder(),
                &["/grant", "*S-1-5-32-546:(OI)(CI)F"]
            ));
            assert_eq!(sddl(&tree.config()), before);
            assert!(sealed(&before, false), "{before}");
        }

        /// The brief's cell: a config another account owns is refused, the
        /// repair leaves it and its folder as they are, and the host runs the
        /// device as one with no machine enrollment.
        #[test]
        fn a_config_another_account_owns_is_refused_and_left_alone() {
            if !elevated_or_skip("a config another account owns") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            let other = local_guest().unwrap_or_else(|| USERS.to_string());
            assert!(icacls(&tree.config(), &["/setowner", &format!("*{other}")]));
            let config = sddl(&tree.config());
            let folder = sddl(tree.folder());
            repair(&tree, false);
            assert_eq!(sddl(&tree.config()), config, "never adopted");
            assert_eq!(sddl(tree.folder()), folder, "a waiting host's folder");
            assert!(matches!(
                private_machine_config(&tree, Switches::ON),
                Err(Refusal::NotPrivate(_))
            ));
        }

        /// A `%ProgramData%\roomler` another account owns (a person's daemon
        /// made it, staging a received file before the service ever ran) is
        /// refused, and the repair leaves it as it is: its owner may change
        /// anything below it. The host runs the device as one with no
        /// machine enrollment, and `keep-system-context` reads no record.
        #[test]
        fn a_parent_another_account_owns_is_refused_and_left_alone() {
            if !elevated_or_skip("a parent another account owns") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            std::fs::write(tree.record(), b"{}").unwrap();
            repair(&tree, false);
            assert_eq!(check(&tree), Ok(()), "a repaired tree passes");
            let other = local_guest().unwrap_or_else(|| USERS.to_string());
            assert!(icacls(tree.parent(), &["/setowner", &format!("*{other}")]));
            let parent = sddl(tree.parent());
            repair(&tree, false);
            assert_eq!(
                sddl(tree.parent()),
                parent,
                "left as it is, its owner included"
            );
            let refused = format!("{} is owned by", tree.parent().display());
            let why = check(&tree).expect_err("a parent another account owns");
            assert!(why.contains(&refused), "the reason names the parent: {why}");
            assert!(matches!(
                private_machine_config(&tree, Switches::ON),
                Err(Refusal::NotPrivate(_))
            ));
            let why = read_record(&tree, Switches::ON).expect_err("no record is read below it");
            assert!(why.contains(&refused), "{why}");
        }

        /// The brief's cell: a machine folder that is not a plain folder is
        /// refused, and the repair never touches what it leads to.
        #[test]
        fn a_folder_that_leads_elsewhere_is_refused_and_never_repaired() {
            if !elevated_or_skip("a machine folder that leads elsewhere") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            let elsewhere = root.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            std::fs::write(elsewhere.join("config.toml"), "agent_token = \"t\"\n").unwrap();
            std::fs::remove_dir(tree.folder()).unwrap();
            junction(tree.folder(), &elsewhere);
            let target = sddl(&elsewhere);
            let config = sddl(&elsewhere.join("config.toml"));
            repair(&tree, true);
            assert_eq!(sddl(&elsewhere), target);
            assert_eq!(sddl(&elsewhere.join("config.toml")), config);
            let why = check(&tree).expect_err("a junction for a machine folder");
            assert!(why.contains("link"), "{why}");
            assert!(!machine_config_opens(&tree, Switches::ON));
        }

        /// The same one level down: a keys folder that is a junction is
        /// refused after the rest of the tree was repaired, and what it
        /// leads to is never touched.
        #[test]
        fn a_keys_folder_that_leads_elsewhere_is_refused_and_never_repaired() {
            if !elevated_or_skip("a keys folder that leads elsewhere") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            repair(&tree, false);
            assert_eq!(check(&tree), Ok(()), "a repaired tree passes");
            let elsewhere = root.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            let key = elsewhere.join("66f0c0ffee00000000000a01.json");
            std::fs::write(&key, br#"{"version":1}"#).unwrap();
            std::fs::remove_dir_all(tree.keys()).unwrap();
            junction(&tree.keys(), &elsewhere);
            let target = sddl(&elsewhere);
            let key_sd = sddl(&key);
            repair(&tree, false);
            assert_eq!(sddl(&elsewhere), target);
            assert_eq!(sddl(&key), key_sd);
            let why = check(&tree).expect_err("a junction for a keys folder");
            assert!(why.contains("link"), "{why}");
        }

        /// The brief's cell and the operator's rule: a keys folder that an
        /// administrator's own account owns (this box's case) is given to
        /// Administrators and kept, with its key; a stray file beside the
        /// keys that the daemon never loads is left alone.
        #[test]
        fn an_administrators_keys_folder_is_taken_for_administrators_and_kept() {
            if !elevated_or_skip("the keys folder's owner") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            let me = me();
            assert!(icacls(&tree.keys(), &["/setowner", &format!("*{me}")]));
            let key = tree.keys().join("66f0c0ffee00000000000a01.json");
            let stray = tree.keys().join("66f0c0ffee00000000000a01.json.minted.bak");
            std::fs::write(&stray, b"x").unwrap();
            assert!(icacls(&stray, &["/setowner", "*S-1-5-32-546"]));
            let stray_before = sddl(&stray);
            repair(&tree, false);
            let keys = sddl(&tree.keys());
            assert_eq!(owner(&keys), "BA", "{keys}");
            assert!(sealed(&keys, true), "{keys}");
            assert!(sealed(&sddl(&key), false));
            assert_eq!(std::fs::read(&key).unwrap(), br#"{"version":1}"#, "kept");
            assert_eq!(
                owner(&sddl(&stray)),
                owner(&stray_before),
                "not loaded, not touched"
            );
            assert_eq!(check(&tree), Ok(()));
        }

        /// The pre-rename segment wins only when it passes too. Such a folder
        /// that another account made, with no `roomler` beside it, is refused
        /// instead of run for existing first.
        #[test]
        fn an_old_segment_that_is_not_private_never_wins() {
            if !elevated_or_skip("the pre-rename segment") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            std::fs::remove_dir(tree.folder()).unwrap();
            let old = tree.parent().join(crate::appdirs::OLD_APP);
            std::fs::create_dir(&old).unwrap();
            std::fs::write(old.join("config.toml"), "agent_token = \"t\"\n").unwrap();
            let other = local_guest().unwrap_or_else(|| USERS.to_string());
            assert!(icacls(&old, &["/setowner", &format!("*{other}")]));
            assert!(icacls(
                &old.join("config.toml"),
                &["/setowner", &format!("*{other}")]
            ));
            let tree = MachineTree::under(tree.parent());
            assert_eq!(tree.folder(), old, "resolved new-then-old");
            assert!(!machine_config_opens(&tree, Switches::ON));
        }

        /// #3073, kept: the repair runs as the daemon does, with the
        /// privileges that override a DACL held but disabled, over a tree it
        /// owns none of (here SYSTEM's; in the field the signed-in person's).
        /// Each entry is written once with its final owner and DACL, so SYSTEM
        /// keeps full control of the folder and of every child, the ones it
        /// reaches only through what the folder hands down included.
        #[test]
        fn repair_keeps_system_in_a_tree_someone_else_owns() {
            if !elevated_or_skip("#3073's tree") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            // #3666 — unsealed, and repaired as a save does: the daemon's own
            // repair takes no folder that still lets Users add to it.
            let tree = unsealed_tree(root.path());
            let crashes = tree.folder().join("crashes");
            std::fs::create_dir(&crashes).unwrap();
            std::fs::write(crashes.join("a.json"), b"x").unwrap();
            assert!(icacls(tree.folder(), &["/setowner", "*S-1-5-18", "/T"]));
            disable_dacl_override_privileges();
            repair(&tree, true);
            let folder = sddl(tree.folder());
            assert_eq!(owner(&folder), "BA", "{folder}");
            assert!(sealed(&folder, true), "{folder}");
            for (child, inherited) in [(&crashes, "OICIID"), (&crashes.join("a.json"), "ID")] {
                let got = sddl(child);
                for sid in ["SY", "BA"] {
                    let ace = format!("A;{inherited};FA;;;{sid}");
                    assert!(
                        aces(&got).contains(&ace),
                        "{}: {ace} in {got}",
                        child.display()
                    );
                }
                assert!(!names(&got, USERS), "{}: {got}", child.display());
            }
            assert_eq!(
                owner(&sddl(&tree.config())),
                "SY",
                "SYSTEM keeps the files it owns"
            );
            assert_eq!(check(&tree), Ok(()));
        }

        /// A tree already as the repair leaves it is not written again: the
        /// host repairs at every tick while it waits, and a start repairs
        /// before its check.
        #[test]
        fn repair_changes_nothing_on_a_tree_already_as_it_should_be() {
            if !elevated_or_skip("a second repair") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            std::fs::write(tree.record(), b"{}").unwrap();
            let first = repair(&tree, false);
            assert!(!first.changed.is_empty(), "{first:?}");
            let entries = [
                tree.parent().to_path_buf(),
                tree.folder().to_path_buf(),
                tree.config(),
                tree.prev(),
                tree.keys(),
                tree.record(),
            ];
            let before: Vec<String> = entries.iter().map(|e| sddl(e)).collect();
            let second = repair(&tree, false);
            assert_eq!(second, Repairs::default());
            let after: Vec<String> = entries.iter().map(|e| sddl(e)).collect();
            assert_eq!(after, before);
        }

        /// A host with the service and no machine enrollment (waiting, or
        /// attended): the repair leaves the machine folder as it was, so the
        /// person's own daemon may still stage files in it, and the check says
        /// nothing at all. #4485 — `%ProgramData%\roomler` keeps an entry for
        /// another account until an elevated save of the machine config, and
        /// Users keep the right to add files and folders there that
        /// `%ProgramData%` hands down.
        #[test]
        fn a_host_with_no_machine_config_keeps_its_folder_open_and_its_check_quiet() {
            if !elevated_or_skip("a waiting host") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            assert!(icacls(
                tree.parent(),
                &["/grant", "*S-1-5-32-546:(OI)(CI)F"]
            ));
            let folder = sddl(tree.folder());
            repair(&tree, false);
            assert_eq!(
                sddl(tree.folder()),
                folder,
                "the machine folder is as it was"
            );
            let parent = sddl(tree.parent());
            assert!(
                aces(&parent).contains(&"A;OICI;FA;;;BG".to_string()),
                "another account's entry stays until an elevated save: {parent}"
            );
            assert!(
                aces(&parent).contains(&"A;CIID;DCLCRPCR;;;BU".to_string()),
                "Users may still add files and folders: {parent}"
            );
            assert_eq!(
                private_machine_config(&tree, Switches::ON),
                Err(Refusal::Absent)
            );
        }

        /// Outside a save, a repair that finds neither a machine config nor
        /// its copy in the machine folder changes nothing but the attempt
        /// record: `%ProgramData%\roomler` keeps every entry it had, an
        /// account's right to change it included, and the machine folder is
        /// as it was.
        #[test]
        fn outside_a_save_a_repair_with_no_config_or_copy_changes_only_the_record() {
            if !elevated_or_skip("a repair outside a save, with no config or copy") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            assert!(icacls(
                tree.parent(),
                &["/grant", "*S-1-5-32-546:(OI)(CI)F"]
            ));
            std::fs::write(tree.record(), b"{}").unwrap();
            let parent = sddl(tree.parent());
            let folder = sddl(tree.folder());
            let repairs = repair(&tree, false);
            assert_eq!(
                sddl(tree.parent()),
                parent,
                "the parent's entries are as they were"
            );
            assert_eq!(
                sddl(tree.folder()),
                folder,
                "the machine folder is as it was"
            );
            let record = tree.record().display().to_string();
            assert!(
                repairs.changed.iter().all(|line| line.starts_with(&record)),
                "nothing but the record is changed: {repairs:?}"
            );
        }

        /// #4485 — outside a save, with neither a machine config nor its copy,
        /// what the repair leaves on `%ProgramData%\roomler` is one line in
        /// `left`, the same at every tick, so it is logged once: for an entry
        /// another account holds there, and for an administrator's own account
        /// as its owner. A tree with neither gets no line, and no change.
        #[test]
        fn outside_a_save_a_repair_with_no_config_or_copy_says_what_it_leaves() {
            if !elevated_or_skip("what a repair with no config or copy leaves") {
                return;
            }
            let said = |tree: &MachineTree| Repairs {
                changed: Vec::new(),
                left: vec![format!(
                    "{} is left as it is until an elevated save of the machine config: the \
                     machine folder holds neither a config nor its copy",
                    tree.parent().display()
                )],
            };
            let plain_root = tempfile::tempdir().unwrap();
            let plain = waiting_tree(plain_root.path());
            assert_eq!(repair(&plain, false), Repairs::default(), "a plain tree");

            let granted_root = tempfile::tempdir().unwrap();
            let granted = waiting_tree(granted_root.path());
            assert!(icacls(
                granted.parent(),
                &["/grant", "*S-1-5-32-546:(OI)(CI)F"]
            ));
            let owned_root = tempfile::tempdir().unwrap();
            let owned = waiting_tree(owned_root.path());
            assert!(icacls(
                owned.parent(),
                &["/setowner", &format!("*{}", me())]
            ));
            for tick in 0..2 {
                assert_eq!(
                    repair(&granted, false),
                    said(&granted),
                    "another account's entry, tick {tick}"
                );
                assert_eq!(
                    repair(&owned, false),
                    said(&owned),
                    "an administrator's own account as the owner, tick {tick}"
                );
            }
        }

        /// W: a file the writer just made is given Administrators as its
        /// owner and a protected DACL of SYSTEM and Administrators alone,
        /// through its handle, before it takes any name; and a file left under
        /// the name it is made at is replaced, never written into.
        #[test]
        fn a_new_file_is_made_fresh_and_sealed_through_its_handle() {
            if !elevated_or_skip("a new file's owner") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("config.toml.tmp.1");
            std::fs::write(&path, b"left there").unwrap();
            let witness = root.path().join("witness");
            std::fs::hard_link(&path, &witness).unwrap();
            {
                use std::io::Write as _;
                let mut file = create_fresh(&path).expect("made fresh");
                file.write_all(b"new").unwrap();
                seal_new_file(&file).expect("sealed");
            }
            assert_eq!(std::fs::read(&witness).unwrap(), b"left there");
            assert_eq!(std::fs::read(&path).unwrap(), b"new");
            let got = sddl(&path);
            assert_eq!(owner(&got), "BA", "{got}");
            assert!(sealed(&got, false), "{got}");
        }

        /// `.prev` is checked where it is loaded, not with the chain: one
        /// another account owns (an old copy an earlier version made) stops
        /// nothing, the repair leaves it, and it is never read back for a
        /// recovery. The next save replaces it with a new file.
        #[test]
        fn a_previous_copy_another_account_owns_stops_nothing_and_is_never_read() {
            if !elevated_or_skip("a previous copy another account owns") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            repair(&tree, false);
            let other = local_guest().unwrap_or_else(|| USERS.to_string());
            assert!(icacls(&tree.prev(), &["/setowner", &format!("*{other}")]));
            let prev = sddl(&tree.prev());
            assert_eq!(check(&tree), Ok(()));
            assert_eq!(sddl(&tree.prev()), prev, "left as it is");
            let why = read_checked(&tree.prev(), 1 << 20).expect_err("not read back");
            assert!(why.contains("owned by an account other than"), "{why}");
            assert_eq!(
                read_checked(&tree.config(), 1 << 20).unwrap().as_deref(),
                Some(&b"agent_token = \"t\"\n"[..])
            );
        }

        /// Who owns an entry, as the repair reads it: SYSTEM and the group are
        /// trusted; this runner's own account, an administrator of this
        /// computer, is one; the built-in Guest and an account of another
        /// domain are not. The group's member list is read through
        /// netapi32's `NetLocalGroupGetMembers`, loaded at run time.
        #[test]
        fn the_owner_rule_reads_this_computers_own_account_database() {
            if !elevated_or_skip("the owner rule") {
                return;
            }
            use super::super::win::{Owner, classify};
            assert_eq!(classify(SYSTEM), Owner::Trusted);
            assert_eq!(classify(ADMINISTRATORS), Owner::Trusted);
            assert_eq!(classify(&me()), Owner::Admin, "this elevated runner");
            if let Some(guest) = local_guest() {
                assert_eq!(classify(&guest), Owner::Other);
            }
            assert_eq!(classify("S-1-5-21-1-2-3-1001"), Owner::Other);
            assert_eq!(classify(USERS), Owner::Other);
            let members = super::super::win::administrators().expect("the group's members");
            assert!(
                !members.is_empty(),
                "the Administrators group names someone"
            );
            assert!(members.iter().all(|m| m.starts_with("S-1-")), "{members:?}");
        }

        /// A machine folder another account made (a person's daemon stages
        /// received files below it before the service ever ran) keeps the
        /// device waiting: the repair never takes it over. An elevated save
        /// of the machine config does before it writes: Administrators own
        /// it, and its own entries keep only full control for SYSTEM and
        /// Administrators, its protection and its inherited entries as found.
        /// Then the repair and the check pass, and what that account made
        /// below the folder keeps its owner.
        #[test]
        fn an_elevated_save_takes_the_machine_folder_and_nothing_below_it() {
            if !elevated_or_skip("the machine folder taken by an elevated save") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            let other = local_guest().unwrap_or_else(|| USERS.to_string());
            let staging = tree.folder().join("staging");
            std::fs::create_dir(&staging).unwrap();
            for dir in [tree.folder(), staging.as_path()] {
                assert!(icacls(dir, &["/setowner", &format!("*{other}")]));
            }
            std::fs::write(tree.config(), "agent_token = \"t\"\n").unwrap();
            repair(&tree, true);
            assert!(
                matches!(
                    private_machine_config(&tree, Switches::ON),
                    Err(Refusal::NotPrivate(_))
                ),
                "without the save's adoption the device waits"
            );
            let before = sddl(tree.folder());
            let staging_owner = owner(&sddl(&staging));
            assert_ne!(staging_owner, "BA", "{staging_owner}");
            assert_eq!(adopt_machine_folder(&tree), Ok(true));
            let adopted = sddl(tree.folder());
            assert_eq!(owner(&adopted), "BA", "{adopted}");
            let mut taken = vec!["A;OICI;FA;;;BA".to_string(), "A;OICI;FA;;;SY".to_string()];
            taken.extend(aces(&before));
            assert_eq!(
                aces(&adopted),
                taken,
                "full control for SYSTEM and Administrators, then the inherited entries: {adopted}"
            );
            assert_eq!(protected(&adopted), protected(&before), "{adopted}");
            repair(&tree, true);
            assert_eq!(check(&tree), Ok(()));
            let folder = sddl(tree.folder());
            assert_eq!(owner(&folder), "BA", "{folder}");
            assert!(sealed(&folder, true), "{folder}");
            assert_eq!(
                owner(&sddl(&staging)),
                staging_owner,
                "what that account made below keeps its owner"
            );
            assert_eq!(
                adopt_machine_folder(&tree),
                Ok(false),
                "a folder Administrators own is left as it is"
            );
        }

        /// `%ProgramData%`'s own DACL, CREATOR OWNER's entry included: whoever
        /// makes a folder below it gets full control of that folder.
        const PROGRAM_DATA: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICIIO;FA;;;CO)\
                                    (A;OICI;0x1200a9;;;BU)(A;CI;0x116;;;BU)";

        /// The field's G7 tree: a person's daemon staged a received file before
        /// the service ever ran, so the parent, the machine folder and the
        /// staging folder are that person's, and the parent's entry from
        /// CREATOR OWNER names whoever made it (this test's account, here).
        fn a_tree_a_person_made(root: &std::path::Path, person: &str) -> MachineTree {
            let program_data = root.join("ProgramData");
            std::fs::create_dir(&program_data).unwrap();
            set_dacl(&program_data, PROGRAM_DATA);
            let parent = program_data.join("roomler");
            let staging = parent.join("roomler").join("staging");
            std::fs::create_dir_all(&staging).unwrap();
            for dir in [&parent, &parent.join("roomler"), &staging] {
                assert!(icacls(dir, &["/setowner", &format!("*{person}")]));
            }
            MachineTree::under(&parent)
        }

        /// G7: a parent a person made is refused, and the repair leaves it.
        /// The elevated save of the machine config takes it for
        /// Administrators, with the machine folder, before it writes: the
        /// parent's entry from CREATOR OWNER then names Administrators, its
        /// other entries stay, what the person made below keeps its owner, and
        /// the check passes.
        #[test]
        fn an_elevated_save_takes_a_parent_a_person_made() {
            if !elevated_or_skip("the parent taken by an elevated save") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let person = local_guest().unwrap_or_else(|| USERS.to_string());
            let tree = a_tree_a_person_made(root.path(), &person);
            let staging = tree.folder().join("staging");
            let staging_owner = owner(&sddl(&staging));
            // Full control for anyone but SYSTEM and Administrators (and the
            // CREATOR OWNER entry that hands it down, which applies to nothing
            // itself).
            let full_for_another = |sddl: &str| {
                aces(sddl).iter().any(|a| {
                    a.contains(";FA;")
                        && !a.ends_with(";SY")
                        && !a.ends_with(";BA")
                        && !a.ends_with(";CO")
                })
            };
            // Where an administrator's new folders are its own (a client
            // Windows' default), the entry names this test's account, as it
            // names the person in the field. Where they are the group's
            // (Windows Server's default), it names Administrators from the
            // start, and the rest still holds.
            if !full_for_another(&sddl(tree.parent())) {
                eprintln!(
                    "note: the creator's entry names Administrators here: {}",
                    sddl(tree.parent())
                );
            }
            std::fs::write(tree.config(), "agent_token = \"t\"\n").unwrap();
            repair(&tree, true);
            let why = check(&tree).expect_err("a parent a person made");
            assert!(
                why.contains(&tree.parent().display().to_string()),
                "the reason names the parent: {why}"
            );
            let before = sddl(tree.parent());

            assert_eq!(adopt_machine_parent(&tree), Ok(true));
            assert_eq!(adopt_machine_folder(&tree), Ok(true));
            let parent = sddl(tree.parent());
            assert_eq!(owner(&parent), "BA", "{parent}");
            assert!(
                !full_for_another(&parent),
                "the creator's entry names Administrators now: {parent}"
            );
            assert_eq!(protected(&parent), protected(&before), "{parent}");
            assert!(
                aces(&parent).iter().any(|a| a.ends_with(";BU")),
                "what %ProgramData% hands Users stays: {parent}"
            );
            repair(&tree, true);
            assert_eq!(check(&tree), Ok(()), "the service takes it");
            assert_eq!(
                owner(&sddl(&staging)),
                staging_owner,
                "what the person made below keeps its owner"
            );
            assert_eq!(adopt_machine_parent(&tree), Ok(false), "taken once");
        }

        /// The parent's adoption takes a plain folder only: one that leads
        /// elsewhere is refused, naming it, and what it leads to keeps its
        /// owner and DACL.
        #[test]
        fn a_parent_that_leads_elsewhere_is_never_taken_over() {
            if !elevated_or_skip("a parent that leads elsewhere, taken over") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let program_data = root.path().join("ProgramData");
            std::fs::create_dir(&program_data).unwrap();
            set_dacl(&program_data, PROGRAM_DATA);
            let elsewhere = root.path().join("elsewhere");
            std::fs::create_dir_all(elsewhere.join("roomler")).unwrap();
            let other = local_guest().unwrap_or_else(|| USERS.to_string());
            assert!(icacls(&elsewhere, &["/setowner", &format!("*{other}")]));
            let parent = program_data.join("roomler");
            junction(&parent, &elsewhere);
            let tree = MachineTree::under(&parent);
            let target = sddl(&elsewhere);
            let why = adopt_machine_parent(&tree).expect_err("never taken over");
            assert!(
                why.contains(&parent.display().to_string()),
                "the reason names the entry: {why}"
            );
            assert_eq!(sddl(&elsewhere), target);
        }

        /// The attempt record stays readable for Users: Setup reads it as the
        /// person who started it, after a background-service install failed,
        /// to say which stage failed. Nobody but SYSTEM and Administrators may
        /// change it, and `keep-system-context` still reads it.
        #[test]
        fn the_attempt_record_stays_readable_for_users() {
            if !elevated_or_skip("the attempt record's readers") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            std::fs::write(tree.record(), b"{}").unwrap();
            assert!(icacls(&tree.record(), &["/grant", "*S-1-5-32-546:(F)"]));
            repair(&tree, false);
            let record = sddl(&tree.record());
            assert!(protected(&record), "{record}");
            let mut got = aces(&record);
            got.sort();
            let mut want = vec![
                "A;;FA;;;SY".to_string(),
                "A;;FA;;;BA".to_string(),
                "A;;0x1200a9;;;BU".to_string(),
            ];
            want.sort();
            assert_eq!(got, want, "{record}");
            assert_eq!(
                read_record(&tree, Switches::ON).unwrap().as_deref(),
                Some(&b"{}"[..])
            );
            assert_eq!(repair(&tree, false), Repairs::default(), "left as it is");

            let made = root.path().join("record.json");
            let file = create_fresh(&made).unwrap();
            seal_new_record(&file).unwrap();
            drop(file);
            let mut got = aces(&sddl(&made));
            got.sort();
            assert_eq!(got, want, "a record made new");
        }

        /// The adoption takes a plain folder only: a machine folder that
        /// leads elsewhere is refused, naming it, and what it leads to keeps
        /// its owner and DACL.
        #[test]
        fn a_machine_folder_that_leads_elsewhere_is_never_taken_over() {
            if !elevated_or_skip("a machine folder that leads elsewhere, taken over") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            let elsewhere = root.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            let other = local_guest().unwrap_or_else(|| USERS.to_string());
            assert!(icacls(&elsewhere, &["/setowner", &format!("*{other}")]));
            std::fs::remove_dir(tree.folder()).unwrap();
            junction(tree.folder(), &elsewhere);
            let target = sddl(&elsewhere);
            let why = adopt_machine_folder(&tree).expect_err("never taken over");
            assert!(
                why.contains(&tree.folder().display().to_string()),
                "the reason names the entry: {why}"
            );
            assert_eq!(sddl(&elsewhere), target);
        }

        /// FR-145 P3a — the adoption takes nothing through a link on the way:
        /// with a junction where the parent goes, to a tree whose machine
        /// folder another account owns, the machine folder's adoption is
        /// refused, naming the link, and the folder it leads to keeps its
        /// owner and DACL. The parent's adoption and the repair leave it too.
        #[test]
        fn the_adoption_takes_nothing_through_a_link_on_the_way() {
            if !elevated_or_skip("the adoption beside a junction on the way") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let program_data = root.path().join("ProgramData");
            std::fs::create_dir(&program_data).unwrap();
            set_dacl(&program_data, PROGRAM_DATA);
            let elsewhere = root.path().join("elsewhere");
            let theirs = elsewhere.join("roomler");
            std::fs::create_dir_all(&theirs).unwrap();
            let other = local_guest().unwrap_or_else(|| USERS.to_string());
            assert!(icacls(&theirs, &["/setowner", &format!("*{other}")]));
            let parent = program_data.join("roomler");
            junction(&parent, &elsewhere);
            let tree = MachineTree::under(&parent);
            let target = sddl(&theirs);
            let why = adopt_machine_folder(&tree).expect_err("never taken over");
            assert!(
                why.contains(&parent.display().to_string()),
                "the reason names the link: {why}"
            );
            assert_eq!(sddl(&theirs), target, "the folder it leads to");
            assert!(adopt_machine_parent(&tree).is_err(), "the parent, never");
            let _ = repair(&tree, true);
            assert_eq!(sddl(&theirs), target, "after the repair too");
        }

        /// FR-145 P3a — the walk of the repair, the adoption, the parent's
        /// seal and a save's close refuses a path that holds a name that is
        /// not valid Unicode, saying so, and opens nothing, with or without
        /// the rights to change an owner or a DACL: below a stand-in whose
        /// machine folder is there, a name below that folder made of `k` and
        /// a lone surrogate.
        #[test]
        fn a_walk_refuses_a_name_that_is_not_valid_unicode() {
            use std::os::windows::ffi::OsStringExt as _;
            let root = tempfile::tempdir().unwrap();
            let base = root.path().join("ProgramData");
            let folder = base.join("roomler").join("roomler");
            std::fs::create_dir_all(&folder).unwrap();
            let path = folder.join(std::ffi::OsString::from_wide(&[u16::from(b'k'), 0xD800]));
            for write in [false, true] {
                let Err(why) = open_by_walk(&base, &path, win::Kind::Dir, write) else {
                    panic!("write {write}: {} was not refused", path.display());
                };
                assert!(
                    why.contains("holds a name that is not valid Unicode"),
                    "{why}"
                );
            }
        }

        /// `path` opened for reading by a handle that shares reading and
        /// writing, and no delete, as another process may hold it.
        fn held_open(path: &Path) -> std::fs::File {
            use std::os::windows::fs::OpenOptionsExt as _;
            // FILE_SHARE_READ | FILE_SHARE_WRITE.
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0x1 | 0x2)
                .open(path)
                .unwrap()
        }

        /// #4453 — a `.prev` that a start would not take is set aside under
        /// the first free name, never over one that is taken, and a link at
        /// its name is moved as itself: what it leads to stays as it is. A
        /// `.prev` a start takes stays at its name.
        #[test]
        fn a_copy_a_start_refuses_is_set_aside_under_a_free_name() {
            use std::os::windows::fs::MetadataExt as _;
            if !elevated_or_skip("a copy a start refuses, set aside") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = config_present(root.path(), ConfigPresent::Sealed);
            std::fs::write(tree.prev(), "taken").unwrap();
            assert_eq!(
                keep_aside_what_was_not_the_machines(&tree, Outgoing::Kept, Switches::ON),
                Ok(())
            );
            assert_eq!(std::fs::read_to_string(tree.prev()).unwrap(), "taken");

            let root = tempfile::tempdir().unwrap();
            let tree = config_present(root.path(), ConfigPresent::CopyInheritsWrite);
            std::fs::write(tree.prev(), "the copy").unwrap();
            let taken = tree.folder().join("config.toml.prev.set-aside");
            std::fs::write(&taken, "one set aside earlier").unwrap();
            assert_eq!(
                keep_aside_what_was_not_the_machines(&tree, Outgoing::Kept, Switches::ON),
                Ok(())
            );
            assert!(tree.prev().symlink_metadata().is_err(), "not at its name");
            assert_eq!(
                std::fs::read_to_string(&taken).unwrap(),
                "one set aside earlier"
            );
            let first_free = tree.folder().join("config.toml.prev.set-aside-1");
            assert_eq!(std::fs::read_to_string(&first_free).unwrap(), "the copy");

            let elsewhere = root.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            std::fs::write(elsewhere.join("kept"), "kept").unwrap();
            junction(&tree.prev(), &elsewhere);
            assert_eq!(
                keep_aside_what_was_not_the_machines(&tree, Outgoing::Kept, Switches::ON),
                Ok(())
            );
            assert!(tree.prev().symlink_metadata().is_err(), "the link is moved");
            let link = tree.folder().join("config.toml.prev.set-aside-2");
            assert_ne!(
                link.symlink_metadata().unwrap().file_attributes() & 0x400,
                0,
                "a link, moved as itself"
            );
            assert_eq!(
                std::fs::read_to_string(elsewhere.join("kept")).unwrap(),
                "kept"
            );
        }

        /// #4453 — a `.prev` that a start would not take, held open by a
        /// handle that shares no delete, is not moved: it stays at its name,
        /// keeping the entries it was found with as its own, none inherited.
        #[test]
        fn a_copy_a_start_refuses_that_is_held_open_keeps_the_entries_it_was_found_with() {
            if !elevated_or_skip("a copy a start refuses, held open") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = config_present(root.path(), ConfigPresent::CopyInheritsWrite);
            std::fs::write(tree.prev(), "the copy").unwrap();
            let found = read(&tree.prev(), win::Kind::File).dacl.unwrap();
            assert!(found.iter().all(|a| a.flags & INHERITED != 0), "{found:?}");
            let held = held_open(&tree.prev());
            assert_eq!(
                keep_aside_what_was_not_the_machines(&tree, Outgoing::Kept, Switches::ON),
                Ok(())
            );
            drop(held);
            assert_eq!(std::fs::read_to_string(tree.prev()).unwrap(), "the copy");
            assert!(
                !tree.folder().join("config.toml.prev.set-aside").exists(),
                "nothing is set aside"
            );
            let own: Vec<Ace> = found
                .iter()
                .map(|a| Ace {
                    flags: a.flags & !INHERITED,
                    ..a.clone()
                })
                .collect();
            let kept = read(&tree.prev(), win::Kind::File);
            assert_eq!(kept.dacl, Some(own), "the entries it was found with");
            assert!(kept.protected, "as its own");
        }

        /// #4453 — a `.prev` that a start would not take, which is neither
        /// moved (held open) nor kept as found (it has no DACL), is an `Err`
        /// that names it and what to do, and it stays as it is.
        #[test]
        fn a_copy_a_start_refuses_that_is_neither_moved_nor_kept_stops_the_save() {
            if !elevated_or_skip("a copy a start refuses, neither moved nor kept") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = config_present(root.path(), ConfigPresent::Sealed);
            std::fs::write(tree.prev(), "the copy").unwrap();
            set_dacl(&tree.prev(), "D:NO_ACCESS_CONTROL");
            let held = held_open(&tree.prev());
            let why = keep_aside_what_was_not_the_machines(&tree, Outgoing::Kept, Switches::ON)
                .expect_err("the save stops");
            drop(held);
            assert!(
                why.contains(&tree.prev().display().to_string()),
                "it names the file: {why}"
            );
            assert!(why.contains("elevated prompt"), "and what to do: {why}");
            assert_eq!(std::fs::read_to_string(tree.prev()).unwrap(), "the copy");
            assert_eq!(read(&tree.prev(), win::Kind::File).dacl, None);
        }

        /// FR-145 P3b-2 — a copy kept as found is a plain file of one link, as
        /// every other entry SYSTEM rewrites in the machine folder: a `.prev`
        /// that a start would not take and that is not moved, of two links,
        /// is not kept. The save stops, naming it, and the file behind its
        /// other link keeps its owner and DACL.
        #[test]
        fn a_copy_a_start_refuses_that_is_a_second_link_is_never_kept_as_found() {
            if !elevated_or_skip("a copy a start refuses, a second link") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = config_present(root.path(), ConfigPresent::CopyInheritsWrite);
            let elsewhere = root.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            // What a file there inherits lets Users write it: a copy a start
            // refuses, with entries that a keep as found would make its own.
            set_dacl(
                &elsewhere,
                "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OIIO;0x120116;;;BU)",
            );
            let outside = elsewhere.join("outside.txt");
            std::fs::write(&outside, "outside").unwrap();
            let _ = std::fs::remove_file(tree.prev());
            std::fs::hard_link(&outside, tree.prev()).unwrap();
            for n in 0..10 {
                let name = match n {
                    0 => "config.toml.prev.set-aside".to_string(),
                    n => format!("config.toml.prev.set-aside-{n}"),
                };
                std::fs::create_dir(tree.folder().join(name)).unwrap();
            }
            let target = sddl(&outside);
            let kept = keep_aside_what_was_not_the_machines(&tree, Outgoing::Kept, Switches::ON);
            assert_eq!(
                sddl(&outside),
                target,
                "the file behind its other link keeps its owner and DACL"
            );
            let why = kept.expect_err("the save stops");
            assert!(
                why.contains(&tree.prev().display().to_string()),
                "it names the file: {why}"
            );
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside");
        }

        /// #4488 — the parents [`SEAL_SHAPES`] was measured on, as they were
        /// made: each one's entries of its own, set by name, inheriting the
        /// rest (`D:P`: inheriting nothing; `None`: a NULL DACL). X10, a
        /// protected DACL with no entry, is not here: it gives Administrators
        /// no right to change the owner, and the seal turns no privilege on.
        const SEAL_MADE: [(&str, Option<&str>); 49] = [
            ("C1", Some("D:")),
            ("C2", Some("D:(A;OICI;FA;;;BG)")),
            ("C3", Some("D:(A;;FA;;;SY)(A;OICI;0x1200a9;;;BA)")),
            ("C4", Some("D:(D;OICI;WD;;;BG)(D;;DC;;;SY)(A;OICI;FA;;;BG)")),
            (
                "C5",
                Some("D:(A;OICI;FA;;;BG)(A;OICI;0x1200a9;;;BU)(A;OICI;FA;;;SY)"),
            ),
            ("C6", Some("D:(A;OICI;GA;;;BG)(A;OICI;GA;;;SY)")),
            ("C7", Some("D:(A;OICIIO;FA;;;CO)(A;OICI;0x1200a9;;;BU)")),
            ("C8", Some("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")),
            (
                "C9",
                Some("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BG)"),
            ),
            ("C10", Some("D:(A;OICI;FA;;;SY)(A;OICI;FA;;;BU)")),
            ("R1", Some("D:(A;OI;FA;;;BG)(A;CI;FA;;;BU)")),
            ("R2", Some("D:(A;OICINP;FA;;;BG)(A;OIIO;FA;;;BU)")),
            ("R3", Some("D:(A;;FA;;;BG)(A;OICI;FA;;;BU)")),
            ("R4", Some("D:(A;OICI;FA;;;BG)(D;OICI;WD;;;BU)")),
            ("R5", Some("D:(D;OICI;WD;;;SY)(A;OICI;FA;;;BG)")),
            (
                "R6",
                Some("D:(A;OICI;0x1200a9;;;SY)(A;OICI;FA;;;BG)(A;OICI;0x120116;;;SY)"),
            ),
            ("R7", Some("D:(A;CI;FA;;;BG)(A;OI;FA;;;BU)(A;OICI;FA;;;BG)")),
            ("R8", Some("D:(A;CI;FA;;;SY)(A;OI;FA;;;BA)")),
            ("R9", Some("D:(D;OICI;WD;;;BG)")),
            (
                "R10",
                Some("D:(A;OICI;FA;;;BA)(A;OICI;FA;;;BG)(A;;FA;;;SY)"),
            ),
            ("X1", Some("D:(A;IO;FA;;;BG)(A;OICI;FA;;;BU)")),
            ("X2", Some("D:(A;NP;FA;;;BG)(A;OICI;FA;;;BU)")),
            ("X3", Some("D:(A;CIIO;FA;;;BG)(A;OICI;FA;;;BU)")),
            ("X4", Some("D:(A;OIIO;FA;;;BG)(A;OICI;FA;;;BU)")),
            ("X5", Some("D:(A;CINP;FA;;;BG)(A;OICI;FA;;;BU)")),
            ("X6", None),
            ("X7", Some("D:(XA;OICI;FA;;;WD;(Member_of {SID(BA)}))")),
            (
                "X8",
                Some("D:(A;OICI;FA;;;BG)(XA;OICI;FA;;;WD;(Member_of {SID(BA)}))"),
            ),
            ("X9", Some("D:(D;OICI;WD;;;SY)(A;OICI;FA;;;SY)")),
            ("Y2", Some("D:(A;OICI;FA;;;SY)(A;OICI;FA;;;SY)")),
            ("Y3", Some("D:(A;OICI;0x1200a9;;;SY)(A;OICI;0x120116;;;SY)")),
            (
                "Y4",
                Some("D:(D;OICI;0x40000;;;SY)(A;OICI;FA;;;BG)(A;OICI;FA;;;SY)"),
            ),
            (
                "Y5",
                Some("D:(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)(A;OICI;FA;;;SY)"),
            ),
            ("Y6", Some("D:(D;OICI;0x40000;;;SY)(A;OICI;0x1200a9;;;SY)")),
            ("Y7", Some("D:(A;OICI;0x1200a9;;;SY)(D;OICI;0x40000;;;SY)")),
            ("Y8", Some("D:(D;OICI;0x40000;;;SY)(D;OICI;0x2;;;SY)")),
            ("Y9", Some("D:(A;OI;FA;;;SY)(A;OICI;0x1200a9;;;SY)")),
            (
                "Y11",
                Some("D:(A;OICI;0x1200a9;;;BA)(A;OICI;0x1200a9;;;SY)"),
            ),
            ("Y12", Some("D:(A;OICI;0x120116;;;SY)(A;OICI;FA;;;SY)")),
            (
                "Y13",
                Some("D:(A;OICI;FA;;;SY)(A;OICI;FA;;;BG)(A;OICI;0x1200a9;;;SY)"),
            ),
            (
                "Y14",
                Some("D:(A;OICI;0x1200a9;;;SY)(A;OICI;FA;;;BG)(A;OICI;FA;;;SY)"),
            ),
            ("Y15", Some("D:(D;OICI;0x1200a9;;;SY)(A;OICI;FA;;;BG)")),
            ("Y16", Some("D:(D;OICI;FA;;;SY)(A;OICI;FA;;;BG)")),
            ("Z1", Some("D:(A;CIIO;FA;;;BG)(A;OICIIO;FA;;;BU)")),
            ("Z3", Some("D:(A;OICINPIO;FA;;;BG)(A;OICI;FA;;;BU)")),
            ("Z4", Some("D:(A;OICI;FA;;;WD)")),
            ("Z6", Some("D:(D;OICI;0x40000;;;SY)")),
            ("Z7", Some("D:(A;OICINP;FA;;;SY)(A;OICI;FA;;;BU)")),
            ("Z8", Some("D:(A;OICIIO;FA;;;SY)(A;OICI;FA;;;BU)")),
        ];

        /// One twin for [`the_parents_seal_leaves_what_the_two_icacls_runs_left`]:
        /// a parent below a `%ProgramData%` stand-in under `root`, made as
        /// `made` says, Administrators', with a folder in it holding a file and
        /// a file beside that folder, each inheriting all it holds.
        fn seal_twin(root: &Path, made: Option<&str>) -> [PathBuf; 4] {
            std::fs::create_dir(root).unwrap();
            let parent = program_data(root).join("roomler");
            let folder = parent.join("roomler");
            std::fs::create_dir_all(&folder).unwrap();
            let config = folder.join("config.toml");
            let record = parent.join("last-system-context-attempt.json");
            std::fs::write(&config, b"x").unwrap();
            std::fs::write(&record, b"{}").unwrap();
            assert!(icacls(&parent, &["/reset", "/T"]), "{}", parent.display());
            assert!(icacls(&parent, &["/setowner", "*S-1-5-32-544"]));
            match made {
                None => set_dacl(&parent, "D:NO_ACCESS_CONTROL"),
                Some(dacl) if dacl.starts_with("D:P") => set_dacl(&parent, dacl),
                Some(dacl) => set_own_entries(&parent, dacl),
            }
            [parent, folder, config, record]
        }

        /// #4488 — Setup's seal through its one handle, against the two
        /// `icacls` runs it replaced, on twin parents made alike for each shape
        /// [`SEAL_SHAPES`] was measured on: one twin sealed by `icacls`, the
        /// other by [`seal_machine_parent`]. The parent ends Administrators',
        /// protected, with the DACL [`parent_seal`] planned from what it held,
        /// and it, the folder in it, the file in that and the file beside it
        /// read the same on both twins, owner and DACL. A parent with a
        /// conditional entry is refused, and all four are left as they were.
        #[test]
        fn the_parents_seal_leaves_what_the_two_icacls_runs_left() {
            if !elevated_or_skip("the parent's seal against icacls") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            for (name, made) in SEAL_MADE {
                let by_icacls = seal_twin(&root.path().join(format!("{name}-icacls")), made);
                let by_handle = seal_twin(&root.path().join(format!("{name}-handle")), made);
                let found = read(&by_handle[0], win::Kind::Dir);
                let before: Vec<String> = by_handle.iter().map(|e| sddl(e)).collect();
                let Ok(plan) = parent_seal(&found) else {
                    let why = seal_machine_parent(&by_handle[0]).expect_err(name);
                    assert!(why.contains("(type 9)"), "{name}: {why}");
                    let after: Vec<String> = by_handle.iter().map(|e| sddl(e)).collect();
                    assert_eq!(after, before, "{name}: left as it was");
                    continue;
                };
                assert!(icacls(&by_icacls[0], &["/setowner", "*S-1-5-32-544"]));
                assert!(icacls(
                    &by_icacls[0],
                    &[
                        "/inheritance:r",
                        "/grant:r",
                        "*S-1-5-18:(OI)(CI)F",
                        "/grant:r",
                        "*S-1-5-32-544:(OI)(CI)F"
                    ]
                ));
                assert_eq!(seal_machine_parent(&by_handle[0]), Ok(()), "{name}");
                let sealed = read(&by_handle[0], win::Kind::Dir);
                assert_eq!(sealed.owner, ADMINISTRATORS, "{name}");
                assert!(sealed.protected, "{name}");
                assert_eq!(
                    sealed.dacl,
                    Some(plan),
                    "{name}: the plan is what is written"
                );
                for (icacls_left, handle_left) in by_icacls.iter().zip(&by_handle) {
                    assert_eq!(
                        sddl(handle_left),
                        sddl(icacls_left),
                        "{name}: {} as icacls left it",
                        handle_left.display()
                    );
                }
            }
        }

        /// Put this process where the daemon is: SeBackup, SeRestore and
        /// SeTakeOwnership held but DISABLED, as in a service's SYSTEM token.
        /// A shell can hand its children a token with them enabled, and then
        /// an open or a rewrite passes that the daemon's would not (#3073).
        pub(crate) fn disable_dacl_override_privileges() {
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LUID};
            use windows_sys::Win32::Security::{
                AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
                TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
            };
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

            let mut token: HANDLE = std::ptr::null_mut();
            // SAFETY: this process's pseudo-handle; `token` is written on success.
            let opened = unsafe {
                OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token)
            };
            assert_ne!(
                opened,
                0,
                "OpenProcessToken: {}",
                std::io::Error::last_os_error()
            );
            for name in [
                "SeBackupPrivilege",
                "SeRestorePrivilege",
                "SeTakeOwnershipPrivilege",
            ] {
                let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
                let mut luid = LUID {
                    LowPart: 0,
                    HighPart: 0,
                };
                // SAFETY: a NUL-terminated name, and a LUID to write.
                let found =
                    unsafe { LookupPrivilegeValueW(std::ptr::null(), wide.as_ptr(), &mut luid) };
                assert_ne!(found, 0, "{name}: {}", std::io::Error::last_os_error());
                // Attributes 0: disabled, still held. A token that does not
                // hold the privilege is already where the test wants it.
                let state = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: 0,
                    }],
                };
                // SAFETY: a token opened for TOKEN_ADJUST_PRIVILEGES, one
                // entry, and no previous state asked for.
                let adjusted = unsafe {
                    AdjustTokenPrivileges(
                        token,
                        0,
                        &state,
                        0,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                assert_ne!(adjusted, 0, "{name}: {}", std::io::Error::last_os_error());
            }
            // SAFETY: opened above, closed once.
            unsafe { CloseHandle(token) };
        }
    }
}
