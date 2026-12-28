# WASM File Safety — CRITICAL

## Never use `git add -A`, `git add .`, or `git add -u` in this repo

These commands will pick up rebuilt WASM binaries from `ui/public/contracts/` and
`cli/contracts/`. WASM builds are **non-reproducible** — rebuilding produces different
binaries with different hashes (the compiler version, absolute paths and the
dependency graph all change the bytes), which changes delegate/contract keys and
breaks room data access. The committed WASMs, not a toolchain pin, fix the keys;
the root `rust-toolchain.toml` deliberately has no `channel`.

**Always add files by name:**
```bash
# RIGHT
git add ui/src/components/conversation.rs ui/src/util.rs

# WRONG — will pick up any rebuilt WASMs in the working tree
git add -A
git add .
git add -u
```

## Never commit WASM files without migration

If `git status` shows modified `.wasm` files in `ui/public/contracts/` or `cli/contracts/`,
**do not commit them** unless you have:
1. Recorded the old key of each WASM that changes:
   `cargo make add-migration` for `chat_delegate.wasm`,
   `cargo make add-room-contract-migration` for `room_contract.wasm`
2. Run `cargo make sync-wasm` to intentionally rebuild WASMs
3. Run `cargo make sign-pointer-records` — a rebuilt WASM invalidates River's
   published pointer records, which third parties resolve instead of pinning a
   key and open UI tabs watch to know they must reload (see
   `pointer-records.toml`, #580). CI's `check-pointer-freshness` fails the PR
   if you skip it.
4. Run `cargo test -p river-core --test migration_test` and
   `cargo test -p river-core --test room_contract_migration_test` to validate
5. Updated the other files that name a generation (`river-publish.md`, Step 3c)

If you see modified WASMs and did NOT intentionally change them (e.g., `cargo make build`
rebuilt them as a side effect), restore them:
```bash
git checkout HEAD -- ui/public/contracts/ cli/contracts/
```

## Use `cargo make build-ui` instead of `cargo make build` when only UI changed

`cargo make build` rebuilds delegate and contract WASMs. `cargo make build-ui` only
rebuilds the UI WASM, preserving the committed delegate/contract WASMs.

**Use `cargo make build`** only when you intentionally changed delegate, contract, or
common code and need new WASMs.

## March 2026 incident

`git add -A` during a commit amend picked up WASMs that `cargo make build` had rebuilt.
The new WASMs had different delegate keys. Users lost access to room data stored under
the old delegate key. Required emergency migration entry and 3 republishes to fix.
