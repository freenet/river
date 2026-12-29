#!/usr/bin/env bash
#
# Tests for scripts/live-web-version.sh, with a stand-in fdev. The check it
# replaced printed nothing and looked like an answer, so what matters most here
# is that every failure exits 1, says why, and prints no version.
#
# Run: ./scripts/tests/live-web-version-test.sh

set -uo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
script="$repo_root/scripts/live-web-version.sh"

failures=0
checks=0

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"

# Copies $STUB_STATE (if set) to the -o path and exits $STUB_RC.
cat >"$work/bin/fdev" <<'STUB'
#!/usr/bin/env bash
echo "stub fdev: $*"
[[ " $* " == *" execute get raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv "* ]] || exit 64
while [[ $# -gt 0 ]]; do
    if [[ "$1" == -o ]]; then out="$2"; fi
    shift
done
if [[ -n "${STUB_STATE:-}" ]]; then cp "$STUB_STATE" "$out"; fi
exit "${STUB_RC:-0}"
STUB
chmod +x "$work/bin/fdev"

# The first 48 bytes of the live state on 2026-12-29, version 30000457.
printf '\x00\x00\x00\x00\x00\x00\x00\x95\xa2\x67version\x1a\x01\xc9\xc5\x49\x69signature\x98\x40\x18\x9d\x18\x84\x0a\x03\x18\xda\x18\x64\x18\xea\x18\xa6' >"$work/good"
: >"$work/empty"
head -c 20 "$work/good" >"$work/truncated"
echo '<!DOCTYPE html><title>Freenet</title>' >"$work/html"

# Arguments after the sixth go to the script. An empty sixth means no stderr at all.
expect() { # <name> <state file or empty> <fdev rc> <expected rc> <expected stdout> <text in stderr>
    local out rc err
    out="$(STUB_STATE="$2" STUB_RC="$3" PATH="$work/bin:$PATH" "$script" "${@:7}" 2>"$work/err")"
    rc=$?
    err="$(cat "$work/err")"
    checks=$((checks + 1))
    if [[ $rc -eq $4 && "$out" == "$5" && "$err" == *"$6"* && ( -n "$6" || -z "$err" ) ]]; then
        printf 'ok   %s\n' "$1"
    else
        failures=$((failures + 1))
        printf 'FAIL %s: rc=%s stdout=[%s] stderr=[%s]\n' "$1" "$rc" "$out" "$err"
    fi
}

expect "good state" "$work/good" 0 0 "live version: 30000457" ""
expect "empty state" "$work/empty" 0 1 "" "does not start with River's version metadata"
expect "truncated state" "$work/truncated" 0 1 "" "does not start with River's version metadata"
expect "not a River state" "$work/html" 0 1 "" "does not start with River's version metadata"
expect "fdev writes no file" "" 0 1 "" "does not start with River's version metadata"
expect "fdev fails" "" 7 1 "" "could not read the contract from the node (exit 7;"
expect "fdev fails after writing" "$work/good" 7 1 "" "could not read the contract from the node (exit 7;"
expect "arguments are refused" "$work/good" 0 1 "" "takes no arguments" --port 7510

# A node that accepts the connection and never answers: only timeout(1) ends that.
printf '#!/usr/bin/env bash\nexit 124\n' >"$work/bin/timeout"
chmod +x "$work/bin/timeout"
expect "node never answers" "$work/good" 0 1 "" "(exit 124;"

printf '\n%d checks, %d failed\n' "$checks" "$failures"
[[ $failures -eq 0 ]]
