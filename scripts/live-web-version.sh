#!/usr/bin/env bash
#
# Print the version of the River web UI that a running Freenet node serves.
#
# Read-only. Compare the number with published-contract/contract-version.txt on
# an up-to-date origin/main. Any failure exits 1 and prints no version, so a
# broken check cannot be mistaken for an answer.
#
# Do not grep the web page instead: the node returns its own shell page, and
# River draws "Built: ..." only once it runs in a browser.
#
# Usage: scripts/live-web-version.sh
#        WS_API_PORT=7510 scripts/live-web-version.sh   # fdev's own variable

set -euo pipefail

contract_id=raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv

fail() {
    echo "live-web-version: $1 Live version unknown." >&2
    exit 1
}

[[ $# -eq 0 ]] || fail "takes no arguments; to ask a node on another port, set WS_API_PORT."

work="$(mktemp -d)" || fail "mktemp failed."
trap 'rm -rf "$work"' EXIT

# timeout(1) as well as --timeout: fdev's own limit does not cover connecting.
timeout -k 5 70 fdev network execute get "$contract_id" --timeout 60 \
    -o "$work/state" >"$work/log" 2>&1 || {
    rc=$?
    cat "$work/log" >&2
    fail "could not read the contract from the node (exit $rc; 124 means no answer within 70 s)."
}

# The state starts with an 8-byte metadata length, then CBOR metadata:
#   a2                       map of two entries
#   67 76 65 72 73 69 6f 6e  "version"
#   1a xx xx xx xx           the version, big-endian u32
# The node checked the signature before it stored the state; this does not.
header="$(od -An -v -tx1 -j8 -N14 "$work/state" 2>/dev/null | tr -d ' \n')" || header=""
[[ "$header" =~ ^a26776657273696f6e1a([0-9a-f]{8})$ ]] ||
    fail "the state does not start with River's version metadata."

echo "live version: $((16#${BASH_REMATCH[1]}))"
