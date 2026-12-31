#!/usr/bin/env bash
# The update keys a release build trusts, for .github/workflows/release-desktop.yml. Run from
# `apps/`. The key sets are PUBLIC and committed, so only a reviewed pull request changes them:
# desktop/update-keyset.hex and desktop/update-recovery-keyset.hex (src/update/keys.rs).
#
#   update-keys.sh export            add them to $GITHUB_ENV, for the Build step (build.rs)
#   update-keys.sh check <river>     the built binary must report exactly these key sets
#   update-keys.sh contains <river>  the same for a binary this machine cannot run: look for
#                                    their bytes in it
set -euo pipefail

die() { echo "::error::$*"; exit 1; }
read_set() { # file
    local hex
    hex="$(tr -d '\r\n' < "$1")"
    [[ "$hex" =~ ^([0-9a-f]{2})+$ ]] || die "apps/$1 must hold one line of lowercase hex."
    echo "$hex"
}
release="$(read_set desktop/update-keyset.hex)"
recovery="$(read_set desktop/update-recovery-keyset.hex)"

case "${1:-}" in
    export)
        {
            echo "RIVER_UPDATE_KEYSET_HEX=$release"
            echo "RIVER_UPDATE_RECOVERY_KEYSET_HEX=$recovery"
        } >> "${GITHUB_ENV:?}"
        ;;
    check)
        # A release build on Windows prints with \r\n.
        if ! status="$("$2" --update-status | tr -d '\r')"; then
            echo "$status"
            die "This build lacks an update key set, so it could never update itself: the key sets were not passed to the Build step."
        fi
        for want in "release key set: $release" "recovery key set: $recovery"; do
            grep -qxF "$want" <<< "$status" \
                || die "The ${want%%:*} compiled into this build is not the committed one."
        done
        echo "the build trusts the committed update key sets"
        ;;
    contains)
        python3 - "$2" "$release" "$recovery" <<'PY'
import sys
data = open(sys.argv[1], "rb").read()
if not all(bytes.fromhex(h) in data for h in sys.argv[2:4]):
    sys.exit("::error::The binary does not contain the committed update key sets.")
print("the binary contains the committed update key sets")
PY
        ;;
    *) die "usage: update-keys.sh export|check <river>|contains <river>" ;;
esac
