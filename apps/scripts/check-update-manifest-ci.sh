#!/usr/bin/env bash
# CI for scripts/check-update-manifest.sh (freenet/river#455), run from `apps/`:
#
#   scripts/check-update-manifest-ci.sh
#
# Runs the release-announcement manifest check against a local HTTP server standing in for
# freenet.org and GitHub release downloads, with a throwaway signing key. Nothing reaches the
# network. It checks that the script:
#   - passes only when the live manifest verifies under update-pubkey.hex, is canonical JSON for
#     the expected channel and version, is not expired, lists all three desktop platforms with
#     reachable artifacts of the declared byte size, and has aged past its HTTP Cache-Control
#     max-age / s-maxage window since Last-Modified on both manifest.json and manifest.json.sig;
#   - accepts bare versions (1.2.3), v-prefixed tags (v1.2.3), and desktop tags
#     (river-desktop-v1.2.3), while failing fast (exit 2, even under --wait) on malformed versions
#     or a placeholder/malformed pubkey file;
#   - fails closed on missing or non-zero Cache-Control, missing Last-Modified, mismatched
#     Last-Modified across .json and .sig, fast local clock vs server Date, wrong version, expired
#     manifest, wrong channel, non-canonical signed JSON, tampered/unverified manifest, missing
#     platform, 404 draft asset, wrong asset Content-Length, disallowed redirect, or plain HTTP;
#   - under --wait, polls across an old version and a transient .json/.sig deploy skew until the
#     new pair is live and past max-age, and exits nonzero on timeout.
set -euo pipefail
cd "$(dirname "$0")/.."

work="$(mktemp -d)"
server_pid=""
bg_pid=""
cleanup() {
    if [[ -n "$bg_pid" ]]; then kill "$bg_pid" 2>/dev/null || true; fi
    if [[ -n "$server_pid" ]]; then kill "$server_pid" 2>/dev/null || true; fi
    rm -rf "$work"
}
trap cleanup EXIT

cargo build --locked -p river-desktop --example update_tool
target_dir="${CARGO_TARGET_DIR:-$PWD/target}"
tool="$target_dir/debug/examples/update_tool"
"$tool" keygen "$work/priv" > "$work/pub"
"$tool" keygen "$work/other-priv" > "$work/other-pub"
script="$PWD/scripts/check-update-manifest.sh"

port=""
for candidate in 40420 40421 40422 40423 40424; do
    if python3 -I -c 'import socket,sys; s=socket.socket(); s.bind(("127.0.0.1", int(sys.argv[1]))); s.close()' "$candidate" 2>/dev/null; then
        port="$candidate"
        break
    fi
done
test -n "$port" || { echo "no free port among 40420-40424"; exit 2; }

mkdir -p "$work/www"
cat > "$work/server.py" <<'PY'
import email.utils
import http.server
import json
import os
import sys
import time

root = sys.argv[1]
port = int(sys.argv[2])
cfg_path = os.path.join(root, "_headers.json")


def fmt_date(ts):
    return email.utils.formatdate(int(ts), usegmt=True)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _serve(self, send_body):
        with open(cfg_path, "r", encoding="utf-8") as f:
            cfg = json.load(f)
        path = self.path.split("?", 1)[0]
        redirects = cfg.get("redirects", {})
        if path in redirects:
            target = redirects[path]
            self.send_response(302)
            self.send_header("Date", fmt_date(cfg.get("date", time.time())))
            self.send_header("Location", target)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        status_overrides = cfg.get("status", {})
        if path in status_overrides:
            code = int(status_overrides[path])
            self.send_response(code)
            self.send_header("Date", fmt_date(cfg.get("date", time.time())))
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        fs_path = os.path.join(root, path.lstrip("/"))
        if not os.path.isfile(fs_path):
            self.send_response(404)
            self.send_header("Date", fmt_date(cfg.get("date", time.time())))
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        with open(fs_path, "rb") as f:
            data = f.read()

        now_ts = cfg.get("date", time.time())
        per_file = cfg.get("files", {}).get(path, {})
        self.send_response(200)
        if not per_file.get("omit_date", cfg.get("omit_date", False)):
            self.send_header("Date", fmt_date(per_file.get("date", now_ts)))
        if not per_file.get("omit_last_modified", cfg.get("omit_last_modified", False)):
            lm = per_file.get("last_modified", cfg.get("last_modified", now_ts - 700))
            self.send_header("Last-Modified", fmt_date(lm))
        cc = per_file.get("cache_control", cfg.get("cache_control", "max-age=600"))
        if cc is not None:
            self.send_header("Cache-Control", cc)
        cl = per_file.get("content_length", len(data))
        if cl is not None:
            self.send_header("Content-Length", str(cl))
        self.end_headers()
        if send_body:
            self.wfile.write(data)

    def do_GET(self):
        self._serve(True)

    def do_HEAD(self):
        self._serve(False)


http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
PY

echo '{}' > "$work/www/_headers.json"
python3 -I -u "$work/server.py" "$work/www" "$port" > "$work/http.log" 2>&1 &
server_pid=$!
for _ in $(seq 50); do
    curl -fsI "http://127.0.0.1:$port/_headers.json" > /dev/null && break
    sleep 0.1
done

printf 'linux-bytes' > "$work/www/River-linux.tar.gz"
printf 'macos-bytes-12' > "$work/www/River-macos.zip"
printf 'windows-bytes-123' > "$work/www/River-windows.zip"

sign_release() { # version [key_file] [extra update_tool sign args...]
    local ver="$1"
    local key="${2:-$work/priv}"
    shift $(( $# >= 2 ? 2 : 1 ))
    "$tool" sign --key "$key" --version "$ver" --out "$work/www" \
        --artifact "linux-x86_64=http://127.0.0.1:$port/River-linux.tar.gz=$work/www/River-linux.tar.gz" \
        --artifact "macos-universal=http://127.0.0.1:$port/River-macos.zip=$work/www/River-macos.zip" \
        --artifact "windows-x86_64=http://127.0.0.1:$port/River-windows.zip=$work/www/River-windows.zip" \
        "$@" > /dev/null
}

set_headers() { # python expression returning dict
    python3 -I -c "import json,sys,time; now=int(time.time()); cfg=($1); json.dump(cfg, open(sys.argv[1],'w'))" "$work/www/_headers.json"
}

raw_ed25519_sign() { # priv_hex_file manifest_file sig_out
    python3 -I - "$1" "$2" "$3" <<'PY'
import subprocess, sys, tempfile
seed = bytes.fromhex(open(sys.argv[1], encoding="utf-8").read().strip())
# PKCS#8 v1 DER prefix for a 32-byte Ed25519 private seed (RFC 8410).
pkcs8 = bytes.fromhex("302e020100300506032b657004220420") + seed
manifest = open(sys.argv[2], "rb").read()
with tempfile.TemporaryDirectory() as d:
    kp = f"{d}/key.der"
    sp = f"{d}/signed"
    open(kp, "wb").write(pkcs8)
    open(sp, "wb").write(b"river-update-manifest-v1\n" + manifest)
    subprocess.run(
        ["openssl", "pkeyutl", "-sign", "-inkey", kp, "-keyform", "DER", "-rawin", "-in", sp, "-out", sys.argv[3]],
        check=True,
    )
PY
}

fails=0
code=0
run_check() { # [ENV=val ...] -- [script args...]
    local env_args=()
    while [[ $# -gt 0 && "$1" != "--" ]]; do
        env_args+=("$1")
        shift
    done
    [[ "${1:-}" == "--" ]] && shift
    set +e
    env RIVER_MANIFEST_URL="http://127.0.0.1:$port" \
        RIVER_UPDATE_PUBKEY_FILE="$work/pub" \
        RIVER_ALLOW_LOOPBACK_HTTP=1 \
        "${env_args[@]}" \
        "$script" "$@" > "$work/out.log" 2>&1
    code=$?
    set -e
}

expect_ok() { # test_name [grep_pattern]
    local name="$1"
    local pat="${2:-}"
    if [[ $code -eq 0 ]] && { [[ -z "$pat" ]] || grep -qE "$pat" "$work/out.log"; }; then
        echo "ok   $name"
    else
        echo "FAIL $name (exit $code)"
        sed 's/^/     | /' "$work/out.log"
        fails=$((fails + 1))
    fi
}

expect_fail() { # test_name expected_code grep_pattern
    local name="$1"
    local want_code="$2"
    local pat="$3"
    if [[ $code -eq "$want_code" ]] && grep -qiE "$pat" "$work/out.log"; then
        echo "ok   $name"
    else
        echo "FAIL $name (got exit $code, wanted $want_code matching /$pat/)"
        sed 's/^/     | /' "$work/out.log"
        fails=$((fails + 1))
    fi
}

# 1. Happy path: bare version, v-tag, and river-desktop-v tag.
sign_release 9.9.9
set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600"}'
run_check -- 9.9.9
expect_ok "live manifest 9.9.9 aged past max-age=600 passes" "9\\.9\\.9"

run_check -- v9.9.9
expect_ok "v-prefixed version passes" "9\\.9\\.9"

run_check -- river-desktop-v9.9.9
expect_ok "river-desktop-v tag passes" "9\\.9\\.9"

# 2. Wrong version on server.
run_check -- 9.9.10
expect_fail "wrong live version refused" 1 "9\\.9\\.9.*9\\.9\\.10|version"

# 3. Cache max-age / s-maxage / Last-Modified / Date checks.
set_headers '{"date": now, "last_modified": now - 120, "cache_control": "max-age=600"}'
run_check -- 9.9.9
expect_fail "recent Last-Modified inside max-age=600 refused" 1 "cache|max-age|480"

set_headers '{"date": now, "last_modified": now - 120, "cache_control": "public, max-age=60, s-maxage=600"}'
run_check -- 9.9.9
expect_fail "larger s-maxage=600 honored over max-age=60" 1 "cache|max-age|480"

set_headers '{"date": now, "last_modified": now - 120, "cache_control": None}'
run_check -- 9.9.9
expect_fail "missing Cache-Control defaults fail-closed to 600s" 1 "cache|max-age"

set_headers '{"date": now, "last_modified": now - 120, "cache_control": "public"}'
run_check -- 9.9.9
expect_fail "Cache-Control without max-age or no-cache/no-store defaults fail-closed to 600s" 1 "cache|max-age"

set_headers '{"date": now, "last_modified": now - 900, "cache_control": "max-age=bogus"}'
run_check -- 9.9.9
expect_fail "malformed Cache-Control max-age refused" 1 "cache-control|max-age"

set_headers '{"date": now, "omit_last_modified": True, "cache_control": "max-age=600"}'
run_check -- 9.9.9
expect_fail "missing Last-Modified refused when cache TTL > 0" 1 "last-modified"

set_headers '{"date": now, "last_modified": now - 700, "cache_control": "max-age=600", "files": {"/manifest.json.sig": {"last_modified": now - 100}}}'
run_check -- 9.9.9
expect_fail "newer Last-Modified on .sig still waits out max-age" 1 "cache|max-age"

set_headers '{"date": now - 500, "last_modified": now - 605, "cache_control": "max-age=600"}'
run_check -- 9.9.9
expect_fail "server Date only 105s past Last-Modified prevents fast local clock bypass" 1 "cache|max-age"

set_headers '{"date": now, "last_modified": now - 2, "cache_control": "no-store"}'
run_check -- 9.9.9
expect_ok "explicit Cache-Control: no-store passes without 600s wait"

# 4. Plain HTTP refused without RIVER_ALLOW_LOOPBACK_HTTP=1.
set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600"}'
run_check RIVER_ALLOW_LOOPBACK_HTTP=0 -- 9.9.9
expect_fail "plain HTTP refused when loopback override is off" 1 "https"

# 5. Signature, canonical JSON, expiry, channel, and required platforms.
python3 -I -c '
import sys
p = sys.argv[1]
raw = open(p, "rb").read().replace(b"\"9.9.9\"", b"\"9.9.8\"")
open(p, "wb").write(raw)
' "$work/www/manifest.json"
run_check -- 9.9.8
expect_fail "tampered manifest refused before JSON trust" 1 "signature|verify"

printf '{"expires_at":"%s"}' "\$(touch $work/PWNED)" > "$work/www/manifest.json"
run_check -- 9.9.9
if [[ $code -eq 1 && ! -e "$work/PWNED" ]] && grep -qiE "signature|verify" "$work/out.log"; then
    echo "ok   hostile unverified manifest runs no command"
else
    echo "FAIL hostile unverified manifest check (code=$code)"
    sed 's/^/     | /' "$work/out.log"
    fails=$((fails + 1))
fi

sign_release 9.9.9 "$work/other-priv"
run_check -- 9.9.9
expect_fail "manifest signed by wrong key refused" 1 "signature|verify"

# Signed non-canonical JSON (pretty whitespace signed by the real trusted key).
sign_release 9.9.9
python3 -I -c 'import json,sys; m=json.load(open(sys.argv[1])); open(sys.argv[1],"w").write(json.dumps(m, indent=2))' "$work/www/manifest.json"
raw_ed25519_sign "$work/priv" "$work/www/manifest.json" "$work/www/manifest.json.sig"
run_check -- 9.9.9
expect_fail "signed non-canonical JSON refused" 1 "canonical"

# Expired manifest signed by the real key.
now_s="$(date +%s)"
sign_release 9.9.9 "$work/priv" --released-at "$((now_s - 40 * 86400))" --expires-in-days 30
run_check -- 9.9.9
expect_fail "expired manifest refused" 1 "expired"

# Wrong channel signed by the real key.
sign_release 9.9.9 "$work/priv" --channel beta
run_check -- 9.9.9
expect_fail "wrong channel refused" 1 "channel"

# Missing one of the three desktop platforms, signed by the real key.
"$tool" sign --key "$work/priv" --version 9.9.9 --out "$work/www" \
    --artifact "linux-x86_64=http://127.0.0.1:$port/River-linux.tar.gz=$work/www/River-linux.tar.gz" \
    --artifact "windows-x86_64=http://127.0.0.1:$port/River-windows.zip=$work/www/River-windows.zip" > /dev/null
run_check -- 9.9.9
expect_fail "manifest missing macos-universal refused" 1 "macos-universal"

# 6. Artifact HEAD checks: 404 (draft release), wrong Content-Length, allowed & disallowed redirects.
sign_release 9.9.9
set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600", "status": {"/River-windows.zip": 404}}'
run_check -- 9.9.9
expect_fail "unpublished 404 artifact refused" 1 "windows-x86_64.*404|404.*windows-x86_64"

set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600", "files": {"/River-macos.zip": {"content_length": 999999}}}'
run_check -- 9.9.9
expect_fail "mismatched artifact Content-Length refused" 1 "macos-universal.*size|content-length"

cp "$work/www/River-linux.tar.gz" "$work/www/River-linux-real.tar.gz"
set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600", "redirects": {"/River-linux.tar.gz": "/River-linux-real.tar.gz"}}'
run_check -- 9.9.9
expect_ok "same-origin artifact redirect passes"

set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600", "redirects": {"/River-linux.tar.gz": "https://evil.example/River-linux.tar.gz"}}'
run_check -- 9.9.9
expect_fail "cross-origin redirect to non-allowlisted host refused" 1 "redirect"

# 7. --wait mode: recovers across old version + transient .sig skew + cache wait, and times out cleanly.
sign_release 9.9.8
set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600"}'
run_check -- --wait --interval 1 --timeout 1 9.9.9
expect_fail "--wait times out when live manifest stays on older version" 1 "9\\.9\\.8|timed out"

cp "$work/www/manifest.json.sig" "$work/old.sig"
(
    sleep 0.3
    # Simulate CDN rollover: new manifest.json arrives while old .sig is still cached.
    sign_release 9.9.9
    cp "$work/www/manifest.json.sig" "$work/new.sig"
    cp "$work/old.sig" "$work/www/manifest.json.sig"
    set_headers '{"last_modified": now, "cache_control": "max-age=3"}'
    sleep 1.1
    cp "$work/new.sig" "$work/www/manifest.json.sig"
) &
bg_pid=$!
run_check -- --wait --interval 1 --timeout 15 9.9.9
wait "$bg_pid"
bg_pid=""
expect_ok "--wait succeeds after transient .sig skew and cache max-age countdown" "signature did not verify"
expect_ok "--wait waited out remaining CDN cache max-age before succeeding" "CDN cache max-age=3s" 

# 8. CLI & pubkey validation fail fast with exit 2 even when --wait is passed.
run_check -- --wait --timeout 30 01.2.3
expect_fail "leading-zero version fails fast with exit 2" 2 "version"

run_check -- --wait --timeout 30 1.2.3-rc1
expect_fail "prerelease suffix version fails fast with exit 2" 2 "version"

printf '%064d\n' 0 > "$work/zero-pub"
run_check RIVER_UPDATE_PUBKEY_FILE="$work/zero-pub" -- --wait --timeout 30 9.9.9
expect_fail "all-zero placeholder pubkey fails fast with exit 2" 2 "placeholder|pubkey"

if [[ $fails -eq 0 ]]; then
    echo "check-update-manifest CI: PASS"
else
    echo "check-update-manifest CI: $fails FAILED"
    exit 1
fi
