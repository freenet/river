#!/usr/bin/env bash
# Keep River desktop's update manifest from expiring (freenet/river#1090).
#
# The manifest at https://freenet.org/river/update/stable/manifest.json expires 30 days after it
# is signed; an expired one makes every installed River report "the update manifest has expired"
# and stop seeing updates. Run daily on nova, this re-signs the SAME release (`update_tool
# resign`: same version and artifacts, a later sequence and expiry) once fewer than
# RESIGN_WITHIN_DAYS (10) days are left, publishes it through a freenet/web pull request, and
# checks the live copy. It emails only when something fails, so a quiet inbox means it worked;
# with 10 days of margin, a failure leaves about ten daily retries and alerts before expiry.
#
# Cron (nova), from a checkout of main that is NOT updated automatically, because whatever it
# runs reads the update key. Update it by hand after a reviewed change to this script or to
# update_tool:
#   23 9 * * * RESIGN_ALERT=<address> $HOME/code/freenet/river/manifest-resign/apps/scripts/resign-update-manifest.sh >> /tmp/river-manifest-resign.log 2>&1
#
# The key is ~/.freenet-signing/river-update.key (see ~/.claude/docs/release-signing.md); it is
# only ever passed to update_tool by path and never printed. DRY_RUN=1 does everything up to
# the push and prints what it would publish.
set -euo pipefail

KEY=${RIVER_UPDATE_KEY:-$HOME/.freenet-signing/river-update.key}
WITHIN_DAYS=${RESIGN_WITHIN_DAYS:-10}
URL=${RIVER_MANIFEST_URL:-https://freenet.org/river/update/stable}
WEB_REPO=${RESIGN_WEB_REPO:-freenet/web}
WEB_PATH=hugo-site/static/river/update/stable
ALERT=${RESIGN_ALERT:?set RESIGN_ALERT to the address that gets failure mail}
SENDMAIL=${RESIGN_SENDMAIL:-/usr/sbin/sendmail}
DRY_RUN=${DRY_RUN:-}

apps="$(cd "$(dirname "$0")/.." && pwd)"
log() { echo "$(date -u +%FT%TZ) resign-update-manifest: $*"; }

work="$(mktemp -d "${RESIGN_WORK_PARENT:-$HOME/code/scratch}/river-manifest-resign.XXXXXX")"
trace="$work/trace.log"
exec 9> "${RESIGN_LOCK:-/tmp/river-manifest-resign.lock}"
flock -n 9 || { log "another run holds the lock; skipping"; exit 0; }

alert() { # $1 = subject
    local body
    body="$(tail -n 60 "$trace" 2>/dev/null)"
    if {
        echo "To: $ALERT"
        echo "Subject: River desktop update manifest: $1"
        echo
        echo "resign-update-manifest.sh on $(hostname) failed: $1"
        echo
        echo "Live manifest: $URL/manifest.json (expires_at ${expires_at:-unknown}, now $(date +%s))."
        echo "If it expires, every installed River stops seeing updates. Re-sign by hand:"
        echo "apps/desktop/examples/update_tool.rs (resign), then freenet/web $WEB_PATH."
        echo
        echo "Last lines of the run:"
        echo "$body"
    } | "$SENDMAIL" -t; then
        log "alert mailed to $ALERT"
    else
        log "WARNING: sendmail failed; alert not delivered"
    fi
}
fail() { log "FAILED: $1"; alert "$1"; rm -rf "$work"; exit 1; }
trap 'fail "unexpected error at line $LINENO (exit $?)"' ERR

# Everything from here is also kept for the alert.
exec > >(tee -a "$trace") 2>&1

pubkey="$(cat "$apps/desktop/update-pubkey.hex")"
curl -fsS --max-time 60 -o "$work/live.json" "$URL/manifest.json" || fail "couldn't fetch $URL/manifest.json"
curl -fsS --max-time 60 -o "$work/live.sig" "$URL/manifest.json.sig" || fail "couldn't fetch $URL/manifest.json.sig"
field() { python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))[sys.argv[2]])' "$1" "$2"; }
expires_at="$(field "$work/live.json" expires_at)"
now="$(date +%s)"
left=$(( expires_at - now ))
if (( left > WITHIN_DAYS * 86400 )); then
    log "ok: river $(field "$work/live.json" version) expires in $(( left / 86400 )) days; nothing to do"
    rm -rf "$work"
    exit 0
fi
log "river $(field "$work/live.json" version) expires in $(( left / 3600 )) hours: re-signing"

cd "$apps"
nice -n 10 cargo build --locked --quiet -p river-desktop --example update_tool \
    || fail "couldn't build update_tool"
tool="$apps/target/debug/examples/update_tool"
"$tool" verify --pubkey "$pubkey" --manifest "$work/live.json" --sig "$work/live.sig" \
    || fail "the live manifest does not verify under update-pubkey.hex"
[[ -r "$KEY" ]] || fail "the update key $KEY is not readable"
"$tool" resign --key "$KEY" --manifest "$work/live.json" --sig "$work/live.sig" --out "$work/new" \
    || fail "update_tool resign failed"
"$tool" verify --pubkey "$pubkey" --manifest "$work/new/manifest.json" --sig "$work/new/manifest.json.sig" \
    || fail "the re-signed manifest does not verify"
sequence="$(field "$work/new/manifest.json" sequence)"

# Publish only on top of what is live: if freenet/web's main holds anything else (a release
# merged since the fetch, a deploy still in flight), re-signing the older one would undo it.
gitw() { git -C "$work/web" -c credential.helper= -c 'credential.helper=!gh auth git-credential' "$@"; }
gh auth status > /dev/null 2>&1 || fail "gh is not logged in"
git -c credential.helper= -c 'credential.helper=!gh auth git-credential' \
    clone --quiet --depth 1 "https://github.com/$WEB_REPO.git" "$work/web" || fail "couldn't clone $WEB_REPO"
if ! cmp -s "$work/web/$WEB_PATH/manifest.json" "$work/live.json" \
    || ! cmp -s "$work/web/$WEB_PATH/manifest.json.sig" "$work/live.sig"; then
    fail "$WEB_REPO main does not hold the live manifest (a release or deploy in flight?); not re-signing over it"
fi
branch="river-manifest-resign-$sequence"
gitw checkout --quiet -b "$branch"
cp "$work/new/manifest.json" "$work/new/manifest.json.sig" "$work/web/$WEB_PATH/"
gitw add "$WEB_PATH/manifest.json" "$WEB_PATH/manifest.json.sig"
gitw -c user.name="River manifest re-sign" -c user.email="noreply@freenet.org" commit --quiet \
    -m "chore(river): re-sign the desktop update manifest (sequence $sequence)" \
    -m "Same release and artifacts, later sequence and expiry. Made by apps/scripts/resign-update-manifest.sh in freenet/river (#1090)."
if [[ -n "$DRY_RUN" ]]; then
    log "DRY_RUN: would push $branch and merge it into $WEB_REPO:"
    gitw show --stat HEAD | sed 's/^/    /'
    rm -rf "$work"
    exit 0
fi
gitw push --quiet origin "$branch" || fail "couldn't push $branch to $WEB_REPO"
pr="$(cd "$work/web" && gh pr create --repo "$WEB_REPO" --base main --head "$branch" \
    --title "chore(river): re-sign the desktop update manifest" \
    --body "The River desktop update manifest expires at $expires_at; this is the same release re-signed with a later sequence ($sequence) and expiry, by \`apps/scripts/resign-update-manifest.sh\` in freenet/river (#1090), verified with \`update_tool verify\` against \`apps/desktop/update-pubkey.hex\`.")" \
    || fail "couldn't open the pull request"
log "opened $pr"
head_sha="$(gitw rev-parse HEAD)"
deadline=$(( $(date +%s) + 1800 ))
while :; do
    checks="$(gh pr checks "$pr" --json name,bucket 2>/dev/null || echo '[]')"
    if [[ "$checks" != "[]" ]] && ! grep -q '"pending"' <<< "$checks"; then break; fi
    (( $(date +%s) < deadline )) || fail "checks on $pr did not finish in 30 minutes"
    sleep 30
done
if grep -qE '"(fail|cancel)"' <<< "$checks"; then fail "a check did not pass on $pr: $checks"; fi
gh pr merge "$pr" --squash --match-head-commit "$head_sha" || fail "couldn't merge $pr"
log "merged $pr; waiting for freenet.org to serve sequence $sequence"
deadline=$(( $(date +%s) + 1800 ))
until curl -fsS --max-time 60 -o "$work/now.json" "$URL/manifest.json" 2>/dev/null \
    && [[ "$(field "$work/now.json" sequence)" == "$sequence" ]]; do
    (( $(date +%s) < deadline )) || fail "merged $pr, but freenet.org did not serve sequence $sequence within 30 minutes"
    sleep 30
done
curl -fsS --max-time 60 -o "$work/now.sig" "$URL/manifest.json.sig" || fail "couldn't fetch the new signature"
"$tool" verify --pubkey "$pubkey" --manifest "$work/now.json" --sig "$work/now.sig" \
    || fail "freenet.org serves sequence $sequence but it does not verify (signature not deployed with it?)"
log "done: river $(field "$work/now.json" version) re-signed, sequence $sequence, expires_at $(field "$work/now.json" expires_at)"
rm -rf "$work"
