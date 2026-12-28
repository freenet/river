#!/bin/bash
# Add a migration entry for the published delegate WASM.
#
# Records the PUBLISHED generation: the WASM committed at the merge-base of HEAD
# and origin/main (see scripts/ci-published-base.sh). The file on disk
# is not read, so this is right before or after a rebuild. If main has re-keyed
# since you branched, merge it first: CI compares a PR with main's tip.
#
# Usage:
#   scripts/add-migration.sh "V7" "Description of what changed"
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TOML="$REPO_ROOT/legacy_delegates.toml"
WASM_PATH="ui/public/contracts/chat_delegate.wasm"

die() { echo "ERROR: $*" >&2; exit 1; }

command -v b3sum >/dev/null 2>&1 || die "b3sum not found. Install with: cargo install b3sum"

VERSION="${1:?Usage: add-migration.sh VERSION DESCRIPTION}"
DESCRIPTION="${2:?Usage: add-migration.sh VERSION DESCRIPTION}"

# Compute code_hash = BLAKE3(wasm)
cd "$REPO_ROOT"
git rev-parse -q --verify origin/main >/dev/null || die "origin/main not found. Run: git fetch origin main"
BASE=$(git merge-base origin/main HEAD) || die "no merge-base with origin/main"
git cat-file -e "$BASE:$WASM_PATH" || die "$WASM_PATH not found at $BASE"
CODE_HASH=$(git show "$BASE:$WASM_PATH" | b3sum --no-names)

# Compute delegate_key = BLAKE3(code_hash_bytes)
# Convert hex to raw bytes and hash again
DELEGATE_KEY=$(echo -n "$CODE_HASH" | xxd -r -p | b3sum --no-names)

echo "Published delegate WASM: $WASM_PATH at $BASE"
echo "  code_hash:    $CODE_HASH"
echo "  delegate_key: $DELEGATE_KEY"

# Check if already exists
if grep -qF "$CODE_HASH" "$TOML"; then
    echo ""
    echo "This code_hash is already in $TOML — no action needed."
    exit 0
fi

# Append entry
DATE=$(date +%Y-%m-%d)
cat >> "$TOML" << EOF

[[entry]]
version = "$VERSION"
description = "$DESCRIPTION"
date = "$DATE"
delegate_key = "$DELEGATE_KEY"
code_hash = "$CODE_HASH"
EOF

echo ""
echo "Added $VERSION to $TOML"
echo ""
echo "Next steps:"
echo "  1. cargo make sync-wasm     # copy new WASMs to committed locations"
echo "  2. cargo make sign-pointer-records  # re-sign the river.chat-delegate pointer"
echo "  3. Update the files in the table in .claude/rules/river-publish.md, Step 3c"
echo "  4. cargo check -p river-ui  # verify build with new migration entry"
echo "  5. git add legacy_delegates.toml pointer-records.toml ui/public/contracts/ cli/contracts/ # and the Step 3c files"
echo "  6. git commit"
