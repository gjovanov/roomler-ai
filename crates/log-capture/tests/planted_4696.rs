// #4696's shape, planted to show scripts/scoped-default-audit.cjs refuses it, and removed in the
// next commit. #4696 showed clippy passing this shape: the fn-level expect written for #3938's `fmt` entry hides
// the `set_default` beside it, since every `disallowed-methods` entry is one lint.

use roomler_log_capture::Captured;

#[expect(
    clippy::disallowed_methods,
    reason = "a test's capture: a buffer, never coloured (root clippy.toml, #3938)"
)]
#[test]
fn a_hand_written_capture() {
    let log = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::warn!("planted");
    assert!(log.saw("planted"));
}
