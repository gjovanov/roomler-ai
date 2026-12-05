// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4815 — the gate on how the wizard builds an HTTP client.
//!
//! Every request the wizard sends has a bound: `wizard_shared::http::builder`
//! takes a `Bound` (the whole request and its connect phase), and there is no
//! way to call it without one. A client built around it has none. The enroll's
//! did not, and a network that accepted the connection and never answered left
//! the step on its hourglass with no words and no Retry; two other requests
//! built their clients beside it too.
//!
//! So the test parses the source of the wizard's own files and its mechanics
//! crate, on every platform (a request on the macOS path matters as much as one
//! on Windows), and fails on any reqwest client built anywhere but the one
//! builder, and on any bound set anywhere but there: a `.timeout(..)` after the
//! builder could undo the `Bound` it was given. Test code is left out: it is
//! not what ships.
//!
//! ⚠️ This catches a call of a client's constructors (`Client::new`,
//! `Client::builder`, `Client::default`, `ClientBuilder::new`), reqwest's
//! one-shot `get`, anything under `reqwest::blocking`, and a method call named
//! `timeout`, `connect_timeout` or `read_timeout` on anything. That is how a
//! client is built and bounded in practice. A `Default::default()` whose type
//! is a client is not seen: the gate reads paths, not types.

use std::path::{Path, PathBuf};

use syn::visit::{self, Visit};

/// Folders scanned whole, from the repository root.
const FOLDERS: &[&str] = &["agents/roomler-setup/src", "crates/roomler-setup-core/src"];

/// The one file that builds a client, and the one function in it that does.
const THE_BUILDER: (&str, &str) = ("crates/roomler-setup-core/src/http.rs", "builder");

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

/// The modules a crate root declares as test code in a file of their own
/// (`#[cfg(test)] mod spawn_gate;`): their files are left out whole.
fn test_files(lib: &str) -> Vec<String> {
    let parsed = syn::parse_file(lib).expect("the crate root parses");
    parsed
        .items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Mod(m) if m.content.is_none() && test_only(&m.attrs) => {
                Some(format!("{}.rs", m.ident))
            }
            _ => None,
        })
        .collect()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("agents/roomler-setup sits two below the root")
        .to_path_buf()
}

/// The gate itself: one client is built, by the one builder, which gives it
/// both bounds; nothing else builds one or sets a bound.
#[test]
fn every_client_the_wizard_builds_comes_from_the_one_builder() {
    let root = repo_root();
    let mut found = Vec::new();
    for folder in FOLDERS {
        let lib = std::fs::read_to_string(root.join(folder).join("lib.rs")).expect(folder);
        let skipped = test_files(&lib);
        for entry in std::fs::read_dir(root.join(folder)).expect(folder) {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.extension().is_some_and(|e| e == "rs") && !skipped.contains(&name) {
                let file = format!("{folder}/{name}");
                let text = std::fs::read_to_string(&path).expect(&file);
                found.extend(sites_in(&file, &text));
            }
        }
    }
    let (builder, elsewhere): (Vec<_>, Vec<_>) = found
        .into_iter()
        .partition(|s| (s.file.as_str(), s.function.as_str()) == THE_BUILDER);
    assert!(
        elsewhere.is_empty(),
        "an HTTP client built, or a bound set, outside wizard_shared::http::builder (#4815): \
         build the client with builder(<a Bound stated beside the request>), and change a \
         request's bound in its Bound: {elsewhere:#?}"
    );
    let mut calls: Vec<&str> = builder.iter().map(|s| s.call.as_str()).collect();
    calls.sort_unstable();
    assert_eq!(
        calls, WHAT_THE_BUILDER_CALLS,
        "wizard_shared::http::builder builds the one client, with both of its bounds"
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

    for clean in [
        "fn f() { wizard_shared::http::builder(BOUND).build(); }",
        "fn f() { crate::http::builder(ENROLL).user_agent(UA).build(); }",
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
