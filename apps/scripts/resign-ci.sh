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
#   - publishes end to end: pushes a branch, opens, waits for and merges the PR, and checks the
#     copy the server then serves (the stub `gh` "deploys" a merge to the local server);
#   - commits as the gh login, so that freenet/web's CLA check can pass;
#   - closes its pull request when a check fails or never finishes;
#   - never evaluates an unverified manifest (a hostile expires_at runs no command);
#   - refuses, and mails, for an expired manifest, a manifest freenet/web's main does not hold,
#     an open pull request changing the manifest (the 31st of 31, through gh's real --jq filter),
#     a live sequence lower than one seen before, a missing update_tool, and a stuck run.
set -euo pipefail
cd "$(dirname "$0")/.."

work="$(mktemp -d)"
server_pid=""
cleanup() { [[ -n "$server_pid" ]] && kill "$server_pid" 2>/dev/null; rm -rf "$work"; }
trap cleanup EXIT

cargo build --locked -p river-desktop --example update_tool
tool="${CARGO_TARGET_DIR:-$PWD/target}/debug/examples/update_tool"
. scripts/test-update-keys.sh
make_update_keys "$tool" "$work/keys"
signers=(--key "$work/keys/priv" --pq-seed "$work/keys/pq" --keyset "$work/keys/keyset")
files=(manifest.json manifest.json.sigset manifest.json.sig)
times_of() { # dir
    "$tool" times --keyset "$work/keys/keyset" --pubkey "$(cat "$work/keys/pub")" --manifest "$1/manifest.json" \
        --sigset "$1/manifest.json.sigset" --sig "$1/manifest.json.sig"
}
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

# Stubs. `gh` keeps its state in $work/gh: `pr list` runs the script's real --jq filter over
# GH_PRS_FIXTURE (and insists on --limit, since gh's default of 30 hides PRs); `pr merge` copies
# the merged branch's pair into the served directory, as the freenet.org deploy would;
# GH_CHECKS is what `pr checks` reports.
mkdir -p "$work/bin" "$work/gh"
printf '#!/usr/bin/env bash\nstate="%s/gh"; web="%s/web.git"; www="%s/www"\n' "$work" "$work" "$work" > "$work/bin/gh"
cat >> "$work/bin/gh" <<'GHSTUB'
arg() { local want="$1"; shift; while [[ $# -gt 0 ]]; do [[ "$1" == "$want" ]] && { echo "$2"; return; }; shift; done; }
echo "$*" >> "$state/calls"
case "$1 $2" in
    "auth status"|"auth git-credential") exit 0 ;;
    "api repos/freenet/web") echo "${GH_CAN_PUSH:-true}" ;;
    "api user")
        [[ -z "${GH_USER_FAILS:-}" ]] || exit 1
        jq -r "$(arg --jq "$@")" <<< '{"login":"ci-user","id":42}' ;;
    "pr list")
        [[ -n "$(arg --limit "$@")" ]] || { echo "gh stub: pr list without --limit sees only 30" >&2; exit 1; }
        jq -r ".[:$(arg --limit "$@")] | $(arg --jq "$@")" "${GH_PRS_FIXTURE:-/dev/null}" ;;
    "pr create")
        [[ -z "${GH_CREATE_FAILS:-}" ]] || exit 1
        arg --head "$@" > "$state/branch"; echo "https://github.com/freenet/web/pull/77" ;;
    "pr checks") echo "${GH_CHECKS:-[{\"name\":\"build\",\"bucket\":\"pass\"}]}" ;;
    "pr merge")
        b="$(cat "$state/branch")"
        for f in manifest.json manifest.json.sigset manifest.json.sig; do
            git --git-dir="$web" show "$b:hugo-site/static/river/update/stable/$f" > "$www/$f"
        done
        echo merged > "$state/merged" ;;
    "pr close") echo closed > "$state/closed" ;;
    *) echo "gh stub: unexpected: $*" >&2; exit 1 ;;
esac
GHSTUB
printf '#!/bin/sh\ncat >> "%s/mail"\n' "$work" > "$work/bin/sendmail"
chmod +x "$work/bin/gh" "$work/bin/sendmail"

web_path=hugo-site/static/river/update/stable
publish() { # released_at_days_ago expires_in_days [--no-web]
    rm -f "$work/www/"*
    printf 'artifact' > "$work/art.tar.gz"
    "$tool" sign "${signers[@]}" --version 9.9.9 --sequence 5000 \
        --released-at "$(( $(date +%s) - $1 * 86400 ))" --expires-in-days "$2" --out "$work/www" \
        --artifact "linux-x86_64=http://127.0.0.1:$port/River-9.9.9-linux-x86_64.tar.gz=$work/art.tar.gz" > /dev/null
    rm -rf "$work/web.git" "$work/web-src"
    git init --quiet -b main "$work/web-src"
    mkdir -p "$work/web-src/$web_path"
    if [[ "${3:-}" == "--no-web" ]]; then echo "{}" > "$work/web-src/$web_path/manifest.json"
    else cp "${files[@]/#/$work/www/}" "$work/web-src/$web_path/"; fi
    git -C "$work/web-src" add -A
    git -C "$work/web-src" -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit --quiet -m init
    git clone --quiet --bare "$work/web-src" "$work/web.git"
}

# 31 open PRs; only the last changes the manifest.
python3 -I -c '
import json, sys
prs = [{"number": n, "files": [{"path": f"content/page{n}.md"}]} for n in range(1, 31)]
prs.append({"number": 31, "files": [{"path": sys.argv[2] + "/manifest.json"}]})
json.dump(prs, open(sys.argv[1], "w"))
' "$work/prs.json" "$web_path"
echo '[]' > "$work/no-prs.json"

fails=0
code=0
script_args=()
run() { # extra env...
    rm -f "$work/mail" "$work/gh/"*
    set +e
    env RESIGN_HOME="$work/home" RESIGN_TOOL="$tool" RESIGN_PUBKEY_FILE="$work/keys/pub" \
        RESIGN_KEYSET_FILE="$work/keys/keyset" RIVER_UPDATE_PQ_SEED="$work/keys/pq" RIVER_UPDATE_KEY="$work/keys/priv" RIVER_MANIFEST_URL="http://127.0.0.1:$port" \
        RESIGN_WEB_GIT="$work/web.git" RESIGN_GH="$work/bin/gh" RESIGN_SENDMAIL="$work/bin/sendmail" \
        RESIGN_ALERT=ci@example.invalid GH_PRS_FIXTURE="$work/no-prs.json" "$@" "$script" "${script_args[@]}" > "$work/out.log" 2>&1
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
times_of "$work/home/dry-run" > /dev/null && echo "ok   re-signed files verify" \
    || { echo "FAIL re-signed files do not verify"; fails=$((fails+1)); }

# An unsigned manifest whose expires_at would run a command if bash evaluated it.
publish 1 30
python3 -I -c 'import json,sys; p=sys.argv[1]; m=json.load(open(p)); m["expires_at"]="a[$(touch '"$work"'/PWNED)]"; json.dump(m,open(p,"w"))' "$work/www/manifest.json"
run RESIGN_WITHIN_DAYS=40
check "hostile unverified manifest: refused, mailed, no command run" \
    "$([[ $code -ne 0 && ! -e $work/PWNED ]] && [[ $(mailed "does not verify") == yes ]] && echo yes || echo no)"

# With only the older signature live, the run must not make the post-quantum one for whoever put
# the manifest there.
publish 1 30
rm "$work/www/manifest.json.sigset"
run RESIGN_WITHIN_DAYS=40
check "no live signature set: refused, mailed" "$([[ $code -ne 0 ]] && mailed "couldn't fetch")"

# The same manifest, by hand. freenet/web holds no signature set yet either.
git clone --quiet "$work/web.git" "$work/web-nosigset"
git -C "$work/web-nosigset" rm --quiet "$web_path/manifest.json.sigset"
git -C "$work/web-nosigset" -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit --quiet -m "no sigset"
git -C "$work/web-nosigset" push --quiet origin main
script_args=(--first-sigset)
run
check "--first-sigset: published with a signature set, same sequence, though not near expiry" \
    "$([[ $code -eq 0 && -e $work/gh/merged && $(times_of "$work/www") == *" 5000" ]] && echo yes || echo no)"
run
check "--first-sigset again: refused, a signature set is live" "$([[ $code -ne 0 && ! -e $work/gh/merged ]] && mailed "with no .sigset")"
publish 1 30
rm "$work/www/manifest.json.sigset"
python3 -I -c 'import sys; p=sys.argv[1]; b=bytearray(open(p,"rb").read()); b[0]^=1; open(p,"wb").write(b)' "$work/www/manifest.json.sig"
run
check "--first-sigset with a bad .sig: refused" "$([[ $code -ne 0 && ! -e $work/gh/merged ]] && mailed "update_tool resign failed")"
script_args=()

publish 1 30
"$tool" new-seed "$work/other-pq"
"$tool" keyset --pubkey "$(cat "$work/keys/pub")" --pq-seed "$work/other-pq" > "$work/other-keyset"
"$tool" sign --key "$work/keys/priv" --pq-seed "$work/other-pq" --keyset "$work/other-keyset" --version 9.9.9 \
    --sequence 5000 --out "$work/www" \
    --artifact "linux-x86_64=http://127.0.0.1:$port/River-9.9.9-linux-x86_64.tar.gz=$work/art.tar.gz" > /dev/null
run RESIGN_WITHIN_DAYS=40
check "signature set by another ML-DSA key: refused, mailed" "$([[ $code -ne 0 ]] && mailed "does not verify")"

publish 40 30
run
check "expired manifest: not re-signed automatically, mailed" \
    "$([[ $code -ne 0 ]] && [[ $(mailed "update_tool resign failed") == yes ]] && grep -q "already expired" "$work/out.log" && echo yes || echo no)"

publish 1 30 --no-web
run RESIGN_WITHIN_DAYS=40
check "freenet/web main differs from live: refused, mailed" "$([[ $code -ne 0 ]] && mailed "does not hold the live manifest")"

publish 1 30
run RESIGN_WITHIN_DAYS=40 GH_PRS_FIXTURE="$work/prs.json"
check "the 31st open PR changes the manifest: refused, mailed" "$([[ $code -ne 0 ]] && mailed "31 change the manifest")"

publish 1 30
old_expiry="$(times_of "$work/www" | cut -d' ' -f1)"
run RESIGN_WITHIN_DAYS=40
new_live="$(times_of "$work/www")"
check "publish end to end: merged, live copy verifies with the same sequence and a later expiry" \
    "$([[ $code -eq 0 && -e $work/gh/merged && ! -e $work/mail && ${new_live#* } == 5000 && ${new_live%% *} -gt $old_expiry ]] && grep -q "done: the live manifest verifies" "$work/out.log" && echo yes || echo no)"
check "publish: checks waited for before a merge pinned to the pushed commit" \
    "$(grep -n '^pr ' "$work/gh/calls" | grep -E 'pr (checks|merge)' | head -2 | grep -c . | grep -q 2 \
        && grep '^pr merge' "$work/gh/calls" | grep -q -- '--match-head-commit' \
        && [[ $(grep -n '^pr checks' "$work/gh/calls" | head -1 | cut -d: -f1) -lt $(grep -n '^pr merge' "$work/gh/calls" | cut -d: -f1) ]] && echo yes || echo no)"

# freenet/web's CLA check stays pending forever on a commit GitHub links to no account.
check "publish: the commit's author and committer are the gh login's GitHub address" \
    "$([[ $(git --git-dir="$work/web.git" log -1 --format='%ae %ce' "$(cat "$work/gh/branch")") \
        == "42+ci-user@users.noreply.github.com 42+ci-user@users.noreply.github.com" ]] && echo yes || echo no)"

publish 1 30
run GH_USER_FAILS=1
check "the gh login cannot be read: mailed every day, not only near expiry" \
    "$([[ $code -ne 0 ]] && mailed "couldn't read the GitHub account")"

publish 1 30
run RESIGN_WITHIN_DAYS=40 GH_CREATE_FAILS=1
check "PR creation fails: the pushed branch is deleted, mailed" \
    "$([[ $code -ne 0 && -z $(git --git-dir="$work/web.git" branch --list 'river-manifest-resign-*') ]] && mailed "couldn't open the pull request")"

publish 1 30
run GH_CAN_PUSH=false
check "the gh login cannot push to freenet/web: mailed every day" "$([[ $code -ne 0 ]] && mailed "cannot push")"

publish 1 30
run RESIGN_WITHIN_DAYS=40 GH_CHECKS='[{"name":"build","bucket":"fail"}]'
check "a failed check: not merged, PR closed, mailed" \
    "$([[ $code -ne 0 && ! -e $work/gh/merged && -e $work/gh/closed ]] && mailed "a check did not pass")"

publish 1 30
run RESIGN_WITHIN_DAYS=40 RESIGN_CHECKS_WAIT_SECS=0 \
    GH_CHECKS='[{"name":"build","bucket":"pass"},{"name":"license/cla","bucket":"pending"}]'
check "a check that never finishes: not merged, PR closed, the mail names it" \
    "$([[ $code -ne 0 && ! -e $work/gh/merged && -e $work/gh/closed ]] && mailed "did not finish.*license/cla")"

# Seen 5000 above; a live manifest with a lower sequence is an older release put back.
rm -f "$work/www/"*; printf 'artifact' > "$work/art.tar.gz"
"$tool" sign "${signers[@]}" --version 9.9.8 --sequence 4000 --out "$work/www" \
    --artifact "linux-x86_64=http://127.0.0.1:$port/River-9.9.8-linux-x86_64.tar.gz=$work/art.tar.gz" > /dev/null
run
check "a live sequence lower than seen before: mailed" "$([[ $code -ne 0 ]] && mailed "lower than 5000")"
rm -f "$work/home/highest-sequence"

run RIVER_UPDATE_PQ_SEED=/nonexistent/seed
check "post-quantum seed missing: mailed every day, not only near expiry" "$([[ $code -ne 0 ]] && mailed "seed .* is not readable")"

run RESIGN_TOOL=/nonexistent/update_tool
check "update_tool missing: mailed every day, not only near expiry" "$([[ $code -ne 0 ]] && mailed "update_tool is missing")"

exec 8> "$work/home/lock"; flock 8
run
check "a stuck run holding the lock: mailed" "$([[ $code -ne 0 ]] && mailed "a previous run is stuck")"
exec 8>&-

[[ $fails -eq 0 ]] && echo "resign CI: PASS" || { echo "resign CI: $fails FAILED"; exit 1; }
