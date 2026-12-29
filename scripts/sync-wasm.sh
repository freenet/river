#!/bin/bash
# Build all WASMs and copy to committed locations.
#
# Usage: scripts/sync-wasm.sh
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

# Any rustc works: an intentional rebuild re-keys the contract and delegate
# whatever compiler builds it, and `cargo make add-migration` and `cargo make
# add-room-contract-migration` record the published keys, before or after this
# runs. Record the compiler used so the PR can say which one it was.
USING=$(rustc --version | awk '{print $2}')

echo "Building room-contract and chat-delegate WASMs with rustc $USING..."
# `--locked` is critical: if Cargo.lock drifts on a release machine, the
# produced WASM bytes (and therefore the delegate / contract key) drift
# silently. Anyone running this script must be operating from the
# committed Cargo.lock — that's the only way the rebuilt WASM matches
# what CI verified.
cargo build --locked --release --target wasm32-unknown-unknown -p room-contract -p chat-delegate --target-dir target

SRC_CONTRACT="target/wasm32-unknown-unknown/release/room_contract.wasm"
SRC_DELEGATE="target/wasm32-unknown-unknown/release/chat_delegate.wasm"

copies=(
    "$SRC_CONTRACT:ui/public/contracts/room_contract.wasm"
    "$SRC_CONTRACT:cli/contracts/room_contract.wasm"
    "$SRC_DELEGATE:ui/public/contracts/chat_delegate.wasm"
)

for pair in "${copies[@]}"; do
    src="${pair%%:*}"
    dst="${pair##*:}"
    if [ ! -f "$src" ]; then
        echo "ERROR: Build output not found: $src"
        exit 1
    fi
    mkdir -p "$(dirname "$dst")"
    cp "$src" "$dst"
    echo "  Copied $(basename "$src") -> $dst"
done

echo ""
echo "All WASMs synced. Verify with:"
echo "  b3sum ui/public/contracts/*.wasm cli/contracts/*.wasm"
