---
description: When modifying code in common/, delegates/, contracts/, or updating the root Cargo.toml/Cargo.lock (not apps/, a separate workspace) — any change that could alter delegate or contract WASM
globs:
  - common/**
  - delegates/**
  - contracts/**
  - Cargo.toml
  - Cargo.lock
paths:
  - "common/**"
  - "delegates/**"
  - "contracts/**"
  - "Cargo.toml"
  - "Cargo.lock"
---

# Delegate & Contract WASM Migration Required

When delegate or contract WASM changes (due to code changes in `delegates/`,
`contracts/`, or `common/`), the delegate/contract key changes. Without a
migration entry, **users lose all room data**.

## Quick Reference

1. Record the old key of each WASM that changes:
   - `cargo make add-migration`: computes old delegate key and appends to `legacy_delegates.toml`
   - `cargo make add-room-contract-migration`: appends the old room-contract code hash to `common/legacy_room_contracts.toml`
2. `cargo make sync-wasm` — builds new WASMs and copies to all committed locations
3. `cargo make check-migration` and `cargo make check-room-contract-migration` validate that the migration entries exist
4. `cargo test -p river-core --test migration_test --test room_contract_migration_test` validates that TOML entries are well-formed

The full sequence, with the pinned test values and pointer records, is under "Upgrade Workflow" below.

**Key rules:**
- Both `add-*` commands record the published WASM (the one at the merge-base with `origin/main`), so they are right before or after a rebuild. Run `git fetch origin main` first
- **Single source of truth**: `legacy_delegates.toml` and `common/legacy_room_contracts.toml`; never manually edit byte arrays
- **Both steps use BLAKE3**: `code_hash = BLAKE3(wasm)`, `delegate_key = BLAKE3(code_hash)` — NOT SHA256
- **Publish both UI and riverctl** when the ROOM-CONTRACT WASM changes: the
  UI with `cargo make publish-river`, riverctl by pushing its
  `riverctl-v<version>` tag (the version bump lands in the PR; the tag
  workflow publishes river-core first). Not `cargo make publish-all`, which
  bumps riverctl again and never publishes river-core (see river-publish.md).
  riverctl embeds only `room_contract.wasm`, so a delegate-only re-key (e.g.
  freenet/river#757) publishes the UI alone.

## Single Source of Truth: `legacy_delegates.toml`

All legacy delegate entries are defined in `legacy_delegates.toml` at the
repo root. This file is the **only** place migration entries are managed.
`ui/build.rs` turns it into Rust at compile time by calling
`freenet_migrate_build::codegen()`; the build script itself keeps only the
local gate that fails the build when the generated table comes out empty.
CI reads the TOML directly for validation.

## Archived generations: never prune a row to save requests

Pruning rows from `legacy_delegates.toml` strands every user whose rooms are
still under them: river#1195 dropped V1-V41 to spare new users 114 failing
requests, and anyone who last opened River before December 2026 came back with
no rooms and no identity. The rows were restored; the cost is avoided this way
instead:

- Generations before `OLDEST_STARTUP_GENERATION` (V42) are ARCHIVED
  (`ui/src/components/app/freenet_api/archived_recovery.rs`; the desktop app has
  the same boundary in `apps/river-app/src/rooms/carry.rs`, and a test compares
  the two). The sweep, journal and walk skip them.
- When a web load settles with no rooms, each archived generation gets ONE
  `ListRequest`, in the background. One that answers is recorded as active in
  the current delegate BEFORE anything is read from it, and is an ordinary
  predecessor from then on. The answer is recorded, so the next load asks
  nothing. The desktop app reads them in its carry under the same condition.
- While one stays silent nothing older is made active: it may hold the tombstone
  of a room an older one still has (river#770). It is given up on after
  `MAX_OPEN_LOADS` loads.
- A user who has rooms is asked for only when they press "Look for rooms from
  older versions". A `rooms_data` blob still stored beside the per-room keys
  never stands in for that sweep (`plan_reread`). An identity they replaced is offered, never swapped in;
  switching keeps the other one, and its sent direct messages, under
  `river_kept_identity:` and `river_kept_dms:`. Those are user data: a re-key
  must carry them. Only messages their recipient purged leave
  `river_kept_dms:` (`forget_purged`), by rewriting the value: delete the key and
  a re-key or sweep fills it again from an older generation. The record of the
  question itself
  (`__river_archived_generations__`) is merged into the new store's before the
  walk imports anything (`carry_record`, freenet/river#1276), so an unfinished
  recovery is finished and a declined offer stays declined.
- To make startup cheaper later, move the boundary in BOTH places. Do not
  delete rows, and do not lower `MIN_WORKING_FLOOR` in
  `scripts/legacy-delegate-gate.sh`.
- A generation the release gate lists as `dead` belongs in both `KNOWN_DEAD`
  lists (a test compares them with the manifest).

## Single Source of Truth: `common/legacy_room_contracts.toml`

The room contract has its own registry, `common/legacy_room_contracts.toml`,
recording the BLAKE3 code hash of every previous room-contract WASM
generation. A client re-derives the contract key any owner's room used
under each generation and probes them newest-to-oldest to recover a room
dormant across one or more WASM upgrades (freenet/river#292).
`common/build.rs` generates `LEGACY_ROOM_CONTRACT_CODE_HASHES` from it via
the same `freenet_migrate_build::codegen()` call; the `river-core`
`migration` feature exposes the lookup. It lives inside
the `common` crate (not the repo root) so it ships with the published
`river-core` crate and riverctl keeps the full registry.

The UI also reads it on every room-contract re-key, in `start_rekey_merge`
(`ui/src/components/app/freenet_api/backward_probe.rs`). Its durable marker is
`RoomData::rekey_merge` (`RekeyMerge::owed`), deliberately separate from
`previous_contract_key`, which older builds set on every re-key and never
cleared. The full flow is in `.claude/rules/contract-upgrade.md`.

## Upgrade Workflow

```bash
# 1. Record the published hash of each WASM that changes. If step 2 leaves one
#    byte-identical, remove its new row again.
git fetch origin main
cargo make add-migration                # if the chat delegate WASM changes
cargo make add-room-contract-migration  # if the room contract WASM changes
#    A new room-contract row usually needs a river-core version bump, which must
#    come before step 2: see river-publish.md, Step 2.

# 2. Build new WASMs and copy to all committed locations
cargo make sync-wasm

# 2b. Re-sign the pointer records against the WASM you just built.
#     Step 1 carries OUR users' data forward; this carries THIRD PARTIES and
#     our users' already-open tabs forward (see "The other half of a re-key"
#     below). Same trigger, and CI's check-pointer-freshness fails the PR if
#     you skip it.
cargo make sign-pointer-records

# 2c. Update the files in the table in river-publish.md, Step 3c.

# 3. Run migration tests
cargo test -p river-core --test migration_test
cargo test -p river-core --test room_contract_migration_test
cargo make check-pointer-freshness

# 4. Verify UI compiles with new generated code
cargo check -p river-ui --target wasm32-unknown-unknown --features no-sync

# 5. Commit everything
git add legacy_delegates.toml common/legacy_room_contracts.toml \
    pointer-records.toml ui/public/contracts/ cli/contracts/
#    ...and the files from step 2c
git commit -m "fix: update WASMs with delegate migration entry"

# 6. AFTER the PR merges, from main: publish the re-signed records.
#    Signing is offline and belongs in the PR; the network write does not.
#    See .claude/rules/river-publish.md Step 7.
```

## The other half of a re-key: pointer records

The registries above carry **our own users'** data across a re-key. They do
nothing for a **third party** integrating with River, whose reference to our
contract or delegate key is a build-time constant that silently goes stale —
every read comes back looking like "this user has nothing stored".

That half is `pointer-records.toml`: a record at a FIXED address naming the
artifact's current code hash, signed by River's author key, which integrators
resolve instead of pinning. Our own users' already-open tabs watch it too, and
reload into the new build only when a newer record lands (freenet/river#580),
so it is not optional for us either.

```bash
cargo make sign-pointer-records      # after sync-wasm, BEFORE committing
cargo make check-pointer-freshness   # what CI runs
# then, from main after the PR merges AND the UI publish is live
# (~2 minutes after it; see river-publish.md Step 7):
cargo make publish-pointer-records
```

CI's `check-pointer-freshness` fails the PR if a pointed-at WASM changed and no
new record was signed. So in practice: whenever you run either `add-*` command, you
also need `sign-pointer-records`. See FREENET.md for the integrator-facing side,
including the scope boundary — **a pointer solves addressing only** and says
nothing about whether secrets survived the re-key, which is exactly what the
rest of this file is about.

## Validation

- **`cargo make check-migration`** — local check: if the delegate WASM differs from the published one, verifies the published hash is in `legacy_delegates.toml` (`cargo make check-room-contract-migration` does the same for the room contract)
- **`cargo test -p river-core --test migration_test`** — validates TOML entries: correct hex, 32-byte keys, delegate_key = BLAKE3(code_hash)
- **CI `check-delegate-migration` workflow** — builds base and PR WASMs, verifies old hash is in `legacy_delegates.toml`
- **CI `check-room-contract-migration` workflow** — verifies a changed room-contract WASM's old hash is in `common/legacy_room_contracts.toml`
- **CI `check-cli-wasm` workflow** — verifies `ui/public/contracts/` and `cli/contracts/` WASMs are in sync
- **CI `check-pointer-freshness` workflow** — verifies every record in `pointer-records.toml` still names the committed WASM and is signed by the author key published in `FREENET.md`

## Key Files

| File | Purpose |
|------|---------|
| `legacy_delegates.toml` | Single source of truth for delegate migration entries |
| `common/legacy_room_contracts.toml` | Single source of truth for room-contract generations (#292) |
| `ui/build.rs` | Calls `freenet_migrate_build::codegen()` to generate the `LEGACY_DELEGATES` const from the delegate TOML |
| `common/build.rs` | Calls `freenet_migrate_build::codegen()` to generate `LEGACY_ROOM_CONTRACT_CODE_HASHES` from the room-contract TOML |
| `common/src/migration.rs` | Re-derives legacy room-contract keys for backward recovery (#292) |
| `ui/src/components/app/chat_delegate.rs` | Uses generated `LEGACY_DELEGATES` for runtime migration |
| `scripts/check-migration.sh` / `scripts/add-migration.sh` | Delegate migration validation / entry |
| `scripts/legacy-delegate-gate/manifest.txt` | Release gate corpus: add each retired generation as `works` or `dead` when `add-migration` adds it (the gate fails if its WASM is in git history and it is not listed) |
| `scripts/check-room-contract-migration.sh` / `scripts/add-room-contract-migration.sh` | Room-contract registry validation / entry |
| `pointer-records.toml` | Signed pointer records — stable identity (addressing only) for third parties, and the re-key signal open UI tabs watch (#580) |
| `scripts/check-pointer-freshness.sh` / `scripts/sign-pointer-records.sh` / `scripts/publish-pointer-records.sh` | Pointer gate / re-sign / network publish |
| `scripts/sync-wasm.sh` | Builds all WASMs and copies to committed locations |
| `common/tests/migration_test.rs` / `common/tests/room_contract_migration_test.rs` | Validate TOML entries are well-formed |

## Comment-only edits re-key the room contract

**Measured, 2026-09-06.** Same canonical co-build, same absolute path, a single
`// probe` comment line at the top of `direct_messages.rs` as the only variable:

```
unmodified                       room_contract.wasm = 0ab72165…
+ one comment line               room_contract.wasm = 237a17ba…
```

The contract WASM embeds panic `Location` records, which carry file **and
line** — `strings` on the artifact shows `common/src/room_state/direct_messages.rs`,
`configuration.rs`, `member_info.rs` and `util.rs`. Inserting or deleting a
comment line in any of those shifts every `panic!`/`expect`/`assert` site below
it and changes the code hash, hence the contract key. The chat delegate is
usually unaffected because dead-code elimination drops those paths from it.

So **"it's only a comment" is not a reason to skip the migration ritual.** If
you edit one of those files at all, either rebuild and record the entry, or keep
the edit LINE-NEUTRAL (each replacement block the same line count as the text it
replaces) and prove it by rebuilding and comparing hashes.

Two related things worth keeping straight:

- **`check-wasm-sync` will NOT catch a source/artifact mismatch.** It compares
  `ui/public/contracts/` against `cli/contracts/` — the two committed copies —
  not against a build of the source. A docs-only push without a rebuild ships an
  artifact that is not the build of its own tree, and every gate stays green.
- **Registry edits ARE hash-neutral**, and that is a narrower result than it
  looks. Appending to `common/legacy_room_contracts.toml` leaves both WASMs
  byte-identical because the generated table sits behind
  `#[cfg(feature = "migration")]` (`common/src/lib.rs`), which the contract build
  does not enable — not because non-code changes are free. Do not generalise it.

## river-core dependency and version changes re-key the room contract

**Measured, 2026-10-09 (freenet/river#757).** Same canonical co-build
(`scripts/sync-wasm.sh`), river-core's own source unchanged except as noted:

```
baseline                                      room_contract.wasm = a3e63c8c…
+ `serde_bytes` dependency on river-core       room_contract.wasm = 48d91e7b…
+ river-core version 0.1.21 -> 0.1.22          room_contract.wasm = c29522a5…
```

Same size, functions reordered, even though the contract never calls the new
code. (The mechanism is not established; river-core's crate metadata feeding
symbol order is a guess.) So a change meant for the delegate alone (a new wire
helper, a dependency only the delegate uses) can still re-key the room
contract, which then needs `add-room-contract-migration` and a riverctl
release. When the change does not need either, keep river-core's dependency
list and version untouched (#757 hand-rolled a ~55-line serde helper instead of
adding `serde_bytes`), and ALWAYS compare `room_contract.wasm` against `main`
after `sync-wasm`. The two `common/src/chat_delegate.rs` changes checked so far
(#345, #757) left it byte-identical, which is an observation, not a rule.

The exception is a release that must ship riverctl anyway: river-core is
published, riverctl pins it with `=`, and `release-riverctl.yml` skips a
river-core version crates.io already has, so a river-core source change that
riverctl needs requires the bump, and with it the room-contract re-key.

Measured again 2026-11-10 (freenet/river#879): river-core 0.4.0 -> 0.4.1 alone
changed BOTH `room_contract.wasm` and `chat_delegate.wasm`. When riverctl needs
only a small river-core helper, it can avoid the bump by carrying a local copy
pinned to river-core by a test, as #879 did for the non-panicking member-secret
decrypt (`cli/src/private_room.rs::try_decrypt_member_secret`, removed by the
freenet/river#43 re-key, as #880 asked). Each such copy names the
river-core function that replaces it at the next river-core release that
re-keys anyway; check `cli/src` for them when making that release.

Note the measurement must use the co-build: building `-p room-contract` alone
resolves river-core with different features and gives a different hash even
on an unmodified tree.

## Build-profile changes re-key both

The root `Cargo.toml`'s `[profile.release.package.*]` overrides (the crypto
crates built at `opt-level = 3` for speed, the rest at `'z'`) are part of
every contract and delegate build. Adding, removing or renaming an entry
changes the WASM bytes, usually of BOTH the room contract and the delegate,
since crates such as `digest` and `subtle` are shared. Treat it like a code
change: migration entries, `sync-wasm`, `sign-pointer-records`.
`crypto_crates_build_optimised` (`contracts/room-contract`) fails when a
listed crate loses its override; a crate renamed upstream silently loses it
until someone adds the new name to that test.

## Keys the migration carries that are not room data

`river_avatar_colour_seed_v1` (the per-device avatar colour seed) is carried
from a predecessor by the journaled walk only: the walk finds it (earliest
seed wins, undecodable skipped), and the walk driver carries it best-effort
after recording the walk and releasing the journal lock, in a detached task
bounded only by its requests' 10 s timeouts, so it never delays real data or
the identity-import gate. It has no fixed probe and did not raise
`RIVER_IMPORT_REVISION`; see "Adding new storage keys" in
`.claude/rules/river-publish.md` for why. It is stored by the UI in the
existing KV store, so it needs no delegate change and no migration entry.

`river_mentions_log_v1` (the Mentions & Replies log, `ui/src/mentions_log.rs`)
is carried by the same walk, with no fixed probe either: the walk merges a
predecessor's log into this device's, which saves itself.

## Legacy generations are compacted, never shrunk in keys

Every legacy generation keeps its copy of every room after migration. On a
hosted node those duplicates share one per-user secret quota and can fill it,
after which no write to the current delegate succeeds. The UI's
`freenet_api/legacy_cleanup.rs` therefore keeps the newest legacy copy of each
room as it is (the rollback copy) and rewrites every older copy without its
`room_state`. Every unrecoverable field stays.

Two rules hold, and any new code that writes to a legacy generation must keep
them:

- **Never delete a legacy key.** freenet-migrate does not believe a
  predecessor that exports fewer items than an import already counted (#44),
  so a missing key keeps that generation pending, and the full sweep running,
  on every load. Rewriting a value in place keeps every count.
- **Never compact a room's newest legacy copy.** It is the rollback copy, and
  may be the only snapshot of a room whose contract the network cannot serve.
  The decision reads nothing from the current delegate, so it works when every
  write there is refused.

The pass starts as soon as the legacy sweep stops sending waves, not when the
whole load settles: with the quota full that takes about two minutes, and users
close the tab first. It holds the legacy slot-fetch lock, which the sweep's
per-room fan-out and the walk (inside the journal lock, in that order) also
take, and visits only generations that answered with room data on that load.

## Technical Details

- **Delegate key formula**: `BLAKE3(BLAKE3(wasm) || params)` — both steps use BLAKE3
- **DelegateKey equality** checks BOTH `key` AND `code_hash` fields
- **WASM on disk is versioned**: `store_delegate()` wraps raw WASM with `to_bytes_versioned()`. The code_hash in `.reg` files is authoritative.
- **WASM committed in 3 places**: `ui/public/contracts/`, `cli/contracts/`, and `target/` (build output). Use `cargo make sync-wasm` to keep them in sync.

See also `.claude/rules/river-publish.md` for the publish-side workflow
(including the runtime legacy-migration probe gate).

## Two web addresses, one storage

River is moving to a new web address (`docs/river-address-move.md`). The delegate
files data under the calling app's address, and `app_address.rs` gives both of
River's the same storage. Keep that mapping in every later generation: a generation
without it shows no rooms at the new address.

V44 and older answer the new address as if they were empty. Code that asks older
generations must take them from `archived_recovery::asked_generations()`, which
leaves those out there, and must never record their silence as "no data".
If a re-key is published before the first one that has the mapping, move
`LAST_GENERATION_BEFORE_MOVE` in `ui/src/components/app/app_move.rs` to it.
