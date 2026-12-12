# FR-145: The Windows machine folder by handle — SYSTEM never writes, creates, renames or removes through a link, seals what it makes, and finds a person's profile by their SID

**Issue:** [#3752](https://github.com/roomler/roomler-ai/issues/3752) · **Status:** P1 merged, [#3758](https://github.com/roomler/roomler-ai/pull/3758) (2026-11-12); P2 merged, [#4493](https://github.com/roomler/roomler-ai/pull/4493) (2026-11-27); P3a merged, [#4872](https://github.com/roomler/roomler-ai/pull/4872) (2026-12-05); P3b is three PRs: P3b-1 (the last writers, and D7's retirement of the segment move) merged, [#4883](https://github.com/roomler/roomler-ai/pull/4883) (2026-12-06); P3b-2 (the gate, D8, with the key folder's seal and the last `service-logs` writers) merged, [#4892](https://github.com/roomler/roomler-ai/pull/4892) (2026-12-08); and P3b-3 (Setup spends the enrollment token only on a machine tree its save will accept) in review. D1–D10 take their defaults (2026-11-12), and the operator may overturn any of them; D4 is decided in P3a, D7 in P3b-1, D8 in P3b-2. D11, added in P3b-2, takes its default (2026-12-05). D12, added and decided in P3b-3: Setup spends the enrollment token only on a machine tree its save will accept
**Builds on:** #3743 (`machine_tree`'s handle code: a folder held by its own handle, a file opened below it, a delete by handle), FR-94 ([#2035](https://github.com/gjovanov/roomler-ai/issues/2035): `machine_tree`'s repair, check and kill switches), #3702 (`appdirs::machine_program_data` and `appdirs::profile_of_account`: the machine's folders and a profile as the system records them)
**Related:** #3737

## Goal

On Windows the device's SYSTEM service, its SYSTEM workers and the per-Machine package's steps keep files of
their own in the machine folder (`%ProgramData%\roomler\<segment>`): crash records, service logs, small state
files. An elevated `roomlerd cleanup-legacy-install` removes some of those folders, and a person's data trees in
their profile, when an install changes flavour. After this FR:

- **Every file and folder that SYSTEM, or an elevated command, writes, creates, renames or removes there is
  reached by handle from a checked base**: one folder at a time, each opened below the handle above it, and never
  through a link or any other reparse point.
- **The folders it creates are sealed when they are created**: owned by Administrators, written by SYSTEM and
  Administrators alone, and read by Users only where a person's process reads them today.
- **The per-user clean-up finds a person's profile by their account's SID**, from the profile list the system
  keeps, never from their user name.
- **One helper, `machine_tree::HeldPath`, carries the rule**, so a new SYSTEM writer gets it by calling the
  helper rather than by re-deriving it.

## Evidence

Anchors are master `84a93e740` (2026-11-12). Everything below is code, read in the tree.

### Today: SYSTEM reaches these folders by path

> 🗄️ **History.** "Today" is the code as of master `84a93e740`, before FR-145's own change, and this table's
> anchors stay there. P1 (#3758) moved the crash records, the uploader's deletes and the clean-up's three arms onto
> `HeldPath`, and the profile row onto the account's SID. The two service-log rows still say what the code does:
> they are P2's.

| What | Today | Anchor |
|---|---|---|
| A crash record the service's supervisor writes | `create_dir_all` of `machine_global_dir()\crashes`; `<ts>-<pid>.json.tmp` created, written and flushed by path; `fs::rename` by path | `crates/agent-core/src/crash_recorder.rs:213-214`, `:275-293`, `:314-317` |
| A record that does not parse | `create_dir_all(crashes\malformed)`, `fs::rename` by path | `crash_recorder.rs:424-433` |
| The uploader, after a verdict | `std::fs::remove_file` of the sidecar's path | `agents/roomlerd/src/crash_uploader.rs:123`, `:135`, `:354-355` |
| The service logs | `create_dir_all(service-logs)`; `tracing_appender`'s daily appender opens `<basename>.<date>` by path at start, and again at every rotation | `crates/agent-core/src/logging.rs:227-238`, `:1044-1048` |
| The prune, the panic file, the stderr file | `read_dir` and `remove_file(entry.path())`; `fs::write(panic-<pid>-<ts>.log)`; an `OpenOptions` create-and-append | `logging.rs:1082-1104`, `:1124-1127`, `:795-801` |
| The clean-up's per-Machine arm | for both segments, `path.exists()`, then `remove_dir_all` of `<ProgramData>\roomler\<segment>\service-logs` | `agents/roomlerd/src/install_cleanup.rs:577-605` |
| The clean-up's per-user arm | each of the four trees checked by path (`appdirs::link_below`, `link_inside`), then removed by path in a second step | `install_cleanup.rs:462-471`, `:514-532` |
| The vacated install folder's sweep | `link_component` by path, then `remove_file` per product file and `remove_dir` by path | `install_cleanup.rs:267-320` |
| The per-user arm's profile | `C:\Users\<the session's user name>`; the clean-up is its only caller | `agents/roomlerd/src/system_context/user_profile.rs:63-67`, `install_cleanup.rs:375-378` |

Two things follow. A check made by path and an act made by path are two lookups of the same name. And the profile
folder the system records for an account can differ from `C:\Users\<name>` (`<name>.000`, `<name>.<DOMAIN>`, a
renamed account, a profile on another drive), while `C:\Users\<name>` can be another account's folder when a local
and a domain account share a name. `agents/roomlerd/src/win_identity.rs:16-20` records the same reasoning for the
file-transfer rule, which already takes the profile from the person's token.

### What #3743 already gives

| Piece | What it does | Anchor |
|---|---|---|
| `HeldFolder::open` | opens one folder itself (`FILE_FLAG_OPEN_REPARSE_POINT`; a reparse point refused) | `crates/agent-core/src/machine_tree.rs:1255-1262`, `win::open` `:1469-1507` |
| `HeldFolder::file` | opens a file below the folder's handle (`NtOpenFile` with the folder as its root, `FILE_OPEN_REPARSE_POINT`; a reparse point refused) | `machine_tree.rs:1274-1283`, `win::open_below` `:1538-1633` |
| `HeldFile::delete` | deletes through the file's own handle (`FileDispositionInfo`) | `machine_tree.rs:1310-1312`, `win::delete_by_handle` `:1638-1657` |

What this FR adds on top: a walk in which each component is opened relative to the handle above it. A single open
by path cannot give that, since its reparse-point flag governs the last component only; so today
`PrivateFolder::open` and the earlier anchor files' deletes check the components by path first
(`link_component`; `machine_tree.rs:1342-1353`, `agents/roomlerd/src/exec_service.rs:1277-1292`). And a create, a
write, a rename and a tree removal by handle, which nothing has yet.

### Who reads these folders today

Sealing closes the write side only. Every reader below keeps working.

| Folder | Read by | Anchor |
|---|---|---|
| `service-logs` | the tray's log view, "Open Logs Folder" and the log tail, as the signed-in person | `agents/roomler-desktop/src/commands.rs:179-190`, `:1931-1936` |
| `crashes` | a worker that runs as the signed-in person: its uploader drains the supervisor's records from that folder. It may not delete one there, so since #3799 the service removes what that worker's ledger says it sent | `agents/roomlerd/src/app.rs:2310-2320`, `crash_recorder.rs:345-361`, `crash_uploader.rs:18-23` |
| the SystemContext attempt record | Setup, as the person who started it (Users read, `record_aces`) | `machine_tree.rs:537-551` |

## Design

### The rule

> A process running as SYSTEM, or elevated, acts on a path below a known base only through handles. The base is
> opened as itself, and its final path must be the base's own name. Every component below it is opened relative
> to the handle above it, never through a link, and its final path must be its parent's plus its own name. A
> folder it makes is sealed when it is made. A file it writes is made fresh and published by a rename relative to
> the held folder. A removal deletes, by handle, what the same walk opened.

The bases in use: `appdirs::machine_program_data()` (`crates/agent-core/src/appdirs.rs:517-523`),
`appdirs::machine_program_files()` (`:528-530`) and `appdirs::profile_of_account(sid)` (`:538-550`).

The writer's walk (`walk_sealed`); the clean-up's `walk` makes nothing and ends in `remove_tree`:

```mermaid
flowchart TD
    B["HeldPath::base: the base opened as itself"] --> F{"its final path is its own name?"}
    F -- no --> R1["refused, one WARN naming both paths (D1)"]
    F -- yes --> C["the next name, opened below the handle above it,<br/>FILE_OPEN_REPARSE_POINT"]
    C --> M{"the last name?"}
    M -- no --> L{"a link, or a final path elsewhere?"}
    L -- yes --> R2["refused, one WARN: the site does without"]
    L -- no --> C
    M -- yes --> P["the leaf policy (D2): made sealed, sealed in place,<br/>or moved aside and made sealed"]
    P --> A["act by handle: write_file, append_file,<br/>rename_file, remove_file, remove_tree"]
```

### The helper: `machine_tree::HeldPath`

Home: `crates/agent-core/src/machine_tree/held.rs`, a child module of `machine_tree.rs` (already 4,000 lines),
re-exported as `machine_tree::{HeldPath, Seal, Refusal, Why, TreeRemoval}`. It reuses `win::open`,
`win::open_below`, `win::delete_by_handle`, `win::set_sd` (`machine_tree.rs:3309`) and `sealed_aces`
(`:878-895`). Windows only.

**As built in P1 (#3758, accepted 2026-11-12):** the module is public, `machine_tree::held`, and the re-export is
`machine_tree::{HeldEntry, HeldPath, Seal, TreeRemoval, Why}`. The refusal stays
`machine_tree::held::Refusal`: `machine_tree::Refusal` is already FR-94's, the machine config's refusal
(`crates/agent-core/src/machine_tree.rs:775`), so the helper's cannot take that name.

| Call | What it does |
|---|---|
| `HeldPath::base(base)` | opens the base itself (a reparse point refused); `GetFinalPathNameByHandleW` must equal `GetLongPathNameW(base)`, both without `\\?\` and compared case-insensitively; a `\\?\UNC\` path is refused |
| `open_dir(name)`, `walk(names)` | each name opened below the previous handle (`NtCreateFile` with `RootDirectory`, `FILE_OPEN`, `FILE_DIRECTORY_FILE` and `FILE_OPEN_REPARSE_POINT`), a reparse point refused, its final path checked. `Ok(None)` when a name is not there. Makes nothing |
| `sealed_dir(name, seal)`, `walk_sealed(names, seal)` | as `walk`, and a folder that is not there is made with the seal's security descriptor in `OBJECT_ATTRIBUTES` (`FILE_OPEN_IF`): sealed from its creation, with no moment in between. The last name gets the leaf policy below |
| `HeldPath::machine(target, seal)` | `base(machine_program_data())`, then `walk_sealed` down the names below it (`appdirs::names_below`, `appdirs.rs:710-736`), so every site names its folder as it does today and the segment rule (`resolve_machine_global`, `appdirs.rs:833-841`) stays in one place. The machine folder and its parent, whether passed through or the `target` itself, are only opened (made sealed when they are not there): the leaf policy never moves or re-seals an existing one of those two, which hold the machine config and are FR-94's to repair, and the seal then goes on the files written in them |
| `write_file(name, bytes, seal)` | a fresh temp below the held folder (`FILE_CREATE`, so an entry already there is never written into), written and flushed (#2955), then renamed onto `name` with `FileRenameInformation` whose `RootDirectory` is the held folder. A folder at `name` fails the rename, and the temp is deleted by handle |
| `write_file_new(name, bytes, seal)` | `FILE_CREATE` straight into `name`: the first writer wins (`Ok(false)` when it was there) |
| `append_file(name, seal)` | for logs: `FILE_OPEN_IF` and append. A file already there must be a plain file with one link, owned by SYSTEM or Administrators; otherwise it is deleted by handle and made again |
| `HeldPath::below(base, dir)` | as built in P1: `base(base)`, then `walk` down the names of `dir` below it. The readers' way down (#3743's `PrivateFolder::open`, the crash records' scan) |
| `read_file(name, max_len)`, `entries()` | read below the held folder, never through a link (the listing through `GetFileInformationByHandleEx` with `FileIdExtdDirectoryInfo`); as built, `read_file` also refuses a folder and a file with more than one name |
| `resealed()`, `keep_only_plain(uses, seal)` | as built in P1: the leaf was there and was sealed in place by this walk, on the folder alone; the site then takes, by handle, each entry whose name `uses` matches: a plain file of one link owned by SYSTEM or Administrators is kept and sealed with `seal` on that file alone (after review), and anything else is deleted (the "sealed in place" row below). Other names are never opened |
| `remove_file(name)`, `remove_empty_dir(name)` | opened below the held folder with `DELETE` and deleted by handle (#3743's `HeldFile::delete`); a link at `name` is refused, never followed |
| `rename_file(from, into, to, replace)` | `from` opened below this folder with `DELETE`, renamed with `RootDirectory` set to `into`'s handle |
| `remove_tree(name, dry_run)` | bottom-up by handle: each entry opened below its folder with `FILE_OPEN_REPARSE_POINT` and deleted with `FileDispositionInfoEx` (POSIX semantics, read-only ignored), falling back to `FileDispositionInfo`. A link met anywhere is never followed and never deleted: it stays, with the folders above it, and `TreeRemoval::left` names it. A first pass leaves the whole tree when it holds a link; the delete pass leaves any link that appeared since |

A refusal is `Refusal { at, why }` (as built, `machine_tree::held::Refusal`), with `Why` one of `Link`,
`NotFolder`, `NotFile`, `Elsewhere { final_path }`, `Foreign { owner }`, `TooManyLinks` and `Io`. A site logs it,
or puts it in a report line. `at`, and every log and report line, name the path as the caller named it (the base as
given, plus the names below it); the checks compare final paths. GitHub's Windows runners name `TEMP` by its 8.3
short name, and that is the name a test's lines show.

| `Seal` | Owner and DACL | Used for |
|---|---|---|
| `Private` | owner Administrators; protected; SYSTEM and Administrators full control, inherited by what is made below (`sealed_aces`, `machine_tree.rs:878-895`) | the companion's launch marker |
| `Readable` | `Private`, plus Users read, list and traverse (`0x1200a9`, as `record_aces` gives the attempt record, `machine_tree.rs:897-911`) | `service-logs` and its files, `crashes` (D10), the attempt record, the machine attention file, the presence lock |

Notes on the calls:

- `OBJ_DONT_REPARSE` in the object attributes is a second lock beside `FILE_OPEN_REPARSE_POINT` and the attribute
  check, on the Windows builds that honour it. P1 confirms which of the supported builds do, and relies on the
  other two where one does not. **Measured in P1:** honoured on Windows 11 build 26300.9818 and on CI's
  `windows-latest` runner (build 26100.33674), each by the probe test `obj_dont_reparse_is_measured_and_never_relied_on_alone`.
  A build that does not know the flag answers `STATUS_INVALID_PARAMETER`; the helper then opens again without it
  and remembers that for the process. Go's runtime does the same, and names Windows 10 build 10240 as such a build
  (`internal/syscall/windows/at_windows.go`). The probe also checks that the helper refuses the junction whatever
  the flag did.
- A held folder is opened with list, traverse, read-attributes, `READ_CONTROL` and `SYNCHRONIZE`; with
  `WRITE_DAC` and `WRITE_OWNER` too when it is a leaf the policy may seal, and `DELETE` when it may be moved aside
  or removed. #3743's `win::open` asks for `READ_CONTROL` alone (`machine_tree.rs:2740`), so `held.rs` opens its
  own handles and wraps them in a `HeldFolder` rather than widening the anchor reader's.
- **As built in P1 (accepted 2026-11-12), a reader's way through a folder it may not list:** a name that a read walk
  (`walk`, `open_dir`, `below`) passes through, and that the caller may not open with that set, is held with
  `FILE_READ_ATTRIBUTES` alone, which NTFS grants through the parent's list right. Nothing is listed, read or done
  in it; its reparse attribute and its final path are still checked on that handle; the last name of a walk is
  always held with the whole set. This is how a worker that runs as the signed-in person reaches the `Readable`
  `crashes` (D10) below a machine folder FR-94 sealed to SYSTEM and Administrators. It never applies in
  `walk_sealed`, `sealed_dir` or any act. Checked on Windows 11 under a token with Administrators deny-only: the
  whole set is refused on such a folder (`STATUS_ACCESS_DENIED`), while `FILE_READ_ATTRIBUTES` opens it, and
  `GetFileInformationByHandle`, `GetFinalPathNameByHandleW` and an open relative to that handle all work. Lab
  cell L1b covers it on a release.
- Files SYSTEM writes, and the folders it holds, are opened with `FILE_SHARE_READ`, `FILE_SHARE_WRITE` and
  `FILE_SHARE_DELETE`: the tray reads a log while it grows, and a held folder never blocks an operator's removal
  (a held folder that was removed fails the next create, and the site walks again at its next open).
- Cost per component: one `NtCreateFile`, one `GetFileInformationByHandle`, one `GetFinalPathNameByHandleW`. A
  crash record walks three or four components; a log rotation opens one file below a folder already held.
- A token that may not name Administrators as an owner (an unelevated test) gets `STATUS_INVALID_OWNER`; the helper
  then makes the entry with the protected DACL and the caller as its owner, as `seal_new_file`'s doc already
  allows (`machine_tree.rs:2444-2454`). SYSTEM and an elevated administrator always get Administrators.
  **As built after review, never on a thread that acts as another account:** a thread that holds an
  impersonation token (read from its effective token; a query that fails counts as one) is refused instead, and
  the site logs its one line. A crash recorded on such a thread (a panic inside `as_session_user`, a transfer
  written as the person) goes unrecorded rather than owned by that person. The recorder does not switch tokens
  inside the panic hook: a failed restore would leave the rest of the unwinding running as SYSTEM. The case runs
  under a LUA-restricted token; with Administrators made deny-only alone, a token may still name them as an
  owner, which a UAC-filtered token may not (measured).

### The leaf policy (D2): what SYSTEM finds where it writes

| Found at the leaf | What happens | What a person or an operator sees |
|---|---|---|
| nothing | made sealed | nothing |
| a folder SYSTEM or Administrators own, with an inherited DACL: every folder the service made before this FR | sealed in place, by handle, on the folder alone. As built after review: the owner and the protected DACL are set with `SetKernelObjectSecurity` on the held handle, which hands nothing down to what the folder holds on any build, so a hard link left in it never carries the seal to a file outside (measured before the change on Windows 11 26300: the handle-based `SetSecurityInfo` handed nothing down there either, so a record kept in the folder kept its earlier inherited entries). An entry in it that the service writes or reads by name is kept only when it is a plain file with one link, owned by SYSTEM or Administrators, and is then sealed through its own handle; any other such entry is deleted by handle. Names the service does not use are left alone and never opened. As built, the site names its own: `keep_only_plain(uses, seal)` after `resealed()`, the crash recorder with `*.json` and `*.tmp`, the verdicts ledger with its own name | nothing; the files in it stay |
| a folder another account owns | moved aside by handle (`FileRenameInformation`, `RootDirectory` = the parent's handle) as `<name>.moved-<unix>`, and a sealed one made. Nothing in it is deleted or changes owner. One WARN names it | a `<name>.moved-<unix>` entry beside the new folder, its content still that account's |
| a link (a junction or a symbolic link) | the link entry itself moved aside by handle, never followed, and a sealed folder made. One WARN | a `<name>.moved-<unix>` entry; whatever the link led to is untouched |
| anything else that is not a folder: a plain file, a file link, a hard link (as built in P1, accepted 2026-11-12) | the entry moved aside by its own handle (opened with `FILE_OPEN_REPARSE_POINT` and `DELETE`), and a sealed folder made: a file link moves as itself, a hard link moves only that name. One WARN | a `<name>.moved-<unix>` entry, its content unchanged |
| above the leaf: a link, or a folder that cannot be opened or whose final path is elsewhere | refused (`Why::Link`, `Why::Elsewhere`), with one throttled WARN, and the site does without: a crash record is not written; the logs take the fallback they take today when `service-logs` cannot be used (`logging.rs:235-258`, `fallback_log_dir` `:361-367`). The machine folder itself is FR-94's to repair, not a log writer's | the WARN line, which names the path |

### P1: crash records

`crashes_dir_for(ctx)` (`crash_recorder.rs:347-359`) answers one of two: the machine tree, on Windows when the
writer runs as SYSTEM (the supervisor's records, `:361-364`, and a SYSTEM process's own below
`service-logs\crashes`); or a plain path otherwise (the person's own daemon in its profile; macOS and Linux
unchanged).

| Site | Today | After |
|---|---|---|
| `record_inner` (`crash_recorder.rs:233-343`) | `create_dir_all`, the temp file and `fs::rename`, by path | `HeldPath::machine(&dir, Seal::Readable)`, then `write_file("<ts>-<pid>.json", ..)` |
| `scan_dir`, `should_suppress` (`:583-585`, `:1072-1073`) | `read_dir` by path | `entries()` and `read_file(name, MAX_PAYLOAD_BYTES)` |
| `quarantine` (`:726-735`) | `create_dir_all(malformed)`, `fs::rename` | `sealed_dir("malformed", ..)` and `rename_file(name, &malformed, name, false)` |
| the uploader's deletes (`crash_uploader.rs:133`, `:429-430`) | `remove_file(path)` | `remove_file(name)` on the held folder the sidecar was read from: the uploader carries a name and its folder, not a path |
| the uploader's verdicts ledger, `crash-verdicts.txt` in the uploading process's log folder (a SYSTEM worker's `service-logs`; before, `crash_uploader.rs:269-293` at `0c5c1dbe6`) | `OpenOptions` create and append, `read_to_string`, by path | as built after review: `crash_recorder::append_verdict` (`crash_recorder.rs:755`): `HeldPath::machine(&log_dir, Seal::Readable)`, then `append_file("crash-verdicts.txt", Seal::Readable)`; `read_verdicts` (`:785`) reads it below the held folder with `read_file`. A refusal is one WARN per process start, not counted |

A refusal is logged once per process start (`crash_recorder: crash records left alone: <at> is a link`, or
`… ends elsewhere (<final path>)`). A refused write is counted with the suppression tally, and the crash goes
unrecorded; it is never written anywhere else. As built after review, a refused read is not counted: before,
every drain whose read walk was refused added one, and the next record reported crashes that never happened.

### P1: the install clean-up

| Arm | Today | After |
|---|---|---|
| per-Machine (`install_cleanup.rs:1142-1182`) | `exists()`, then `remove_dir_all` of both segments' `service-logs` | `HeldPath::base(machine_program_data())`, `walk(["roomler", segment])`, `remove_tree("service-logs", dry_run)` |
| per-user (`:990-1032`, `:1042-1060`) | each tree checked by path, then removed by path | for each of the four trees: `HeldPath::base(profile)`, `walk(["AppData", area, "roomler"])`, `remove_tree(segment, dry_run)`. The walk that finds no link is the walk whose handles delete; `link_below` and `link_inside` leave this arm |
| the vacated install folder (`:349-425`) | `link_component`, then `remove_file` and `remove_dir` by path | `HeldPath::base(<the install root's parent>)` (`machine_program_files()` for a per-Machine install; for a per-User one, the profile from `profile_of_account(own SID)` and `AppData\Local\Programs`), `walk`, `remove_file` per product file, `remove_empty_dir`. The running-exe guard stays |

The report keeps today's words ("not present", "left in place: <path> is a link") and gains a line wherever a walk
meets a link or is refused, naming the path. `remove_tree` takes `dry_run`: its first pass only, with today's
`[dry-run] rmdir /s` line when it would remove.

### P1: the per-user arm's profile, by SID

1. A new `system_context::user_profile::session_account_sid()`: `WTSQuerySessionInformationW` for `WTSUserName`
   and `WTSDomainName` of the step's session, then `LookupAccountNameW("<domain>\<user>")` to a SID
   (`SidTypeUser` only), as text through `sid_string` (`agents/roomlerd/src/win_token.rs:122`). The
   domain-qualified name names exactly one account. It needs no privilege beyond the elevated operator's, so it
   works where this arm runs, a command run by hand; the session's token (`WTSQueryUserToken`, then
   `token_user_sid`, `agents/roomlerd/src/win_identity.rs:358`) would need SYSTEM's.
2. The profile is `appdirs::profile_of_account(&sid)` (`appdirs.rs:538-550`): `ProfileList\<sid>\ProfileImagePath`,
   with only `%SystemRoot%` and `%SystemDrive%` filled in, from the kernel's answers.
3. No profile recorded: nothing is removed, and the report says why, in words that tell the cases apart: "the
   system records no profile for the session's account", or "cannot tell the session's account". Today's "no
   active interactive session" stays for its own case.
4. `active_user_profile_root` and `user_name_for_session` are deleted (at master `84a93e740`: `user_profile.rs:63-67`,
   `:88`; the clean-up is the only caller, `install_cleanup.rs:377`), with their test (`user_profile.rs:162`). No
   code builds `C:\Users\<name>` any more.
5. The profile is the per-user removal's `HeldPath::base`: a profile folder whose final path is elsewhere is
   refused with a report line (D1).

### P1: #3743's readers (D6)

`PrivateFolder::open` (`machine_tree.rs:2589-2603`) becomes `HeldPath::base(&machine_program_data())` and `walk`,
plus its verdict, and the earlier anchor files' deletes (`exec_service.rs:1594-1607`) the same, so their way down
is by handle too. #3743's elevated tests already cover both.

### P2: service logs

`open_log_appender` (`logging.rs:380`) gets, for a process with a `ServiceLogRole` on Windows (`logging.rs:101-122`:
the service host, the SYSTEM worker, `netd`, the per-Machine package's steps), a `HeldRollingWriter` in place of
`tracing_appender`'s `RollingFileAppender` (D3):

- built from `HeldPath::machine(&service_log_dir, Seal::Readable)` and held for the life of the process in a
  `OnceLock<Arc<HeldPath>>` that the other `service-logs` writers, and the crash recorder's SYSTEM-worker arm,
  reuse;
- `impl std::io::Write`: when the UTC date has changed since the last write, it opens `<basename>.<YYYY-MM-DD>`
  with `append_file(.., Seal::Readable)`. Those are `tracing_appender`'s daily names, so `rolling_basenames`, the
  prune and the log tail read them unchanged (`logging.rs:1159-1161`);
- wrapped in `tracing_appender::non_blocking`, as today (`logging.rs:266`);
- a refusal takes today's fallback for an unusable `service-logs`, the reason logged first (#3073,
  `logging.rs:235-258`).

| Site | Today | After |
|---|---|---|
| the prune (`logging.rs:1201-1216`) | `read_dir`, `remove_file(entry.path())` | `entries()`, the same name and age rule, `remove_file(name)` |
| the panic file (`:1119-1140`) | `fs::write` | the hook keeps the `Arc<HeldPath>`: `write_file("panic-<pid>-<ts>.log", ..)` |
| the stderr file (`:810-816`) | `OpenOptions`, create and append | `append_file(name, Seal::Readable)` |
| the encoder caps cache (`agents/roomlerd/src/encode/caps_cache.rs:339-375`, its path `:183-187`) | `create_dir_all`, `fs::write(tmp)`, `fs::rename` | `write_file(FILE_NAME, ..)`; its readers read with `read_file` |
| the install outcome (`agents/roomlerd/src/post_install.rs:206-208`, `:254-313`) | `create_dir_all`, `fs::write` | `write_file("last-install.json", ..)` |
| the wedged MSI log (`post_install.rs:1000-1017`) | `fs::rename` to `.prev`, `fs::copy` | `rename_file("msi-wedged.log", held, "msi-wedged.prev.log", true)`, then `write_file` of the copy, read from SYSTEM's own staging |
| the update-attempt marker (`agents/roomlerd/src/updater.rs:249-251`, `:261-287`) | `create_dir_all`, `fs::write` | `write_file("update-attempt", ..)` |

The uploader's verdicts ledger (`crash-verdicts.txt`) is a `service-logs` writer too, and P1's since the review
(see P1: crash records).

### P3: the rest

The attempt record lives in the machine folder's parent, and the attention file and the launch marker in the
machine folder itself: their walk opens those folders and never applies the leaf policy to them (`HeldPath::machine`
above).

**As built in P3a ([#4872](https://github.com/gjovanov/roomler-ai/pull/4872)):**

- Each writer of the machine folder or its parent holds its folder with `HeldPath::machine_owned(base, target, seal)`
  (`crates/agent-core/src/machine_tree/held.rs:477`): `machine`'s walk from an explicit base (the machine's
  `%ProgramData%`, or a test's stand-in). It reads the owner of the parent and of the machine folder through their
  handles, and refuses one that is not an administrator's (`Why::Foreign`) before anything is made, sealed, moved or
  written. A folder on the way that is not there is made with the writer's seal. A removal walks with
  `machine_owned_if_there`, which makes nothing.
- The machine config's save holds its folder once, before the save's close and the repair (`hold_for_a_save`,
  `crates/agent-core/src/config.rs:5269`), and writes the temp file, the `.prev` and the config below that handle
  under the names a save by path uses. A refusal stops the save with the config as it was, and its error names the
  folder and why.
- The repair, the adoption, Setup's seal of the parent and a save's close keep their own judgement, and open each
  entry they change below a walk from the base (`open_by_walk`, `crates/agent-core/src/machine_tree.rs:579`): a link
  on the way is refused.
- The presence lock's folder is neither the machine folder nor its parent: it takes the leaf policy (`sealed_dir`,
  D4), and only a worker running as SYSTEM writes it. `peer-presence-status` reads it through the same walk and
  writes nothing.

**As built in P3b-1:**

- A save's close moves what it keeps aside below the machine folder it holds (`kept_by`,
  `crates/agent-core/src/machine_tree.rs:5526`; `rename_below`, `:5550`): each entry is opened as itself below its
  own folder, reached by a walk, and renamed through its handle relative to the machine folder's handle, never over
  an entry already there (`HeldPath::rename_entry_where_none_is`, `crates/agent-core/src/machine_tree/held.rs:898`).
  The machine folder is held by the keep-aside's own walk (`HeldPath::machine_for_the_keep_aside`,
  `crates/agent-core/src/machine_tree/held.rs:497`): it never follows a link and makes nothing, and it alone holds a
  machine folder or a parent owned by an account that is not an administrator. Every other writer's walk refuses
  such a folder. So what such a folder holds that was not the machine's is kept aside too, as the keep-aside by path
  kept it before P3b: the closes are written back as found, and the check refuses the tree. A walk that is refused
  stops the save, so Setup's read stops before the enrollment token. Where the machine folder is not there, nothing
  is moved, with one INFO line. A copy that is kept as found is opened by the walk too (`keep_as_found`,
  `crates/agent-core/src/machine_tree.rs:5474`).
- Setup's probe holds the folder a save holds and makes the save's temp file below it (`probe_held`,
  `crates/agent-core/src/config.rs:4269`). A parent or machine folder another account owns is left as found and
  answers as a probe by path did, with one INFO line naming the folder and its owner: on the background-service
  role Setup's take takes it for Administrators, and the save's own hold refuses it otherwise.
- After it takes and seals the parent, and before the enroll, Setup looks at the machine folder and makes nothing
  (`check_machine_folder_before_the_token`, `crates/agent-core/src/config.rs:5874`, from `seal_parent`,
  `agents/roomler-setup/src/machine_write.rs:519`). A link, an entry that is not a folder, or one that ends elsewhere
  there stops Setup, in words that say what was found. A machine folder another account owns is left for the take
  after the enroll, with one INFO line; any other refusal is a warning. So Setup stops before the token at a link its
  read finds at the machine folder or on the way to it, and at one its look finds at the machine folder. The read
  goes no further where an account that is not an administrator owns the parent; below such a parent, Setup looks
  once it has taken and sealed the parent, and it skips that look when the take or the seal fails (a warning), as
  when the parent's owner makes the parent a link before the take. Wherever Setup does not stop, the token is spent:
  any change made to the tree after it has looked still costs the token, and the save's own hold, its repair or the
  service's check then refuses what changed or seals it, so nothing is written through a link. P3b-3 widens this look
  (below): it runs whatever the takes and the seal answered, looks at `%ProgramData%` and the parent too, and stops at
  a parent or machine folder another account still owns.
- Setup's take takes the parent first and then makes the machine folder below it by handle (`make_machine_folder`,
  `crates/agent-core/src/config.rs:5687`), never in a parent another account owns. A link, an entry that is not a
  folder, or one that ends elsewhere at the machine folder is an error that names what was found. With
  `ROOMLERD_MACHINE_TREE_HELD=0` the take keeps its order from before P3b: the machine folder made by path first, and
  nothing taken when that fails (`take_machine_folder`, `:5647`). Setup's seal makes the parent by handle, never
  through a link (`make_machine_parent`, `:5713`).
- The service's restart record is written below the held machine folder (`write_record_in`,
  `agents/roomlerd/src/supervision.rs:612`), and the unattended `recordings` folder is made and sealed by the walk's
  leaf policy (`prepare_unattended_in`, `agents/roomlerd/src/recording/folder.rs:102`). The recorder's own writes
  inside that folder are not P3b-1's.
- D7: nothing renames the machine folder onto the `roomler` segment any more (below).

**As built in P3b-2:**

- The key folder's seal makes a missing config folder that is the machine folder at the end of a walk from the
  machine's `%ProgramData%` (`sealed::seal_in`, `agents/roomlerd/src/peer_auth.rs:1435`;
  `HeldPath::machine_owned(.., Seal::Private)`): sealed from its making, never through a link, never in a parent
  another account owns. A refusal leaves the key unwritten; it is never written by path instead. A person's own
  config folder is made by path, as before. With the switch at 0, so is the machine's, and only when it is not
  there; `peer-auth` and its files are still sealed and written by handle. The WARN comes only with that make, and
  only once the seal holds the folder it made, so a folder the seal then refuses never gets it; it comes once a
  process, says just that, and names the variable that turned the switch off (`made_by_path`,
  `agents/roomlerd/src/peer_auth.rs:1564`).
- The last three `service-logs` writers go below the held folder. The GPU clock pin's marker is written and removed
  through `held_logs::held_file` (`agents/roomlerd/src/gpu_clock.rs:433`, `:452`), the removal by a new
  `HeldLogDir::remove_file` (`crates/agent-core/src/logging/held_logs.rs:125`), which deletes by handle and refuses
  a link at the name. The rate-class cache writes through the probe cache's own write (`fps_class_cache::record`,
  `agents/roomlerd/src/encode/fps_class_cache.rs:107`; `caps_cache::write_atomic`,
  `agents/roomlerd/src/encode/caps_cache.rs:349`). The stall capture prunes its older reports only where it writes
  one, on macOS and Linux (`thread_dump::capture`, `agents/roomlerd/src/thread_dump.rs:67`), so on Windows it removes
  nothing from the folder it is given. Names, formats, meanings and readers are unchanged. With the switch on, these
  writers act under the machine's `ProgramData`, in the machine folder or not, only through a hold: where no hold of the
  process covers the file, the marker's write and removal and the caches' write leave that file as it is, and the
  first such file is named in one WARN, once a process, which speaks of that file alone
  (`held_logs::not_by_path`, `crates/agent-core/src/logging/held_logs.rs:320`); their callers go on as after a
  failed write. With the switch at 0, and for a file not under `ProgramData` (a process with no service role logs in
  a profile's folder), they write by path, as P2's writers do.
- A copy that is kept as found must be a plain file of one link, as every other entry SYSTEM rewrites in the machine
  folder must be (`keep_as_found`, `crates/agent-core/src/machine_tree.rs:5474`). A copy of more than one link is
  not kept, and the save stops, naming it and what to do.
- Setup writes the machine config in its own process when it is elevated, and through the step when it is not. Both
  run one sequence (`sealed_after_the_read`, `agents/roomler-setup/src/machine_write.rs:560`): the read as found,
  then the parent taken and sealed, then the seal's warnings and the read's. A stop at the seal is said alone: the
  read's words (a fresh config written in place of one that is not carried over, or a last good copy used) are said
  only once the install goes on.
- Setup and `roomlerd enroll --machine-global` say of a machine config that is not private that it "is not carried
  over" (`describe_not_private`, `crates/agent-core/src/config.rs:4219`); before, "is set aside", which was not true
  in every tree.
- Each WARN for the held switch names the variable that turned it off, with its value
  (`held_switch_turned_off_by`, `crates/agent-core/src/machine_tree.rs:710`): the crash recorder's, the service
  log's and the machine config's key files', as the P3 writers' WARN already did (the kill switch, below).
- The gate (D8), below.

**As built in P3b-3:**

- Setup spends the enrollment token only on a machine tree its save will accept (D12). Before the enroll it runs one
  sequence (`seal_parent`, `agents/roomler-setup/src/machine_write.rs:519`): the parent taken, then sealed (no seal
  follows a take that failed), then an existing machine folder that an account other than an administrator of this
  computer owns taken, then the look at `%ProgramData%`, the parent and the machine folder, whatever the takes and
  the seal answered (`check_machine_folder_before_the_token`, `crates/agent-core/src/config.rs:5874`). The look
  stops Setup before the token, in words that say what was found and what to do:
  - a link, an entry that is not a folder, or one that ends elsewhere, at the parent or at the machine folder;
  - a parent or machine folder that such an account still owns, or that this process may not open, once its take
    had its turn: its take failed, or, at the machine folder, `ROOMLERD_MACHINE_TREE_REPAIR=0` turned the take off
    (`not_taken_for_administrators`, `:5931`, names the variable, and no command);
  - a link, an entry that is not a folder, or one that ends elsewhere at `%ProgramData%` itself, judged as the
    save's walk judges its base (`HeldPath::base`), in words that say what was found there and that the
    machine-global install does not write through it, naming no command (D1).

  An absent machine folder is no stop. Any other refusal stays a warning. With `ROOMLERD_MACHINE_TREE_HELD=0` the
  look does nothing, as before.
- The take of a folder whose owner as found is not an administrator of this computer (the walk's owner rule) is the
  trust transition (`taken_dacl`, `crates/agent-core/src/machine_tree.rs:493`): of the folder's own entries only
  the allows for SYSTEM and Administrators stay, in their order; every other account's entries go, allows and
  denies alike, and every deny goes; SYSTEM and Administrators are then given full control, as the parent's seal
  gives it, so a protected DACL is never written empty. Whether the DACL is protected stays as found, and what an
  unprotected folder inherits is derived again, after the owner's write. Both takes do it: the parent's
  (`adopt_machine_parent_under`, `:1695`) and the machine folder's (`adopt_machine_folder_under`, `:1370`). A
  folder an administrator's own account owns is taken as before. Inside a save that holds the tree, a DACL a take writes is
  recorded as the save's own, whatever the protection, so the write-back leaves the folder as the take wrote it; the
  seal opens a hold of its own and plans from what the take left.
- Each take opens the entry it takes for writing at the end of a walk from `%ProgramData%` (`open_to_take`,
  `crates/agent-core/src/machine_tree.rs:613`), and so does the close of a save that takes. Where the system refuses
  that open access, as at a folder whose DACL keeps Administrators out, the take opens the entry once more as an
  elevated administrator may open it to take it: with backup intent, while the right to restore files and directories
  is in effect on the take's own thread alone, for that one open alone; the process's token is left as it is
  (`HeldPath::open_any_below_to_take`, `crates/agent-core/src/machine_tree/held.rs:1308`; `restoring`, `:1436`). That
  open, like every open below a held folder, opens a link as the link, never what it leads to, and checks the entry's
  final path. A thread that already acts as another account is refused it. Where the process does not hold the right,
  as where a policy takes it from Administrators, the take fails with a warning, and the look stops Setup (above).
  Setup's probe leaves such a parent or machine folder to the take, with one INFO line (`probe_held`,
  `crates/agent-core/src/config.rs:4269`). Where the walk to the machine folder is refused below a parent that keeps
  Administrators out, the close closes the parent first, as found, and walks once more, so that what the machine
  folder holds is judged against the parent as found (`close_and_keep_aside_for_a_take`,
  `crates/agent-core/src/machine_tree.rs:5011`).
- Setup takes an existing machine folder that such an account owns before the token, in a hold of its own, as the
  take after the enroll takes it (`take_existing_machine_folder`, `crates/agent-core/src/config.rs:5828`). It
  makes nothing: a machine folder that is not there stays so until the save after the enroll makes it, sealed. The
  take after the enroll is unchanged.
- The parent's take writes the owner, then the DACL, on one handle: the owner goes first, so that what the parent
  inherits is derived for Administrators. The machine folder's take does the same, writing the DACL only for an owner
  that is not an administrator (`adopt_machine_folder_unless`, `crates/agent-core/src/machine_tree.rs:1420`). Where
  the DACL's write fails after the owner's, each take judges its entry, at the parent whoever owned it, as Setup
  leaves it before the token (`judged_as_left`, `:1650`): as read through that handle after the write, or, where the
  save's close holds the entry and the write changed nothing, with the DACL the close writes back, as found. Where the
  read through that handle before the write failed, whether the write changed the DACL cannot be told, and the take
  judges both states, as the close may leave the entry in either (`as_it_may_end`, `:1624`). It asks two questions of
  each state, in this order (`as_left`, `:1582`):
  - the question a start's check asks of the entry (`verdict`, `:232`, with `SWAP` at the parent and `WRITE_LIKE` at
    the machine folder, as `check_folders` asks them): whether an account other than SYSTEM or Administrators may
    still rename or replace what the parent holds, or change the machine folder;
  - whether the look before the token may open the entry, judged for this process against that state itself, never
    by an open of a state the close will still change (`the_look_may_open`,
    `crates/agent-core/src/machine_tree/held.rs:1548`).

  Where either refuses any state, or the entry cannot be read again, Setup stops before the token
  (`NotTaken::OwnerOnly`, `crates/agent-core/src/machine_tree.rs:1543`; `untaken_before_the_token`,
  `crates/agent-core/src/config.rs:5768`), in words that say that Administrators own the entry now, that its
  permissions could not be rewritten, with the error, what refuses it, and how to reset its permissions. No credit is
  given for a repair after the token. No seal follows a take that failed, and nothing before the token takes an
  inherited entry away. The save after the enroll seals the machine folder, but only after the token, and until then
  an entry that lets the account that owned the folder change it is that account's way back in: a machine folder
  left with such an entry stops Setup, rather than warning that the save seals it. Otherwise the failure is a
  warning, and a DACL the write changed is the save's to keep. At the machine folder, where the write changed
  nothing, the warning says that Administrators own the folder now, that its permissions were not rewritten, with
  the error, and that the machine config's save seals it, after which the account that owned it keeps no entry
  there; the look passes such a folder, and the save after the enroll seals it.
- A stop names a command only where one acts on the entry itself and works there. The one it names is the reset of the
  permissions of the parent or the machine folder after a take that wrote only its owner,
  `icacls "<the folder>" /reset /L` (`RESET_COMMAND`, `crates/agent-core/src/config.rs:5951`): what the folder
  inherits is derived again, at the parent for Administrators, and, run at a junction or a symbolic link, it changes
  the link itself, never what it leads to. The words for a parent or machine folder that is still another account's,
  or that this process may not open, name no command (`not_taken_for_administrators`): they say whose it is and why
  it was not taken, naming the variable where one turned the take off, and that the install stops. Where the take
  could not run, a command at an elevated prompt can do no more than the take did, or is refused there.
- A walk below a held folder reads that folder's own listing when an open of a name is refused access: a name the
  listing shows as a reparse point is refused as a link, as a link the process may open is, by every step of a walk
  and by the opens of the takes and the seal (`HeldPath::as_listed`,
  `crates/agent-core/src/machine_tree/held.rs:1371`; `open_any_below`, `:1274`). A listing that cannot be read
  leaves the system's answer as it is.
- A DACL write that a take or a seal makes in the tree changes nothing that a junction or a directory symbolic link
  inside it leads to: what such a link leads to keeps its owner and DACL after each of Setup's steps before the
  token, and after the save (T85, a guard).

| Site | Today | After |
|---|---|---|
| the SystemContext attempt record (`agents/roomlerd/src/win_service/system_context_attempt.rs:158-162`, `:214-233`) | `create_dir_all(parent)`, `create_fresh(tmp)`, `seal_new_record`, `fs::rename` | `HeldPath` on the machine parent, `write_file(.., Seal::Readable)` |
| the machine attention file (`crates/agent-core/src/notify.rs:123-166`, `:218-229`, `:315-319`, `:339-349`) | `create_dir_all`, `fs::write`, `remove_file` | `write_file` and `remove_file`, `Seal::Readable`; a person's own attention file in their profile is unchanged |
| the companion's launch marker (`agents/roomlerd/src/companion/launch_once.rs:153-222`, `:248-277`, `:572`) | `create_dir_all`, `create_new`, `remove_file` | `write_file_new` (the first one wins, as `create_new` does today), `remove_file`, `Seal::Private` |
| the peer-presence lock (`agents/roomlerd/src/system_context/peer_presence.rs:75-79`, `:177-251`, `:256-287`) | `create_dir_all`, `fs::write`, `remove_file` | `HeldPath::base(machine_program_data())` and `sealed_dir(<its folder>, Seal::Readable)`, then `write_file` and `remove_file`; its reader (`app.rs:7966`) reads through the same `HeldPath` (D4). Decided in P3a: the path stays, behind `HeldPath`; a worker running as SYSTEM writes it, and a worker that is not SYSTEM no longer does (nothing has decided on the lock since 0.3.0-rc.7) |
| the machine config's saves (`crates/agent-core/src/config.rs:4353`, `:5173`, `:5975`) | `create_fresh` and `fs::rename`, after `repair(writing = true)` sealed the folder | `write_file` below the held machine folder |
| the repair's and the adoption's opens (`machine_tree.rs:968-980`, `:1361-1427`) | `win::open` of the whole path | `HeldPath::walk` |
| a save's close, keeping aside what was not the machine's (`crates/agent-core/src/machine_tree.rs:5353`) | `MoveFileExW` of two paths | P3b-1: `rename_entry_where_none_is` below the machine folder held by the keep-aside's own walk, which alone holds a folder or parent another account owns |
| the restart record (`agents/roomlerd/src/supervision.rs:612`) | `File::create` and `fs::rename` beside the config | P3b-1: `HeldPath::machine_owned` on the machine folder, then `write_file(.., Seal::Private)` |
| the unattended `recordings` folder (`agents/roomlerd/src/recording/folder.rs:102`) | `create_dir_all`, then a DACL set by path | P3b-1: `HeldPath::machine_owned(.., Seal::Private)`, the leaf policy |
| Setup's probe, take and seal (`crates/agent-core/src/config.rs:4269`, `:5687`, `:5713`) | `create_dir_all`, `File::create`, `remove_file` | P3b-1: `machine_owned` and `write_temp`; `open_or_make_dir` below the held parent, or below `%ProgramData%` opened as itself; before the token, a look at the machine folder that makes nothing (`:5874`) |
| the machine folder's one-time segment move (`migrate_legacy_trees`, `crates/agent-core/src/appdirs.rs:963`) | one rename by path | retired in P3b-1 (D7) |
| the key folder's seal, where the config's folder is the machine folder (`agents/roomlerd/src/peer_auth.rs:1435`) | `create_dir_all` | P3b-2: `HeldPath::machine_owned(.., Seal::Private)`; a person's own config folder by path, as before |
| the GPU clock pin's marker in `service-logs` (`agents/roomlerd/src/gpu_clock.rs:433`, `:452`) | `fs::write`, `fs::remove_file` | P3b-2: `write_file` and `remove_file` through `held_logs::held_file` |
| the rate-class cache in `service-logs` (`agents/roomlerd/src/encode/fps_class_cache.rs:107`) | `create_dir_all`, a temp file, `fs::rename` | P3b-2: the probe cache's write (`caps_cache::write_atomic`), so P2's `write_file` |
| a file under `ProgramData`, in `service-logs` or elsewhere, that no hold of the process covers: the marker's write and removal, the caches' write (`agents/roomlerd/src/gpu_clock.rs:433`, `:452`, `agents/roomlerd/src/encode/caps_cache.rs:349`) | `fs::write`, `fs::remove_file`; `create_dir_all`, a temp file, `fs::rename` | P3b-2, with the switch on: nothing, and the first such file named in one WARN, once a process (`held_logs::not_by_path`, `crates/agent-core/src/logging/held_logs.rs:320`); the caller goes on as after a failed write. With the switch at 0, and not under `ProgramData`, by path, as before |
| the stall capture's prune, in the folder it is given (`agents/roomlerd/src/thread_dump.rs:67`, `:157`) | `read_dir` and `remove_file`, on every OS | P3b-2: only where a report is written (macOS, Linux); on Windows nothing is removed |
| a copy kept as found (`crates/agent-core/src/machine_tree.rs:5474`) | any file the walk opens | P3b-2: a plain file of one link, or the save stops |
| the gate (D8) | none | P3b-2: `machine_folder_gate`, a test that reads the source and fails on a new write by path in the machine folder (below) |
| Setup's look before the token (`crates/agent-core/src/config.rs:5874`) | the machine folder alone; a stop only at a link, an entry that is not a folder, or one that ends elsewhere there, and no look after a failed take or seal | P3b-3: `%ProgramData%`, the parent and the machine folder, whatever the takes and the seal answered; a stop wherever the save's own hold would refuse (D12) |
| the takes of the parent and the machine folder (`crates/agent-core/src/machine_tree.rs:1695`, `:1370`) | the owner, and for the parent what it inherits derived again; the machine folder taken only after the enroll | P3b-3: for an owner that is not an administrator, the DACL too (the trust transition); a folder whose DACL keeps Administrators out opened with the right to restore files and directories, on the take's own thread, for that one open; an existing machine folder such an account owns taken before the token; and a take that wrote only the owner of the parent or the machine folder stops Setup where a start's check or the look would refuse that folder as the take leaves it, in any state it may end in |

### P3b-2: the gate (D8)

`machine_folder_gate` (`crates/agent-core/src/machine_folder_gate.rs`), a test beside `folder_gate`, keeps every
write in the machine folder on `HeldPath`: a new write by path there fails it, by name.

| Question | Answer |
|---|---|
| What it reads | every file a Windows product build of the daemon, Setup and the per-Machine package's custom actions compiles, with every package of this repository each of them links (`ROOTS`, `crates/agent-core/src/machine_folder_gate.rs:81`), parsed with `syn` as `folder_gate` parses the daemon. Code behind `cfg(test)` or the `test-fixtures` feature is not read. A `cfg` the gate cannot read counts as compiled, in this gate and in `folder_gate` |
| What acts on the machine folder | a function, `const` or `static` whose body names it: a call of `SOURCES` (`machine_folder_gate.rs:90`: `appdirs::machine_global_dir` and the other calls that name the machine folder or `%ProgramData%`, and `logging::log_dir`, which is `service-logs` in a process with a service role), or `MachineTree::here` or `::under`; a function returning a path, or a `const` or `static`, that names one, found to a fixed point; a literal path below `%ProgramData%`. And every function a row names: one whose callers hand it such a path |
| What a write by path is | `std::fs` or `tokio::fs` create, write, rename, copy, remove, link or `set_permissions`; `File::create`, `OpenOptions::new`, `DirBuilder::new` and its `create` by its type, `tempfile`'s `*_in` and `persist` (and `persist_noclobber`), and tracing-appender's rolling log; `machine_tree::create_fresh`; the Win32 calls that create, move, copy, delete, link or re-permission by path. Called or passed as a value, by its path, imported or renamed, in a macro's arguments too. `tempfile`'s `Builder` calls and `persist` count as methods by their names alone (`METHOD_WRITES`, `crates/agent-core/src/machine_folder_gate.rs:163`), as a parser does not know a receiver's type |
| The rule | outside `machine_tree::held`, such a function makes no write by path, or exactly the writes its row in `BY_PATH` (`machine_folder_gate.rs:264`) names. The writes compare as a multiset: a second write of one call or a write of another call fails, and so do a stale row, a second row for one function and a row with no reason. A row names one function of one file: no wildcard, no folder, no module. A failure names its `file:line` and the way out. A glob import of a module whose writes it knows by their names (`std::fs`, `tokio::fs`, `tempfile`, tracing-appender's `rolling`; `hides_writes`, `crates/agent-core/src/machine_folder_gate.rs:1415`), in a product build, in any form, fails it too, naming its line: import the names |
| A row's reason | one of four (`Why`, `machine_folder_gate.rs:198`): the kill switch's branch; a write that is not the machine's (a person's own config folder, Setup's own staging, the wizard when it is not elevated); D5, file transfer; D11, the recorder's own writes inside `recordings`. Every run prints the count: `machine folder gate: 60 rows (D11 9, D5 8, not the machine's 3, the kill switch's branch 40)` |
| What it does not see | a function its callers hand a machine-folder path that no row names (the rows name every one known); a path that reaches a write through a method (a parser does not know a receiver's type) or through a helper's helper that returns no path; a write by a method whose name many types share (`open`, `create`) on an `OpenOptions` or a `DirBuilder` made in another function; a glob import that a macro builds from its input; and a process the roots do not link, such as the tray, which runs as the signed-in person |

### The kill switch

`ROOMLERD_MACHINE_TREE_HELD=0` (or `false`, `no`, `off`, in any case; `ROOMLER_NODE_MACHINE_TREE_HELD` is read
where the first is not set): a third field of `Switches`, beside FR-94's `ROOMLERD_MACHINE_TREE_REPAIR` and
`ROOMLERD_MACHINE_TREE_CHECK` (`machine_tree.rs:515-548`), read through `switched_off("MACHINE_TREE_HELD")`
(`:702-735`), from the process environment only (the service's `Environment` block), never from the config.

- On: a `service-logs` writer acts under the machine's `ProgramData` only through a hold (`held_logs::not_by_path`,
  `crates/agent-core/src/logging/held_logs.rs:320`, since P3b-2): where no hold of the process covers the file, it
  writes, renames and removes nothing there, names the first such file in one WARN, once a process, and its caller
  goes on as after a failed write.
- Off: the crash recorder (P1), the log writer and the other `service-logs` writers (P2), and the P3 writers write
  as they do today, by path, with one WARN that names the switch. Each WARN names the variable that turned it off,
  with its value, as `ROOMLER_NODE_MACHINE_TREE_HELD=off`: the P3 writers' (`held_switch_on`, `machine_tree.rs:555`)
  since P3b-1, and the crash recorder's, the logs' and the key files' (`held_switch_turned_off_by`, `:710`) since
  P3b-2. Before P3b-2 those three printed `ROOMLERD_MACHINE_TREE_HELD=0` whichever variable and value turned it off.
  The key folder's seal makes the machine config's folder by path, and only when it is not there; `peer-auth` and
  its files are still sealed and written by handle. Its WARN comes only with that make, once the seal holds the
  folder made, once a process, and names the variable too (`made_by_path`, `agents/roomlerd/src/peer_auth.rs:1564`,
  since P3b-2).
- No switch for the clean-up's removals: a removal that follows a link has no safe old way to return to.
- No switch for the gate, which is a test, or for the stall capture's prune: on Windows, where no report is written,
  it removes nothing (P3b-2).
- `ROOMLERD_MACHINE_TREE_HELD=0` also turns Setup's look before the token off, as it turned off P3b-1's (P3b-3).
- `ROOMLERD_MACHINE_TREE_REPAIR=0` turns Setup's takes off, before the token and after the enroll, as before; a
  machine folder another account owns then stops Setup before the token, in words that name the variable (P3b-3),
  since the save after the enroll would refuse it.
- Rollback: every phase is code only. Nothing it writes needs undoing after a downgrade: a sealed folder is one the
  older build still writes into as SYSTEM, and a `<name>.moved-<unix>` entry is inert.

### Tests

**RED first, through a seam commit.** The PR's first commit is a refactor that only lets a test name its roots
(`record_inner_at(root, ..)`, `cleanup_per_machine_service_logs(program_data, ..)`, the profile lookup passed in,
an injected clock for the log writer). It changes no behaviour, and the site tests fail on it: the file is written
or deleted through the link. The fix commits turn them green, and CI shows both runs. The helper's own tests are new
API, so each carries a control in which the same act with no link succeeds; a helper that refuses everything fails
them.

- Junctions (`mklink /J`) need no privilege, so most cases run on every Windows lane. A case that needs an owner
  other than the test's own account, Administrators as an owner at creation, or a symbolic link starts with #3743's
  `test_support::elevated_or_skip` (`machine_tree.rs:3998-4024`): a loud skip locally, a failure in the lane that
  sets `ROOMLERD_TEST_REQUIRE_ELEVATED`.
- The swap case uses #3743's `test_support::between_check_and_use` (`machine_tree.rs:4358-4360`), run from
  `HeldPath`'s step loop as `HeldFolder::file` runs it (`:2512-2513`). **As built in P1 (accepted 2026-11-12):**
  the hook runs once, when a walk holds its last name, before the first act below it, and not at every step:
  D6 puts #3743's readers on the walk, and #3743's swap cases (`exec_service`'s
  `the_copy_reads_the_file_of_the_folder_it_checked` and
  `a_folder_swapped_for_a_junction_after_its_check_loses_nothing_elsewhere`) need it after `exec-service` is held.
  Those cases are unchanged and pass. T3 makes a true mid-walk swap with a walk in two halves.
- GitHub's Windows runners set `TEMP` to an 8.3 short path, so T4's control pins the `GetLongPathNameW` compare;
  without it every tempdir-based case would fail in CI.
- ⚠️ `roomler-node-core`'s Windows cases run elevated in one step only, filtered to `machine_tree::tests` and three
  others (`.github/workflows/ci.yml:2411-2413`; `ROOMLERD_TEST_REQUIRE_ELEVATED` job-wide at `:2337`). P1 adds
  `machine_tree::held::tests` and `crash_recorder::tests` to that filter, or the new cases never run on Windows.
  The `install_cleanup` cases run in the daemon's whole `--lib` step (`ci.yml:2249-2260`).

| # | Test | Where | What it holds | Elevated | RED at the seam |
|---|---|---|---|---|---|
| T1 | `a_walk_refuses_a_junction_on_the_way` | `machine_tree/held.rs` | a junction as a middle name: `walk_sealed` is refused there, and nothing is made where it leads. Control: a real folder, the leaf made | no | new API |
| T2 | `a_walk_refuses_a_symbolic_link_on_the_way` | same | T1 with a directory symbolic link | yes | new API |
| T3 | `a_folder_swapped_for_a_junction_mid_walk_is_not_followed` | same | once a name is held, it is renamed and a junction put at the name (`between_check_and_use`): the file lands in the held folder, or the walk is refused; never where the junction leads. As built, two shapes: (a) the walk's last name, `crashes`, once held: the write lands in the renamed folder; (b) a middle name, `a`, between `walk(["a"])` and `walk_sealed(["b", "crashes"])` below it: the second half is refused (`Elsewhere`) or lands in the renamed folder. NTFS itself refuses to rename a folder while a handle below it is open, so a name above a held walk cannot be swapped | no | new API |
| T4 | `a_base_reached_through_a_link_is_refused` | same | a base below a junction: `Elsewhere`, naming the final path. Control: the same base named by its 8.3 short name is accepted (skipped, with a note, on a volume without short names) | no | new API |
| T5 | `a_write_replaces_the_name_and_never_writes_through_it` | same | at the name, (a) a file symbolic link, (b) a junction, (c) a hard link: (a) and (c) replace the name and leave what it led to byte-identical; (b) is refused, nothing left behind. Control: a plain file is replaced | (a) yes | new API |
| T6 | `an_append_never_writes_into_a_hard_link` | same | a log name that is a hard link to another file: the line goes to a new file of one link, and the other file is unchanged | no | new API |
| T7 | `a_junction_where_the_leaf_goes_is_moved_aside` | same | `crashes` is a junction: a real, sealed `crashes`, the junction as `crashes.moved-*`, nothing where it led | no | new API |
| T7b | `a_file_where_the_leaf_goes_is_moved_aside` | same | as built in P1: a plain file at `crashes` is moved aside whole as `crashes.moved-*`, its content kept, and a sealed folder made | no | new API |
| T8 | `an_open_leaf_ours_is_sealed_in_place` | same | an Administrators-owned folder with an inherited DACL and a file in it: `sealed_dir(.., Seal::Private)` keeps the same folder, sealed (`test_support::sealed`), and the file | yes | new API |
| T9 | `a_leaf_another_account_owns_is_moved_aside` | same | `crashes` owned by another local account, with a file in it: moved aside with its file and owner; the new one sealed | yes | new API |
| T10 | `a_tree_removal_follows_no_link_and_leaves_what_holds_one` | same | a tree holding a junction: what it leads to is kept, `left` names it, the root stays. Control: a tree with none is removed | no | new API |
| T11 | `a_crash_record_lands_in_a_sealed_crashes_never_through_a_junction` | `crash_recorder.rs` tests | `crashes` is a junction: the record lands in a new, sealed `crashes`, with no `.json` or `.tmp` where the junction led. A junction above it: refused, nothing written anywhere, one WARN | yes, as built (writing into a sealed folder takes SYSTEM's or an elevated token; accepted 2026-11-12) | yes |
| T12 | `the_per_machine_clean_up_removes_no_service_logs_through_a_link` | `install_cleanup.rs` tests | a junction as the `roomler` folder, then as the segment folder: the file where it leads stays, and the report names the link | no | yes |
| T13 | `the_per_machine_clean_up_still_removes_both_segments_service_logs` | same | no link: both `service-logs` removed, two report lines | no | control |
| T14 | `the_per_user_removal_acts_on_the_tree_it_checked` | same | after the plan, a folder on the way replaced by a junction: what it leads to stays, and the report names the link | no | yes |
| T15 | `the_per_user_clean_up_reads_the_profile_the_system_records` | same | the lookup injected: the recorded profile's trees removed, a folder named after the session's user untouched; with no recorded profile, nothing removed and the report says why | no | yes |
| T14b | `the_per_user_removal_acts_through_the_folder_it_holds` | `install_cleanup.rs` tests | after review: the swap at the act, through `between_check_and_use` once the walk holds `AppData\Local\roomler`: the held folder's tree is removed, nothing the junction leads to, and the next walk is refused with a line. A removal by path after the walk fails it either way; checked with such a change, which T14 passes and T14b does not | no | new after review |
| T16 | `a_reseal_in_place_hands_nothing_down_through_a_hard_link` | `machine_tree/held.rs` | after review: an open folder Administrators own, holding a hard link at a name the site does not use, a hard link and a junction at names it uses, and its own record: sealed in place; the two at used names deleted as names; no file outside changes its DACL or its bytes; the record sealed through its own handle | yes | new after review; its control failed on the earlier reseal |
| T17 | `nothing_is_made_for_the_account_a_thread_acts_as` | same | after review: on a thread impersonating a LUA-restricted token (Administrators deny-only), the make is refused and nothing is made. Control: the same make on a thread that is itself, Administrators the owner | yes | new after review; failed with the guard off |
| T18 | `a_reader_as_the_person_reaches_a_readable_folder_below_a_sealed_one` | same | after review, D10: under that token, `walk` passes a folder sealed to SYSTEM and Administrators with `FILE_READ_ATTRIBUTES` alone and reads the record in the `Readable` `crashes` below it. Control: with that way through turned off for the thread, the walk is refused at the sealed folder | yes | new after review |
| T19 | `a_verdict_is_never_written_through_a_hard_link_or_a_junction` | `crash_recorder.rs` tests | after review: the uploader's ledger in a SYSTEM worker's `service-logs`. A first verdict makes that folder sealed, Administrators its owner; then the ledger's name is a hard link to a file outside that Administrators own, and the next verdict, with nothing sealed or deleted before it, reaches `append_file`'s own check: it lands in a new file of one name, the file outside unchanged and nothing moved aside. Then `service-logs` a junction: the verdict lands in a sealed `service-logs` and nothing where the junction leads. A walk by handle that then appends by path fails it; checked with such a change, which the test's first form passed | yes | yes, at its own test commit |
| T20 | `a_refused_read_is_not_counted_as_a_suppressed_crash` | same | after review: three refused read walks leave the crash tally as it was. Control: a refused write adds one | yes | failed before its fix |
| T21 | `records_are_moved_and_deleted_by_handle_never_through_a_link` | same | after review: a record that does not parse goes by handle into a sealed `malformed`, a junction at `malformed` moved aside; a record whose name became a symbolic link after it was read is not deleted through it. Control: a record read is deleted through its folder | yes | new after review |

P2 and P3 add their own with their phase: the log writer's rotation below the held folder (an injected clock;
failing at its seam, since today's appender opens each day's file by path), the prune by handle, the presence lock,
the attempt record, the attention file and the launch marker.

P3b-1's, each failing at its PR's seam commit except T29, the control. T40–T46 and T22 as it now reads came with
the review's fix round: each failed on `41b7411f1`, the PR's head before that round, except T43, which holds what
that head already did. They are unit tests with P3a's stand-ins: a folder another account owns, made in a
temporary tree. T22–T26 and T44–T46 run in the elevated node-core step of the Windows recorder job, T27–T28 in the
daemon's whole `--lib` step, T29–T31 in that job's step for the recording folder, and T40–T43 in the setup wizard's
Windows step (`.github/workflows/ci.yml:2086`). Each of them but T46 requires elevation.

| # | Test | Where | What it holds |
|---|---|---|---|
| T22 | `a_saves_close_keeps_aside_by_handle_under_a_folder_or_parent_another_account_owns` | `machine_tree.rs` tests, `on_ntfs` | a machine folder, then a parent, owned by another account, holding a config, its copy and a key file that were not the machine's: each is kept aside under the name no reader loads, keeping its owner, DACL and contents; the parent, the folder and `peer-auth\` keep theirs; the check still refuses the tree, and a writer's walk (`machine_owned_if_there`) still refuses the folder |
| T23 | `the_probe_makes_a_missing_machine_folder_sealed_and_leaves_nothing_in_it` | `config.rs` tests, `machine_merge_base` | Setup's probe below a parent Administrators own: the machine folder made, Administrators its owner, sealed, and nothing left in it |
| T24 | `the_probe_leaves_a_parent_another_account_owns_as_found` | same | a parent another account owns: the probe answers as before, nothing is made in it, and its owner and DACL are as found |
| T25 | `the_take_makes_a_missing_machine_folder_sealed_below_the_parent_it_took` | same | a parent another account owns, with an entry of its own for Guests, and no machine folder: the take takes the parent, then makes the machine folder sealed, inheriting nothing from it |
| T26 | `the_parents_seal_makes_nothing_through_a_link` | same | `%ProgramData%` reached through a junction: the seal is refused, and nothing is made where the junction leads |
| T27 | `the_restart_record_is_written_below_the_machine_folder_it_holds` | `agents/roomlerd/src/supervision.rs` tests | the machine folder a junction: an error, and nothing written where it leads. Control: in a machine folder Administrators own, the record lands alone, sealed, Administrators its owner |
| T28 | `the_restart_record_leaves_a_folder_or_parent_another_account_owns_as_found` | same | a machine folder, then a parent, another account owns: refused, nothing written, owners and DACLs as found |
| T29 | `the_unattended_folder_is_made_sealed_below_the_machine_folder_it_holds` | `agents/roomlerd/src/recording/folder.rs` tests, `in_the_machine_folder` | the control: `recordings` made sealed; loosened, then sealed again; a junction above it refused, and nothing made |
| T30 | `the_unattended_folder_leaves_a_folder_or_parent_another_account_owns_as_found` | same | a machine folder, then a parent, another account owns: refused, nothing made, as found |
| T31 | `an_unattended_folder_another_account_owns_is_moved_aside_whole` | same | `recordings` owned by another account, holding a file: moved aside whole as `recordings.moved-<unix>`, file and all, and a sealed, empty `recordings` made in its place |
| T40 | `under_a_folder_another_account_owns_setup_keeps_aside_what_was_not_the_machines` | `agents/roomler-setup/src/machine_write.rs` tests, `on_ntfs` | the parent, then the machine folder, owned by another account; the sealed machine folder holds a config, its copy and a key file, each SYSTEM's and Administrators' alone: Setup's read keeps each aside holding what it held and says the config is not carried over (P3b-2; "is set aside" before it), the parent's seal goes on, the write after the enroll folds none of them, and the check takes what it leaves |
| T41 | `under_a_parent_another_account_owns_setup_stops_before_the_token_when_it_cannot_keep_aside` | same | a parent another account owns, and a copy that was not the machine's with every name it is kept aside under taken by a folder: Setup's read stops before the token and says so; the parent, the folder and the copy keep their owners and entries, and the copy what it holds |
| T42 | `a_link_at_the_machine_folder_stops_setup_before_the_token_under_a_parent_another_account_owns` | same | a parent another account owns, and the machine folder a junction to an empty folder elsewhere: the parent's seal stops Setup before the token, saying what is at the machine folder; nothing is made where the junction leads, which keeps its owner and DACL |
| T43 | `the_parents_seal_leaves_a_missing_machine_folder_missing` | same | a fresh host: the parent is made and sealed, and the machine folder is still not there, because the look before the token makes nothing |
| T44 | `with_the_switch_off_a_take_that_cannot_make_the_machine_folder_takes_nothing` | `config.rs` tests, `machine_merge_base` | `ROOMLERD_MACHINE_TREE_HELD=0` in a child process, a file at the machine folder's name below a parent another account owns: the take says it could not make the folder, the parent keeps its owner and DACL, and the file stays a file |
| T45 | `the_probe_says_in_one_line_where_another_accounts_parent_stopped_it` | same | a parent another account owns: the probe answers as before, in one INFO line naming the parent and its owner |
| T46 | `the_switch_warn_names_the_variable_that_turned_it_off` | `machine_tree.rs` tests | `ROOMLER_NODE_MACHINE_TREE_HELD=0` in a child process: one WARN that names that variable, never the `ROOMLERD_` one nobody set |

P3b-2's: T32–T36 each fail at one of its PR's two seam commits, with every site as on master (T32 at the first,
T33–T36 at the second), and T37–T39 are the gate's own. T47–T50 came with the fixes after them, each failing on the
commit before its fix, and T51–T55 pin what P3b does at the keep-aside and at the look before the token. T32,
T34–T36 and T48 run in the daemon's whole `--lib` step of the Windows agent unit tests
(`.github/workflows/ci.yml:2249`), T33, T47 and T50–T53 in the elevated node-core step of the Windows recorder job
(`:2411-2413`), T49, T54 and T55 in the setup wizard's Windows step (`:2086`), and T37–T39 in the Linux unit lane's
node-core step (`:580`) and in that recorder step. T32–T35 and T49–T55 require elevation, T33–T35 in a child as
P2's site tests run; T36–T39, T47 and T48 need none. P2's `only_a_role_process_with_the_switch_on_holds_its_log_folder`
now turns the switch off by its alias, as T47 and T48 do, so it holds the service log's WARN. The gate is also shown
failing on a deliberate write by path, a commit of its own (AC4). T71–T73 came with the review's fix round, each
failing on the commit before its fix, as T38's new cases did. They run in the daemon's whole `--lib` step, each in
a child process: T71 and T72 need no elevation, T73 requires it. T74 came with the review's second read, failing on
the commit before its fix, as that read's new assertions in T71–T73 did; it runs where T37–T39 run and needs none.

| # | Test | Where | What it holds |
|---|---|---|---|
| T32 | `the_machine_folder_the_seal_makes_is_made_by_handle` | `agents/roomlerd/src/peer_auth.rs` tests, `sealed_folder` | the key folder's seal, finding no config folder where that folder is the machine folder: below a parent Administrators own, the folder made sealed, Administrators its owner; below a parent another account owns, refused, nothing made, the parent's owner and DACL as found; below a parent that is a junction, refused, nothing made where it leads |
| T33 | `a_removal_goes_by_handle_never_where_a_junction_leads` | `crates/agent-core/src/logging/held_logs/tests.rs` | `HeldLogDir::remove_file`: a file below the held folder goes, a second removal finds nothing, and with the folder swapped for a junction, a file of the same name where it leads stays as it was |
| T34 | `the_marker_goes_by_handle_below_the_held_folder` | `agents/roomlerd/src/gpu_clock.rs` tests | with `service-logs` swapped for a junction, the pin's marker lands in a sealed `service-logs` made again and nothing where the junction leads; a removal never deletes a marker where a junction leads |
| T35 | `a_verdict_goes_by_handle_below_the_held_folder` | `agents/roomlerd/src/encode/fps_class_cache.rs` tests | the same for a rate-class verdict, which then reads back |
| T36 | `a_capture_that_writes_no_report_removes_nothing` | `agents/roomlerd/src/thread_dump.rs` tests | on Windows, a stall capture leaves every file in the folder it is given, older reports' names included |
| T37 | `no_write_in_the_machine_folder_goes_by_path` | `crates/agent-core/src/machine_folder_gate.rs` | the gate on the tree: every write by path in the machine folder has its row, every row is live, and the scan reaches the files that write there. Prints the rows' count by reason |
| T38 | `the_gate_sees_each_write_by_path_in_the_machine_folder` | same | made-up sources: each kind of write by path in an item that acts on the machine folder is flagged, with its file and line (since the review's fix round also `DirBuilder`, `tempfile`'s `Builder` calls, `persist` and `persist_noclobber` as methods and by their types, its other `*_in` calls, a crate's function imported by name, and a write behind a `cfg` the gate cannot read); what is not one is not, an empty `any()` among them; the helper's own file is not checked |
| T39 | `a_row_holds_exactly_its_writes` | same | a listed write passes; a second write of one call, a write of another call, a write in a function a row watches, a row naming a write no longer made, a function no longer there, a second row, a row with no reason and a wildcard each fail |
| T47 | `the_switch_warn_names_the_variable_that_turned_it_off` | `crates/agent-core/src/crash_recorder.rs` tests | in a child process with only `ROOMLER_NODE_MACHINE_TREE_HELD=0` set, the crash recorder's WARN names that variable |
| T48 | `the_switch_warn_names_the_variable_that_turned_it_off` | `agents/roomlerd/src/peer_auth.rs` tests | the same for the machine config's key files |
| T49 | `an_elevated_setup_that_stops_before_the_token_says_only_why` | `agents/roomler-setup/src/machine_write.rs` tests, `on_ntfs` | an elevated Setup's writer, a parent another account owns, and the machine folder a junction to a folder holding a config: Setup stops before the token, saying what is at the machine folder and none of the read's words; what the junction leads to is as it was |
| T50 | `a_copy_a_start_refuses_that_is_a_second_link_is_never_kept_as_found` | `crates/agent-core/src/machine_tree.rs` tests, `on_ntfs` | a copy that is not a plain file of one link is not kept as found: the save stops, naming it, and the file behind its other link keeps its owner and DACL |
| T51 | `a_keys_folder_another_account_owns_is_kept_aside_whole_by_handle` | same | `peer-auth` owned by an account that is not an administrator is kept aside whole, by handle, as `peer-auth.set-aside`, holding what it held, every owner and DACL as found: below a sealed machine folder, and below one another account owns |
| T52 | `a_keep_aside_that_cannot_hold_the_machine_folder_stops_the_save` | same | a save whose keep-aside cannot hold the machine folder stops, naming what it did not move, why and what to do; nothing is moved and every entry is as found |
| T53 | `a_key_file_that_cannot_be_moved_stops_the_save` | same | an entry that cannot be moved while it is kept aside stops the save, naming it and what to do; it stays where it is, holding what it held |
| T54 | `setup_stops_before_the_token_where_a_save_cannot_hold_the_machine_folder_to_keep_aside` | `agents/roomler-setup/src/machine_write.rs` tests, `on_ntfs` | where the keep-aside cannot hold the machine folder, Setup's read stops before the token, nothing spent |
| T55 | `a_machine_folder_that_is_no_folder_or_ends_elsewhere_stops_setup_before_the_token` | same | under a parent another account owns, an entry at the machine folder's name that is not a folder, or a name that ends elsewhere, stops Setup before the token, saying what was found there; what stands there keeps its owner, DACL and content |
| T71 | `with_no_hold_the_marker_never_goes_by_path_in_the_machine_folder` | `agents/roomlerd/src/gpu_clock.rs` tests | a process with a service role, a stand-in machine folder and no hold: with the switch on, the pin's marker is neither written nor removed in `service-logs`, nor where a junction at its name leads, and one WARN, once, names the marker and says it is under `ProgramData` and no hold covers it; with the switch at 0 it goes by path, as before, and nothing is said |
| T72 | `with_no_hold_the_cache_never_goes_by_path_in_the_machine_folder` | `agents/roomlerd/src/encode/caps_cache.rs` tests | the same for the caches' write (the caps cache, `gpu-cross.json`, the rate-class verdicts): it fails without making `service-logs`, writing in it, or writing where a junction at its name leads, with one WARN, once, naming the cache; a file under `ProgramData` outside the machine folder, as a by-hand `gpu-cross-smoke --write` may name, is refused the same way, its folder not made; not under `ProgramData`, and with the switch at 0, it writes by path |
| T73 | `with_the_switch_off_the_key_folders_warn_comes_only_with_its_make_by_path` | `agents/roomlerd/src/peer_auth.rs` tests, `sealed_folder` | the switch at 0: a seal that finds the config's folder says nothing, and so does one that makes it where a junction leads and then refuses it as unsealable; two seals that each make one say one WARN, for the first, naming the variable, the make by path, and that `peer-auth` and its files are still sealed and written by handle; each `peer-auth` is sealed |
| T74 | `a_glob_import_of_a_module_the_gate_reads_writes_from_is_a_finding` | `crates/agent-core/src/machine_folder_gate.rs` | made-up sources: a glob import of `std::fs`, `tokio::fs`, `tempfile` (with a leading `::` too) or tracing-appender's `rolling` is a finding of its own, naming its line and saying to import the names, in every form: `pub(crate)`, in braces beside other names or `self`, braced alone, across lines, in a function body, in an inline module, through a `use … as` or an `extern crate … as`, in a macro's arguments, and after a `cfg(test)` one; a glob of `std`, `std::io`, `super` or a Win32 module, one in a `cfg(test)` module or function or behind `cfg(unix)`, names imported, a comment, and the helper's own file are not |

P3b-3's: each failed, in an elevated local run, on the code before its fix, but for T59, the control, T61 and T64,
unit tests of what their fix adds, and T68, which holds what the closes already did and fails with a close whose
write-back never derives what a written folder hands down; and, of T75 onward, but for T78, the tests of the take's
second open, which the code before it did not have, T84's cases in which an administrator's own account owned the
parent, T82's two cases that end in a warning and the `none` case of T83's second test, which held before their fix
too, and T85, a guard, which passes before and after. T75–T78, T82, T83's second test and T86 first put their
process, or each case's child, where a prompt from the Start menu and the service are: the rights that override a
DACL held but disabled. What they show then depends neither on the shell that started the test process nor on the
tests that ran before them, and no test enables one of those rights process-wide. T75–T78 so fail, alone and in
their lane, on a take whose second open does not turn the right on for its own thread, and T78 on one that turns it
on in the process's token. T70, T81, T83 and T84 stand in for the system's refusal of the parent's DACL write at that
one call (`test_support::fail_the_parents_dacl_write`), having written the DACL or not, T82 for the machine folder's
(`fail_the_folders_dacl_write`), and T86 for both, after a failed read of the DACL through the same handle before
that write (`fail_the_read_before_the_dacl_write`), with what the folder above hands down changed on that folder
alone (`set_dacl_here_alone`): no test can make the system refuse that write on a handle that holds `WRITE_DAC`
right after the owner's write on it succeeded. T77 stands in for a policy that takes the right to restore files and
directories from Administrators (`test_support::refuse_the_restore`); T63's and T65's children take that right out
of their own token, so that the take still cannot take what they stop at. T56–T61, T64, T66–T68, T70 and T77–T86
run in the elevated node-core step of the Windows recorder job (`.github/workflows/ci.yml:2411-2413`), T61 also in
the Linux unit lane's node-core step (`:580`), and T62, T63, T65, T69, T75 and T76 in the setup wizard's Windows
step (`:2086`). T61, T66, T67 and T79 need no elevation; the rest require it, T62, T63, T65 and T69 with a child
process per case. Three older tests change with the take:
`machine_tree::tests::on_ntfs::an_elevated_save_takes_the_machine_folder_and_nothing_below_it` and
`config::tests::machine_merge_base::taking_a_tree_another_owner_made_under_a_creator_owner_entry_ends_as_the_takes_alone_leave_it`
now hold the trust transition (the take no longer leaves the DACL of a folder another account owned as found), and
`machine_write::tests::on_ntfs::the_repair_switch_skips_the_parents_take_and_never_its_seal` now holds that a link at
the parent's name stops Setup before the token, with the take on and with it turned off. T9 and T64 compare
accounts by SID, as T79 does, and T63, T65 and T77 hold that the words for a folder not taken name no command.

| # | Test | Where | What it holds |
|---|---|---|---|
| T56 | `setups_take_and_seal_leave_no_entry_for_the_account_that_owned_the_parent` | `crates/agent-core/src/config.rs` tests, `machine_merge_base` | the take and the seal of a parent another account owns leave no entry for that account, and the check's rule for the parent passes |
| T57 | `a_protected_parent_whose_only_entry_is_its_former_owners_is_taken_and_sealed` | same | a protected parent whose only entry is its former owner's ends with full control for SYSTEM and Administrators and nothing else; the seal raises no warning |
| T58 | `the_take_of_a_parent_another_account_owns_drops_a_deny_naming_administrators` | same | a deny that names Administrators is gone after the take |
| T59 | `a_parent_an_administrators_own_account_owns_keeps_its_own_entries_at_the_take` | same | the control: a parent that an administrator's own account owns keeps the entry it held |
| T60 | `the_take_of_a_machine_folder_another_account_owns_leaves_no_entry_for_it` | same | the take of a machine folder another account owns leaves no entry for that account |
| T61 | `the_takes_dacl_keeps_only_system_and_administrators_allows_with_full_control` | `crates/agent-core/src/machine_tree.rs` tests | the DACL the take writes, entry by entry: another account's allows and denies go, so does a deny that names Administrators, and SYSTEM and Administrators hold full control; protection as found |
| T62 | `setup_takes_a_machine_folder_another_account_owns_before_the_token` | `agents/roomler-setup/src/machine_write.rs` tests, `on_ntfs` | a machine folder another account owns, with an entry of its own for that account and a folder it made inside: after Setup's read and the parent's seal, before the token, Administrators own it, no entry names that account, nothing was made, and what that account made keeps its owner |
| T63 | `a_machine_folder_another_account_still_owns_stops_setup_before_the_token` | same | the same kind of folder where this process may not change its owner (the child takes the right to restore files and directories out of its own token), and again with `ROOMLERD_MACHINE_TREE_REPAIR=0`: Setup stops before the token, nothing spent, the words name why (the variable, when one turned the take off) and no command, and the folder is as found |
| T64 | `the_take_before_the_token_takes_only_a_machine_folder_another_account_owns` | `crates/agent-core/src/config.rs` tests, `machine_merge_base` | the take before the token takes only a folder whose owner is not an administrator, and makes no folder that is not there |
| T65 | `the_look_stops_setup_before_the_token_at_a_parent_its_save_would_refuse` | `agents/roomler-setup/src/machine_write.rs` tests, `on_ntfs` | Setup's look at the parent, a child process per case: a link at the parent's name that the take finds, and one this process may not open; a parent another account owns that the take could not take (the child takes the right to restore files and directories out of its own token), in words that name no command; a file at the parent's name; a name that ends elsewhere. Each stops Setup before the token, nothing spent, and nothing is made where a link leads. With `ROOMLERD_MACHINE_TREE_HELD=0`, Setup goes on with the take's warning |
| T66 | `a_walk_refuses_as_a_link_an_entry_it_may_not_open_that_its_folder_lists_as_one` | `crates/agent-core/src/machine_tree/held/tests.rs` | a walk's open, a make and the leaf policy each refuse as a link an entry they may not open that the folder's listing shows as one, the name matched without regard to case; nothing is made where it leads. Controls: a plain folder they may not open, and the same entry below a folder held without its listing, keep the system's answer |
| T67 | `an_open_any_below_refused_on_an_entry_its_folder_lists_as_a_link_is_a_link` | same | the opens of the takes and the seal answer such an entry as a link. Control: a plain folder, access denied |
| T68 | `setups_takes_and_seal_in_their_closes_end_as_with_nothing_held` | `crates/agent-core/src/config.rs` tests, `machine_merge_base` | twin trees, each with a machine folder another account owned, inheriting, with an entry of its own for that account and `peer-auth\`: Setup's takes and seal, each in its own close, leave the parent, the folder, `peer-auth\` and every file with the same owner and DACL as the same takes and seal with nothing held, and nothing below the machine folder keeps an entry for that account |
| T69 | `a_program_data_that_is_a_link_no_folder_or_ends_elsewhere_stops_setup_before_the_token` | `agents/roomler-setup/src/machine_write.rs` tests, `on_ntfs` | `%ProgramData%` a junction, a file, or a name reached through a junction above it, a child process per case: Setup's read stops, saying what is there; the seal and the look, asked on their own, then stop before the token in the base's words and never ask that anything be moved; the tree behind it keeps its owners and DACLs, and nothing is made |
| T70 | `a_take_that_wrote_only_the_parents_owner_stops_setup_before_the_token` | `crates/agent-core/src/config.rs` tests, `machine_merge_base` | a parent Guests own, inheriting full control from a CREATOR OWNER entry in a stand-in `%ProgramData%`, with and without a machine folder, and the parent's DACL write refused after its owner write: where nothing was written, Administrators own the parent with its DACL as found, the look passes it, the save after the enroll goes through and a start's check refuses it, so the take stops Setup before the token, naming the reset (`/reset /L`); where the DACL was written, a warning, and the start's check passes |
| T75 | `setup_takes_a_parent_that_keeps_administrators_out_before_the_token` | `agents/roomler-setup/src/machine_write.rs` tests, `on_ntfs` | a parent Guests own whose protected DACL lets Administrators and SYSTEM read it and nothing more, or names neither, with no machine folder, each case in a child that holds the rights that override a DACL disabled, so that the take's second open has only what the take turns on for its own thread: before the token, Administrators own it, no entry on it names Guests, and Setup goes on; no machine folder is made |
| T76 | `setup_takes_a_machine_folder_that_keeps_administrators_out_before_the_token` | same | the same two DACLs at an existing machine folder Guests own, below a parent Administrators own, each case in such a child: before the token, Administrators own it, no entry on it names Guests, and Setup goes on; nothing is made in it |
| T77 | `the_look_stops_at_a_machine_folder_this_process_may_not_open` | `crates/agent-core/src/config.rs` tests, `machine_merge_base` | a machine folder Guests own whose protected DACL names neither Administrators nor SYSTEM, where the take may not have the right to restore files and directories: the take warns, and the look stops before the token, saying the folder could not be taken for Administrators, in words that name no command; once the right may be had, from a process that holds the rights that override a DACL disabled, the take takes it |
| T78 | `held::tests::the_take_turns_the_restore_right_on_for_its_thread_alone_and_reverts`, `held::tests::the_take_refuses_its_second_open_to_a_thread_that_acts_as_another_account`, `held::tests::the_takes_second_open_opens_a_folder_that_keeps_administrators_out_and_never_a_link_through`, `config::tests::machine_merge_base::a_take_asks_for_the_right_to_restore_only_where_its_first_open_is_refused`, `config::tests::machine_merge_base::a_take_of_a_parent_that_keeps_administrators_out_judges_its_machine_folder` | `crates/agent-core/src/machine_tree/held/tests.rs`; `crates/agent-core/src/config.rs` tests, `machine_merge_base` | the take's second open, all but the refusal from a process that holds the rights that override a DACL disabled: the right in effect on the thread's own token alone, for that open alone, the process token holding it disabled before, inside and after, and the thread itself again after, a panic inside included; refused to a thread that already acts as another account, which is left as it was; it opens a folder that denies Administrators every right, and a junction that does as the junction itself, never what it leads to; a take asks for the right only where its first open is refused, and the save's take after the enroll of a host with the service and no enrollment asks nothing; and below a parent that keeps Administrators out, the take judges what the machine folder holds against the parent as found: a copy of the config there is kept aside, holding what it held, and the parent is taken |
| T79 | `an_entry_names_its_account_whatever_the_spelling` | `crates/agent-core/src/machine_tree.rs` tests | an entry names its account whichever way SDDL and the system spell it: a two-letter alias (`LG`, `LA`, `BG`, `BA`, `SY`) or the SID in full |
| T80 | `every_command_a_stop_names_acts_on_the_entry_itself` | `crates/agent-core/src/config.rs` tests, `machine_merge_base` | every command a stop's words name (`STOP_COMMANDS`), run as the words print it (`cmd /c`), at a junction and at a directory symbolic link to a folder SYSTEM owns, whose DACL is protected: the link itself takes the change, and the folder it leads to keeps its owner and DACL |
| T81 | `a_take_whose_dacl_write_fails_warns_where_no_entry_names_the_account_that_owned_it` | same | a parent Guests own whose protected DACL names only SYSTEM and Administrators, with no machine folder, and a DACL write that writes that DACL and then answers an error: a warning, and Setup goes on; Administrators own the parent, and no entry on it names Guests |
| T82 | `a_take_of_a_machine_folder_whose_dacl_write_fails_stops_where_the_folder_as_left_is_refused` | same | Setup's take before the token of an existing machine folder Guests own, in Setup's order, its DACL write refused after its owner write. Nothing written: where an entry of its own gives Guests full control (`write-like`), or its protected DACL gives them full control and names neither Administrators nor SYSTEM (`none`), a start's check refuses the folder as left, and where that DACL gives them read only (`read-only none`), the look's open does; each stops Setup before the token, in words that say what refuses it and name the reset, and the reset, run as they print it, and Setup again go through. Where its entry of its own gives Guests read only (`read`), nothing written, a warning whose words say that Administrators own the folder now, that its permissions were not rewritten, with the error, and that the save seals it; where the DACL was written (`written`), a warning, the folder as a take that finished leaves it. In every case Setup then goes on through the save, after which Administrators own the folder, its DACL is protected, no entry names Guests, and a start's check passes |
| T83 | `a_take_that_leaves_the_parent_as_a_start_refuses_it_stops_setup_and_its_reset_recovers`, `a_take_of_a_parent_that_keeps_administrators_out_whose_dacl_write_fails_stops_and_its_reset_recovers` | same | the parent's DACL write refused after its owner write, where a start's check would refuse the parent as the take and the save's close leave it: an administrator's own account named by the entry a stand-in `%ProgramData%`'s CREATOR OWNER entry hands down, and a standard account whose parent gives Everyone full control, each with and without a machine folder. Setup stops before the token, whoever owned the parent, in words that say what the check says and name the reset; for the first, had Setup gone on, the save passes and a start's check refuses the parent. The reset, run as the words print it, and Setup's take, seal, look and save again leave a parent a start's check passes. The second test: a parent Guests own whose protected DACL gives them full control and names neither Administrators nor SYSTEM, which a start's check refuses, or holds no entry at all, which that check passes and the look's open refuses, nothing written. Each stops Setup before the token, in words that say what refuses it and name the reset; had Setup gone on, the look would have stopped; and the reset, run as the words print it, and Setup again go through |
| T84 | `a_take_that_leaves_a_parent_a_start_accepts_warns_whoever_owned_it` | same | the parent's DACL write failing after its owner write, where a start's check passes the parent as the take leaves it: an administrator's own account below a stand-in `%ProgramData%` with no CREATOR OWNER entry, with and without a machine folder; the same account with an inherit-only entry of its own of a kind the take cannot write back, which fails the write itself; and a standard account left with a read entry only, with and without a machine folder. A warning, and Setup goes on, and after the save a start's check passes the parent |
| T85 | `setups_takes_seal_and_save_hand_nothing_down_through_a_junction_or_a_directory_symlink_inside` | same | passes before and after: the guard. A DACL write that a take or a seal makes in the tree changes nothing that a junction or a directory symbolic link inside it leads to: below a stand-in `%ProgramData%`, a machine folder Guests own, or a parent Guests own, inheriting, holds a junction and a directory symbolic link to folders outside (the parent holds them beside the machine folder), and each target inherits its DACL from a folder outside that holds an entry of its own. After each of Setup's take of the parent, its seal, the take of the machine folder and the look, and after the save's take and the save, each of which goes through, every target keeps its owner and DACL, read through its own path; the links themselves may change. Controls: before the takes, each link reads as a reparse point, and a DACL written on a target directly is seen by the same comparison |
| T86 | `a_take_that_cannot_tell_what_its_failed_dacl_write_changed_stops_where_any_state_it_may_end_in_is_refused` | same | a take whose read of its entry's DACL before its DACL write fails, and whose DACL write writes and then answers an error, cannot tell whether that write changed the DACL, and judges every state the entry may end in: as read after the write, and with the DACL the save's close writes back. The folder above has changed what it hands down since the entry last inherited, on that folder alone, so the state as written is refused while the state as found passes: a parent Guests own, below a stand-in `%ProgramData%` that now hands down full control to Everyone; and a machine folder Guests own, with an entry of its own that gives them read only, below a sealed parent that now hands down to Users the right to add files and folders. Each stops Setup before the token, in words that say what a start's check says and name the reset, and the entry ends as the write left it, which that check refuses |

### Lab cells (the release candidate, Windows 11 guests)

Each cell shows that what worked still works on the candidate. Nothing in them makes a link.

| Cell | Host | Steps | Passes when |
|---|---|---|---|
| L1 a crash record lands | per-Machine, SystemContext, enrolled | as an administrator, end the worker (`taskkill /F`), which the supervisor records | a new `<ts>-<pid>.json` in `%ProgramData%\roomler\roomler\crashes`; `icacls` shows that folder sealed (`Seal::Readable`, D10); the crash is on the device's server-side crash list after the worker's next start |
| L1b the person's worker reads the supervisor's records (added 2026-11-12, with the reader's way through above) | per-Machine, attended: the worker runs as the signed-in person | as an administrator, end the worker (`taskkill /F`), which the supervisor records; let the worker start again as the person | the record is on the device's server-side crash list after the worker's next start, and the person's worker log has no `crash records left alone` line |
| L2 an upgrade keeps the folders | per-Machine, on the previous release, with `crashes` and `service-logs` there | upgrade to the candidate | the same folders, no `.moved-*`, now sealed; the old log files still there; the tray of an account that is not an administrator lists and opens them ("Open Logs Folder") |
| L3 the logs write and age | L2's host | leave it across a UTC midnight (or move the guest's clock); as an administrator, add a `roomlerd-service.log.<date>` 15 days old | a new daily file per role (`roomlerd-service.log`, `roomlerd.log`, `roomlerd-netd.log`); the 15-day-old file pruned at the next start (`KEEP_DAYS` is 14, `logging.rs:89`); the tray's diagnostics bundle holds the service logs |
| L4 a machine folder a per-User install made first | a per-User install first (its daemon makes the machine folder), then the per-Machine one | a file transfer as the person; restart the service | service logs and a crash record (L1's step) land; the person's file transfer still completes |
| L5 the per-Machine arm cleans | a per-Machine host | as an elevated operator, `roomlerd cleanup-legacy-install --target-flavour perUser` from the per-Machine exe | both segments' `service-logs` removed, with the report's lines as before |
| L6 the per-user arm cleans the recorded profile | a per-User install by an account whose profile folder is not `C:\Users\<name>` (a renamed account, or `<name>.000`) | elevated, `roomlerd cleanup-legacy-install --target-flavour perMachine` by hand | the four trees under the profile `ProfileList` records are removed, and nothing else under `C:\Users` changes; with nobody signed in, the report says no profile was looked up |
| L7 the kill switch | L1's host, `ROOMLERD_MACHINE_TREE_HELD=0` in the service's environment | L1's step, and a restart | the record and the logs land as on the previous release, and one WARN names the switch |

### What a person and an operator see

- Normally nothing: the same files under the same names, now sealed, and the same report lines.
- A WARN line in the service log when a folder was moved aside, or a link was found and not followed.
- A `<name>.moved-<unix>` entry beside `crashes` or `service-logs`: something in the service's place was not the
  service's, and was moved aside whole.
- In the clean-up's report, a "left in place: <path> is a link" line where a walk met one.
- Setup stopping before the enrollment token, in words that say what stands where and what to do: a link, an entry
  that is not a folder, or one that ends elsewhere at the machine folder (move it out of `%ProgramData%\roomler`
  from an elevated prompt) or, since P3b-3, at the parent (move it out of `%ProgramData%`), then run Setup again;
  since P3b-3, a parent or machine folder another account still owns, or that Setup may not open, once its take had
  its turn (the words say whose it is and why it was not taken, and name no command), a parent or machine folder
  whose take wrote only its owner where a start's check would refuse it as it stands, or Setup's look could not open
  it (the words say which, and name the reset of its permissions, a command that acts on that folder itself, never
  where a link leads), and `%ProgramData%` itself a link, no folder, or ending elsewhere (no command: the
  machine-global install does not write through it).
- P3b-2 changes nothing in the folders' contents: the GPU clock pin's marker and the rate-class cache keep their
  names, formats and meanings, and the stall capture never wrote a report on Windows. Setup's words for a machine
  config that is not private now say that it "is not carried over"; an elevated Setup that stops before the token says
  only why; and a switch WARN names the variable that turned the switch off. A `service-logs` writer that finds no
  hold of its process for a file under `ProgramData` writes nothing there, and names the first such file in one
  WARN, once a process.
- P3b-3 changes what a take leaves in a folder whose owner was not an administrator: Administrators own it, and of
  its own entries only the allows for SYSTEM and Administrators stay, both with full control, so the account that
  owned it keeps no entry of its own there. An existing machine folder is taken so before the token, and an elevated
  Setup takes a folder whose DACL keeps Administrators out as well. Where a take's DACL write fails after its owner's,
  a warning says so where the folder as it stands passes a start's check and Setup's look could open it (at the
  machine folder, where the write changed nothing, adding that the save seals it); otherwise it is a stop instead,
  at the parent and at the machine folder alike.

## Phases

| phase | what | kill switch | status |
|---|---|---|---|
| P1 | the seam commit with T11–T15 failing; `machine_tree::held` with T1–T10; the crash records (create, write, rename, quarantine, reads, the uploader's deletes); the clean-up's per-Machine arm, per-user arm and vacated-folder sweep on `HeldPath`; the per-user arm's profile by SID; #3743's readers (D6); the CI filter (`ci.yml:2413`) | `ROOMLERD_MACHINE_TREE_HELD=0`: the crash recorder writes as today, with a WARN. None for the clean-up | merged: [#3758](https://github.com/gjovanov/roomler-ai/pull/3758) |
| P2 | service logs: `HeldRollingWriter` and every other `service-logs` writer (the prune, the panic and stderr files, the caps cache, the install outcome, the wedged MSI log, the update marker) | the same switch: `RollingFileAppender` and today's writers | merged: [#4493](https://github.com/gjovanov/roomler-ai/pull/4493) (2026-11-27). The crash recorder's SYSTEM-worker arm and the verdicts ledger keep P1's own walk |
| P3a | the writers: the attempt record, the machine attention file, the launch marker, the presence lock and its reader (D4), the machine config's saves (the config, its `.prev`, the copy of a config that does not load); the opens of the repair, the adoption, Setup's seal of the parent and a save's close, onto a walk from the base. Each writer of the machine folder or its parent holds it with `HeldPath::machine_owned`, which refuses a parent or machine folder an account other than an administrator owns before anything changes | the same switch: each site's write by path, with one WARN per site | merged: [#4872](https://github.com/gjovanov/roomler-ai/pull/4872) (2026-12-05) |
| P3b-1 | the last writers: a save's close and its rename, the restart record, the unattended `recordings` folder, Setup's probe, the take's and the seal's makes, and Setup's look at the machine folder before the token; D7's retirement of the segment move; their tests, red at a seam commit, and the review's, red on the head before its fix round; its PR lists every write left by path, with why | the same switch: each site's write by path, with one WARN per site. None for D7's retirement | merged: [#4883](https://github.com/gjovanov/roomler-ai/pull/4883) (2026-12-06) |
| P3b-2 | the gate (D8), shown failing on a deliberate write by path; the key folder's seal by handle where it makes the machine folder; the last `service-logs` writers (the GPU clock pin's marker, the rate-class cache, the stall capture's prune); a copy kept as found, a plain file of one link; Setup's words for a config that is not private, and an elevated Setup that stops before the token says only why; each switch WARN names the variable that turned it off; T32–T39, red at two seam commits, T47–T55 and T71–T74; D8's decided text, D11 and AC4's wording; `docs/security-baseline.md`'s sites and the gate, and the rest of the docs | the same switch for the seal, the marker and the cache. None for the gate, a test, or the prune | merged: [#4892](https://github.com/roomler/roomler-ai/pull/4892) (2026-12-08) |
| P3b-3 | Setup spends the enrollment token only on a machine tree its save will accept (D12): after its takes and its seal, and before the enroll, Setup looks at `%ProgramData%`, the parent and the machine folder, whatever the takes and the seal answered, and stops wherever the save's own hold would refuse; the take of a folder whose owner is not an administrator is the trust transition, and an existing machine folder such an account owns is taken before the token; a walk refuses as a link an entry it may not open that its folder's listing shows as one; a take opens a folder whose DACL keeps Administrators out with the right to restore files and directories, on its own thread, for that one open; a take that wrote only the owner of the parent or the machine folder stops Setup where a start's check or the look would refuse that folder as the take leaves it, in any state it may end in; a stop names a command only where one acts on the entry itself; a DACL write of the takes and the seal changes nothing that a junction or a directory symbolic link inside the tree leads to (a guard); T56–T70 and T75–T86, each red on the code before its fix but for those the Tests section names | no new switch: with `ROOMLERD_MACHINE_TREE_HELD=0` the look does nothing, as before; with `ROOMLERD_MACHINE_TREE_REPAIR=0` no take runs, as before, and a machine folder another account owns then stops Setup before the token | in review |
| Docs | the docs below, each in the PR of the phase it describes, the rest by P3b-2 | none | in review: P1's in [#3758](https://github.com/roomler/roomler-ai/pull/3758), P2's in [#4493](https://github.com/roomler/roomler-ai/pull/4493), P3a's in [#4872](https://github.com/roomler/roomler-ai/pull/4872); P3b-1's (this spec's P3b-1 notes, D7, `docs/installation.md`'s note on the older machine folder, `docs/operator-systemcontext-smoke.md`'s rows for Setup's stop before the token and its lines, the module docs) in [#4883](https://github.com/roomler/roomler-ai/pull/4883); the rest in P3b-2, [#4892](https://github.com/roomler/roomler-ai/pull/4892): this spec's P3b-2 notes, D8, D11 and AC4, `docs/security-baseline.md`, `.claude/rules/security.md`, `docs/operator-systemcontext-smoke.md` and `docs/installation.md`'s words, `docs/encoders.md`'s `--write` row, `docs/README.md` and the module docs; P3b-3's in its own PR: this spec's P3b-3 notes, D12 and its tests, `docs/operator-systemcontext-smoke.md`'s step 2b and its rows for Setup's stops before the token, `docs/installation.md`'s words for the take, `docs/security-baseline.md`'s row for Setup's look, `docs/encoders.md`'s words for the switch, the FR registry's row and the module docs |
| Field | the read on a released build (AC6) | read only | not started |

The docs:

- `docs/installation.md`, the clean-up's row (`docs/installation.md:2195`) and wherever it describes
  `cleanup-legacy-install`: every removal acts through the folder it checked and leaves a path with a link on it,
  with a report line; the per-user arm reads the profile the system records for the session's account, and removes
  nothing when none is recorded.
- `docs/security-baseline.md`: a rule beside "A Windows machine config is the machine's only as found"
  (`docs/security-baseline.md:760`): a privileged process acts on the machine folder only through
  `machine_tree::HeldPath`, with the walk as a mermaid flow, the two seals, the leaf policy, the sites and the gate.
- `.claude/rules/security.md`: the one-line rule for new code, and the gate.
- `docs/operator-systemcontext-smoke.md` (`:521-523`): the folders are sealed (SYSTEM and Administrators write,
  Users read), and what a `<name>.moved-<unix>` entry means; and (P3b-2, `:50`, `:167`, `:504`, `:507`, `:538`)
  what Setup says of a machine config that is not private, and what becomes of that config; and (`:529`) the WARN
  of a `service-logs` writer that no hold covers; and (P3b-3, `:144-155`, `:512`, `:534-538`) what Setup's take
  leaves in a folder another account owned, and each stop of Setup's before the token.
- `docs/encoders.md` (P3b-2, `:779`): with the switch on, `gpu-cross-smoke --write` refuses a path under
  `ProgramData` too; P3b-3 names the switch there as the code reads it.
- The module docs: `machine_tree.rs:3-108`, `install_cleanup.rs:19-47`, `crash_recorder.rs:17-62`,
  `win_identity.rs:16-20`; P3b-2's `logging/held_logs.rs`, whose table names the `service-logs` writers, and
  `machine_folder_gate.rs`.
- `docs/README.md`: the `security-baseline.md` row names the rule.
- FR specs that mention these folders are dated history and stay as they are.

## Acceptance criteria

- [ ] **AC1** (P1 tests): T1–T21, T7b and T14b pass on the Windows lanes; T2, T5 (a), T8, T9, T11 and T16–T21
  run, not skipped, in the lane that sets `ROOMLERD_TEST_REQUIRE_ELEVATED`; T11, T12, T14 and T15 are shown failing
  at the seam commit in the same PR's CI history.
- [ ] **AC2** (P1 code): no `std::fs` create, write, rename or remove of the machine folder is left in
  `crash_recorder.rs`, `crash_uploader.rs` or `install_cleanup.rs`; `active_user_profile_root` and
  `user_name_for_session` are deleted, and no code builds `C:\Users\<name>`.
- [ ] **AC3** (P2 tests): the log writer opens the next day's file below the held folder (an injected clock; shown
  failing at its seam, where today's appender opens it by path), and the prune, the panic file and the other
  `service-logs` writers go by handle.
- [ ] **AC4** (P3 and the gate): no `std::fs` create, write, rename or remove below the machine folder is left in
  SYSTEM-side code outside `machine_tree::held`, but for the kill switch's branch (each site's write by path with
  `ROOMLERD_MACHINE_TREE_HELD=0`) and the two design passes of their own, D5 (file transfer) and D11 (the recorder's
  own writes inside `recordings`). The gate (D8) lists each of those by name and fails on a new one, shown failing
  on a deliberate one in its own PR.
- [ ] **AC5** (lab, the release candidate): L1–L7 pass on Windows 11 guests.
- [ ] **AC6** (field, read only, a released build): on three per-Machine devices of different shapes (a SYSTEM
  worker, a worker as the signed-in person, one more on another Windows build), `icacls` of `crashes` and
  `service-logs` shows the sealed shape, the tray reads the logs, and the next crash upload arrives. The same read
  on the release before P1 is in the field log as the baseline.
- [ ] **AC7** — Docs updated in house style (tables, the walk as a mermaid flow, `file:line` anchors):
  `docs/installation.md`, `docs/security-baseline.md`, `.claude/rules/security.md`,
  `docs/operator-systemcontext-smoke.md` and the module docs listed under Phases, linked from `docs/README.md`.

## Open decisions

Each takes its default (2026-11-12); the operator may overturn any of them.

- **D1. A base reached through a link** (`%ProgramData%` relocated with a junction, a profile folder redirected the
  same way). Options: refuse, with one WARN naming both paths; or accept when the final path is on a local volume.
  **Default: refuse.** Microsoft does not support relocating `ProgramData`, and the final-path compare cannot tell
  a relocation from a redirect. A read of the online Windows devices on 2026-11-12 found `%ProgramData%` at
  `C:\ProgramData` on every one, reached through no link.
- **D2. The leaf the service finds already there.** Options: refuse it; take it over in place; the mixed policy.
  **Default: the mixed policy** of the leaf table: sealed in place when SYSTEM or Administrators own it, moved aside
  when another account owns it, a link entry moved aside, refused above the leaf. Refusing would stop crash records
  and service logs on every device whose folders the service made before this FR. Taking over in place needs
  `SeTakeOwnershipPrivilege` for a folder another account owns, takes that account's own files from it, and keeps
  what it held inside SYSTEM's folder.
- **D3. The daily log.** Options: a writer of our own below the held folder; or `tracing_appender` kept, after a
  check at start. **Default: our own writer, `HeldRollingWriter`, in P2.** `tracing_appender` opens each day's file
  by path at rotation (`logging.rs:252-257`), which a check at start does not cover.
- **D4. The presence lock's folder**, which sits directly below `%ProgramData%`, outside the machine folder
  (`peer_presence.rs:75-79`). Options: keep its path, behind `HeldPath`; or move it below the machine folder.
  **Default: keep the path, behind `HeldPath`, in P3.** The leaf policy covers it, and moving it changes what its
  reader reads (`app.rs:7966`) for no gain. Decided in P3a: the path stays, behind `HeldPath`; a worker running as
  SYSTEM writes it, and a worker that is not SYSTEM no longer does (nothing has decided on the lock since
  0.3.0-rc.7).
- **D5. File-transfer staging** (`agents/roomlerd/src/files.rs:1694-1696`). Options: in this FR; a design pass of
  its own. **Default: a design pass of its own**, outside this FR: staging has a pipeline of its own, and its
  layout is that pass's to decide. The gate (D8) lists each of its writes by name, with D5 as the reason.
- **D6. #3743's readers onto `HeldPath`** (`PrivateFolder::open`, `machine_tree.rs:2589-2603`; the earlier anchor
  files' deletes, `exec_service.rs:1594-1607`). Options: the helper's PR; the next one. **Default: the helper's
  PR.** A few lines, and #3743's elevated tests already cover both.
- **D7. The one-time segment move** (the machine folder's pair in `migrate_legacy_trees`,
  `crates/agent-core/src/appdirs.rs:963`). Options: onto a rename by handle in P3; retire it. **Default: read first**
  how many Windows devices still keep only the older segment; retire the move if none does, else P3 moves it onto a
  rename by handle. **Decided in P3b-1: retired, with no read and no switch.** The read would not change what any
  device keeps. The resolution (`resolve_machine_global`, `crates/agent-core/src/appdirs.rs:833`) names the older
  machine folder (the segment an install before rc.194 made; its path is in [`installation.md`, where a step finds its folders](../installation.md#where-a-step-on-the-service-account-finds-its-folders-3702)), exactly when the newer one is absent and the older one present, and
  every writer of the machine folder takes its folder from that answer (`machine_global_dir`, `:812`): a device that
  still has only the older folder keeps using it, as it did while the rename failed.
  `appdirs::tests::machine_global_keeps_a_pre_rename_tree` holds that case. Fresh installs have made the newer
  folder since rc.194, released on 2026-07-17, and every device in the fleet was past the rename on 2026-08-29
  (`appdirs.rs:829-830`). The per-user folders' moves, and macOS's and Linux's, are unchanged.
- **D8. A gate against a new path-based SYSTEM write.** Options: none; a grep test; clippy's
  `disallowed-methods`. **Default: a grep test in `crates/agent-core`.** Clippy's list would also stop the person's
  own daemon, which writes its profile with the same calls. **Decided in P3b-2: a test in `crates/agent-core` that
  parses the source rather than greps it** (`machine_folder_gate`, P3b-2: the gate, above). A grep sees a call, not
  where its path comes from: it cannot tell the machine folder from a person's profile, which the same code writes
  in the person's own daemon, or a product build from a test. The scan reads what a Windows product build of the
  daemon, Setup and the per-Machine package's custom actions compiles, follows which functions name the machine
  folder, and fails on a write by path in one of them that no row of `BY_PATH` names. Each row names one function
  of one file, its writes and its reason; there is no wildcard, and no row covers a folder or a module.
- **D9. Phasing.** Options: one PR; phases. **Default: P1, P2 and P3 as above**, each its own PR (P1 may take more
  than one). P3 took two PRs: P3a, the writers and the opens of the repair and the adoption
  ([#4872](https://github.com/gjovanov/roomler-ai/pull/4872)); P3b, the rest. P3b took three: P3b-1, the last
  writers and D7's retirement; P3b-2, the gate, with the key folder's seal and the last `service-logs` writers;
  P3b-3, Setup spending the enrollment token only on a machine tree its save will accept.
- **D10. Who may read `crashes`.** Options: SYSTEM and Administrators alone (`Seal::Private`); Users read and list
  as well (`Seal::Readable`). **Default: Users read and list.** A worker that runs as the signed-in person
  drains the supervisor's records from that folder (`app.rs:2398-2408`, `crash_recorder.rs:571`); without read
  those records would stay on the device. Only the write side closes.
- **D11. The recorder's own writes inside `recordings`** (`agents/roomlerd/src/recording/recorder.rs`, `mp4.rs`,
  `export.rs`, `manager.rs`). Options: in this FR; a design pass of its own. **Default, taken on 2026-12-05: a design
  pass of its own.** The folder is made and sealed by handle (P3b-1); the pipeline's partial files, muxer and export
  are that pass's to decide. The gate (D8) lists each of those writes by name, with D11 as the reason, never by
  folder or module.
- **D12. What Setup checks before it spends the enrollment token.** Options: spend the token, and leave a machine
  tree the save would refuse to the save's own hold after the enroll; or look before the token, and stop wherever
  the save would refuse. **Added and decided in P3b-3: Setup spends the enrollment token only on a machine tree its
  save will accept.** After its takes and its seal, and before the enroll, Setup looks at `%ProgramData%`, the
  parent and the machine folder, whatever the takes and the seal answered, and makes nothing
  (`check_machine_folder_before_the_token`, `crates/agent-core/src/config.rs:5874`). It stops before the token
  wherever the save's own hold (`HeldPath::machine_owned`) or its check would refuse the tree: a link, an entry that
  is not a folder, or one that ends elsewhere, at any of the three; a parent or machine folder that an account other
  than an administrator of this computer still owns, or that this process may not open, once its take had its turn
  (its take failed, or, at the machine folder, `ROOMLERD_MACHINE_TREE_REPAIR=0` turned the take off); and a parent
  or machine folder whose take wrote its owner but not its DACL, where a start's check would refuse it as the take
  leaves it, or the look could not open it, in any state it may end in, with no credit for the save's seal of the
  machine folder, which comes after the token.
  Each stop says what was found, where, and why; it names a command only where one acts on the entry itself and
  works there, and none at `%ProgramData%` (D1). An absent machine folder is no stop: the save makes it, sealed.
  Any other refusal stays a warning, an access denial at `%ProgramData%` included. Before P3b-3 each of
  these trees was refused after the token, by the save's own hold or by the service's check, so the stop moves that
  refusal before the token. Two takes serve the rule. The take of a folder whose owner is not an administrator is
  the trust transition: it writes the folder's DACL as well as its owner, and the account that owned it keeps no
  entry of its own there (`taken_dacl`, `crates/agent-core/src/machine_tree.rs:493`). And an existing machine
  folder such an account owns is taken before the token, so that account holds no right in it while the enroll
  runs. A take also takes a folder whose DACL keeps Administrators out: an elevated administrator holds the right to
  restore files and directories, and the take has it in effect on its own thread, for the one open that the system
  otherwise refuses it, so that such a folder is taken before the token rather than refused by the save after it;
  where that right is not held, the look stops Setup. Any change made to the tree after the look still costs the
  token; the save's own hold, its repair or the service's check then refuses or seals it, and nothing is written
  through it. A `%ProgramData%` reached through a link stops Setup on that host (D1), a known limitation; whether a
  real host has one is a field question, and trusting such a link is a decision of its own.

## Out of scope

- File-transfer staging (`files.rs:1694-1696` and its pipeline): its own design pass (D5).
- The recorder's own writes inside `recordings` (its partial files, muxer and export): their own design pass (D11).
  The folder itself is held (P3b-1).
- The person's own daemon's files in their profile, which stay as they are.
- macOS and Linux.
- Folders SYSTEM makes for itself outside the machine folder, such as the updater's staging (`updater.rs:1210`).
- Uninstall: the MSIs remove no tree of the machine folder (`agents/roomlerd/wix/main.wxs:355` removes only the
  Start-menu subfolder, and `agents/roomlerd/wix-perMachine/main.wxs` removes none).
- The clean-up's removal of the SCM service and of the Scheduled Tasks.

## Field log

| date | what | result |
|---|---|---|
