#!/bin/bash
# The pointer-freshness gate under the same eight stacked-PR cases as
# ci-published-base-test.sh, then with PRs that main moved ahead of and registries the scripts
# do not read, then the signer. Throwaway repos, throwaway author key.
#
# Needs `pointer-record` and `openssl` on PATH. It mints its own THROWAWAY ed25519 key in a
# temp dir (override with $POINTER_TEST_KEY); it never reads or needs the real author key.
# POINTER_GATE_SCRIPT=<file> runs the cases against another version of the gate (to show what an
# older script missed). Without the tools it exits 0 and says SKIPPED on stderr.
set -uo pipefail
HERE="$(cd "$(dirname "$0")/.." && pwd)"; ROOT="$(cd "$HERE/.." && pwd)"
if ! command -v pointer-record >/dev/null || ! command -v openssl >/dev/null; then
  echo "SKIPPED: needs pointer-record and openssl on PATH" >&2; exit 0; fi
T="$(mktemp -d)" || exit 3; trap 'rm -rf "$T"' EXIT
KEY="${POINTER_TEST_KEY:-}"
if [ -z "$KEY" ]; then
  KEY="$T/key.toml"
  openssl genpkey -algorithm ed25519 -out "$T/k.pem" 2>/dev/null || exit 3
  seed=$(openssl pkey -in "$T/k.pem" -outform DER | tail -c 32 | xxd -p -c64)
  pub=$(openssl pkey -in "$T/k.pem" -pubout -outform DER | tail -c 32 | xxd -p -c64)
  python3 - "$seed" "$pub" > "$KEY" <<'PY'
import sys
A='123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz'
def b58(h):
    b=bytes.fromhex(h); n=int.from_bytes(b,'big'); s=''
    while n: n,r=divmod(n,58); s=A[r]+s
    return '1'*(len(b)-len(b.lstrip(b'\0')))+s
print('signing_key = "river:v1:sk:%s"'%b58(sys.argv[1])); print('verifying_key = "river:v1:vk:%s"'%b58(sys.argv[2]))
PY
fi
mkdir -p "$T/repo"
VK="$(sed -n 's/^verifying_key *= *"\(.*\)"/\1/p' "$KEY" | head -1)"
FAILS=0
cd "$T/repo" || exit 3
git init -q -b main .; git config user.email t@t; git config user.name t; git remote add origin .
mkdir -p scripts ui/public/contracts
cp "${POINTER_GATE_SCRIPT:-$HERE/check-pointer-freshness.sh}" scripts/check-pointer-freshness.sh; cp "$HERE/pointer-toml-lib.sh" "$HERE/ci-published-base.sh" "$HERE/sign-pointer-records.sh" scripts/
git -C "$ROOT" show HEAD:pointer-records.toml | sed "s|^author_verifying_key *=.*|author_verifying_key = \"$VK\"|" > pointer-records.toml
printf '%s\n' "$VK" > FREENET.md
printf rc0 > ui/public/contracts/room_contract.wasm; printf dl0 > ui/public/contracts/chat_delegate.wasm
. scripts/pointer-toml-lib.sh
RC=river.room-contract; CD=river.chat-delegate
# setrec APP VERSION: sign APP at VERSION for the WASM currently on disk and write it into the toml.
setrec() {
  local app="$1" ver="$2" i wasm h out st k
  for i in $(seq 1 "$(pointer_record_count pointer-records.toml)"); do
    [ "$(pointer_field pointer-records.toml "$i" app_id)" = "$app" ] && wasm="$(pointer_field pointer-records.toml "$i" wasm_path)"; done
  h="$(b3sum "$wasm" | cut -d' ' -f1)"
  out="$(pointer-record sign --author-vk "$VK" --app-id "$app" --version "$ver" --code-hash "$h" < "$KEY")" || exit 3
  st="$(printf '%s\n' "$out" | sed -n 's/^state=//p')"; k="$(printf '%s\n' "$out" | sed -n 's/^key=//p')"
  python3 - pointer-records.toml "$app" "$ver" "$h" "$st" "$k" <<'PY'
import re,sys
p,app,ver,h,st,k=sys.argv[1:7]; bl=open(p).read().split('[[record]]'); o=[bl[0]]
for b in bl[1:]:
    if re.search(r'^app_id\s*=\s*"%s"\s*$'%re.escape(app),b,re.M):
        b=re.sub(r'^version\s*=.*$','version = %s'%ver,b,count=1,flags=re.M)
        b=re.sub(r'^code_hash\s*=.*$','code_hash = "%s"'%h,b,count=1,flags=re.M)
        b=re.sub(r'^state\s*=.*$','state = "%s"'%st,b,count=1,flags=re.M)
        b=re.sub(r'^pointer_key\s*=.*$','pointer_key = "%s"'%k,b,count=1,flags=re.M)
    o.append(b)
open(p,'w').write('[[record]]'.join(o))
PY
}
both() { setrec $RC "$1"; setrec $CD "$1"; }
commit() { git add -A; git commit -qm "$1"; git rev-parse HEAD; }
old() { scripts/check-pointer-freshness.sh --ci "$1" "$2" >/dev/null 2>&1 && echo PASS || echo FAIL; }
new() { local b; b=$(scripts/ci-published-base.sh "$1" "$2" "$3" 2>/dev/null) || { echo ERR; return; }; old "$b" "$3"; }
check() { local mark=""; [ "$3" != "$4" ] && mark="  (differs, intended)"; local ok=ok
  [ "$4" != "$2" ] && { ok="WRONG (expected $2)"; FAILS=$((FAILS+1)); }
  printf '%-34s old=%-4s new=%-4s %s%s\n' "$1" "$3" "$4" "$ok" "$mark"; }
chg() { printf '%s' "$1" > ui/public/contracts/room_contract.wasm; printf '%s' "$2" > ui/public/contracts/chat_delegate.wasm; }

both 10; M=$(commit main0)
git checkout -q -B c1 $M; chg rc1 dl1; H=$(commit c1)
check "pointer 1 main-based, no re-sign" FAIL "$(old $M $H)" "$(new main $M $H)"
git checkout -q -B c2 $M; chg rc1 dl1; both 11; H=$(commit c2)
check "pointer 2 main-based, re-signed" PASS "$(old $M $H)" "$(new main $M $H)"
git checkout -q -B s1 $M; chg rc1 dl1; both 11; S1=$(commit s1)
git checkout -q -B s2 $S1; chg rc2 dl2; both 12; H=$(commit s2)
check "pointer 3 stack, all re-signed" PASS "$(old $S1 $H)" "$(new s1 $S1 $H)"
git checkout -q -B t1 $M; chg rc1 dl1; both 15; T1=$(commit t1)
git checkout -q -B t2 $T1; chg rc2 dl2; both 12; H=$(commit t2)
check "pointer 4 stack, v above main<tip" PASS "$(old $T1 $H)" "$(new t1 $T1 $H)"
git checkout -q -B u1 $M; chg rc1 dl1; both 11; U1=$(commit u1)
git checkout -q -B u2 $U1; chg rc2 dl2; both 10; H=$(commit u2)
check "pointer 5 stack, v not above main" FAIL "$(old $U1 $H)" "$(new u1 $U1 $H)"
git checkout -q -B v1 $M; chg rc1 dl1; both 11; python3 - <<'PY'
import re
p='pointer-records.toml'; s=re.split(r'(?m)^(?=\[\[record\]\])',open(p).read())
assert len(s)==3, len(s)   # header + two records; keep exactly one
open(p,'w').write(s[0]+s[1])
PY
H=$(commit v1)
check "pointer 6 one record deleted" FAIL "$(old $M $H)" "$(new main $M $H)"
git checkout -q -B w1 $M; chg rc1 dl1; both 10; H=$(commit w1)
check "pointer 7 main-based, same version" FAIL "$(old $M $H)" "$(new main $M $H)"
git checkout -q -B x1 $M; chg rc1 dl1; both 11; X1=$(commit x1)
git checkout -q -B x2 $X1; chg rc2 dl2; both 12; H=$(commit x2)
git checkout -q -B main $M; chg rcM dlM; both 11; commit main1 >/dev/null
check "pointer 8 stale merge-base (gap)" PASS "$(old $X1 $H)" "$(new x1 $X1 $H)"
# 9: the base commit cannot be read (git error, not "file absent"): fail closed.
git checkout -q -B y1 $M; chg rc1 dl1; both 11; H=$(commit y1)
check "pointer 9 unreadable base sha" FAIL "$(old 0123456789abcdef0123456789abcdef01234567 $H)" "$(old 0123456789abcdef0123456789abcdef01234567 $H)"
# 10: the registry did not exist at the base (a new file): nothing to compare, passes.
git checkout -q -B z0 $M; git rm -q pointer-records.toml; Z0=$(commit z0)
git checkout -q -B z1 $Z0; git checkout -q $M -- pointer-records.toml; chg rc1 dl1; both 11; H=$(commit z1)
check "pointer 10 registry absent at base" PASS "$(old $Z0 $H)" "$(old $Z0 $H)"
# The cases below also match the output, so that a rejection for another reason is not a pass.
# report NAME PASS|FAIL TEXT GOT OUTPUT
report() { local ok=ok
  if [ "$4" != "$2" ] || ! grep -qF -- "$3" <<<"$5"; then
    ok="WRONG (expected $2 with: $3)"; FAILS=$((FAILS+1)); sed 's/^/      /' <<<"$5"; fi
  printf '%-44s %-4s %s\n' "$1" "$4" "$ok"; }
# gate NAME PASS|FAIL TEXT BASE HEAD
gate() { local got=PASS out; out="$(scripts/check-pointer-freshness.sh --ci "$4" "$5" 2>&1)" || got=FAIL
  report "$1" "$2" "$3" "$got" "$out"; }
# addrec APP VERSION FILE: append a signed record for FILE.
addrec() {
  printf '\n[[record]]\napp_id = "%s"\nwasm_path = "%s"\npointer_key = ""\nversion = 0\ncode_hash = ""\nstate = ""\n' \
    "$1" "$3" >> pointer-records.toml
  setrec "$1" "$2"; }

# Main moved after the PR forked. What main did to a record is not the PR's doing.
git checkout -q -B fa $M; printf x > extra.wasm; addrec river.extra 1 extra.wasm; MAIN_ADDED=$(commit main-added)
git checkout -q -B fr $M; chg rc2 dl2; both 11; MAIN_SIGNED=$(commit main-signed)
git checkout -q -B fp $M; echo hi > README; H=$(commit untouched)
gate "main added a record after the fork" PASS "All 2 pointer record(s)" $MAIN_ADDED $H
gate "main re-signed records after the fork" PASS "All 2 pointer record(s)" $MAIN_SIGNED $H
# What the PR itself did still counts when main has moved.
git checkout -q -B fd $M; sed -i '/^app_id = "river.chat-delegate"/,$d' pointer-records.toml
sed -i '$d' pointer-records.toml; H=$(commit deleted)   # the line left over is its [[record]] header
gate "the PR deleted a record, main moved" FAIL "is GONE at head" $MAIN_ADDED $H
git checkout -q -B fv $M; chg rc1 dl1; both 10; H=$(commit same-version)
gate "the PR kept the version, main moved" FAIL "version did not increase" $MAIN_ADDED $H
git checkout -q --orphan alone; H=$(commit alone)
gate "no common ancestor" FAIL "no common ancestor" $M $H
# Two branches merged into each other have two merge bases.
git checkout -q -B k1 $M; echo 1 > k1.txt; K1=$(commit k1)
git checkout -q -B k2 $M; echo 2 > k2.txt; K2=$(commit k2)
git merge -q -m k21 $K1; K21=$(git rev-parse HEAD)
git checkout -q k1; git merge -q -m k12 $K2; K12=$(git rev-parse HEAD)
gate "two merge bases" FAIL "more than one merge base" $K21 $K12

# A base record without a version cannot show that the version moved.
git checkout -q -B nv $M; sed -i '/^version = /d' pointer-records.toml; NV=$(commit no-version)
git checkout -q $M -- pointer-records.toml; chg rc1 dl1; both 11; H=$(commit version-back)
gate "the base record has no version" FAIL "version did not increase" $NV $H

# Each record has one app_id, and no app_id is used twice.
git checkout -q -B a1 $M; printf 'app_id = "river.extra"\n' >> pointer-records.toml; H=$(commit two-ids)
gate "two app_ids in one record" FAIL "a different number of app_id lines" $M $H
git checkout -q -B a2 $MAIN_ADDED; addrec river.extra 1 extra.wasm; H=$(commit same-id)
gate "two records for one app" FAIL "more than one record" $M $H

# A third record, correctly signed, in a form that is valid TOML but that the scripts do not read.
# It must be refused, not left out of the count.
UNREAD="line(s) the pointer scripts do not read"
# hidden NAME SED: apply SED to the third record only.
hidden() { local h n
  git checkout -q -B hid $MAIN_ADDED; n=$(grep -n '^\[\[record\]\]' pointer-records.toml | tail -1 | cut -d: -f1)
  sed -i -E "$n,\$ { $2 }" pointer-records.toml; h=$(commit "$1"); gate "$1" FAIL "$UNREAD" $M $h; }
hidden "an indented record" 's/^(.)/  \1/'
hidden "a tab-indented record" 's/^(.)/\t\1/'
hidden "[[ record ]] with indented fields" 's/^([a-z])/  \1/; s/^\[\[record\]\]/[[ record ]]/'
hidden "[[ record ]] alone" 's/^\[\[record\]\]/[[ record ]]/'
hidden "quoted keys" 's/^([a-z_]+) =/"\1" =/; s/^\[\[record\]\]/[[ record ]]/'
hidden "an indented field" 's/^version/  version/'
hidden "an escape in a string" 's/river\.extra/river\\u002eextra/'
hidden "CRLF line endings" 's/$/\r/'
hidden "CRLF after comments" 's/$/  # a comment\r/'
# What the scripts do read must still pass, including a header inside a comment.
git checkout -q -B cm $M
sed -i -E 's/^\[\[record\]\]/&  # a comment/; s/^version = (.*)/version=\1\t# [[record]]/' pointer-records.toml
printf '   \n  # an indented comment, [[record]]\n#[[record]]\n' >> pointer-records.toml; H=$(commit comments)
gate "comments, blank lines and spacing" PASS "All 2 pointer record(s)" $M $H

# The signer rewrites the registry with its own code, which must find the same records.
# It ends by running the gate on the working tree.
(umask 077; cat "$KEY" > "$T/sign-key.toml")
signer() { local got=PASS out
  out="$(RIVER_POINTER_KEY_FILE="$T/sign-key.toml" scripts/sign-pointer-records.sh 2>&1)" || got=FAIL
  report "$1" "$2" "$3" "$got" "$out"; }
git checkout -q -B sg $M; chg rc1 dl1
sed -i -E 's/^app_id = .*/&  # a comment\n# [[record]]/; s/^version = .*/&  # [[record]]/' pointer-records.toml
signer "the signer reads past comments" PASS "All 2 pointer record(s)"
H=$(commit signed); gate "and raised the version" PASS "version advanced 10 -> 11" $M $H
git checkout -q -B sh $MAIN_ADDED; sed -i 's/^app_id = "river.extra"/  &/' pointer-records.toml
signer "the signer refuses a line it does not read" FAIL "$UNREAD"

[ "$FAILS" -eq 0 ] && echo "pointer matrix: all cases as expected" || { echo "pointer matrix: $FAILS WRONG"; exit 1; }
