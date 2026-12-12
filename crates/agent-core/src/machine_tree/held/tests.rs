// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-145 T1-T10 — `HeldPath` never acts through a link. Each case carries
//! its control: the same act with no link succeeds, so a helper that refuses
//! everything fails them. Junctions (`mklink /J`) need no privilege; a case
//! that needs a symbolic link, Administrators as an owner, or another
//! account's folder starts with `elevated_or_skip`, which fails in CI's
//! elevated lane instead of skipping.

use std::path::{Path, PathBuf};

use super::{Below, HeldPath, Seal, Why};
use crate::machine_tree::test_support::{
    between_check_and_use, elevated_or_skip, icacls, junction, local_guest, owner, protected,
    same_account, sddl, sealed,
};

const CHECKED: &str = "held-path case: checked";
const CHILD: &str = "ROOMLER_NODE_TEST_HELD_CHILD";

fn base_of(dir: &Path) -> HeldPath {
    HeldPath::base(dir).expect("a test's own folder is a base")
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// The names in `dir`, sorted; none when it is not there.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// The one entry of `dir` whose name starts with `prefix`.
fn moved_in(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    names_in(dir)
        .into_iter()
        .filter(|n| n.starts_with(prefix))
        .map(|n| dir.join(n))
        .collect()
}

fn named(at: &Path, name: &str) -> bool {
    at.file_name().and_then(|n| n.to_str()) == Some(name)
}

/// The case `name`, in a child process of this test binary with one test
/// thread: a case that sets #3743's swap hook, which is process-wide. `true`
/// in the child, which runs the case; the parent waits for it and checks it
/// said it ran.
fn in_child(name: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let module = module_path!();
    let test = format!(
        "{}::{name}",
        module.split_once("::").map_or(module, |(_, rest)| rest)
    );
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{said}");
    assert!(said.contains(CHECKED), "the child ran the case: {said}");
    false
}

/// T1 — a junction as a middle name: `walk_sealed` is refused there, and
/// nothing is made where it leads. Control: a real folder on the way, the
/// leaf made.
#[test]
fn a_walk_refuses_a_junction_on_the_way() {
    let root = tempfile::tempdir().unwrap();
    let elsewhere = root.path().join("elsewhere");
    let base = root.path().join("base");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::create_dir(&base).unwrap();
    junction(&base.join("a"), &elsewhere);
    let refused = base_of(&base)
        .walk_sealed(&["a", "b", "crashes"], Seal::Private)
        .expect_err("a junction on the way is refused");
    assert!(matches!(refused.why, Why::Link), "{refused}");
    assert!(named(&refused.at, "a"), "{refused}");
    assert!(names_in(&elsewhere).is_empty(), "nothing made where it led");

    let control = root.path().join("control");
    std::fs::create_dir_all(control.join("a").join("b")).unwrap();
    let held = base_of(&control)
        .walk_sealed(&["a", "b", "crashes"], Seal::Private)
        .expect("a real folder on the way");
    let crashes = control.join("a").join("b").join("crashes");
    assert!(crashes.is_dir() && !is_link(&crashes), "{held:?}");
    assert!(named(held.path(), "crashes"), "{held:?}");
}

/// T2 — T1 with a directory symbolic link.
#[test]
fn a_walk_refuses_a_symbolic_link_on_the_way() {
    if !elevated_or_skip("T2: a directory symbolic link on the way") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let elsewhere = root.path().join("elsewhere");
    let base = root.path().join("base");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::create_dir(&base).unwrap();
    std::os::windows::fs::symlink_dir(&elsewhere, base.join("a")).expect("a symbolic link");
    let refused = base_of(&base)
        .walk_sealed(&["a", "b", "crashes"], Seal::Private)
        .expect_err("a symbolic link on the way is refused");
    assert!(matches!(refused.why, Why::Link), "{refused}");
    assert!(names_in(&elsewhere).is_empty(), "nothing made where it led");

    let control = root.path().join("control");
    std::fs::create_dir_all(control.join("a").join("b")).unwrap();
    base_of(&control)
        .walk_sealed(&["a", "b", "crashes"], Seal::Private)
        .expect("a real folder on the way");
    assert!(control.join("a").join("b").join("crashes").is_dir());
    println!("{CHECKED}");
}

/// T3 — once a name is held, it is renamed and a junction put at its name
/// (#3743's `between_check_and_use`): the file lands in the held folder, or
/// the walk is refused; never where the junction leads. (a) the walk's last
/// name, once held; (b) a middle name, between two halves of a walk, so the
/// second half starts below the renamed folder. (While a walk holds a folder
/// below a name, NTFS itself refuses to rename that name.)
#[test]
fn a_folder_swapped_for_a_junction_mid_walk_is_not_followed() {
    if !in_child("a_folder_swapped_for_a_junction_mid_walk_is_not_followed") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    // The swap of `dir\name`: renamed to `<name>.old`, a junction in its
    // place, to `elsewhere`.
    let swap = |dir: &Path, name: &str, elsewhere: &Path| {
        let (at, elsewhere) = (dir.join(name), elsewhere.to_path_buf());
        move || {
            std::fs::rename(&at, at.with_extension("old")).unwrap();
            junction(&at, &elsewhere);
        }
    };

    // (a) `crashes`, once the walk holds it.
    let base = root.path().join("a-case");
    let elsewhere = root.path().join("a-elsewhere");
    let b = base.join("a").join("b");
    std::fs::create_dir_all(b.join("crashes")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    between_check_and_use(swap(&b, "crashes", &elsewhere));
    let held = base_of(&base)
        .walk(&["a", "b", "crashes"])
        .unwrap()
        .expect("held");
    held.write_file("x.json", b"{}", Seal::Private)
        .expect("written below the held folder");
    assert!(is_link(&b.join("crashes")), "the swap ran");
    assert_eq!(
        names_in(&b.join("crashes.old")),
        ["x.json"],
        "where it was held"
    );
    assert!(
        names_in(&elsewhere).is_empty(),
        "nothing where the junction leads"
    );

    // (b) `a`, between `walk(["a"])` and the rest of the way.
    let base = root.path().join("b-case");
    let elsewhere = root.path().join("b-elsewhere");
    std::fs::create_dir_all(base.join("a").join("b").join("crashes")).unwrap();
    std::fs::create_dir_all(elsewhere.join("b").join("crashes")).unwrap();
    between_check_and_use(swap(&base, "a", &elsewhere));
    let a = base_of(&base).walk(&["a"]).unwrap().expect("a held");
    assert!(is_link(&base.join("a")), "the swap ran");
    let landed = base.join("a.old").join("b").join("crashes");
    match a.walk_sealed(&["b", "crashes"], Seal::Private) {
        Ok(held) => {
            held.write_file("y.json", b"{}", Seal::Private).unwrap();
            assert_eq!(names_in(&landed), ["y.json"], "{held:?}");
        }
        Err(refused) => assert!(
            matches!(refused.why, Why::Elsewhere { .. }),
            "refused because the held folder moved: {refused}"
        ),
    }
    assert!(
        names_in(&elsewhere.join("b").join("crashes")).is_empty(),
        "nothing where the junction leads"
    );
    println!("{CHECKED}");
}

/// T4 — a base reached through a junction is refused, naming its final path.
/// Control: the same base named by its 8.3 short name is accepted, as
/// GitHub's runners name `TEMP` (skipped, with a note, on a volume without
/// short names).
#[test]
fn a_base_reached_through_a_link_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real");
    std::fs::create_dir_all(real.join("base")).unwrap();
    junction(&root.path().join("j"), &real);
    let refused = HeldPath::base(&root.path().join("j").join("base"))
        .expect_err("a base through a junction is refused");
    match &refused.why {
        Why::Elsewhere { final_path } => {
            assert!(
                final_path.ends_with(Path::new("real").join("base")),
                "{refused}"
            )
        }
        other => panic!("refused as elsewhere, not {other:?}"),
    }

    let long = root.path().join("a folder with a long name");
    std::fs::create_dir(&long).unwrap();
    let short = short_path(&long);
    if short == long {
        eprintln!(
            "NOTE T4's control: this volume makes no 8.3 names; the short-name case is not exercised here"
        );
    }
    std::fs::create_dir(long.join("below")).unwrap();
    let held = HeldPath::base(&short).expect("a short name of a real folder is accepted");
    assert_eq!(held.path(), short, "named as the caller named it");
    let below = held.open_dir("below").unwrap().expect("a walk below it");
    assert!(named(below.path(), "below"), "{below:?}");
}

fn short_path(path: &Path) -> PathBuf {
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut buf = vec![0u16; 1024];
    // SAFETY: a NUL-terminated path; `buf` holds its length in units.
    let n = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(
            wide.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    } as usize;
    assert!(n > 0 && n < buf.len(), "GetShortPathNameW");
    PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))
}

/// T5 — at the name a write publishes: (a) a file symbolic link, (b) a
/// junction, (c) a hard link. (a) and (c) are replaced as names, and what
/// they led to is byte-identical; (b) is refused, nothing left behind.
/// Control: a plain file is replaced.
#[test]
fn a_write_replaces_the_name_and_never_writes_through_it() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("dir");
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&dir).unwrap();
    std::fs::create_dir(&elsewhere).unwrap();
    let held = base_of(&dir);

    // Control: a plain file.
    std::fs::write(dir.join("rec.json"), b"old").unwrap();
    held.write_file("rec.json", b"new", Seal::Private).unwrap();
    assert_eq!(std::fs::read(dir.join("rec.json")).unwrap(), b"new");

    // (c) A hard link.
    std::fs::remove_file(dir.join("rec.json")).unwrap();
    let outside2 = root.path().join("outside2.txt");
    std::fs::write(&outside2, b"theirs").unwrap();
    std::fs::hard_link(&outside2, dir.join("rec.json")).unwrap();
    held.write_file("rec.json", b"new", Seal::Private).unwrap();
    assert_eq!(std::fs::read(&outside2).unwrap(), b"theirs");
    assert_eq!(std::fs::read(dir.join("rec.json")).unwrap(), b"new");
    let one = HeldPath::base(&dir)
        .unwrap()
        .read_file("rec.json", 64)
        .expect("a file of one name");
    assert_eq!(one.as_deref(), Some(&b"new"[..]));

    // (b) A junction.
    std::fs::remove_file(dir.join("rec.json")).unwrap();
    junction(&dir.join("rec.json"), &elsewhere);
    let refused = held
        .write_file("rec.json", b"new", Seal::Private)
        .expect_err("a junction at the name is refused");
    assert!(names_in(&elsewhere).is_empty(), "{refused}");
    assert_eq!(names_in(&dir), ["rec.json"], "no temp file left: {refused}");
    assert!(is_link(&dir.join("rec.json")));

    // (a) A file symbolic link.
    if elevated_or_skip("T5 (a): a file symbolic link at the name") {
        std::fs::remove_dir(dir.join("rec.json")).unwrap();
        let outside = root.path().join("outside.txt");
        std::fs::write(&outside, b"theirs").unwrap();
        std::os::windows::fs::symlink_file(&outside, dir.join("rec.json")).unwrap();
        held.write_file("rec.json", b"new", Seal::Private).unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"theirs");
        assert!(!is_link(&dir.join("rec.json")));
        assert_eq!(std::fs::read(dir.join("rec.json")).unwrap(), b"new");
        println!("{CHECKED}: T5 (a)");
    }
}

/// T6 — a log name that is a hard link to another file: the line goes to a
/// new file of one name, and the other file is unchanged. Control: a name
/// that is not there is made, and the line written.
#[test]
fn an_append_never_writes_into_a_hard_link() {
    use std::io::Write as _;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("logs");
    std::fs::create_dir(&dir).unwrap();
    let outside = root.path().join("outside.txt");
    std::fs::write(&outside, b"theirs\n").unwrap();
    let log = dir.join("roomlerd.log.2026-11-12");
    std::fs::hard_link(&outside, &log).unwrap();
    let held = base_of(&dir);
    let mut file = held
        .append_file("roomlerd.log.2026-11-12", Seal::Readable)
        .expect("a fresh log file");
    file.write_all(b"a line\n").unwrap();
    drop(file);
    assert_eq!(std::fs::read(&outside).unwrap(), b"theirs\n");
    assert_eq!(std::fs::read(&log).unwrap(), b"a line\n");

    let mut file = held
        .append_file("roomlerd.log.2026-11-13", Seal::Readable)
        .expect("made");
    file.write_all(b"a line\n").unwrap();
    drop(file);
    assert_eq!(
        std::fs::read(dir.join("roomlerd.log.2026-11-13")).unwrap(),
        b"a line\n"
    );
}

/// T7 — `crashes` is a junction: a real, sealed `crashes` is made, the
/// junction kept beside it as `crashes.moved-<unix>`, nothing where it led.
#[test]
fn a_junction_where_the_leaf_goes_is_moved_aside() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("machine");
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&dir).unwrap();
    std::fs::create_dir(&elsewhere).unwrap();
    junction(&dir.join("crashes"), &elsewhere);
    let held = base_of(&dir)
        .sealed_dir("crashes", Seal::Private)
        .expect("a sealed folder in its place");
    let crashes = dir.join("crashes");
    assert!(crashes.is_dir() && !is_link(&crashes), "{held:?}");
    let moved = moved_in(&dir, "crashes.moved-");
    assert!(moved.len() == 1 && is_link(&moved[0]), "{moved:?}");
    assert!(names_in(&elsewhere).is_empty());
    assert!(!held.resealed());
}

/// T7b — a plain file where the leaf goes is moved aside whole, its content
/// kept, and a sealed folder made.
#[test]
fn a_file_where_the_leaf_goes_is_moved_aside() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("machine");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("crashes"), b"a file").unwrap();
    base_of(&dir)
        .sealed_dir("crashes", Seal::Private)
        .expect("a sealed folder in its place");
    assert!(dir.join("crashes").is_dir());
    let moved = moved_in(&dir, "crashes.moved-");
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(std::fs::read(&moved[0]).unwrap(), b"a file");
}

/// T8 — an Administrators-owned folder with an inherited DACL and a file in
/// it: `sealed_dir` keeps the same folder and the file, and seals it.
#[test]
fn an_open_leaf_ours_is_sealed_in_place() {
    if !elevated_or_skip("T8: an open folder Administrators own") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let crashes = root.path().join("crashes");
    std::fs::create_dir(&crashes).unwrap();
    std::fs::write(crashes.join("1-1.json"), b"{}").unwrap();
    assert!(icacls(&crashes, &["/setowner", "*S-1-5-32-544"]));
    assert!(!sealed(&sddl(&crashes), true), "inherited before");
    let held = base_of(root.path())
        .sealed_dir("crashes", Seal::Private)
        .expect("sealed in place");
    assert!(held.resealed());
    let shape = sddl(&crashes);
    assert!(sealed(&shape, true), "sealed: {shape}");
    assert_eq!(owner(&shape), "BA", "{shape}");
    assert_eq!(names_in(&crashes), ["1-1.json"], "the file is kept");
    assert!(moved_in(root.path(), "crashes.moved-").is_empty());

    // Sealed already: nothing more to do.
    let again = base_of(root.path())
        .sealed_dir("crashes", Seal::Private)
        .unwrap();
    assert!(!again.resealed());
    println!("{CHECKED}: T8");
}

/// T9 — `crashes` owned by another local account, with a file in it: moved
/// aside with its file and its owner; the new one sealed.
#[test]
fn a_leaf_another_account_owns_is_moved_aside() {
    if !elevated_or_skip("T9: a folder another account owns") {
        return;
    }
    let Some(guest) = local_guest() else {
        panic!(
            "T9 needs a local account to own the folder: this process runs as no account of this computer"
        );
    };
    let root = tempfile::tempdir().unwrap();
    let crashes = root.path().join("crashes");
    std::fs::create_dir(&crashes).unwrap();
    std::fs::write(crashes.join("keep.txt"), b"theirs").unwrap();
    assert!(icacls(&crashes, &["/setowner", &format!("*{guest}")]));
    base_of(root.path())
        .sealed_dir("crashes", Seal::Private)
        .expect("a sealed folder in its place");
    let moved = moved_in(root.path(), "crashes.moved-");
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(names_in(&moved[0]), ["keep.txt"]);
    let kept = owner(&sddl(&moved[0]));
    assert!(same_account(&kept, &guest), "its owner is kept: {kept}");
    let shape = sddl(&crashes);
    assert!(sealed(&shape, true) && owner(&shape) == "BA", "{shape}");
    assert!(names_in(&crashes).is_empty());
    println!("{CHECKED}: T9");
}

/// #3956 — `open_or_make_dir`, the machine config's `peer-auth`: a folder
/// that is not there is made sealed, Administrators its owner, and a file
/// written in it is sealed from its creation; one that is there is opened as
/// it is, inheriting what it had, never re-sealed or moved (FR-94's repair
/// decides on it, by its as-found rule); a junction there is refused, and
/// nothing is made where it leads.
#[test]
fn a_folder_another_repair_keeps_is_opened_as_it_is_or_made_sealed() {
    if !elevated_or_skip("#3956: open_or_make_dir names Administrators as the owner") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("machine");
    std::fs::create_dir(&base).unwrap();

    let made = base_of(&base)
        .open_or_make_dir("peer-auth", Seal::Private)
        .expect("made");
    assert!(!made.resealed());
    let shape = sddl(&base.join("peer-auth"));
    assert!(sealed(&shape, true) && owner(&shape) == "BA", "{shape}");
    made.write_file("66f0c0ffee00000000000a01.json", b"{}", Seal::Private)
        .expect("written");
    let file = sddl(&base.join("peer-auth").join("66f0c0ffee00000000000a01.json"));
    assert!(file_sealed(&file, false) && owner(&file) == "BA", "{file}");
    assert_eq!(
        names_in(&base.join("peer-auth")),
        ["66f0c0ffee00000000000a01.json"]
    );

    let open = base.join("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::write(open.join("kept.json"), b"{}").unwrap();
    let as_found = sddl(&open);
    assert!(!protected(&as_found), "it inherits: {as_found}");
    let held = base_of(&base)
        .open_or_make_dir("open", Seal::Private)
        .expect("opened");
    assert!(!held.resealed());
    assert_eq!(sddl(&open), as_found, "never re-sealed");
    assert_eq!(names_in(&open), ["kept.json"]);
    assert!(moved_in(&base, "open.moved-").is_empty(), "never moved");

    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    junction(&base.join("linked"), &elsewhere);
    let refused = base_of(&base)
        .open_or_make_dir("linked", Seal::Private)
        .expect_err("a junction is refused");
    assert!(matches!(refused.why, Why::Link), "{refused}");
    assert!(
        is_link(&base.join("linked")),
        "the junction is left as it is"
    );
    assert!(names_in(&elsewhere).is_empty(), "nothing made where it led");
    assert!(moved_in(&base, "linked.moved-").is_empty(), "never moved");
    println!("{CHECKED}: #3956");
}

/// FR-145 P3a — `machine_owned`, the walk of a writer of the machine
/// folder's own files: a parent, then a machine folder, that another account
/// owns is refused where the walk meets it, and left as found (its owner, its
/// DACL, what it holds); nothing is made below it. Control: the same tree
/// owned by Administrators is held as it is, never re-sealed, and a tree
/// that is not there is made sealed. `machine_owned_if_there` makes nothing.
#[test]
fn a_machine_writer_refuses_a_parent_or_folder_another_account_owns() {
    if !elevated_or_skip("P3a: a machine folder another account owns") {
        return;
    }
    let other = local_guest().unwrap_or_else(|| "S-1-5-32-546".to_string());
    for foreign in ["parent", "folder"] {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("ProgramData");
        let parent = base.join("roomler");
        let folder = parent.join("roomler");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("kept.txt"), b"theirs").unwrap();
        for dir in [&parent, &folder] {
            assert!(icacls(dir, &["/setowner", "*S-1-5-32-544"]));
        }
        let theirs = if foreign == "parent" {
            &parent
        } else {
            &folder
        };
        assert!(icacls(theirs, &["/setowner", &format!("*{other}")]));
        let found = [sddl(&parent), sddl(&folder)];
        let refused = HeldPath::machine_owned(&base, &folder, Seal::Private)
            .expect_err("a folder another account owns is refused");
        assert!(matches!(refused.why, Why::Foreign { .. }), "{refused}");
        assert_eq!(&refused.at, theirs, "{refused}");
        assert_eq!([sddl(&parent), sddl(&folder)], found, "{foreign}: as found");
        assert_eq!(names_in(&folder), ["kept.txt"], "{foreign}: nothing made");
        assert_eq!(names_in(&parent), ["roomler"], "{foreign}: nothing moved");

        // Control: Administrators its owner, the same walk holds it as it is.
        assert!(icacls(theirs, &["/setowner", "*S-1-5-32-544"]));
        let found = [sddl(&parent), sddl(&folder)];
        let held = HeldPath::machine_owned(&base, &folder, Seal::Private).expect("held");
        assert!(!held.resealed(), "{held:?}");
        assert_eq!([sddl(&parent), sddl(&folder)], found, "never re-sealed");
    }

    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("ProgramData");
    std::fs::create_dir(&base).unwrap();
    let folder = base.join("roomler").join("roomler");
    let none = HeldPath::machine_owned_if_there(&base, &folder).expect("not there");
    assert!(none.is_none());
    assert!(names_in(&base).is_empty(), "nothing made");
    HeldPath::machine_owned(&base, &folder, Seal::Private).expect("made");
    for dir in [base.join("roomler"), folder] {
        let shape = sddl(&dir);
        assert!(sealed(&shape, true) && owner(&shape) == "BA", "{shape}");
    }
    println!("{CHECKED}: P3a machine_owned");
}

/// The folder seal's shape for a file: protected; SYSTEM and Administrators
/// full control, Users read when `readable`.
fn file_sealed(sddl: &str, readable: bool) -> bool {
    let mut want = vec!["A;;FA;;;BA".to_string(), "A;;FA;;;SY".to_string()];
    if readable {
        want.insert(0, "A;;0x1200a9;;;BU".into());
    }
    let mut got = crate::machine_tree::test_support::aces(sddl);
    got.sort();
    crate::machine_tree::test_support::protected(sddl) && got == want
}

/// T16 — an open folder Administrators own is sealed in place without
/// handing the seal down: the scrub deletes, as names, a hard link and a
/// junction at names the site uses, and a hard link at a name it does not use
/// is left alone; no file outside changes its DACL or its bytes. Control: the
/// site's own plain record stays, sealed through its own handle.
#[test]
fn a_reseal_in_place_hands_nothing_down_through_a_hard_link() {
    if !elevated_or_skip("T16: hard links in a folder sealed in place") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    // As under `ProgramData`: what is made below inherits automatically (`AI`).
    assert!(icacls(
        root.path(),
        &["/grant", "*S-1-5-32-545:(OI)(CI)(RX)"]
    ));
    let outside = root.path().join("outside");
    std::fs::create_dir_all(outside.join("dir")).unwrap();
    std::fs::write(outside.join("dir").join("kept.txt"), b"kept").unwrap();
    let (t, u) = (outside.join("t.txt"), outside.join("u.txt"));
    std::fs::write(&t, b"t").unwrap();
    std::fs::write(&u, b"u").unwrap();
    let crashes = root.path().join("crashes");
    std::fs::create_dir(&crashes).unwrap();
    std::fs::hard_link(&t, crashes.join("x.dat")).unwrap();
    std::fs::hard_link(&u, crashes.join("a.json")).unwrap();
    junction(&crashes.join("b.json"), &outside.join("dir"));
    std::fs::write(crashes.join("1-1.json"), b"{}").unwrap();
    // A record SYSTEM wrote: the elevated test token makes files its user owns.
    assert!(icacls(
        &crashes.join("1-1.json"),
        &["/setowner", "*S-1-5-32-544"]
    ));
    assert!(icacls(&crashes, &["/setowner", "*S-1-5-32-544"]));
    let (t_before, u_before) = (sddl(&t), sddl(&u));

    let held = base_of(root.path())
        .sealed_dir("crashes", Seal::Readable)
        .expect("sealed in place");
    assert!(held.resealed());
    let gone = held.keep_only_plain(|n| n.ends_with(".json"), Seal::Readable);

    let (t_after, u_after) = (sddl(&t), sddl(&u));
    assert!(
        t_after == t_before && u_after == u_before,
        "no file outside changes its DACL: t {t_before} -> {t_after}; u {u_before} -> {u_after}"
    );
    assert_eq!(std::fs::read(&t).unwrap(), b"t");
    assert_eq!(std::fs::read(&u).unwrap(), b"u");
    assert_eq!(names_in(&outside.join("dir")), ["kept.txt"]);
    assert_eq!(names_in(&crashes), ["1-1.json", "x.dat"], "{gone:?}");
    let mut deleted: Vec<String> = gone
        .iter()
        .filter_map(|r| r.at.file_name()?.to_str().map(str::to_owned))
        .collect();
    deleted.sort();
    assert_eq!(deleted, ["a.json", "b.json"], "{gone:?}");
    let record = sddl(&crashes.join("1-1.json"));
    assert!(
        file_sealed(&record, true),
        "the record is sealed by its own handle: {record}"
    );
    let shape = sddl(&crashes);
    assert!(protected(&shape) && owner(&shape) == "BA", "{shape}");
    println!("{CHECKED}: T16");
}

/// Run `f` on this thread as this process's token with Administrators made
/// deny-only (`CreateRestrictedToken`, then `ImpersonateLoggedOnUser`): as a
/// worker that runs as the signed-in person, or a SYSTEM thread acting as
/// one. The thread is itself again afterwards, a panic included.
fn as_restricted<T>(f: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        CreateRestrictedToken, CreateWellKnownSid, DISABLE_MAX_PRIVILEGE, ImpersonateLoggedOnUser,
        LUA_TOKEN, RevertToSelf, SID_AND_ATTRIBUTES, TOKEN_DUPLICATE, TOKEN_QUERY,
        WinBuiltinAdministratorsSid,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    struct Revert;
    impl Drop for Revert {
        fn drop(&mut self) {
            // SAFETY: ends this thread's impersonation; no arguments.
            unsafe { RevertToSelf() };
        }
    }
    let mut process: HANDLE = std::ptr::null_mut();
    // SAFETY: the process pseudo-handle; `process` receives a token handle,
    // closed below.
    let ok = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut process,
        )
    };
    assert!(ok != 0, "{}", std::io::Error::last_os_error());
    let mut sid = [0u64; 9];
    let mut size = std::mem::size_of_val(&sid) as u32;
    // SAFETY: `sid` holds `size` bytes, aligned for a SID.
    let ok = unsafe {
        CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            std::ptr::null_mut(),
            sid.as_mut_ptr().cast(),
            &mut size,
        )
    };
    assert!(ok != 0, "{}", std::io::Error::last_os_error());
    let disable = SID_AND_ATTRIBUTES {
        Sid: sid.as_mut_ptr().cast(),
        Attributes: 0,
    };
    let mut restricted: HANDLE = std::ptr::null_mut();
    // SAFETY: a token opened for duplication, one SID to make deny-only;
    // `restricted` receives a new token handle, closed below.
    let ok = unsafe {
        CreateRestrictedToken(
            process,
            LUA_TOKEN | DISABLE_MAX_PRIVILEGE,
            1,
            &disable,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            &mut restricted,
        )
    };
    // SAFETY: the handle OpenProcessToken gave, closed once.
    unsafe { CloseHandle(process) };
    assert!(ok != 0, "{}", std::io::Error::last_os_error());
    // SAFETY: a token this process made from its own; closed once after.
    let ok = unsafe { ImpersonateLoggedOnUser(restricted) };
    let err = std::io::Error::last_os_error();
    // SAFETY: as above.
    unsafe { CloseHandle(restricted) };
    assert!(ok != 0, "{err}");
    let _revert = Revert;
    f()
}

/// T17 — a thread that acts as another account never makes an entry that
/// account owns: the token may not name Administrators as the owner, and the
/// make is refused instead of falling back to the caller as the owner.
/// Control: the same make on a thread that is itself is made, Administrators
/// its owner.
#[test]
fn nothing_is_made_for_the_account_a_thread_acts_as() {
    if !elevated_or_skip("T17: a make while the thread acts as another account") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let made = as_restricted(|| base_of(root.path()).sealed_dir("crashes", Seal::Private));
    let refused = made.expect_err("refused while the thread acts as another account");
    assert!(
        !root.path().join("crashes").exists(),
        "nothing is made: {refused}"
    );
    let held = base_of(root.path())
        .sealed_dir("crashes", Seal::Private)
        .expect("made by a thread that is itself");
    let shape = sddl(&root.path().join("crashes"));
    assert!(
        sealed(&shape, true) && owner(&shape) == "BA",
        "{shape} {held:?}"
    );
    println!("{CHECKED}: impersonation");
}

/// T18, D10 — a reader that runs as the person reaches the `Readable`
/// `crashes` below a folder it may not list: a middle folder sealed to SYSTEM
/// and Administrators, `crashes` below it `Readable` with a record in it.
/// Under a token with Administrators deny-only, `walk` passes the middle
/// folder with `FILE_READ_ATTRIBUTES` alone and reads the record. Control:
/// the same walk with that way through turned off is refused there.
#[test]
fn a_reader_as_the_person_reaches_a_readable_folder_below_a_sealed_one() {
    if !elevated_or_skip("D10: a read walk under a token with Administrators deny-only") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    {
        let mid = base_of(root.path())
            .sealed_dir("mid", Seal::Private)
            .unwrap();
        let crashes = mid.sealed_dir("crashes", Seal::Readable).unwrap();
        crashes
            .write_file("1-1.json", b"{}", Seal::Readable)
            .unwrap();
    }
    let read = as_restricted(|| {
        let held = HeldPath::base(root.path())?.walk(&["mid", "crashes"])?;
        held.expect("crashes is there").read_file("1-1.json", 64)
    });
    assert_eq!(
        read.as_ref().ok().cloned().flatten().as_deref(),
        Some(&b"{}"[..]),
        "the record is read through the folder it may not list: {read:?}"
    );
    let off = as_restricted(|| {
        super::NO_READ_THROUGH.with(|off| off.set(true));
        let walked = HeldPath::base(root.path()).and_then(|base| base.walk(&["mid", "crashes"]));
        super::NO_READ_THROUGH.with(|off| off.set(false));
        walked
    });
    let refused = off.expect_err("without the way through, the walk is refused");
    assert!(
        named(&refused.at, "mid"),
        "refused at the folder it may not list: {refused}"
    );
    println!("{CHECKED}: D10");
}

/// T10 — a tree holding a junction: what it leads to is kept, `left` names
/// it, the root stays. Control: a tree with none is removed.
#[test]
fn a_tree_removal_follows_no_link_and_leaves_what_holds_one() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("dir");
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir_all(dir.join("t").join("sub")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("keep.txt"), b"theirs").unwrap();
    std::fs::write(dir.join("t").join("sub").join("a.log"), b"x").unwrap();
    junction(&dir.join("t").join("sub").join("j"), &elsewhere);
    std::fs::create_dir_all(dir.join("u").join("sub")).unwrap();
    std::fs::write(dir.join("u").join("sub").join("a.log"), b"x").unwrap();
    std::fs::write(dir.join("u").join("b.log"), b"x").unwrap();
    let held = base_of(&dir);

    let dry = held.remove_tree("u", true).unwrap();
    assert!(dry.would_remove() && !dry.root_removed, "{dry:?}");
    assert!(
        dir.join("u").join("b.log").is_file(),
        "a dry run removes nothing"
    );

    let done = held.remove_tree("t", false).unwrap();
    assert!(elsewhere.join("keep.txt").is_file(), "{done:?}");
    assert!(!done.root_removed, "{done:?}");
    assert!(
        done.left.len() == 1 && named(&done.left[0].0, "j") && matches!(done.left[0].1, Why::Link),
        "{done:?}"
    );
    assert!(
        dir.join("t").join("sub").join("a.log").is_file(),
        "the whole tree is left"
    );

    let control = held.remove_tree("u", false).unwrap();
    assert!(
        control.root_removed && control.left.is_empty(),
        "{control:?}"
    );
    assert_eq!(control.removed_files, 2, "{control:?}");
    assert!(!dir.join("u").exists());

    let absent = held.remove_tree("v", false).unwrap();
    assert!(!absent.present && absent.left.is_empty(), "{absent:?}");
}

/// What this build does with `OBJ_DONT_REPARSE` (FR-145 records it): a name
/// with a junction in its middle, opened below a held folder with the flag.
/// Whatever the answer, the helper refuses the junction.
#[test]
fn obj_dont_reparse_is_measured_and_never_relied_on_alone() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("dir");
    let target = root.path().join("target");
    std::fs::create_dir(&dir).unwrap();
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("x"), b"x").unwrap();
    junction(&dir.join("j"), &target);
    let held = base_of(&dir);
    let answer = super::dont_reparse_answer(held.handle(), r"j\x");
    let build = std::process::Command::new(crate::appdirs::system32_tool("cmd.exe"))
        .args(["/c", "ver"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    println!("OBJ_DONT_REPARSE honoured: {answer} ({build})");
    let refused = held.walk(&["j"]).expect_err("the junction is refused");
    assert!(matches!(refused.why, Why::Link), "{refused}");
}

/// Each entry's deny entries for Administrators, taken out when a case ends,
/// passed or failed: the entry's owner may always change its DACL.
struct Undeny(Vec<PathBuf>);

impl Drop for Undeny {
    fn drop(&mut self) {
        for entry in &self.0 {
            icacls(entry, &["/remove:d", "*S-1-5-32-544", "/L"]);
        }
    }
}

/// `base`, under `root`, holding `Link`, a junction, and `plain`, a folder,
/// each denying Administrators every right, and `closed`, a folder that
/// denies them its listing, holding `link`, a junction that denies them every
/// right. No privilege is needed: each entry is this process's own, and an
/// owner may still read and change its DACL.
fn denied_entries(root: &Path) -> (PathBuf, Undeny) {
    let base = root.join("base");
    let target = root.join("target");
    std::fs::create_dir_all(base.join("plain")).unwrap();
    std::fs::create_dir_all(base.join("closed")).unwrap();
    std::fs::create_dir(&target).unwrap();
    junction(&base.join("Link"), &target);
    junction(&base.join("closed").join("link"), &target);
    let undeny = Undeny(vec![
        base.join("closed"),
        base.join("Link"),
        base.join("plain"),
        base.join("closed").join("link"),
    ]);
    for entry in &undeny.0[1..] {
        let denied = icacls(entry, &["/deny", "*S-1-5-32-544:(F)", "/L"]);
        assert!(denied, "{}", entry.display());
    }
    assert!(icacls(&undeny.0[0], &["/deny", "*S-1-5-32-544:(RD)"]));
    (base, undeny)
}

/// The system's own refusal of an open, access denied.
fn denied(why: &Why) -> bool {
    matches!(why, Why::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// FR-145 P3b-3 — a walk's open, refused access, of an entry that the held
/// folder's own listing shows as a reparse point is refused as a link, the
/// name matched without regard to case: a junction whose own DACL keeps
/// this process out, which no open of it as itself can read. Opened, made
/// where it is not there, or given the leaf policy, alike, and nothing is
/// made where it leads. Controls: a plain folder that denies the same stays
/// the system's answer, and so does the junction below a folder the walk
/// holds without its listing.
#[test]
fn a_walk_refuses_as_a_link_an_entry_it_may_not_open_that_its_folder_lists_as_one() {
    let root = tempfile::tempdir().unwrap();
    let (base, _undeny) = denied_entries(root.path());
    let held = base_of(&base);
    let refused = held
        .open_dir("link")
        .expect_err("a junction it may not open is refused");
    assert!(matches!(refused.why, Why::Link), "{refused}");
    assert!(named(&refused.at, "link"), "{refused}");
    let made = held
        .open_or_make_dir("link", Seal::Private)
        .expect_err("a junction it may not open is refused");
    assert!(matches!(made.why, Why::Link), "{made}");
    let leaf = held
        .sealed_dir("link", Seal::Private)
        .expect_err("a junction it may not open to move is refused");
    assert!(matches!(leaf.why, Why::Link), "{leaf}");
    assert!(
        names_in(&root.path().join("target")).is_empty(),
        "nothing made where it leads"
    );

    let plain = held
        .open_dir("plain")
        .expect_err("a folder it may not open is refused");
    assert!(denied(&plain.why), "{plain}");
    let unlisted = held
        .walk(&["closed", "link"])
        .expect_err("a junction it may not open is refused");
    assert!(denied(&unlisted.why), "{unlisted}");
}

/// FR-145 P3b-3 — the same entry, opened as `machine_tree::open_by_walk`
/// opens the last name (the takes, the parent's seal, a save's close), is
/// answered as a link too. Control: the plain folder that denies the same
/// stays the system's answer.
#[test]
fn an_open_any_below_refused_on_an_entry_its_folder_lists_as_a_link_is_a_link() {
    let root = tempfile::tempdir().unwrap();
    let (base, _undeny) = denied_entries(root.path());
    let held = base_of(&base);
    let below = held.open_any_below("link", super::READ_CONTROL);
    assert!(matches!(below, Err(Below::Link)), "{below:?}");
    let plain = held.open_any_below("plain", super::READ_CONTROL);
    assert!(
        matches!(&plain, Err(Below::Failed(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
        "{plain:?}"
    );
}

/// `GetCurrentProcessToken`'s pseudo-handle: this process's token, to query.
const PROCESS_TOKEN: windows_sys::Win32::Foundation::HANDLE = -4isize as _;
/// `GetCurrentThreadToken`'s pseudo-handle: this thread's own token, to query.
const THREAD_TOKEN: windows_sys::Win32::Foundation::HANDLE = -5isize as _;

/// The attributes `SeRestorePrivilege` has in `token` (`TokenPrivileges`), or
/// `None` where the token does not hold it or cannot be read.
fn restore_attributes(token: windows_sys::Win32::Foundation::HANDLE) -> Option<u32> {
    use windows_sys::Win32::Foundation::LUID;
    use windows_sys::Win32::Security::{
        GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_RESTORE_NAME,
        TOKEN_PRIVILEGES, TokenPrivileges,
    };
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    // SAFETY: a NUL-terminated name, and a LUID to write.
    if unsafe { LookupPrivilegeValueW(std::ptr::null(), SE_RESTORE_NAME, &mut luid) } == 0 {
        return None;
    }
    let mut len = 0u32;
    // SAFETY: a size query: no buffer, and `len` to write.
    unsafe { GetTokenInformation(token, TokenPrivileges, std::ptr::null_mut(), 0, &mut len) };
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` holds `len` bytes, aligned for the struct.
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenPrivileges,
            buf.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    };
    if read == 0 {
        return None;
    }
    let privileges = buf.as_ptr().cast::<TOKEN_PRIVILEGES>();
    // SAFETY: the struct the call wrote, and the count of entries it holds,
    // each within `buf`.
    let held: &[LUID_AND_ATTRIBUTES] = unsafe {
        std::slice::from_raw_parts(
            (*privileges).Privileges.as_ptr(),
            (*privileges).PrivilegeCount as usize,
        )
    };
    held.iter()
        .find(|p| p.Luid.LowPart == luid.LowPart && p.Luid.HighPart == luid.HighPart)
        .map(|p| p.Attributes)
}

/// FR-145 P3b-3 (T78) — the take's second open runs with the right to restore
/// files and directories in effect on its own thread alone, for that open
/// alone (`restoring`): inside, the thread acts on a token of its own in which
/// the right is on; the process token holds the right disabled before, inside
/// and after; and afterwards the thread acts as itself again, a panic inside
/// included. The process is first put where a prompt from the Start menu and
/// the service are, the right held but disabled, whatever shell started it
/// and whatever ran before: from there only the take can turn it on.
#[test]
fn the_take_turns_the_restore_right_on_for_its_thread_alone_and_reverts() {
    use windows_sys::Win32::Security::SE_PRIVILEGE_ENABLED;
    if !elevated_or_skip("T78: the take's right to restore files, on its thread alone") {
        return;
    }
    crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
    let disabled = |at: &str| {
        let attributes = restore_attributes(PROCESS_TOKEN);
        assert!(
            attributes.is_some_and(|it| it & SE_PRIVILEGE_ENABLED == 0),
            "{at}, the process token holds the right, disabled: {attributes:?}"
        );
    };
    disabled("before");
    let process = restore_attributes(PROCESS_TOKEN);
    assert!(!super::impersonating(), "the test thread acts as itself");
    let inside = super::restoring(|| {
        (
            super::impersonating(),
            restore_attributes(THREAD_TOKEN),
            restore_attributes(PROCESS_TOKEN),
        )
    })
    .expect("an elevated token may turn the right on");
    assert!(inside.0, "inside, the thread acts on a token of its own");
    assert!(
        inside.1.is_some_and(|it| it & SE_PRIVILEGE_ENABLED != 0),
        "the right is on in the thread's own token: {:?}",
        inside.1
    );
    assert!(
        inside.2.is_some_and(|it| it & SE_PRIVILEGE_ENABLED == 0),
        "inside, the process token holds the right, disabled: {:?}",
        inside.2
    );
    assert_eq!(inside.2, process, "inside, the process token is unchanged");
    assert!(!super::impersonating(), "after, the thread acts as itself");
    disabled("after");
    assert_eq!(restore_attributes(PROCESS_TOKEN), process, "after too");
    let panicked = std::panic::catch_unwind(|| {
        super::restoring::<()>(|| panic!("T78: a panic inside the take's second open"))
    });
    assert!(panicked.is_err(), "the panic came out");
    assert!(
        !super::impersonating(),
        "the thread acts as itself after a panic inside"
    );
    disabled("after a panic inside");
    assert_eq!(
        restore_attributes(PROCESS_TOKEN),
        process,
        "and the process token is unchanged"
    );
    println!("{CHECKED}: restoring");
}

/// FR-145 P3b-3 (T78) — a thread that already acts as another account is
/// refused the take's second open, which never runs; what the thread acts as
/// is left as it was. Control: the same thread, itself again, is not
/// impersonating.
#[test]
fn the_take_refuses_its_second_open_to_a_thread_that_acts_as_another_account() {
    use windows_sys::Win32::Security::{ImpersonateSelf, RevertToSelf, SecurityImpersonation};
    struct Revert;
    impl Drop for Revert {
        fn drop(&mut self) {
            // SAFETY: ends this thread's impersonation; no arguments.
            unsafe { RevertToSelf() };
        }
    }
    assert!(!super::impersonating(), "the test thread acts as itself");
    // SAFETY: the impersonation level alone; reverted by the guard below.
    let on = unsafe { ImpersonateSelf(SecurityImpersonation) };
    assert_ne!(on, 0, "{}", std::io::Error::last_os_error());
    let revert = Revert;
    let mut ran = false;
    let refused = super::restoring(|| ran = true);
    assert!(
        refused.is_err() && !ran,
        "refused, and never run: {refused:?}"
    );
    assert!(
        super::impersonating(),
        "what the thread acts as is left as it was"
    );
    drop(revert);
    assert!(!super::impersonating(), "itself again");
}

/// FR-145 P3b-3 (T78) — the take's second open opens what the first could
/// not, below the same held folder, and never through a link: a folder that
/// denies Administrators every right is opened, a plain folder; a junction
/// that denies them every right is opened as the junction itself (the caller
/// refuses it as a link), and what it leads to keeps its owner and DACL. The
/// process holds the rights that override a DACL disabled first, as a prompt
/// from the Start menu and the service do: the open has only what the take
/// turns on for its own thread.
#[test]
fn the_takes_second_open_opens_a_folder_that_keeps_administrators_out_and_never_a_link_through() {
    use std::os::windows::fs::MetadataExt as _;
    const WRITE: u32 = super::READ_CONTROL | super::WRITE_DAC | super::WRITE_OWNER;
    if !elevated_or_skip("T78: the take's second open below a held folder") {
        return;
    }
    crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
    let root = tempfile::tempdir().unwrap();
    let (base, _undeny) = denied_entries(root.path());
    let target = sddl(&root.path().join("target"));
    let held = base_of(&base);
    let first = held.open_any_below("plain", WRITE);
    assert!(
        matches!(&first, Err(Below::Failed(e)) if e.raw_os_error() == Some(5)),
        "the first open is refused: {first:?}"
    );
    let plain = held
        .open_any_below_to_take("plain", WRITE)
        .expect("the second open opens it")
        .expect("it is there");
    let meta = plain.metadata().unwrap();
    assert!(
        meta.is_dir() && meta.file_attributes() & super::FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "a plain folder"
    );
    let link = held
        .open_any_below_to_take("Link", WRITE)
        .expect("the second open opens the junction itself")
        .expect("it is there");
    assert_ne!(
        link.metadata().unwrap().file_attributes() & super::FILE_ATTRIBUTE_REPARSE_POINT,
        0,
        "the junction itself, never what it leads to"
    );
    drop((plain, link));
    assert_eq!(
        sddl(&root.path().join("target")),
        target,
        "what it leads to keeps its owner and DACL"
    );
    println!("{CHECKED}: the second open");
}
