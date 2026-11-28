#!/usr/bin/env bash
# CI for scripts/resign-update-manifest.sh (freenet/river#1090), run from `apps/`:
#
#   scripts/resign-ci.sh
#
# Runs the re-sign script against a local HTTP server standing in for freenet.org, a local bare
# repository standing in for freenet/web, and stubs for `gh` and `sendmail`, with a throwaway
# key. Nothing reaches the network. It checks that the script:
#   - does nothing and mails nothing while the manifest has more than ten days left;
#   - re-signs (DRY_RUN) to the same release and sequence with a later expiry;
#   - never evaluates an unverified manifest (a hostile expires_at runs no command);
#   - refuses, and mails, for an expired manifest, a manifest freenet/web's main does not hold,
#     an open pull request changing the manifest, a missing update_tool, and a stuck run.
set -euo pipefail
cd "$(dirname "$0")/.."

work="$(mktemp -d)"
server_pid=""
cleanup() { [[ -n "$server_pid" ]] && kill "$server_pid" 2>/dev/null; rm -rf "$work"; }
trap cleanup EXIT

cargo build --locked -p river-desktop --example update_tool
tool="$PWD/target/debug/examples/update_tool"
"$tool" keygen "$work/priv" > "$work/pub"
script="$PWD/scripts/resign-update-manifest.sh"

port=""
for candidate in 40410 40411 40412 40413; do
    if python3 -I -c 'import socket,sys; socket.socket().bind(("127.0.0.1", int(sys.argv[1])))' "$candidate" 2>/dev/null; then
        port="$candidate"; break
    fi
done
test -n "$port" || { echo "no free port among 40410-40413"; exit 2; }
mkdir -p "$work/www"
python3 -I -m http.server "$port" --bind 127.0.0.1 --directory "$work/www" > "$work/http.log" 2>&1 &
server_pid=$!
for _ in $(seq 50); do curl -fs "http://127.0.0.1:$port/" > /dev/null && break; sleep 0.1; done

# Stubs. `gh` answers what the script asks before DRY_RUN stops it; GH_OPEN_PRS is what
# `pr list` reports.
mkdir -p "$work/bin"
cat > "$work/bin/gh" <<'EOF'
#!/usr/bin/env bash
case "$1 $2" in
    "auth status") exit 0 ;;
    "pr list") echo "${GH_OPEN_PRS:-}"; exit 0 ;;
    "auth git-credential") exit 0 ;;
    *) echo "gh stub: unexpected: $*" >&2; exit 1 ;;
esac
EOF
printf '#!/bin/sh\ncat >> "%s/mail"\n' "$work" > "$work/bin/sendmail"
chmod +x "$work/bin/gh" "$work/bin/sendmail"

web_path=hugo-site/static/river/update/stable
publish() { # released_at_days_ago expires_in_days [--no-web]
    rm -f "$work/www/"*
    printf 'artifact' > "$work/art.tar.gz"
    "$tool" sign --key "$work/priv" --version 9.9.9 --sequence 5000 \
        --released-at "$(( $(date +%s) - $1 * 86400 ))" --expires-in-days "$2" --out "$work/www" \
        --artifact "linux-x86_64=http://127.0.0.1:$port/River-9.9.9-linux-x86_64.tar.gz=$work/art.tar.gz" > /dev/null
    rm -rf "$work/web.git" "$work/web-src"
    git init --quiet -b main "$work/web-src"
    mkdir -p "$work/web-src/$web_path"
    if [[ "${3:-}" == "--no-web" ]]; then echo "{}" > "$work/web-src/$web_path/manifest.json"
    else cp "$work/www/manifest.json" "$work/www/manifest.json.sig" "$work/web-src/$web_path/"; fi
    git -C "$work/web-src" add -A
    git -C "$work/web-src" -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit --quiet -m init
    git clone --quiet --bare "$work/web-src" "$work/web.git"
}

fails=0
code=0
run() { # extra env...
    rm -f "$work/mail"
    set +e
    env RESIGN_HOME="$work/home" RESIGN_TOOL="$tool" RESIGN_PUBKEY_FILE="$work/pub" \
        RIVER_UPDATE_KEY="$work/priv" RIVER_MANIFEST_URL="http://127.0.0.1:$port" \
        RESIGN_WEB_GIT="$work/web.git" RESIGN_GH="$work/bin/gh" RESIGN_SENDMAIL="$work/bin/sendmail" \
        RESIGN_ALERT=ci@example.invalid "$@" "$script" > "$work/out.log" 2>&1
    code=$?
    set -e
}
check() { # name condition-result
    if [[ "$2" == yes ]]; then echo "ok   $1"; else echo "FAIL $1"; sed 's/^/     | /' "$work/out.log"; fails=$((fails+1)); fi
}
mailed() { [[ -s "$work/mail" ]] && grep -q "$1" "$work/mail" && echo yes || echo no; }
mkdir -p "$work/home"

publish 1 30
run
check "30 days left: exit 0, nothing to do, no mail" \
    "$([[ $code -eq 0 && ! -e $work/mail ]] && grep -q "nothing to do" "$work/out.log" && echo yes || echo no)"

run DRY_RUN=1 RESIGN_WITHIN_DAYS=40
check "inside the window: DRY_RUN re-signs" "$([[ $code -eq 0 && -s $work/home/dry-run/manifest.json ]] && echo yes || echo no)"
check "re-signed: same release and sequence, later expiry, verifies" "$(python3 -I - "$work/www/manifest.json" "$work/home/dry-run/manifest.json" <<'EOF'
import json, sys
old, new = (json.load(open(p)) for p in sys.argv[1:])
moved = old.pop("expires_at") < new.pop("expires_at")
print("yes" if moved and old == new else "no")
EOF
)"
"$tool" verify --pubkey "$(cat "$work/pub")" --manifest "$work/home/dry-run/manifest.json" \
    --sig "$work/home/dry-run/manifest.json.sig" > /dev/null && echo "ok   re-signed pair verifies" \
    || { echo "FAIL re-signed pair does not verify"; fails=$((fails+1)); }

# An unsigned manifest whose expires_at would run a command if bash evaluated it.
publish 1 30
python3 -I -c 'import json,sys; p=sys.argv[1]; m=json.load(open(p)); m["expires_at"]="a[$(touch '"$work"'/PWNED)]"; json.dump(m,open(p,"w"))' "$work/www/manifest.json"
run RESIGN_WITHIN_DAYS=40
check "hostile unverified manifest: refused, mailed, no command run" \
    "$([[ $code -ne 0 && ! -e $work/PWNED ]] && [[ $(mailed "does not verify") == yes ]] && echo yes || echo no)"

publish 40 30
run
check "expired manifest: not re-signed automatically, mailed" \
    "$([[ $code -ne 0 ]] && [[ $(mailed "update_tool resign failed") == yes ]] && grep -q "already expired" "$work/out.log" && echo yes || echo no)"

publish 1 30 --no-web
run RESIGN_WITHIN_DAYS=40
check "freenet/web main differs from live: refused, mailed" "$([[ $code -ne 0 ]] && mailed "does not hold the live manifest")"

publish 1 30
run RESIGN_WITHIN_DAYS=40 GH_OPEN_PRS=12
check "an open PR changes the manifest: refused, mailed" "$([[ $code -ne 0 ]] && mailed "12 change the manifest")"

run RESIGN_TOOL=/nonexistent/update_tool
check "update_tool missing: mailed every day, not only near expiry" "$([[ $code -ne 0 ]] && mailed "update_tool is missing")"

exec 8> "$work/home/lock"; flock 8
run
check "a stuck run holding the lock: mailed" "$([[ $code -ne 0 ]] && mailed "a previous run is stuck")"
exec 8>&-

[[ $fails -eq 0 ]] && echo "resign CI: PASS" || { echo "resign CI: $fails FAILED"; exit 1; }
