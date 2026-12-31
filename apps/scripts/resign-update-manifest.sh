#!/usr/bin/env bash
# Keep River desktop's update manifest from expiring (freenet/river#1090).
#
# The manifest at https://freenet.org/river/update/stable/manifest.json expires 30 days after it
# is signed; an expired one makes every installed River report "the update manifest has expired"
# and stop seeing updates. Run daily on nova, this re-signs the live manifest (`update_tool
# resign`: same release, same sequence, later expiry) once fewer than RESIGN_WITHIN_DAYS (10)
# days are left, publishes it through a freenet/web pull request, and checks the live copy. It
# emails only when something fails, so with 10 days of margin a failure gets about ten daily
# alerts and retries before anything expires. The `update-manifest-expiry` workflow checks the
# live expiry from GitHub independently, in case this never runs at all.
#
# Install (or update after a reviewed change to this script or update_tool), from a clean
# checkout of main:
#   apps/scripts/resign-update-manifest.sh --install
# copies this script, a freshly built update_tool and the public keys into RESIGN_HOME
# (~/.local/share/river-manifest-resign) and prints the crontab line. The cron job runs only
# that copy: nothing is built or fetched as code at run time, because the run reads the keys.
#
# The keys are ~/.freenet-signing/river-update.key (Ed25519) and river-update-pq-seed.hex
# (ML-DSA) (see ~/.claude/docs/release-signing.md); they are only ever passed to update_tool by
# path and never printed. Installed Rivers need both signatures, so both are always renewed.
# DRY_RUN=1 does everything up to the push and prints what it would publish. RESIGN_ALERT (the
# address failures go to) is required, and set in the crontab line, so no address lives in this
# public file.
#
# Once, by hand, for a live manifest from before there were signature sets (freenet/river#1161):
#   RESIGN_ALERT=<address> [DRY_RUN=1] resign-update-manifest.sh --first-sigset
# publishes it re-signed with a .sigset, however many days it has left (an expired one is refused,
# as always). Only its Ed25519 signature can be
# checked, so first compare the manifest with the GitHub release. The daily run never does this:
# whoever could forge Ed25519 would get the ML-DSA signature made for them.
set -euo pipefail

RESIGN_HOME=${RESIGN_HOME:-$HOME/.local/share/river-manifest-resign}

if [[ "${1:-}" == "--install" ]]; then
    apps="$(cd "$(dirname "$0")/.." && pwd)"
    [[ -z "$(git -C "$apps" status --porcelain)" ]] || { echo "the checkout has changes; install from a clean main"; exit 1; }
    git -C "$apps" fetch --quiet origin main
    [[ "$(git -C "$apps" rev-parse HEAD)" == "$(git -C "$apps" rev-parse origin/main)" ]] \
        || { echo "HEAD is not origin/main; install from main"; exit 1; }
    (cd "$apps" && cargo build --locked --quiet --release -p river-desktop --example update_tool)
    mkdir -p "$RESIGN_HOME"
    install -m 0755 "$apps/target/release/examples/update_tool" "$RESIGN_HOME/update_tool"
    install -m 0755 "$apps/scripts/resign-update-manifest.sh" "$RESIGN_HOME/resign-update-manifest.sh"
    install -m 0644 "$apps/desktop/update-pubkey.hex" "$RESIGN_HOME/update-pubkey.hex"
    install -m 0644 "$apps/desktop/update-keyset.hex" "$RESIGN_HOME/update-keyset.hex"
    { git -C "$apps" rev-parse HEAD; sha256sum "$RESIGN_HOME/update_tool"; } > "$RESIGN_HOME/installed-from"
    echo "installed into $RESIGN_HOME from $(head -1 "$RESIGN_HOME/installed-from"). Crontab line:"
    echo "23 9 * * * PATH=/usr/local/bin:/usr/bin:/bin RESIGN_ALERT=<address> $RESIGN_HOME/resign-update-manifest.sh >> /tmp/river-manifest-resign.log 2>&1"
    exit 0
fi

first=""
if [[ "${1:-}" == "--first-sigset" ]]; then first=1; shift; fi
[[ $# -eq 0 ]] || { echo "usage: $0 [--install | --first-sigset]"; exit 2; }

KEY=${RIVER_UPDATE_KEY:-$HOME/.freenet-signing/river-update.key}
PQ_SEED=${RIVER_UPDATE_PQ_SEED:-$HOME/.freenet-signing/river-update-pq-seed.hex}
TOOL=${RESIGN_TOOL:-$RESIGN_HOME/update_tool}
PUBKEY_FILE=${RESIGN_PUBKEY_FILE:-$RESIGN_HOME/update-pubkey.hex}
KEYSET_FILE=${RESIGN_KEYSET_FILE:-$RESIGN_HOME/update-keyset.hex}
WITHIN_DAYS=${RESIGN_WITHIN_DAYS:-10}
CHECKS_WAIT_SECS=${RESIGN_CHECKS_WAIT_SECS:-1800}
URL=${RIVER_MANIFEST_URL:-https://freenet.org/river/update/stable}
WEB_REPO=${RESIGN_WEB_REPO:-freenet/web}
WEB_GIT=${RESIGN_WEB_GIT:-https://github.com/$WEB_REPO.git}
WEB_PATH=hugo-site/static/river/update/stable
ALERT=${RESIGN_ALERT:?set RESIGN_ALERT to the address that gets failure mail}
SENDMAIL=${RESIGN_SENDMAIL:-/usr/sbin/sendmail}
GH=${RESIGN_GH:-gh}
DRY_RUN=${DRY_RUN:-}

log() { echo "$(date -u +%FT%TZ) resign-update-manifest: $*"; }
mail_alert() { # $1 = subject, $2 = file whose tail goes in the body (may be missing)
    if {
        echo "To: $ALERT"
        echo "Subject: River desktop update manifest: $1"
        echo
        echo "resign-update-manifest.sh on $(hostname) failed: $1"
        echo
        echo "Live manifest: $URL/manifest.json (expires_at ${expires_at:-unknown}, now $(date +%s))."
        echo "If it expires, every installed River stops seeing updates. To re-sign by hand:"
        echo "update_tool resign (apps/desktop/examples/update_tool.rs), then freenet/web $WEB_PATH."
        echo
        echo "Last lines of the run:"
        tail -n 60 "$2" 2>/dev/null || true
    } | timeout 60 "$SENDMAIL" -t; then
        log "alert mailed"
    else
        log "WARNING: sendmail failed; alert not delivered"
    fi
}

mkdir -p "$RESIGN_HOME"
exec 9> "$RESIGN_HOME/lock"
if ! flock -n 9; then
    # A run takes minutes and this runs daily, so a held lock means a run is stuck.
    log "a previous run still holds the lock"
    mail_alert "a previous run is stuck (it still holds $RESIGN_HOME/lock)" "$RESIGN_HOME/last-run.log"
    exit 1
fi

work="$(mktemp -d)"
# This run's output, kept for the alert and copied to the cron log at exit. Written directly
# (not through a pipe) so the tail an alert quotes is complete.
trace="$RESIGN_HOME/last-run.log"
: > "$trace"
exec 3>&1
exec >> "$trace" 2>&1
trap 'cat "$trace" >&3' EXIT
pr=""
pushed=""
fail() {
    log "FAILED: $1"
    if [[ -z "$pr" && -n "$pushed" ]]; then
        timeout 300 git -C "$work/web" -c credential.helper= -c 'credential.helper=!gh auth git-credential' \
            push --quiet origin --delete "$pushed" > /dev/null 2>&1 \
            && log "deleted the branch $pushed" || log "WARNING: couldn't delete the branch $pushed"
    fi
    if [[ -n "$pr" ]]; then
        # An unmerged re-sign must not be merged later by hand over something newer.
        if timeout 120 "$GH" pr close "$pr" --repo "$WEB_REPO" --delete-branch > /dev/null 2>&1; then
            log "closed $pr"
        else
            log "WARNING: couldn't close $pr"
        fi
    fi
    mail_alert "$1" "$trace"
    rm -rf "$work"
    exit 1
}
trap 'fail "unexpected error at line $LINENO"' ERR

# Checked every day, not only near expiry, so a broken setup alerts within a day of breaking
# rather than in the last ten days.
[[ -x "$TOOL" ]] || fail "update_tool is missing at $TOOL (run --install)"
[[ -r "$PUBKEY_FILE" ]] || fail "the public key is missing at $PUBKEY_FILE (run --install)"
[[ -r "$KEYSET_FILE" ]] || fail "the public key set is missing at $KEYSET_FILE (run --install)"
[[ -r "$PQ_SEED" ]] || fail "the post-quantum update seed $PQ_SEED is not readable"
[[ -r "$KEY" ]] || fail "the update key $KEY is not readable"
[[ -x "$SENDMAIL" ]] || log "WARNING: $SENDMAIL is not executable, so failures cannot be mailed"
timeout 60 "$GH" auth status > /dev/null 2>&1 || fail "gh is not logged in"
[[ "$(timeout 60 "$GH" api "repos/$WEB_REPO" --jq .permissions.push 2>/dev/null)" == true ]] \
    || fail "this gh login cannot push to $WEB_REPO"
# The commit is made as this account, by the address GitHub gives every account. freenet/web's CLA
# check waits forever on a commit whose address GitHub links to no account.
commit_email="$(timeout 60 "$GH" api user --jq '"\(.id)+\(.login)@users.noreply.github.com"' 2>/dev/null)" \
    && [[ "$commit_email" =~ ^[0-9]+\+[A-Za-z0-9-]+@users\.noreply\.github\.com$ ]] \
    || fail "couldn't read the GitHub account of this gh login"
pubkey="$(cat "$PUBKEY_FILE")"

fetch() { # url file
    curl -fsS --max-time 60 --max-filesize 262144 -o "$2" "$1"
}
files=(manifest.json manifest.json.sigset manifest.json.sig)
live_files=("${files[@]}")
fetch_all() { # dir: the live manifest and the signature files expected beside it
    mkdir -p "$1"
    local f
    for f in "${live_files[@]}"; do fetch "$URL/$f" "$1/$f" || return 1; done
}
times_of() { # dir: verify it as current and older installs do, and print its times
    "$TOOL" times --keyset "$KEYSET_FILE" --pubkey "$pubkey" --manifest "$1/manifest.json" \
        --sigset "$1/manifest.json.sigset" --sig "$1/manifest.json.sig"
}
resign() { # [--first-sigset]: write the re-signed files to $work/new
    "$TOOL" resign --key "$KEY" --pq-seed "$PQ_SEED" --keyset "$KEYSET_FILE" \
        --manifest "$work/live/manifest.json" --sigset "$work/live/manifest.json.sigset" \
        --sig "$work/live/manifest.json.sig" --out "$work/new" "$@" \
        || fail "update_tool resign failed"
}
if [[ -n "$first" ]]; then
    status="$(curl -sS --max-time 60 -o /dev/null -w '%{http_code}' "$URL/manifest.json.sigset")"
    [[ "$status" == 404 ]] || fail "--first-sigset is only for a live manifest with no .sigset (got HTTP $status)"
    live_files=(manifest.json manifest.json.sig)
fi
fetch_all "$work/live" || fail "couldn't fetch $URL/ ${live_files[*]}"
# Nothing is read from the manifest until it verifies, and then only through update_tool.
if [[ -n "$first" ]]; then
    resign --first-sigset
    times="$(times_of "$work/new")" || fail "the re-signed manifest does not verify"
else
    times="$(times_of "$work/live")" \
        || fail "the live manifest does not verify under the River update keys"
fi
[[ "$times" =~ ^([0-9]{1,12})\ ([0-9]{1,18})$ ]] || fail "update_tool printed unexpected times"
expires_at="${BASH_REMATCH[1]}"
sequence="${BASH_REMATCH[2]}"
# Sequences only rise from release to release, and a re-sign keeps them, so a live manifest
# with a lower one than seen before is an older release put back: say so rather than renew it.
last_seen="$(cat "$RESIGN_HOME/highest-sequence" 2>/dev/null || echo 0)"
[[ "$last_seen" =~ ^[0-9]{1,18}$ ]] || last_seen=0
if (( 10#$sequence < 10#$last_seen )); then
    fail "the live manifest's sequence $sequence is lower than $last_seen, seen before: an older release is live. If that is intended, delete $RESIGN_HOME/highest-sequence"
fi
echo "$sequence" > "$RESIGN_HOME/highest-sequence"
now="$(date +%s)"
left=$(( expires_at - now ))
# These were the times of the new files, not of the live manifest an alert would describe.
[[ -z "$first" ]] || expires_at=""
if [[ -z "$first" ]] && (( left > WITHIN_DAYS * 86400 )); then
    log "ok: the live manifest expires in $(( left / 86400 )) days; nothing to do"
    rm -rf "$work"
    exit 0
fi
if [[ -n "$first" ]]; then log "adding the first signature set"
else log "the live manifest expires in $(( left / 3600 )) hours: re-signing"; fi

# A clock far off would sign an expiry the installs judge differently.
server_date="$(curl -fsSI --max-time 60 "$URL/manifest.json" | tr -d '\r' | sed -n 's/^[Dd]ate: //p' | head -1)"
[[ -n "$server_date" ]] || fail "freenet.org sent no Date header to compare clocks with"
server_now="$(date -d "$server_date" +%s 2>/dev/null)" || fail "couldn't read freenet.org's clock"
[[ "$server_now" =~ ^[0-9]{1,12}$ ]] || fail "couldn't read freenet.org's clock"
skew=$(( now - server_now ))
(( ${skew#-} < 3600 )) || fail "this computer's clock differs from freenet.org's by ${skew}s"

# Publish only on top of what is live, and not while someone else's change to it is open: a
# release merged or in review since the fetch would otherwise be raced.
timeout 300 git -c credential.helper= -c 'credential.helper=!gh auth git-credential' \
    clone --quiet --depth 1 "$WEB_GIT" "$work/web" || fail "couldn't clone $WEB_REPO"
for f in "${live_files[@]}"; do
    cmp -s "$work/web/$WEB_PATH/$f" "$work/live/$f" \
        || fail "$WEB_REPO main does not hold the live manifest ($f differs; a release or deploy in flight?); not re-signing over it"
done
# gh lists 30 PRs and 100 files per PR unless told otherwise; a PR at the file cap counts as
# touching the manifest, since its list may be cut short.
open_prs="$(timeout 120 "$GH" pr list --repo "$WEB_REPO" --state open --limit 1000 --json number,files \
    --jq "[.[] | select((.files | length) >= 100 or any(.files[]; .path | startswith(\"$WEB_PATH/\"))) | .number] | map(tostring) | join(\" \")")" \
    || fail "couldn't list open $WEB_REPO pull requests"
[[ -z "$open_prs" ]] || fail "open $WEB_REPO pull request(s) $open_prs change the manifest; merge or close them first"

[[ -n "$first" ]] || resign
new_times="$(times_of "$work/new")" \
    || fail "the re-signed manifest does not verify"
new_expiry="${new_times%% *}"
[[ "$new_times" == "$new_expiry $sequence" ]] || fail "the re-signed manifest changed the sequence"

gitw() { timeout 300 git -C "$work/web" -c credential.helper= -c 'credential.helper=!gh auth git-credential' "$@"; }
branch="river-manifest-resign-$new_expiry"
gitw checkout --quiet -b "$branch"
for f in "${files[@]}"; do
    cp "$work/new/$f" "$work/web/$WEB_PATH/"
    gitw add "$WEB_PATH/$f"
done
gitw -c user.name="River manifest re-sign" -c user.email="$commit_email" -c commit.gpgsign=false \
    commit --quiet -m "chore(river): re-sign the desktop update manifest (expires_at $new_expiry)" \
    -m "Same release and sequence, later expiry. Made by apps/scripts/resign-update-manifest.sh in freenet/river (#1090)."
if [[ -n "$DRY_RUN" ]]; then
    log "DRY_RUN: would push $branch and merge it into $WEB_REPO:"
    gitw show --stat HEAD | sed 's/^/    /'
    rm -rf "$RESIGN_HOME/dry-run"
    cp -r "$work/new" "$RESIGN_HOME/dry-run"
    log "DRY_RUN: the re-signed files are in $RESIGN_HOME/dry-run"
    rm -rf "$work"
    exit 0
fi
gitw push --quiet origin "$branch" || fail "couldn't push $branch to $WEB_REPO"
pushed="$branch"
pr="$(cd "$work/web" && timeout 120 "$GH" pr create --repo "$WEB_REPO" --base main --head "$branch" \
    --title "chore(river): re-sign the desktop update manifest" \
    --body "${first:+Adds the first post-quantum signature set (freenet/river#1161). }This is the same manifest (same release, same sequence) re-signed to expire at $new_expiry, by \`apps/scripts/resign-update-manifest.sh\` in freenet/river (#1090), verified against \`apps/desktop/update-keyset.hex\` and \`update-pubkey.hex\`.")" \
    || fail "couldn't open the pull request"
log "opened $pr"
head_sha="$(gitw rev-parse HEAD)"
deadline=$(( $(date +%s) + CHECKS_WAIT_SECS ))
while :; do
    checks="$(timeout 120 "$GH" pr checks "$pr" --repo "$WEB_REPO" --json name,bucket 2>/dev/null || echo '[]')"
    if [[ "$checks" != "[]" ]] && ! grep -q '"pending"' <<< "$checks"; then break; fi
    (( $(date +%s) < deadline )) || fail "checks on $pr did not finish in $(( CHECKS_WAIT_SECS / 60 )) minutes: $checks"
    sleep 30
done
if grep -qE '"(fail|cancel)"' <<< "$checks"; then fail "a check did not pass on $pr: $checks"; fi
timeout 120 "$GH" pr merge "$pr" --repo "$WEB_REPO" --squash --match-head-commit "$head_sha" \
    || fail "couldn't merge $pr"
merged="$pr"; pr=""; pushed=""
log "merged $merged; waiting for freenet.org to serve it"
deadline=$(( $(date +%s) + 1800 ))
live_files=("${files[@]}")
until fetch_all "$work/now" 2>/dev/null \
    && [[ "$(times_of "$work/now" 2>/dev/null)" == "$new_expiry $sequence" ]]; do
    (( $(date +%s) < deadline )) || fail "merged $merged, but freenet.org did not serve a verifying copy expiring at $new_expiry within 30 minutes"
    sleep 30
done
log "done: the live manifest verifies and expires at $new_expiry"
rm -rf "$work"
