# shellcheck shell=bash
# Throwaway update keys for the self-update CI scripts, which source this file.
#
# make_update_keys <update_tool> <dir>: write a full set of new keys into <dir>:
#   priv, pub          the Ed25519 release key and its public half
#   pq                 the ML-DSA release seed
#   keyset             the release key set (public)
#   recovery, recovery-keyset   the recovery seed and key set
make_update_keys() {
    local tool="$1" dir="$2"
    mkdir -p "$dir"
    "$tool" keygen "$dir/priv" > "$dir/pub"
    "$tool" new-seed "$dir/pq"
    "$tool" new-seed "$dir/recovery"
    "$tool" keyset --pubkey "$(cat "$dir/pub")" --pq-seed "$dir/pq" > "$dir/keyset"
    "$tool" keyset --recovery-seed "$dir/recovery" > "$dir/recovery-keyset"
}

# sign_key_fixture <update_tool> <fixture dir> <release.sigset|recovery.sigset> <signing options...>:
# sign the manifest of apps/desktop/src/update/committed_keys.rs with real keys, when they change.
sign_key_fixture() {
    local tool="$1" dir="$2" name="$3" tmp
    shift 3
    tmp="$(mktemp -d)"
    printf 'not a River build\n' > "$tmp/River-0.0.0-linux-x86_64.tar.gz"
    "$tool" sign "$@" --version 0.0.0 --channel fixture --sequence 1 --released-at 1 --expires-in-days 1 \
        --notes "Test fixture. Not a release." --out "$tmp/out" \
        --artifact "linux-x86_64=https://example.invalid/River-0.0.0-linux-x86_64.tar.gz=$tmp/River-0.0.0-linux-x86_64.tar.gz" \
        > /dev/null
    mkdir -p "$dir"
    cp "$tmp/out/manifest.json" "$dir/manifest.json"
    cp "$tmp/out/manifest.json.sigset" "$dir/$name"
    rm -rf "$tmp"
}
