#!/bin/bash
# Add a migration entry for the published room-contract WASM.
#
# It records that generation's BLAKE3 code hash in
# common/legacy_room_contracts.toml, so clients can probe the old contract key
# and recover a room that was dormant across the upgrade (freenet/river#292).
#
# Records the PUBLISHED generation: the WASM committed at the merge-base of HEAD
# and origin/main (see scripts/ci-published-base.sh). The file on disk
# is not read, so this is right before or after a rebuild. If main has re-keyed
# since you branched, merge it first: CI compares a PR with main's tip.
#
# Usage:
#   scripts/add-room-contract-migration.sh "V25" "Description of what changed"
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TOML="$REPO_ROOT/common/legacy_room_contracts.toml"
WASM_PATH="ui/public/contracts/room_contract.wasm"

die() { echo "ERROR: $*" >&2; exit 1; }

command -v b3sum >/dev/null 2>&1 || die "b3sum not found. Install with: cargo install b3sum"
[ -f "$TOML" ] || die "Registry not found: $TOML"

VERSION="${1:?Usage: add-room-contract-migration.sh VERSION DESCRIPTION}"
DESCRIPTION="${2:?Usage: add-room-contract-migration.sh VERSION DESCRIPTION}"

# code_hash = BLAKE3(wasm) — exactly what CodeHash::from_code computes.
cd "$REPO_ROOT"
git rev-parse -q --verify origin/main >/dev/null || die "origin/main not found. Run: git fetch origin main"
BASE=$(git merge-base origin/main HEAD) || die "no merge-base with origin/main"
git cat-file -e "$BASE:$WASM_PATH" || die "$WASM_PATH not found at $BASE"
CODE_HASH=$(git show "$BASE:$WASM_PATH" | b3sum --no-names)

echo "Published room-contract WASM: $WASM_PATH at $BASE"
echo "  code_hash: $CODE_HASH"

if grep -qF "$CODE_HASH" "$TOML"; then
    echo ""
    echo "This code_hash is already in $TOML — no action needed."
    exit 0
fi

DATE=$(date +%Y-%m-%d)
cat >> "$TOML" << EOF

[[entry]]
version = "$VERSION"
description = "$DESCRIPTION"
date = "$DATE"
code_hash = "$CODE_HASH"
EOF

echo ""
echo "Added $VERSION to $TOML"
echo ""
echo "Next steps:"
echo "  0. If river-core's version is already on crates.io, bump it first"
echo "     (.claude/rules/river-publish.md, Step 2)"
echo "  1. cargo make sync-wasm     # rebuild + copy the NEW room-contract WASM"
echo "  2. cargo test -p river-core --test room_contract_migration_test"
echo "  3. cargo make sign-pointer-records  # re-sign the river.room-contract pointer"
echo "  4. Update the files in the table in .claude/rules/river-publish.md, Step 3c"
echo "  5. git add common/legacy_room_contracts.toml pointer-records.toml ui/public/contracts/ cli/contracts/ # and the Step 3c files"
echo "  6. git commit"
