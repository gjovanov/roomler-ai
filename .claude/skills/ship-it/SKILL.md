---
name: ship-it
description: How roomler releases and deploys — the hosted server image (Actions builds, GHCR serves, a dispatch promotes), the agent release lane (MSI/.deb/.pkg, code signing, GPG sidecars, the updater's trust chain), the break-glass build-host path, and the couplings that silently freeze the whole fleet's updates when they drift. Load BEFORE cutting an agent-v*/setup-v* tag, promoting or rolling back a server image, touching release-agent.yml / hosted-image.yml / promote.yml / the Dockerfile / the wxs installer, or changing a version number or signing step. FR-73 / FR-7.
---

# Shipping: the server image and the agent release

Reference docs: [`docs/deployment.md`](../../../docs/deployment.md) (server); [`docs/installation.md`](../../../docs/installation.md) + [`docs/code-signing.md`](../../../docs/code-signing.md) (agent).
This file is the set of couplings that fail *silently*.

## 1 · Build ≠ deploy

GitHub Actions builds the hosted image on every merge to `master` that can change it (`hosted-image.yml`: `crates/**`, `ui/**`, `files/**`, `config/**`, the two installer scripts, the Dockerfile, `Cargo.*`).
It is smoke-booted with Mongo + Redis, attested, and pushed as `ghcr.io/roomler/roomler-ai:hosted-<YYYYMMDD>-<sha7>` plus the moving `hosted` pointer.

**Nothing rolls until someone promotes.**

```bash
gh run list --workflow hosted-image.yml --limit 3        # find the image a merge produced
gh workflow run promote.yml -f tag=hosted-20260905-5ef0030   # empty tag = whatever `hosted` points at
# then FIELD-VERIFY from the fleet — see §5
```

- ⚠️ **The lane never writes `latest`**: that is the self-host `full` image (no `saas`), owned by `publish-selfhost-image.yml`.
- ⚠️ **`promote` runs in the `release` environment** and uses that environment's secret `DEPLOY_REPO_TOKEN` after proving write access with a dry-run push.
  - **An environment secret is invisible to a job that does not declare the environment.** The symptom is the job's "not set" branch, not an error.
  - Without it the job prints the exact manual bump.
- ⚠️ `promote` refuses anything that is not an existing `hosted-*` tag.
- ⚠️ **Two packages since 2026-12-08**, when the repository moved to the `roomler` organisation. GHCR keeps a package with its owner, so a tag built since then is only in `ghcr.io/roomler/roomler-ai` and an older one only in `ghcr.io/gjovanov/roomler-ai`.
  - `promote` finds the package that holds the tag and writes it as `newName` in the same commit as `newTag`, so a roll back across that date works.
  - It refuses while the deploy repo's `newName` is neither of the two.
- ⚠️ **`DEPLOY_REPO_TOKEN` must be minted with resource owner `roomler`**: it is fine-grained, and such a token reaches only its one resource owner's repositories. One from another owner fails at the clone, and the job says so.
- ⚠️ **The package must be public**: neither the job nor a cluster node logs in to ghcr.io. A new package starts private. `promote` asks the registry first; when a tag cannot be read, its error says the package is private and names its settings page.
- ⚠️ The e2e lane (`scripts/e2e-nightly.sh`, `e2e-run.sh`) reads the registry from the deploy repo's `newName`: a bare tag is resolved against it; a full reference containing `/` pins anything.

ArgoCD reconciles the deploy repo's `master` with Automated + selfHeal + prune and a webhook: a push rolls out within ~5 s.
The cluster pulls from GHCR with no pull secret (the package is public; `regcred` is vestigial).

⚠️ **A promote is two commits, 30 s apart** (FR-28): first the `roomler2-prepull` DaemonSet's image, which rolls nothing, then `newTag`, which rolls. So a replacement pod starts without pulling.
- Reading `newTag` during the wait shows the old tag, and that is correct.
- A manual bump moves `newTag` alone and rolls without a pre-pull.
- The kill switch is deleting the DaemonSet's file from the deploy repo (`docs/deployment.md`, "The pre-pull").

## 2 · The couplings that freeze the fleet

These do not error. They make every device quietly stop updating.

- **`msi_product_version_for` (in `roomlerd`) vs the "Derive the MSI ProductVersion" step in `release-agent.yml`**: the same `MAJOR.MINOR.RC` mapping, twice. Change one and every agent refuses every update, a silent fleet-wide freeze. Re-check with `cargo test -p roomlerd --lib -- --ignored real_published_msi`.
- **The GPG sidecar job.** Non-Windows `download_asset` requires `<asset-url>.asc` and refuses fail-closed, so a release whose GPG job skipped freezes every Linux/macOS agent. `release-agent.yml` hard-fails on a tag when `GPG_PRIVATE_KEY` is absent (graceful skip only on a branch dispatch), and asserts after signing that every `.deb`/`.pkg`/`.msi` got a sidecar.
- **The version scheme (rolling `0.4.<counter>`)**: six coupled MSI-mapping copies. Agents ≤ rc.483 refuse 0.4.x MSIs.
- **Asset ORDER in a release.** A frozen agent's picker takes the first `.deb` matching its arch, and `/api/agent/latest-release` forwards GitHub's order.
  - Publishing the Linux companion `.deb` into the agent release froze every pre-0.4.16 Linux agent: they apt-installed the companion *as* their daemon update.
  - Fixed server-side (`agent_release::order_assets_daemon_first`), because a frozen agent cannot receive an agent-side fix.
- **`depends` in `agents/roomlerd/Cargo.toml` vs what a bare host resolves it to.** `apt-get install` exits 0 whichever provider it picks, so a package can install and not start: 0.4.190 and 0.4.191 on a bare Ubuntu 24.04 (#3204).
  - `verify-linux-debs` installs the finished packages on five bare images, on both arches, and `release` needs it.
  - Read a red before re-running it: a failed fetch in the log is a mirror; anything else is a package that does not start.
  - Why the ALSA line reads as it does: `docs/installation.md`, "What a bare host needs".

⚠️ **The MSI's `Name` (what Apps & Features lists) is a display name**, not a fleet coupling: upgrades, `install_detect`, the version sweep and the updater's own MSI reader never read it (FR-133 P1).
- Its one consumer is `install.ps1`, which matches exact names (`$MsiNamesPerUser`, `$MsiNamesPerMachine`). The server image serves that script, not the release.
- **So a change to the name ships in this order:**
  1. the script learns the new name;
  2. promote that image;
  3. only then publish a release with it.
- The other way round, the served `install.ps1 -Uninstall` removes nothing and exits 0 (measured 2026-10-31: `done.`, and the product stayed installed).

- ⚠️ **A tag can publish nothing.** Always check `gh release view <tag>` assets before believing a release shipped; re-cut on a fresh number rather than re-pushing a tag.
- ⚠️ **`agent-v*` tags are a lineage separate from master**: `git tag --contains <master-sha>` misdates a fix. Test with `merge-base --is-ancestor` on the tag lineage.
- ⚠️ **A tag run reuses its rehearsal's compile** when both built the same git tree (FR-6 wave 29): its build steps finish in seconds, and the run page shows the notice "Reusing a same-tree build".
  - A reused daemon must report the tag's version, or the job fails.
  - If you suspect a reused build, set the repository variable `SEED_REUSE_SAME_TREE=off` and re-run; every job then recompiles from source.

## 3 · The updater's trust chain

The updater runs what it downloads as the daemon identity: root under systemd; on Windows the worker's, SYSTEM in SystemContext mode, else the signed-in user.

**The manifest's SHA-256 is not a tamper anchor**: the digest arrives in the same manifest, from the same origin, as the `browser_download_url`.

| Platform | Anchor |
|---|---|
| Windows | `code_signature::verify_publisher`: `WinVerifyTrust` plus an assert that the signer contains `G ROX LTD`. ⚠️ **Both halves are load-bearing**: `WinVerifyTrust` alone proves only that *someone Windows trusts* signed it |
| Linux / macOS | `pgp_verify.rs`: the release signing subkey's ed25519 point is pinned in the binary; the `.asc` sidecar is required |
| Rollback | `artifact_version::verify_artifact_version`: the MSI's own `ProductVersion` (inside the signed envelope) must equal the tag the manifest claimed. Without it, a tampered manifest advertising a high tag while pointing at a genuinely-signed older build passed every check and downgraded the fleet |

- ⚠️ **The version binding is deliberately `Unsupported` (not a refusal) for `.deb`/`.pkg`**: with no signature to anchor it, a version check there compares a claim against a claim while reading like a control.
- ⚠️ **Still open:** the manifest itself is unsigned (version+url+hash not attested as a unit), and the tunnel CLI's separate `self-update` does not share `download_asset`, so it is not pinned, and it fails open when the manifest carries no digest.

### Signing rules that break quietly

- **Every azure-signing job must carry `environment: release`**: the tenant rejects wildcard tag-subject federated credentials.
- **MSI payload (`roomlerd.exe`, `roomler-shim.exe`, per-user's `roomlerdw.exe`) is signed before `cargo wix` harvests.** Third-party DLLs (wintun, VC-CRT) are staged after signing and must keep their original signers (CI asserts).
- **Nothing after payload signing may `cargo build`**: a relink strips signatures.
- **VERSIONINFO comes from `build.rs` + `embed_resource::compile_for`. Never winres/winresource**: its link-lib leaks a second `RT_VERSION` into the Tauri EXEs.
- **Rehearse with `signing_mode=off` dispatches, never with throwaway `agent-v*` tags.** `local` fails: no local cert is set (run 43676947954, #3901).
- macOS is all-or-nothing on six `APPLE_*` secrets.
- ⚠️ **Signing a `.app` re-signs its main executable**: with `--force` that replaces the binary's own signature, entitlements and all.
  - **The bundle `codesign` must pass `--entitlements` too.** Without it every release shipped NONE, unnoticed while every key was `false`, until FR-97 P2f needed `device.audio-input` (a hardened-runtime microphone without it is refused).
  - The lane asserts the key on the final binary.
- ⚠️ **There is no canary channel.** The updater (`pick_latest_release`) and `/api/agent/latest-release` skip drafts only; a PRE-release is accepted. So publishing ANY `agent-v*` release, even one marked pre-release, reaches the whole fleet.
  - A canary is a `workflow_dispatch` with `publish_release=false` from a branch that changes the feature line. Its signed artifact is installed by hand, with auto-update off on that host.
  - ⚠️ **By hand on a SystemContext host** (every corporate laptop in the fleet), an MSI built before #1727 needs `ENABLE_SYSTEM_CONTEXT=1` on the command line.
    - Without it, the install switches SystemContext off and the device goes offline; CORPLAP-2 did on 2026-09-26.
    - To rescue it, run `roomlerd enable-system-context`.
    - From #1727 on, leaving the property out keeps the host's mode.
- 🔒 **`0.4.106` is RESERVED** for the FR-85 Windows canary (branch `fr85-canary-0.4.106`, never merged; the operator, 2026-09-26).
  - **Never tag `agent-v0.4.106`.** The fleet release after it was `0.4.107`, and no `agent-v0.4.106` tag exists.
  - A fleet build and a canary that share a version cannot upgrade into each other: the MSI's `MajorUpgrade` refuses the same version, and the updater calls it "up to date".
- 🔒 **`0.4.109` is RESERVED** for the FR-85 macOS canary (branch `fr85-canary-0.4.109`, never merged; `recording` in the macOS build line only; reserved 2026-09-27, after 0.4.108).
  - **Never tag `agent-v0.4.109`.** The fleet release after it was `0.4.110`, and no `agent-v0.4.109` tag exists.
  - **A canary takes the NEXT number, never one past it**: re-enabling `auto_update` on the canary host must carry it to the very next fleet release. A canary numbered above a fleet release cut later from a newer master strands the host (the updater only moves up), and the version order stops matching source age.
  - The macOS canary PASSED on 2026-09-27. Its update helper was left intact so that `0.4.110` would replace it, and `agent-v0.4.110` has since been published. The supervised MacBook reports the fleet's current version (`0.4.246`, read 2026-12-12), so the canary build is no longer installed.
- 📜 **The LGPL offer must describe what the tag ships.** release-agent's FR-24 gate refuses a tag while the `…corresponding-source.inputs.txt` on `vendored-ffmpeg-9.0.1` disagrees with the checkout's FFmpeg patches, vcpkg baseline, or vendor recipe (`vendor-ffmpeg-windows.yml`, `vendor-ffmpeg-macos.yml`, which carry the configure options; checked since FR-85 P4c).
  - **After any change to one of them, dispatch `lgpl-source-offer.yml` on master before tagging.**
  - `0.4.110` was the first tag that needed it: P4c changed the recipe and brought the recorder into `full`.

## 4 · Break-glass: the build-host path

For a GitHub outage, or a fix that must not wait for a runner. Full recipe: [`docs/deployment.md`](../../../docs/deployment.md).

1. ⚠️ **First `cd ui && bun docs/dates.ts --write`** in a clone with full history (FR-87). The image has no `.git`, so the docs' `<lastmod>` and "Last updated" dates come from that manifest. Skip it and the image ships with no dates: honest, but a regression.
2. Build, and push to the build host's registry.
3. Set both `newName: registry.roomler.ai/roomler-ai` and `newTag` in the deploy repo (`promote` refuses until `newName` is switched back to GHCR).
4. ⚠️ **Always `docker system prune -af && docker builder prune -f` after a build-host deploy.**
   - Every deploy bakes a fresh multi-stage image plus intermediate layers and build cache. Without pruning they pile up until the build host's root FS fills (2026-07-12: `/` hit 100 % from ~13 GB of stale build images, mid-deploy).
   - `-a` drops images not backed by a *running* container, so the mongo + registry containers are untouched.
   - **No `--volumes`**, so mongo data is safe.

- ⚠️ `registry-retention.sh` (weekly, Sun 04:00) keeps at most 2 tags per repo. Run it manually if the registry is fat: the blob store is the registry's own storage, and `docker system prune` never touches it.
- ⚠️ **Never touch `/var/lib/libvirt`** (the running k8s VM disks) or the active container data volumes. The fattest safe reclaimables are the *other* projects' Rust `target/` dirs on the build host.

## 5 · CI green ≠ done

**Networking and remote-desktop changes are proven on the real fleet after every roll.** The workflow only proves the public `/health` kept answering.

```bash
# pods on the new image · online-agent count · an RC session ·
# an overlay pair · a tunnel forward
roomler exec <device> '<cmd>'      # ⚠️ argv is re-split: Windows targets need ONE quoted arg, ";" never "&&"
roomler peers
```

- ⚠️ **An exec sweep is a biased sample**: it only reaches devices that are online. Query the server for the denominator.
- ⚠️ `roomler exec` on a host that restarts its own service answers "no answer from the device within 45s" (the timeout, 30 s by default, plus 15 s of grace; 80s where the device's exec consent mode is not `auto`). The command ran.

## 6 · The wizard ships in lockstep (FR-84 S1)

`/api/setup/{windows,linux,macos}` (the landing page's download button and the admin UI's install link) serve the newest `setup-v*` release (`setup_release.rs::pick_release_for`).
Nothing cut one between `setup-v0.4.48` (2026-09-02) and `agent-v0.4.102`: 54 agent releases shipped while every new install downloaded a three-week-old wizard, and `/api/setup/macos` answered 404 the whole time. A lane a human has to remember is a lane that drifts.

**So every `agent-v<V>` release also publishes `setup-v<V>`, at the same commit.**
- `release-agent.yml`'s `dispatch-setup-release` job (after `release`, so it can never block the agent) tags `setup-v<V>` at the built commit and dispatches `release-setup.yml --ref setup-v<V>`.
- The dispatch is explicit because a tag pushed with `GITHUB_TOKEN` triggers no workflow, and `workflow_dispatch` is the documented exception.
- The wizard lane builds all three platforms (macOS is no longer skippable), publishes the release on that tag, and opens/closes a "roomler-setup release failed" issue like the agent lane's seed alert.

⚠️ **#2013: never send `target_commitish` for a tag that already exists.**
- GitHub refuses a release (create *or* update) whose `target_commitish` adds or changes anything under `.github/workflows` relative to master, because that needs a `workflows` permission `GITHUB_TOKEN` cannot hold.
- The 403 reads "Resource not accessible by integration" although the job has `contents: write`.
- `setup-v0.4.128` never published for this reason: master changed one line of `ci.yml` 13 minutes after its commit.
- The lane now sends it only when the release must create the tag.
- A run on a tag executes the workflow as it stood at that tag, so a pre-fix tag cannot be re-published: release the next version.

```bash
# Verify a lockstep roll — both must hold
git ls-remote origin 'refs/tags/setup-v<V>' 'refs/tags/agent-v<V>^{}'   # the SAME commit: setup-v<V> is a LIGHTWEIGHT tag (`git tag`, no -a), so it has no ^{} line and its own line is the commit; agent-v<V> is annotated (the release's targetCommitish now reads `master`)
gh release view setup-v<V> --json assets   # 4 platform archives + the Windows .exe (FR-129 C2), each with .sha256 + .asc
for p in windows linux macos; do curl -sI https://roomler.ai/api/setup/$p | grep -i content-disposition; done   # every filename carries <V>; windows is the .exe
curl -sI 'https://roomler.ai/api/setup/windows?format=zip' | grep -i content-disposition   # the zip, for a proxy that refuses an EXE

# Re-run after a failure (the tag already exists at the agent commit; idempotent)
gh workflow run release-setup.yml --ref setup-v<V> -f version=<V> -f publish_release=true
```

- ⚠️ **Never re-cut a wizard under a number that already shipped.** Bump the version and release again.
  - The resolver serves by number, so the bytes behind one download URL would change underneath everyone who already fetched them.
  - The lockstep job refuses a `setup-v<V>` that exists at a *different* commit for the same reason.
- ⚠️ **The kill switch is the repo variable `SETUP_LOCKSTEP=false`** (skips the job; nothing else changes). With it set, a wizard release is a human pushing a `setup-v*` tag again, and the drift above is the failure mode you are opting back into.
- ⚠️ `/api/setup/*` is served from the same per-pod release cache as the agent feed. The wizard lane's `refresh-release-cache` busts it, and the 15 min TTL is the backstop.

### The SourceForge listing

**The SourceForge listing follows the wizard release by itself (FR-143).** Nothing to do at a cut.
- The wizard lane's last job (`sourceforge` in `release-setup.yml`) dispatches `sourceforge-publish.yml` for the tag it has just published.
- That run uploads the release's 16 assets, moves the listing's Windows, macOS and Linux Download defaults to it, and removes versions older than the newest 10.
- A failure opens a "SourceForge publish failed" issue. The reconcile sends the release again every 6 hours while it is open, and the next green publish closes it. `roomler.ai` is never affected.
- Runbook, the two secrets and the manual fallback: `docs/sourceforge.md`.

- ⚠️ **A run that `GITHUB_TOKEN` started starts no workflow, not even by finishing.**
  - The wizard run's actor is `github-actions[bot]`, so neither `on: release` nor `workflow_run` on "Release roomler-setup" ever fires for a real release (measured 2026-11-11; a wizard run dispatched from a person's account does fire `workflow_run`, which is how a rehearsal can look fine).
  - **Anything that must follow a wizard release is a `workflow_dispatch` from inside it.**
- ⚠️ **The dispatch job never fails a release, so a lost dispatch is silent.**
  - The publish workflow's `reconcile` job (every 6 hours) sends it again when SourceForge has no folder for the newest setup release, or while an alert is open.
  - `gh workflow run sourceforge-publish.yml` with no tag runs it at once.
- ⚠️ **Pulling a wizard release back** (deleted, or back to draft) after SourceForge took it leaves the listing's buttons on it. Every reconcile run then fails with "SourceForge is ahead of GitHub" and says so on the alert issue.
  - Move the buttons with `gh workflow run sourceforge-publish.yml -f tag=<the release before it>`.
  - Remove the pulled folder from SourceForge's Files (`docs/sourceforge.md` §5).
- ⚠️ The publish needs the secrets `SOURCEFORGE_SSH_KEY` and `SOURCEFORGE_API_KEY`. Without them a run warns "SourceForge publish is not configured" and skips, and the listing stays on the release someone last moved it to by hand.

```bash
# After a cut: all four entries name setup-v<V> within ~15 min of the wizard run
curl -s https://sourceforge.net/projects/roomler-ai/best_release.json \
  | jq '{generic: .release.filename} + (.platform_releases | map_values(.filename))'
# Re-publish by hand (idempotent), or rehearse with -f dry_run=true
gh workflow run sourceforge-publish.yml -f tag=setup-v<V>
```

⚠️ **Never reconnect SourceForge's "GitHub Releases Integration".** It is a webhook on every `release` event with no filter, and `seed-cache` is a release: it mirrored the 31 GiB CI cache, re-imported it about 500 times a day, and took the listing to 85.5 GB against a 5 GB limit (2026-11-11).

### `scripts/install.sh` on two trains

⚠️ **`scripts/install.sh` ships on two trains (FR-129 B1).** A fix reaches each path only on its own train.

| Copy | Compiled in by | Changes with |
|---|---|---|
| The terminal's, served as `/api/setup/install.sh` | the server (`crates/modules/fleet/src/setup_release.rs:366`) | a promote |
| The GUI's, for the Linux and macOS daemon installs | the wizard (`agents/roomler-setup/src/unix_daemon.rs:78`) | an agent release (its `setup-v<V>` twin) |

The two copies differ whenever the deployed image and the newest wizard come from different commits, which during a promote hold can last weeks. (`agents/roomlerd/src/updater.rs` includes it too, in a test only.)

⚠️ Both copies install the newest packages (`/api/agent/latest-release`), and a wizard someone downloaded keeps running its own copy for as long as the download is kept: an admin's share, or one of the ten wizards SourceForge keeps (and its Download default, which stays on an older `setup-v` for as long as the publish above is failing). So everything the script assumes about a package is a compatibility surface:
- the asset names it matches;
- the macOS marker that must exist before the `.pkg` (`/etc/roomler/enable-daemon`), and what the postinstall does with it;
- the `adopt-enrollment` verb.

**A package that changes one of these must keep the old behaviour working for the scripts already out there.**
