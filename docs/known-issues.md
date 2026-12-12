# Known issues

The open known issues, word for word as `CLAUDE.md` carried them until 2026-12-10; `CLAUDE.md` points here from its table. Where an issue binds code, its invariant is also in the path-scoped rule of that area.

## Known Issues (OPEN only)

Fixed-and-shipped issues live in `git log` and the docs.

- **[MEDIUM]** [2026-08-23] **User sessions are irrevocable**: no `token_epoch`, no
  password-change route, no refresh rotation (`docs/security-baseline.md` §1).
- **[MEDIUM]** [2026-08-23] **The updater's manifest is unsigned**: version + url +
  hash are not attested as a unit. Artifacts are publisher-verified on all three OSes,
  and since FR-97 P6a they carry their version inside the signed bytes
  (`docs/code-signing.md` §7b). A hostile manifest can therefore withhold an update
  but not downgrade one. The tunnel CLI has been key-pinned since `tunnel-v0.4.149`.
- **[MEDIUM]** [2026-04-17, FR-27] **Host consent**: every `PromptSurface` is
  field-verified except the **macOS native panel**, which since #4053 sends a question
  to the app when its root daemon cannot reach the screen (started before login, or
  after a log-out); lab-pending. On Wayland the native panel is X11 through Xwayland,
  with no stacking guarantee (#2286). Invariants: `.claude/rules/remote-desktop.md`.
- **[LOW]** [2026-08-03] Overlay ACL is not field-proven under `enforce`. Flip a
  tenant to `warn` and read `rx_denied` first.
- **[LOW]** [2026-04-20] NVENC `ActivateObject` fails with 0x8000FFFF on RTX 5090
  (Blackwell). The cascade routes around it and the probe filters AV1 from caps.
  Re-test on newer drivers.
- **[LOW]** [2026-03-10] No lint git hooks and no secret scanner (gitleaks/trufflehog)
  in CI.
