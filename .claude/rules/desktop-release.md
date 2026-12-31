---
description: Releasing the River desktop app (river-desktop-v* tags), its version floors, signing secrets and the release workflow's checks
globs:
  - apps/desktop/**
  - apps/scripts/*update-manifest*
  - .github/workflows/release-desktop.yml
paths:
  - "apps/desktop/**"
  - "apps/scripts/*update-manifest*"
  - "apps/Cargo.toml"
  - ".github/workflows/release-desktop.yml"
  - "scripts/tests/verify-release-test.sh"
---

# Releasing the desktop app

Releases are GitHub releases under `river-desktop-v<version>` tags, built and signed by `.github/workflows/release-desktop.yml`.

| Asset | Platform |
|---|---|
| Tarball | Linux x86_64 |
| `River-<v>-macos-universal.zip`: `River.app`, signed and notarized. The self-update artifact; do not change its name or contents | macOS universal |
| `River-<v>.dmg`: the same `River.app` plus an Applications link, signed, notarized and stapled. For new installs (open it, drag River into Applications); not in the update manifest | macOS universal |
| Zip, signed | Windows x86_64 |
| Exe, signed | Windows x86_64: `River-<v>-windows-x86_64.exe`, the same signed `river.exe` as inside the zip (the release workflow compares their hashes). The download for new users: run from outside `%LOCALAPPDATA%\Programs\River` it offers to install itself (`apps/desktop/src/winstall.rs`). The zip stays the self-update artifact. |
| `SHA256SUMS.txt` (every download, the DMG when present) | all |

The workflow creates the release as a **draft**. A maintainer publishes it.

## Version floors

| Constant (`apps/desktop/src/release.rs`) | Meaning | When to raise |
|---|---|---|
| `MIN_INSTALL_VERSION` | Oldest Freenet the installer installs | **Every desktop release**, to the current Freenet release. It is the only thing stopping someone who can edit GitHub releases (but not sign them) from steering new users to an old signed release |
| `MIN_NODE_VERSION` | Oldest running node River accepts | Only when River needs something newer. Nodes update over hours to days, so raising it early tells people with a working node that theirs is too old |

The tests derive from both constants, so raising either needs no test change. Reading rooms needs app grants (freenet-core v0.2.156), so `MIN_NODE_VERSION` is 0.2.156: an older node would connect and then be unusable, and saying so at once is kinder.

The installer ties a release's signed checksums to its tag by finding `Freenet-<version>.dmg` in them, on every platform (`check_manifest_version` in `release.rs`). If freenet-core stops shipping that DMG, River refuses every release until that check changes.

## One-time setup (repository admin, in this order)

1. Create the `release` environment.
2. Give it a deployment policy that allows only `river-desktop-v*` tags.
3. Add a tag ruleset that restricts creating `river-desktop-v*` tags to admins.
4. Only then add the signing secrets (below) to the environment.

The `if: github.event_name == 'push'` conditions on the sign and release jobs are not a security boundary. Every branch and tag runs its own copy of the workflow file, so whoever can push one can remove them. The environment's deployment policy, which GitHub enforces outside the file, keeps the signing secrets to `river-desktop-v*` tags, and the ruleset decides who can create those. Both sign jobs use the one `release` environment, so a required-reviewer rule on it asks for approval twice per release.

## Each release

1. In one PR, raise `MIN_INSTALL_VERSION` to the current Freenet release (check the latest freenet-core release; nothing automates this) and bump `[workspace.package] version` in `apps/Cargo.toml`. Merge it. For a re-key, do this in the re-key PR ("Re-keying publishes" below).
2. `git tag river-desktop-v<version> <main commit> && git push origin river-desktop-v<version>`
3. Download the draft's assets, check them against `SHA256SUMS.txt`, and run them on a real Mac (open the DMG, drag River into Applications, launch it) and a real Windows PC: install Freenet, approve the grant, see rooms, send a message.
4. Publish the draft with "Set as the latest release" unticked: `gh release edit <tag> --draft=false --latest=false` (API: `make_latest=false`). The workflow cannot enforce this. Every desktop release, from 1.0 on too, stays off "Latest" because riverctl releases hold the repo's "Latest" badge. 0.x versions are prereleases.
5. Publish the signed update manifest, or installed copies never see the release (0.1.0 shipped without one and its update check showed "the server answered 404"). On nova: `update_tool sign --key ~/.freenet-signing/river-update.key --pq-seed ~/.freenet-signing/river-update-pq-seed.hex --keyset apps/desktop/update-keyset.hex --version <version> --out <dir> --artifact linux-x86_64=<URL>=<River-<v>-linux-x86_64.tar.gz> --artifact windows-x86_64=<URL>=<River-<v>-windows-x86_64.zip> --artifact macos-universal=<URL>=<River-<v>-macos-universal.zip>` (all three platforms update themselves from the release that carries freenet/river#1089; each key must name exactly that platform's release asset, signed as released: the Windows zip holds the signed `river.exe`, the macOS zip the signed, notarized, stapled `River.app`), check it with `update_tool verify --keyset apps/desktop/update-keyset.hex --pubkey $(cat apps/desktop/update-pubkey.hex) --manifest <dir>/manifest.json --sigset <dir>/manifest.json.sigset --sig <dir>/manifest.json.sig`, then commit all three files (`manifest.json`, `manifest.json.sigset`, which current installs check, and `manifest.json.sig`, which installs older than freenet/river#1161 check) to `hugo-site/static/river/update/stable/` in freenet/web and merge. Details in `apps/desktop/examples/update_tool.rs`. The manifest expires after 30 days. nova re-signs the live one daily from 10 days before expiry (`apps/scripts/resign-update-manifest.sh`, cron; `update_tool resign` keeps the release and sequence and moves only the expiry) through a freenet/web PR, and emails only when it fails; the `update-manifest-expiry` workflow fails independently when fewer than 5 days are left or the live signature files do not verify. The cron job runs an installed copy, not a checkout: after changing the script or `update_tool`, run `apps/scripts/resign-update-manifest.sh --install` from a clean main. A release PR that conflicts with a re-sign PR keeps the release's files (its sequence is higher).
6. Point freenet.org at the new version: bump `$ver` at the top of the chooser section in `hugo-site/themes/freenet/layouts/river/list.html` in freenet/web (one line) and merge it. That page (`https://freenet.org/river/#desktop`) is the stable download link to give people: GitHub's `releases/latest` points at riverctl, and pre-releases are never "Latest". Installed copies update themselves, so this matters for new installs only.
7. Correct the release notes by hand before publishing if they say something the app no longer does; the text is generated from `release-desktop.yml` and drifts.
8. Before announcing the release anywhere (such as the Official room), run `apps/scripts/check-update-manifest.sh --wait <version>` and wait for exit 0 (requires `python3`, OpenSSL 3.0+ and cargo, which builds `update_tool` unless `RIVER_UPDATE_TOOL` names one). Published GitHub release assets are not enough: installed copies check `https://freenet.org/river/update/stable/manifest.json` (served with `Cache-Control: max-age=600`), so announcing before the signed manifest is deployed and its CDN cache window since `Last-Modified` (the GitHub Pages build timestamp, anchored under `--wait` to at least the last poll that still saw an older version or rollover signature skew) has elapsed tells users an update is out while their app still reports "up to date". The script verifies the live signature set as the app does, and the older Ed25519 signature under `apps/desktop/update-pubkey.hex`, requires an exact `<version>` match, checks HTTP 200 reachability and `Content-Length` (not SHA-256) on all three platform artifacts (`linux-x86_64`, `macos-universal`, `windows-x86_64`), and waits out the `Cache-Control` `max-age` / `s-maxage` (+ `stale-while-revalidate`) window.

**One-time changeover to signature sets (freenet/river#1161), before the first release that requires them.** Do both steps together, from a clean main, with the ML-DSA seed in place:

1. `apps/scripts/resign-update-manifest.sh --install`. The copy installed before renews only `manifest.json` and `.sig`: once a `.sigset` is live, its next renewal would leave that stale, every new install would refuse the manifest, and it would report success.
2. `RESIGN_ALERT=<address> DRY_RUN=1 <installed copy> --first-sigset`, compare the manifest it leaves in `dry-run/` with the live GitHub release, then run it again without `DRY_RUN`. Until this is done the new copy fails and mails every day, because it needs a live `.sigset`.

The `update-manifest-expiry` workflow verifies the live `.sigset` daily, so it fails too until step 2.

To rehearse, run the workflow by hand (`workflow_dispatch`) on any branch. This dry run runs every `verify` check except "the commit is on main", runs `test-release` across all three platforms, builds, packages and writes the notes header. It does not exercise the secrets check, signing, or the draft-release logic. Those have no rehearsal path other than a real tag, and the draft is what makes a first run safe.

## What `verify` refuses

The `verify` job runs `apps/desktop/packaging/verify-release.sh`, tested by `scripts/tests/verify-release-test.sh` in `build.yml`. It refuses the tag unless:

| Check | Why |
|---|---|
| Tag version matches `apps/Cargo.toml` | |
| The commit is on main | |
| `ui/public/contracts/` is byte-identical to the latest `chore(publish): bump webapp contract version` commit on main's first-parent history | The app compiles in the chat delegate and room contract WASM and reads and writes the user's rooms under their keys, so it must carry exactly what the live web UI carries (it carries rooms forward from EARLIER keys, never to newer ones) |
| Both WASMs' BLAKE3 hashes match `pointer-records.toml` | Same |

If the WASM changed since the last UI publish, publish the UI first. The release notes record the published web UI version and both hashes, and say what the app can do and which old rooms still need River in the browser.

## Re-keying publishes

A re-keying River publish needs a new desktop release ready and visible on the live update manifest first. Once its pointer records are published, every installed desktop build is read-only until the user updates (`.claude/rules/river-publish.md`, step 7): publish the desktop release, merge its signed update manifest PR in freenet/web, and wait for `apps/scripts/check-update-manifest.sh --wait <version>` to exit 0 **before** publishing the pointer records. The new release carries a desktop-only user's rooms from the earlier chat delegates and room-contract keys the registries list (`apps/river-app/src/rooms/carry.rs` and `rekey.rs`, freenet/river#889), so the registry rows the publish adds are all it needs. **Before the web publish, run the rehearsal** on the commit to be published: `apps/scripts/rekey-rehearsal.sh <work dir>` (with no commit it seeds from the build before the last change to either WASM, `chat_delegate.wasm` or `room_contract.wasm`; give older commits too, oldest first, to rehearse a skipped release). It must end with `rekey rehearsal passed`; record the command and result in the re-key PR.

### Keep the gap short

From the web publish until the pointer records are out, updated web tabs write to the new room contract while everything that follows the records stays on the old one: the moderator bot, riverctl, river-mirror, open tabs and installed desktop apps. **The bot does not see, and so cannot moderate, messages sent from the updated web UI.** On 2026-12-28 this lasted 116 minutes, about half of them avoidable. The order of the steps is fixed, so do whatever can be done early before the web publish.

Before the web publish:

1. Put the desktop version bump and `MIN_INSTALL_VERSION` in the re-key PR, so that no second PR has to pass CI before the tag.
2. Ask the maintainer whether the desktop release may go out without the hands-on test (step 3 of "Each release"). If not, agree when the test will happen. On 2026-12-28 the finished draft waited 24 minutes for this answer.
3. Dry-run the pointer publish (command below; it writes nothing) from a clean, current checkout of main, once the re-key PR is merged and every CI run on that commit has finished. It **should** pass `[provenance]`, `[node]` and `[1]`, then stop at `[2]` with "the artifact LIVE on the network hashes to", because the live site still has the old WASM. A stop anywhere earlier needs fixing now, not during the gap.

After it:

4. Merge the counter PR as soon as its four required checks are green (about 10 minutes); the Playwright shards take about 10 more and are not required. Tag the desktop release on the merged commit at once.
5. Merge nothing else to main until the pointer records are out. The pointer publish needs every run on main's newest commit to have finished and passed, so each merge costs a full CI run: usually 20 to 26 minutes, once 45.
6. When the draft is ready (18 to 27 minutes after the tag), download its assets, check them, sign the update manifest from them and open the freenet/web PR. Publish the draft, and only then merge that PR: the manifest names the public download URLs. Then start `check-update-manifest.sh --wait`, which takes about 12 minutes, mostly the CDN cache window.
7. During that wait, repeat the dry run. Now it must pass every check. Do not expect that sooner: the desktop release run belongs to the tagged commit and counts as CI there, so until it has finished the script stops in `[provenance]` and names `Release desktop app`. That stop is not a fault. A riverctl tag on the same commit has the same effect.
8. When the wait exits 0, publish the pointer records (`river-publish.md`, step 7).

Done this way the gap should be about 50 minutes, plus any hands-on test.

```bash
scripts/publish-pointer-records.sh --dry-run --node-port <a network node of yours, NOT 7509> \
  --pointer-wasm ~/code/freenet/freenet-migrate/contracts/pointer-contract/pointer-v1.wasm
```

## What CI checks per platform

| Platform | Version check |
|---|---|
| Linux | `river --version` runs |
| macOS arm64 slice | `river --version` runs |
| macOS x86_64 slice | Compiled and linked, never executed |
| Windows | The exe's `ProductVersion` resource. `river.exe --version` prints nothing in a console: release builds use the GUI subsystem (diagnostics go to the log file, `desktop/src/log.rs`). It does print to a pipe, which is how the self-update checks a new exe before installing it (`desktop/src/update/unpack.rs`); `package-windows.ps1` checks that on the real exe, signed and unsigned |

## Packaging and signing

Packaging lives in `apps/desktop/packaging/`. `make-dmg.sh` builds the DMG (plain `hdiutil`, UDZO, no background image). In the `sign-macos` job it runs after `sign-macos.sh`, on the signed app, and signs, notarizes (a second notarization submission), staples and checks the image (`spctl -a -t open --context context:primary-signature`, `stapler validate`, and the app's signature inside the mounted image). `package-macos` (fed by parallel `build-macos-arm64` and `build-macos-x86_64` jobs) also builds an unsigned DMG on every run, so pull requests and the dry run rehearse the packaging. The icons in `icons/` are generated from `ui/assets/river_logo.svg` and committed. Whoever changes the logo runs `generate-icons.sh` and commits the result; `apps.yml` fails a PR that changes the logo without the icons. `apps/desktop/build.rs` embeds the Windows icon and version resource. Each window River opens on Windows loads that icon (resource id 1) for its title bar, taskbar button and Alt+Tab (`apps/desktop/src/app_icon.rs`); check the title bar on the real Windows PC in step 3.

Pull requests that touch the packaging run the build and package jobs on all three platforms, without secrets. Signing runs only for tags, in jobs that use the `release` environment. It holds:

| Secret | For |
|---|---|
| `APPLE_DEVELOPER_ID_P12_BASE64`, `APPLE_DEVELOPER_ID_P12_PASSWORD` | macOS code signing |
| `APPLE_ASC_API_KEY_P8_BASE64`, `APPLE_ASC_API_KEY_ID`, `APPLE_ASC_API_KEY_ISSUER_ID` | Notarization |
| `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_SUBSCRIPTION_ID` | Windows signing. The Entra federated credential is for `repo:freenet/river:environment:release` |

Installed copies hold each update to the signer of the copy that is running: on macOS the Developer ID team and bundle identifier, on Windows the organization (O) and common name (CN) of the Authenticode certificate (`apps/desktop/src/update/authenticode.rs`; Azure's certificates and intermediate CAs rotate every few days, the validated name does not). **Changing the macOS team, or the Windows signing identity's O or CN, stops every installed copy from updating**: each refuses the new build and keeps running the old one, so its users must download the new version by hand once.

`SHA256SUMS.txt` is not signed. **Never use `FREENET_RELEASE_SIGNING_KEY` here**: it is the Freenet updater's trust root.
