#!/usr/bin/env bash
#
# scripts/legacy-delegate-gate.sh must build freenet-core with the toolchain core's
# rust-toolchain.toml pins. `cargo make` runs under rustup, which exports
# RUSTUP_TOOLCHAIN (River's toolchain) to everything below it, and that variable
# beats rust-toolchain.toml: the gate stopped building at freenet 1.0.3, and every
# web publish with it. The gate otherwise runs only at publish time.
#
# Runs the real script on a throwaway core checkout with a stub `cargo`.
# Needs full git history and b3sum, like the gate itself.
#
# Run: ./scripts/tests/legacy-delegate-gate-toolchain-test.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

core="$work/fake-core"
mkdir -p "$core/crates/core/src/wasm_runtime/delegate" "$work/bin"
echo '// stub' > "$core/crates/core/src/wasm_runtime/delegate/test.rs"
printf '[package]\nname = "freenet"\nversion = "0.0.0"\n' > "$core/crates/core/Cargo.toml"
git init -q -b main "$core"
git -C "$core" add crates
git -C "$core" -c user.email=t@example.invalid -c user.name=t -c commit.gpgsign=false commit -q -m init
sha="$(git -C "$core" rev-parse HEAD)"

# Records what the gate's cargo would see, then reports the pass the gate expects.
cat > "$work/bin/cargo" <<STUB
#!/bin/sh
{ echo "toolchain=\${RUSTUP_TOOLCHAIN-<unset>}"; echo "cwd=\$(pwd -P)"; echo "args=\$*"; } > "$work/seen"
echo 'test result: ok. 3 passed'
STUB
chmod +x "$work/bin/cargo"

if ! out="$(PATH="$work/bin:$PATH" GATE_WORK="$work/gate" RUSTUP_TOOLCHAIN=river-toolchain \
    "$repo_root/scripts/legacy-delegate-gate.sh" --core-path "$core" 2>&1)"; then
    printf 'FAIL the gate did not run on the stub core:\n%s\n' "$out"
    exit 1
fi

expected="toolchain=<unset>
cwd=$(cd "$work/gate/core-$sha" && pwd -P)
args=test -p freenet --lib -- legacy_gate:: --nocapture --test-threads=1"
if [[ "$(cat "$work/seen")" != "$expected" ]]; then
    printf 'FAIL cargo must run in the core checkout without RUSTUP_TOOLCHAIN\nexpected:\n%s\ngot:\n%s\n' \
        "$expected" "$(cat "$work/seen")"
    exit 1
fi
echo 'ok   the gate builds core without the caller'"'"'s RUSTUP_TOOLCHAIN'
