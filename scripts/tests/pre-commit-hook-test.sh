#!/bin/bash
# Test .githooks/pre-commit against a scratch repo with fixture files staged.
set -euo pipefail
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE
hook="$(cd "$(dirname "$0")/../.." && pwd)/.githooks/pre-commit"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT

DELEGATE=ui/public/contracts/chat_delegate.wasm
ROOM="ui/public/contracts/room_contract.wasm cli/contracts/room_contract.wasm"
DELEGATE_ROW=legacy_delegates.toml
ROOM_ROW=common/legacy_room_contracts.toml
REMINDER="cargo make add-room-contract-migration"

fails=0
earlier=""  # files an earlier commit on the branch already changed
check() { # <name> <expected exit> <reminder: yes|no> <staged files...>
    local name="$1" want="$2" reminder="$3" got=0 out f; shift 3
    rm -rf "$tmp/repo"; git init -q "$tmp/repo"
    if [ -n "$earlier" ]; then
        local g=(git -C "$tmp/repo" -c user.name=t -c user.email=t@t -c core.hooksPath=/dev/null)
        "${g[@]}" commit -q --allow-empty -m main
        "${g[@]}" update-ref refs/remotes/origin/main HEAD
        for f in $earlier; do
            mkdir -p "$tmp/repo/$(dirname "$f")"; echo old > "$tmp/repo/$f"
            "${g[@]}" add "$f"
        done
        "${g[@]}" commit -q -m earlier
    fi
    for f in "$@"; do
        mkdir -p "$tmp/repo/$(dirname "$f")"; echo x > "$tmp/repo/$f"
        git -C "$tmp/repo" add "$f"
    done
    out="$(cd "$tmp/repo" && "$hook" 2>&1)" || got=$?
    local reminded=no
    if [[ "$out" == *"$REMINDER"* && "$out" == *"$ROOM_ROW"* ]]; then reminded=yes; fi
    if [ "$got" != "$want" ] || [ "$reminded" != "$reminder" ]; then
        echo "FAIL: $name${earlier:+ (second commit)}: exit $got (want $want), reminder $reminded (want $reminder)"
        printf '%s\n' "$out" | sed 's/^/    /'
        fails=$((fails + 1))
    fi
}

# shellcheck disable=SC2086  # $ROOM is two paths
{
check "no WASM"                            0 no  README.md
check "unrelated WASM"                     0 no  cli/contracts/freenet_shortkey_v1.wasm
check "room contract without its row"      0 yes $ROOM
check "room contract with its row"         0 no  $ROOM $ROOM_ROW
check "both WASMs, delegate row only"      0 yes $DELEGATE $ROOM $DELEGATE_ROW
check "both WASMs, both rows"              0 no  $DELEGATE $ROOM $DELEGATE_ROW $ROOM_ROW
check "delegate with its row"              0 no  $DELEGATE $DELEGATE_ROW
check "delegate without its row"           1 no  $DELEGATE
check "both WASMs, room row only"          1 no  $DELEGATE $ROOM $ROOM_ROW
check "both WASMs, no rows"                1 yes $DELEGATE $ROOM

earlier="$DELEGATE $ROOM $DELEGATE_ROW $ROOM_ROW"
check "both WASMs rebuilt, rows committed" 0 no  $DELEGATE $ROOM
earlier="$DELEGATE $ROOM"
check "both WASMs rebuilt, rows missing"   1 yes $DELEGATE $ROOM
}

[ "$fails" -eq 0 ] || exit 1
echo "PASS: pre-commit hook"
