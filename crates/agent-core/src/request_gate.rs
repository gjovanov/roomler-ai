// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4865 — the gate on how this crate builds an HTTP client.
//!
//! Every request `roomler-node-core` sends has a bound: [`crate::http::builder`]
//! takes a `Bound` (the whole request and its connect phase), and there is no
//! way to call it without one. A client built around it has none. The
//! enrollment's did not (`reqwest::Client::new()`), and a network that accepted
//! the connection and never answered left `roomlerd enroll`, a re-enroll, an
//! org join and the companion's enroll waiting forever. This is #4815's gate
//! (`agents/roomler-setup/src/request_gate.rs`) for the daemon's shared crate.
//!
//! So the test parses the source of every file this crate compiles, in every
//! folder under `src` and on every platform (a request on the macOS path
//! matters as much as one on Windows), and fails on any reqwest client built
//! anywhere but the one builder, and on any bound set anywhere but there: a
//! `.timeout(..)` after the builder could undo the `Bound` it was given. Test
//! code is left out: it is not what ships. That is an item under
//! `#[cfg(test)]`, and the file of a module declared under it
//! (`#[cfg(test)] mod tests;`) with every file below that module.
//!
//! ⚠️ This catches a call of a client's constructors (`Client::new`,
//! `Client::builder`, `Client::default`, `ClientBuilder::new`), reqwest's
//! one-shot `get`, anything under `reqwest::blocking`, and a method call named
//! `timeout`, `connect_timeout` or `read_timeout` on anything. That is how a
//! client is built and bounded in practice. A `Default::default()` whose type
//! is a client is not seen: the gate reads paths, not types. A pool setting
//! (`pool_idle_timeout`) is no bound, and is left alone.
//!
//! #4869 — the gate reads the tunnel CLI's source too (`agents/roomler-cli`,
//! which `roomlerd` links): it builds every client with this crate's builder,
//! and builds none and sets no bound itself. Its enrollment, its mesh's roster
//! fetch and its self-update had no bound, and a network that never answered
//! left each waiting forever. The CLI has no parser of its own to run the gate
//! with, so it runs here, on the CLI's files read from this crate's place in
//! the repository.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use syn::visit::{self, Visit};

/// The folder of this crate's source, scanned with every folder below it,
/// from the repository root.
const FOLDER: &str = "crates/agent-core/src";

/// #4869 — the folder of the tunnel CLI's source, scanned the same way.
const CLI_FOLDER: &str = "agents/roomler-cli/src";

/// The one file that builds a client, and the one function in it that does.
const THE_BUILDER: (&str, &str) = ("crates/agent-core/src/http.rs", "builder");

/// What the builder calls: the client's constructor, and both of its bounds.
const WHAT_THE_BUILDER_CALLS: &[&str] =
    &[".connect_timeout", ".timeout", "reqwest::Client::builder"];

/// The methods that set a bound on a client or a request.
const SETS_A_BOUND: &[&str] = &["timeout", "connect_timeout", "read_timeout"];

/// A place the source builds a client, or sets a bound.
#[derive(Debug, PartialEq, Eq)]
struct Site {
    file: String,
    /// The function it is in, or `-` outside one.
    function: String,
    /// The call: a path, or `.method` for a method call.
    call: String,
}

/// Is the item these attributes sit on test code? Only `cfg(test)` is: every
/// platform's code ships somewhere.
fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Meta>()
                .is_ok_and(|meta| matches!(&meta, syn::Meta::Path(p) if p.is_ident("test")))
    })
}

/// Does this call path build a reqwest client?
fn builds_a_client(segments: &[String]) -> bool {
    let tail = |a: &str, b: &str| {
        segments.len() >= 2
            && segments[segments.len() - 2] == a
            && segments[segments.len() - 1] == b
    };
    tail("Client", "new")
        || tail("Client", "builder")
        || tail("Client", "default")
        || tail("ClientBuilder", "new")
        || segments == ["reqwest", "get"]
        || segments.starts_with(&["reqwest".to_string(), "blocking".to_string()])
}

struct Scan<'a> {
    file: &'a str,
    function: Vec<String>,
    found: Vec<Site>,
}

impl Scan<'_> {
    fn found(&mut self, call: String) {
        self.found.push(Site {
            file: self.file.to_string(),
            function: self.function.last().cloned().unwrap_or_else(|| "-".into()),
            call,
        });
    }
}

impl<'ast> Visit<'ast> for Scan<'_> {
    fn visit_item_mod(&mut self, i: &'ast syn::ItemMod) {
        if !test_only(&i.attrs) {
            visit::visit_item_mod(self, i);
        }
    }
    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        if !test_only(&i.attrs) {
            self.function.push(i.sig.ident.to_string());
            visit::visit_item_fn(self, i);
            self.function.pop();
        }
    }
    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        if !test_only(&i.attrs) {
            visit::visit_item_impl(self, i);
        }
    }
    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        if !test_only(&i.attrs) {
            self.function.push(i.sig.ident.to_string());
            visit::visit_impl_item_fn(self, i);
            self.function.pop();
        }
    }
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = &*call.func {
            let segments: Vec<String> = path
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            if builds_a_client(&segments) {
                self.found(segments.join("::"));
            }
        }
        visit::visit_expr_call(self, call);
    }
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let method = call.method.to_string();
        if SETS_A_BOUND.contains(&method.as_str()) {
            self.found(format!(".{method}"));
        }
        visit::visit_expr_method_call(self, call);
    }
}

/// Every client `source` builds, and every bound it sets, outside test code.
fn sites_in(file: &str, source: &str) -> Vec<Site> {
    let parsed = syn::parse_file(source).unwrap_or_else(|e| panic!("{file}: {e}"));
    let mut scan = Scan {
        file,
        function: Vec::new(),
        found: Vec::new(),
    };
    scan.visit_file(&parsed);
    scan.found
}

/// The folder that holds the files of the modules `file` declares: its own
/// folder for a crate root or a `mod.rs`, else the folder named after it.
fn module_folder(file: &Path) -> PathBuf {
    let folder = file.parent().expect("a file sits in a folder");
    match file.file_name().and_then(|n| n.to_str()) {
        Some("lib.rs" | "main.rs" | "mod.rs") => folder.to_path_buf(),
        _ => folder.join(file.file_stem().expect("a file has a name")),
    }
}

/// The modules `source` (the text of `file`) declares as test code in a file
/// of their own (`#[cfg(test)] mod tests;`): the paths where that file can be
/// (`name.rs` and `name/mod.rs`) and the module's own folder, below which
/// every file is that module's too.
fn test_modules(file: &Path, source: &str) -> Vec<PathBuf> {
    let parsed = syn::parse_file(source).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    let folder = module_folder(file);
    parsed
        .items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Mod(m) if m.content.is_none() && test_only(&m.attrs) => {
                Some(folder.join(m.ident.to_string()))
            }
            _ => None,
        })
        .flat_map(|module| [module.with_extension("rs"), module])
        .collect()
}

/// Every `.rs` file under `folder`, sorted.
fn rust_files(folder: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(next) = folders.pop() {
        for entry in std::fs::read_dir(&next).unwrap_or_else(|e| panic!("{}: {e}", next.display()))
        {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/agent-core sits two below the root")
        .to_path_buf()
}

/// The files a crate ships, each as its path from the repository root (with
/// `/`) and its text: every `.rs` file under `folder` ([`FOLDER`],
/// [`CLI_FOLDER`]) but a test module's.
fn shipped_files(folder: &str) -> Vec<(String, String)> {
    let root = repo_root();
    let all: Vec<(PathBuf, String)> = rust_files(&root.join(folder))
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            (path, text)
        })
        .collect();
    let test_code: BTreeSet<PathBuf> = all
        .iter()
        .flat_map(|(path, text)| test_modules(path, text))
        .collect();
    all.into_iter()
        .filter(|(path, _)| !test_code.iter().any(|t| path == t || path.starts_with(t)))
        .map(|(path, text)| {
            let name = path
                .strip_prefix(&root)
                .expect("under the root")
                .to_string_lossy()
                .replace('\\', "/");
            (name, text)
        })
        .collect()
}

/// The gate itself: one client is built, by the one builder, which gives it
/// both bounds; nothing else builds one or sets a bound.
#[test]
fn every_client_this_crate_builds_comes_from_the_one_builder() {
    let found: Vec<Site> = shipped_files(FOLDER)
        .iter()
        .flat_map(|(file, text)| sites_in(file, text))
        .collect();
    let (builder, elsewhere): (Vec<_>, Vec<_>) = found
        .into_iter()
        .partition(|s| (s.file.as_str(), s.function.as_str()) == THE_BUILDER);
    assert!(
        elsewhere.is_empty(),
        "an HTTP client built, or a bound set, outside roomler_node_core::http::builder \
         (#4865): build the client with builder(<a Bound stated beside the request>), and change \
         a request's bound in its Bound: {elsewhere:#?}"
    );
    let mut calls: Vec<&str> = builder.iter().map(|s| s.call.as_str()).collect();
    calls.sort_unstable();
    assert_eq!(
        calls, WHAT_THE_BUILDER_CALLS,
        "roomler_node_core::http::builder builds the one client, with both of its bounds"
    );
}

/// #4869 — the gate on the tunnel CLI: it builds no client and sets no bound
/// itself. Each of its requests is sent on a client from this crate's
/// builder, with a `Bound` stated beside the request.
#[test]
fn every_client_the_tunnel_cli_builds_comes_from_the_one_builder() {
    let found: Vec<Site> = shipped_files(CLI_FOLDER)
        .iter()
        .flat_map(|(file, text)| sites_in(file, text))
        .collect();
    assert!(
        found.is_empty(),
        "an HTTP client built, or a bound set, in the tunnel CLI outside \
         roomler_node_core::http::builder (#4869): build the client with \
         roomler_node_core::http::builder(<a Bound stated beside the request>), and change a \
         request's bound in its Bound: {found:#?}"
    );
}

/// The walk reaches the files in this crate's sub-folders, and leaves out
/// what is test code: this gate's file, the folder gate's, and the `tests`
/// modules declared in a file of their own.
#[test]
fn the_gate_reads_every_file_that_ships_and_no_test_file() {
    let files: Vec<String> = shipped_files(FOLDER)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    for ships in [
        "crates/agent-core/src/lib.rs",
        "crates/agent-core/src/enrollment.rs",
        "crates/agent-core/src/http.rs",
        "crates/agent-core/src/logs_upload.rs",
        "crates/agent-core/src/pairing.rs",
        "crates/agent-core/src/tcc.rs",
        "crates/agent-core/src/logging/held_logs.rs",
        "crates/agent-core/src/machine_tree/held.rs",
    ] {
        assert!(files.iter().any(|f| f == ships), "{ships}: {files:#?}");
    }
    for test_code in [
        "crates/agent-core/src/request_gate.rs",
        "crates/agent-core/src/folder_gate.rs",
        "crates/agent-core/src/logging/held_logs/tests.rs",
        "crates/agent-core/src/machine_tree/held/tests.rs",
    ] {
        assert!(!files.iter().any(|f| f == test_code), "{test_code}");
    }
}

/// #4869 — the walk of the tunnel CLI's tree reaches every file with a
/// request in it, and both of its crate roots, and leaves out its tests'
/// server, a module declared under `#[cfg(test)]` in a file of its own.
#[test]
fn the_gate_reads_every_file_the_tunnel_cli_ships_and_no_test_file() {
    let files: Vec<String> = shipped_files(CLI_FOLDER)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    for ships in [
        "agents/roomler-cli/src/lib.rs",
        "agents/roomler-cli/src/main.rs",
        "agents/roomler-cli/src/cli.rs",
        "agents/roomler-cli/src/credential.rs",
        "agents/roomler-cli/src/mesh.rs",
        "agents/roomler-cli/src/update.rs",
        "agents/roomler-cli/src/forward.rs",
    ] {
        assert!(files.iter().any(|f| f == ships), "{ships}: {files:#?}");
    }
    assert!(
        !files
            .iter()
            .any(|f| f == "agents/roomler-cli/src/silent.rs"),
        "the tests' server is test code: {files:#?}"
    );
}

/// A gate that cannot see the thing it guards passes on anything, so it is
/// shown each shape it must catch and each it must leave alone.
#[test]
fn the_gate_sees_what_it_is_for() {
    let calls = |source: &str| {
        sites_in("t.rs", source)
            .into_iter()
            .map(|s| format!("{} in {}", s.call, s.function))
            .collect::<Vec<_>>()
    };
    for (source, call) in [
        (
            "fn f() { reqwest::Client::new(); }",
            "reqwest::Client::new in f",
        ),
        (
            "fn f() { let c = Client::builder(); }",
            "Client::builder in f",
        ),
        (
            "fn f() { reqwest::ClientBuilder::new(); }",
            "reqwest::ClientBuilder::new in f",
        ),
        (
            "fn f() { let c = reqwest::Client::default(); }",
            "reqwest::Client::default in f",
        ),
        (
            "async fn f(u: &str) { reqwest::get(u).await; }",
            "reqwest::get in f",
        ),
        (
            "fn f() { reqwest::blocking::Client::new(); }",
            "reqwest::blocking::Client::new in f",
        ),
        (
            "fn f(u: &str) { reqwest::blocking::get(u); }",
            "reqwest::blocking::get in f",
        ),
        (
            "struct S; impl S { fn send(&self) { spawn(async move { reqwest::Client::builder(); }); } }",
            "reqwest::Client::builder in send",
        ),
        (
            "#[cfg(target_os = \"macos\")] fn f() { let g = || reqwest::Client::new(); }",
            "reqwest::Client::new in f",
        ),
        (
            "async fn enroll(i: I) { enroll_issued_with(&reqwest::Client::new(), i).await; }",
            "reqwest::Client::new in enroll",
        ),
        (
            "static C: LazyLock<Client> = LazyLock::new(|| reqwest::Client::new());",
            "reqwest::Client::new in -",
        ),
        ("fn f(b: B) { b.timeout(D); }", ".timeout in f"),
        (
            "fn f(b: B) { b.connect_timeout(D); }",
            ".connect_timeout in f",
        ),
        (
            "async fn f(c: C) { c.get(U).read_timeout(D).send().await; }",
            ".read_timeout in f",
        ),
    ] {
        assert_eq!(calls(source), vec![call.to_string()], "{source}");
    }
    assert_eq!(
        calls("fn g() { builder(B).timeout(D).build(); }"),
        vec![".timeout in g".to_string()],
        "a bound undone after the builder"
    );
    assert_eq!(
        calls("async fn poll(u: &str) { reqwest::Client::new().post(u).timeout(T).send().await; }"),
        vec![
            ".timeout in poll".to_string(),
            "reqwest::Client::new in poll".to_string()
        ],
        "the pairing's shape before #4865: a client of its own, bounded on the request"
    );
    assert_eq!(
        calls(
            "async fn enroll_cmd(u: &str) { reqwest::Client::new().post(u).json(&B).send().await; }"
        ),
        vec!["reqwest::Client::new in enroll_cmd".to_string()],
        "the tunnel CLI's enrollment before #4869, and its roster fetch: no bound at all"
    );
    assert_eq!(
        calls(
            "async fn self_update() { let h = reqwest::Client::builder().user_agent(UA).build(); }"
        ),
        vec!["reqwest::Client::builder in self_update".to_string()],
        "the tunnel CLI's self-update before #4869: a User-Agent and no bound"
    );
    assert_eq!(
        calls(
            "async fn request() { reqwest::Client::builder().user_agent(UA).timeout(T).build(); }"
        ),
        vec![
            ".timeout in request".to_string(),
            "reqwest::Client::builder in request".to_string()
        ],
        "the tunnel CLI's renewal before #4869: a whole bound of its own, no connect bound"
    );

    for clean in [
        "fn f() { crate::http::builder(BOUND).build(); }",
        "fn f() { crate::http::builder(ENROLL).user_agent(UA).build(); }",
        "fn f() { crate::http::builder(UPLOAD).pool_idle_timeout(P).build(); }",
        "fn client(b: Bound) -> R { roomler_node_core::http::builder(b).user_agent(UA).build() }",
        "async fn f(c: &reqwest::Client) { c.post(U).json(&B).send().await; }",
        "async fn f() { tokio::time::timeout(D, g()).await; }",
        "fn f(c: C) { c.wait_timeout(D); }",
        "#[cfg(test)] mod tests { fn f() { reqwest::Client::new().timeout(D); } }",
        "#[cfg(test)] fn f() { reqwest::Client::new(); }",
        "fn f() { let s = \"reqwest::Client::new()\"; }",
        "// reqwest::Client::new() in a comment\nfn f() {}",
        "fn f() { roomler_localapi::Client::connect(); }",
    ] {
        assert_eq!(calls(clean), Vec::<String>::new(), "{clean}");
    }
}

/// The walk's own rule for a module's file: `#[cfg(test)] mod tests;` in
/// `a/b.rs` is `a/b/tests.rs` (or `a/b/tests/mod.rs`) and everything below
/// `a/b/tests/`; in a crate root or a `mod.rs` it sits beside the file. A
/// module that ships is no test file.
#[test]
fn a_test_module_is_found_where_its_file_is() {
    let found = |file: &str, source: &str| {
        test_modules(Path::new(file), source)
            .into_iter()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        found("src/logging/held_logs.rs", "#[cfg(test)]\nmod tests;"),
        [
            "src/logging/held_logs/tests.rs",
            "src/logging/held_logs/tests"
        ]
    );
    assert_eq!(
        found("src/lib.rs", "#[cfg(test)] mod request_gate;"),
        ["src/request_gate.rs", "src/request_gate"]
    );
    assert_eq!(
        found("src/a/mod.rs", "#[cfg(test)] mod t;"),
        ["src/a/t.rs", "src/a/t"]
    );
    assert!(found("src/lib.rs", "pub mod http; mod tests { }").is_empty());
    assert!(found("src/lib.rs", "#[cfg(target_os = \"macos\")] pub mod tcc;").is_empty());
}
