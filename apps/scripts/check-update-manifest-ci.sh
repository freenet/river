#!/usr/bin/env bash
# CI for scripts/check-update-manifest.sh, run from `apps/`:
#
#   scripts/check-update-manifest-ci.sh
#
# Runs the release-announcement manifest check against a local HTTP server standing in for
# freenet.org and GitHub release downloads, with a throwaway signing key. Nothing reaches the
# network. It checks that the script:
#   - passes only when the live manifest verifies under the update keys (.sigset and .sig), is canonical JSON for
#     the expected channel and version, is not expired, lists all three desktop platforms with
#     reachable artifacts of the declared byte size, and has aged past its HTTP Cache-Control
#     max-age / s-maxage (+ stale-while-revalidate) window since Last-Modified on both
#     manifest.json and manifest.json.sig;
#   - accepts bare versions (1.2.3), v-prefixed tags (v1.2.3), and desktop tags
#     (river-desktop-v1.2.3), while failing fast (exit 2, even under --wait) on malformed
#     versions, unsupported openssl, invalid env config, or a placeholder/small-order/malformed
#     pubkey file;
#   - defaults missing Cache-Control to 600s and honors explicit no-store/no-cache, while failing
#     closed on missing/future Last-Modified, mismatched Last-Modified across .json and .sig, fast
#     local clock vs server Date, wrong version, expired or future-dated manifest, wrong channel,
#     trailing-newline fields, non-canonical signed JSON, tampered/unverified manifest, missing
#     platform, 404 draft asset, wrong or conflicting Content-Length, disallowed redirect, or
#     plain HTTP;
#   - under --wait, deterministically recovers across transient connection resets, an older live
#     version (anchoring the cache window to at least the last poll that still saw the old
#     version), and a transient .json/.sig deploy skew until the new pair is live and past
#     max-age, and exits nonzero on timeout.
set -euo pipefail
cd "$(dirname "$0")/.."

work="$(mktemp -d)"
server_pid=""
cleanup() {
    if [[ -n "$server_pid" ]]; then kill "$server_pid" 2>/dev/null || true; fi
    rm -rf "$work"
}
trap cleanup EXIT

CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export CARGO_TARGET_DIR
cargo build --locked -p river-desktop --example update_tool
tool="$CARGO_TARGET_DIR/debug/examples/update_tool"
. scripts/test-update-keys.sh
make_update_keys "$tool" "$work/keys"
make_update_keys "$tool" "$work/other-keys"
script="$PWD/scripts/check-update-manifest.sh"

mkdir -p "$work/www" "$work/stage"
cat > "$work/server.py" <<'PY'
import email.utils
import http.server
import json
import os
import sys
import threading
import time

root = sys.argv[1]
port_file = sys.argv[2]
cfg_path = os.path.join(root, "_headers.json")
state_lock = threading.Lock()
state = {"manifest_gets": 0, "dropped": 0}


def fmt_date(ts):
    return email.utils.formatdate(int(ts), usegmt=True)


class Server(http.server.ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _begin(self, code):
        self.send_response_only(code)
        self.send_header("Server", "river-manifest-ci/1")

    def _serve(self, send_body):
        with open(cfg_path, "r", encoding="utf-8") as f:
            cfg = json.load(f)
        path = self.path.split("?", 1)[0]

        with state_lock:
            if cfg.get("reset_token") != state.get("reset_token"):
                state["reset_token"] = cfg.get("reset_token")
                state["manifest_gets"] = 0
                state["dropped"] = 0

            drop_count = int(cfg.get("drop_first", 0))
            if state["dropped"] < drop_count and path == "/manifest.json":
                state["dropped"] += 1
                # Simulate abrupt CDN/origin disconnect mid-response (RemoteDisconnected).
                self.close_connection = True
                try:
                    self.connection.shutdown(2)
                except OSError:
                    pass
                return

            if send_body and path == "/manifest.json":
                state["manifest_gets"] += 1
            poll_num = state["manifest_gets"]

            phases = cfg.get("phases") or []
            active_cfg = cfg
            for ph in phases:
                max_poll = ph.get("up_to_poll")
                if max_poll is None or poll_num <= int(max_poll):
                    active_cfg = dict(cfg)
                    active_cfg.update(ph)
                    break

        redirects = active_cfg.get("redirects", {})
        if path in redirects:
            target = redirects[path]
            self._begin(302)
            self.send_header("Date", fmt_date(active_cfg.get("date", time.time())))
            self.send_header("Location", target)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        status_overrides = active_cfg.get("status", {})
        if path in status_overrides:
            code = int(status_overrides[path])
            self._begin(code)
            self.send_header("Date", fmt_date(active_cfg.get("date", time.time())))
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        alt_files = active_cfg.get("serve_from", {})
        rel = alt_files.get(path, path.lstrip("/"))
        fs_path = os.path.join(root, rel) if not os.path.isabs(rel) else rel
        if not os.path.isfile(fs_path):
            self._begin(404)
            self.send_header("Date", fmt_date(active_cfg.get("date", time.time())))
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        with open(fs_path, "rb") as f:
            data = f.read()

        now_ts = active_cfg.get("date", time.time())
        per_file = active_cfg.get("files", {}).get(path, {})
        self._begin(200)
        if not per_file.get("omit_date", active_cfg.get("omit_date", False)):
            self.send_header("Date", fmt_date(per_file.get("date", now_ts)))
        if not per_file.get("omit_last_modified", active_cfg.get("omit_last_modified", False)):
            lm = per_file.get("last_modified", active_cfg.get("last_modified", now_ts - 700))
            self.send_header("Last-Modified", fmt_date(lm))
        cc = per_file.get("cache_control", active_cfg.get("cache_control", "max-age=600"))
        if cc is not None:
            self.send_header("Cache-Control", cc)
        age = per_file.get("age", active_cfg.get("age"))
        if age is not None:
            self.send_header("Age", str(age))
        extra_cl = per_file.get("extra_content_length")
        cl = per_file.get("content_length", len(data))
        if cl is not None:
            self.send_header("Content-Length", str(cl))
        if extra_cl is not None:
            self.send_header("Content-Length", str(extra_cl))
        self.end_headers()
        if send_body:
            drip_ms = per_file.get("drip_delay_ms", active_cfg.get("drip_delay_ms"))
            if drip_ms:
                drip_limit = int(per_file.get("drip_max_bytes", active_cfg.get("drip_max_bytes", len(data))))
                for b in data[:drip_limit]:
                    try:
                        self.wfile.write(bytes([b]))
                        self.wfile.flush()
                    except OSError:
                        return
                    time.sleep(float(drip_ms) / 1000.0)
            else:
                self.wfile.write(data)

    def do_GET(self):
        self._serve(True)

    def do_HEAD(self):
        self._serve(False)


httpd = Server(("127.0.0.1", 0), Handler)
bound_port = httpd.server_address[1]
tmp_port = port_file + ".tmp"
with open(tmp_port, "w", encoding="utf-8") as pf:
    pf.write(f"{bound_port}\n")
os.replace(tmp_port, port_file)
httpd.serve_forever()
PY

echo '{}' > "$work/www/_headers.json"
python3 -I -u "$work/server.py" "$work/www" "$work/server.port" > "$work/http.log" 2>&1 &
server_pid=$!
port=""
server_ready=0
for _ in $(seq 50); do
    if [[ -s "$work/server.port" ]]; then
        port="$(tr -d '\r\n' < "$work/server.port")"
        if [[ -n "$port" ]] && curl -fsI "http://127.0.0.1:$port/_headers.json" > /dev/null 2>&1; then
            server_ready=1
            break
        fi
    fi
    sleep 0.1
done
if [[ "$server_ready" -ne 1 ]]; then
    echo "local test HTTP server failed to become ready" >&2
    cat "$work/http.log" >&2 || true
    exit 2
fi

printf 'linux-bytes' > "$work/www/River-linux.tar.gz"
printf 'macos-bytes-12' > "$work/www/River-macos.zip"
printf 'windows-bytes-123' > "$work/www/River-windows.zip"

sign_release_into() { # out_dir version [keys_dir] [extra update_tool sign args...]
    local out_dir="$1"
    local ver="$2"
    local keys="${3:-$work/keys}"
    shift $(( $# >= 3 ? 3 : 2 ))
    mkdir -p "$out_dir"
    "$tool" sign --key "$keys/priv" --pq-seed "$keys/pq" --keyset "$keys/keyset" --version "$ver" --out "$out_dir" \
        --artifact "linux-x86_64=http://127.0.0.1:$port/River-linux.tar.gz=$work/www/River-linux.tar.gz" \
        --artifact "macos-universal=http://127.0.0.1:$port/River-macos.zip=$work/www/River-macos.zip" \
        --artifact "windows-x86_64=http://127.0.0.1:$port/River-windows.zip=$work/www/River-windows.zip" \
        "$@" > /dev/null
}

sign_release() { # version [keys_dir] [extra update_tool sign args...]
    sign_release_into "$work/stage" "$@"
    mv -f "$work/stage/manifest.json" "$work/www/manifest.json"
    mv -f "$work/stage/manifest.json.sig" "$work/www/manifest.json.sig"
    mv -f "$work/stage/manifest.json.sigset" "$work/www/manifest.json.sigset"
}

reset_seq=0
set_headers() { # python expression returning dict (atomic replace)
    reset_seq=$((reset_seq + 1))
    python3 -I -c '
import json, os, sys, time
now = int(time.time())
cfg = eval(sys.argv[2], {"now": now})
cfg.setdefault("reset_token", int(sys.argv[3]))
dst = sys.argv[1]
tmp = dst + ".tmp"
with open(tmp, "w", encoding="utf-8") as f:
    json.dump(cfg, f)
os.replace(tmp, dst)
' "$work/www/_headers.json" "$1" "$reset_seq"
}

raw_ed25519_sign() { # priv_hex_file manifest_file sig_out
    python3 -I - "$1" "$2" "$3" <<'PY'
import os, subprocess, sys, tempfile
seed = bytes.fromhex(open(sys.argv[1], encoding="utf-8").read().strip())
# PKCS#8 v1 DER prefix for a 32-byte Ed25519 private seed (RFC 8410).
pkcs8 = bytes.fromhex("302e020100300506032b657004220420") + seed
manifest = open(sys.argv[2], "rb").read()
tmp_out = sys.argv[3] + ".tmp"
with tempfile.TemporaryDirectory() as d:
    kp = f"{d}/key.der"
    sp = f"{d}/signed"
    open(kp, "wb").write(pkcs8)
    open(sp, "wb").write(b"river-update-manifest-v1\n" + manifest)
    subprocess.run(
        ["openssl", "pkeyutl", "-sign", "-inkey", kp, "-keyform", "DER", "-rawin", "-in", sp, "-out", tmp_out],
        check=True,
    )
os.replace(tmp_out, sys.argv[3])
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
        RIVER_UPDATE_PUBKEY_FILE="$work/keys/pub" \
        RIVER_UPDATE_KEYSET_FILE="$work/keys/keyset" \
        RIVER_UPDATE_RECOVERY_KEYSET_FILE="$work/keys/recovery-keyset" \
        RIVER_UPDATE_TOOL="$tool" \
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

# 2. Wrong version on server (older and newer).
run_check -- 9.9.10
expect_fail "older live version refused" 1 "9\\.9\\.9.*9\\.9\\.10|version"

run_check -- 9.9.8
expect_fail "newer live version refused with clear message" 1 "9\\.9\\.9.*newer.*9\\.9\\.8"

# 3. Cache max-age / s-maxage / stale-while-revalidate / Last-Modified / Date checks.
set_headers '{"date": now, "last_modified": now - 120, "cache_control": "max-age=600"}'
run_check -- 9.9.9
expect_fail "recent Last-Modified inside max-age=600 refused" 1 "cache|max-age|480"

set_headers '{"date": now, "last_modified": now - 120, "cache_control": "public, max-age=60, s-maxage=600"}'
run_check -- 9.9.9
expect_fail "larger s-maxage=600 honored over max-age=60" 1 "cache|max-age|480"

set_headers '{"date": now, "last_modified": now - 120, "cache_control": "max-age=60, stale-while-revalidate=540"}'
run_check -- 9.9.9
expect_fail "stale-while-revalidate extends effective cache window" 1 "cache|max-age|480"

set_headers '{"date": now, "last_modified": now - 120, "cache_control": "ext=\"a, no-store, b\""}'
run_check -- 9.9.9
expect_fail "quoted comma inside Cache-Control extension does not spoof no-store" 1 "cache|max-age|480"

set_headers '{"date": now, "last_modified": now - 120, "cache_control": None}'
run_check -- 9.9.9
expect_fail "missing Cache-Control defaults fail-closed to 600s" 1 "cache|max-age"

set_headers '{"date": now, "last_modified": now - 120, "cache_control": "public"}'
run_check -- 9.9.9
expect_fail "Cache-Control without max-age or no-cache/no-store defaults fail-closed to 600s" 1 "cache|max-age"

set_headers '{"date": now, "last_modified": now - 900, "cache_control": "max-age=bogus"}'
run_check -- 9.9.9
expect_fail "malformed Cache-Control max-age refused" 1 "cache-control|max-age"

set_headers '{"date": now, "last_modified": now - 900, "cache_control": "no-store, ext=\"unclosed, max-age=3600"}'
run_check -- 9.9.9
expect_fail "unclosed quote in Cache-Control header refused" 1 "malformed Cache-Control"

set_headers '{"date": now, "omit_last_modified": True, "cache_control": "max-age=600"}'
run_check -- 9.9.9
expect_fail "missing Last-Modified refused when cache TTL > 0" 1 "last-modified"

set_headers '{"omit_date": True, "last_modified": now - 900, "cache_control": "max-age=600"}'
run_check -- 9.9.9
expect_fail "missing Date header refused when cache TTL > 0" 1 "missing Date"

set_headers '{"date": now, "last_modified": now + 3600, "cache_control": "max-age=600"}'
run_check -- 9.9.9
expect_fail "Last-Modified ahead of reference clock refused" 1 "ahead of reference clock"

set_headers '{"date": now, "last_modified": now - 700, "cache_control": "max-age=600", "files": {"/manifest.json.sig": {"last_modified": now - 100}}}'
run_check -- 9.9.9
expect_fail "newer Last-Modified on .sig still waits out max-age" 1 "cache|max-age"

set_headers '{"date": now, "last_modified": now - 700, "cache_control": "max-age=600", "files": {"/manifest.json.sigset": {"last_modified": now - 100}}}'
run_check -- 9.9.9
expect_fail "newer Last-Modified on .sigset still waits out max-age" 1 "cache|max-age"

set_headers '{"date": now - 500, "last_modified": now - 605, "cache_control": "max-age=600"}'
run_check -- 9.9.9
expect_fail "server Date only 105s past Last-Modified prevents fast local clock bypass" 1 "cache|max-age"

set_headers '{"date": now, "last_modified": now - 2, "cache_control": "no-store"}'
run_check -- 9.9.9
expect_ok "explicit Cache-Control: no-store passes without 600s wait"

# 4. Plain HTTP or invalid channel env refused fast (exit 2) without RIVER_ALLOW_LOOPBACK_HTTP=1.
set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600"}'
run_check RIVER_ALLOW_LOOPBACK_HTTP=0 -- --wait --timeout 10 9.9.9
expect_fail "plain HTTP manifest base refused fast with exit 2" 2 "https"

run_check RIVER_UPDATE_CHANNEL="BAD_CHANNEL" -- --wait --timeout 10 9.9.9
expect_fail "malformed RIVER_UPDATE_CHANNEL refused fast with exit 2" 2 "channel"

# 5. Signature, canonical JSON, trailing-newline fields, expiry, future skew, channel, platforms.
python3 -I -c '
import os, sys
p = sys.argv[1]
raw = open(p, "rb").read().replace(b"\"9.9.9\"", b"\"9.9.8\"")
tmp = p + ".tmp"
open(tmp, "wb").write(raw)
os.replace(tmp, p)
' "$work/www/manifest.json"
run_check -- 9.9.8
expect_fail "tampered manifest refused before JSON trust" 1 "signature|verify"

printf '{"expires_at":"%s"}' "\$(touch $work/PWNED)" > "$work/www/manifest.json.tmp"
mv -f "$work/www/manifest.json.tmp" "$work/www/manifest.json"
run_check -- 9.9.9
if [[ $code -eq 1 && ! -e "$work/PWNED" ]] && grep -qiE "signature|verify" "$work/out.log"; then
    echo "ok   hostile unverified manifest runs no command"
else
    echo "FAIL hostile unverified manifest check (code=$code)"
    sed 's/^/     | /' "$work/out.log"
    fails=$((fails + 1))
fi

sign_release 9.9.9 "$work/other-keys"
run_check -- 9.9.9
expect_fail "manifest signed by wrong key refused" 1 "signature|verify"

# The older signature is right and the signature set is another release's, altered or missing.
sign_release 9.9.9 "$work/other-keys"
cp "$work/www/manifest.json.sigset" "$work/other.sigset"
sign_release 9.9.9
cp "$work/other.sigset" "$work/www/manifest.json.sigset"
run_check -- 9.9.9
expect_fail "signature set by other keys refused although .sig verifies" 1 "sigset did not verify"
rm "$work/www/manifest.json.sigset"
run_check -- 9.9.9
expect_fail "missing signature set refused although .sig verifies" 1 "manifest.json.sigset.*404"
sign_release 9.9.9
run_check RIVER_UPDATE_KEYSET_FILE=/dev/null -- --wait --timeout 30 9.9.9
expect_fail "unusable key set file fails fast with exit 2" 2 "invalid key set"

# Signed non-canonical JSON (pretty whitespace signed by the real trusted key).
sign_release 9.9.9
python3 -I -c '
import json, os, sys
p = sys.argv[1]
m = json.load(open(p, encoding="utf-8"))
tmp = p + ".tmp"
open(tmp, "w", encoding="utf-8").write(json.dumps(m, indent=2))
os.replace(tmp, p)
' "$work/www/manifest.json"
raw_ed25519_sign "$work/keys/priv" "$work/www/manifest.json" "$work/www/manifest.json.sig"
run_check -- 9.9.9
expect_fail "signed non-canonical JSON refused" 1 "canonical"

# Signed canonical JSON with trailing newline inside version and min_supported (must match manifest.rs refusal).
sign_release 9.9.9
python3 -I -c '
import json, os, sys
p = sys.argv[1]
m = json.load(open(p, encoding="utf-8"))
m["version"] = "9.9.9\n"
tmp = p + ".tmp"
open(tmp, "wb").write(json.dumps(m, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))
os.replace(tmp, p)
' "$work/www/manifest.json"
raw_ed25519_sign "$work/keys/priv" "$work/www/manifest.json" "$work/www/manifest.json.sig"
run_check -- 9.9.9
expect_fail "trailing newline in manifest version field refused" 1 "malformed version"

sign_release 9.9.9
python3 -I -c '
import json, os, sys
p = sys.argv[1]
m = json.load(open(p, encoding="utf-8"))
m["min_supported"] = "0.0.0\n"
tmp = p + ".tmp"
open(tmp, "wb").write(json.dumps(m, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))
os.replace(tmp, p)
' "$work/www/manifest.json"
raw_ed25519_sign "$work/keys/priv" "$work/www/manifest.json" "$work/www/manifest.json.sig"
run_check -- 9.9.9
expect_fail "trailing newline in manifest min_supported field refused" 1 "malformed version"

# Expired manifest signed by the real key.
now_s="$(date +%s)"
sign_release 9.9.9 "$work/keys" --released-at "$((now_s - 40 * 86400))" --expires-in-days 30
run_check -- 9.9.9
expect_fail "expired manifest refused" 1 "expired"

# Future-dated manifest (>24h ahead) signed by the real key.
sign_release 9.9.9 "$work/keys" --released-at "$((now_s + 2 * 86400))"
run_check -- 9.9.9
expect_fail "future released_at (>24h) refused" 1 "future"

# Wrong channel signed by the real key.
sign_release 9.9.9 "$work/keys" --channel beta
run_check -- 9.9.9
expect_fail "wrong channel refused" 1 "channel"

# Missing one of the three desktop platforms, signed by the real key.
"$tool" sign --key "$work/keys/priv" --pq-seed "$work/keys/pq" --keyset "$work/keys/keyset" --version 9.9.9 --out "$work/stage" \
    --artifact "linux-x86_64=http://127.0.0.1:$port/River-linux.tar.gz=$work/www/River-linux.tar.gz" \
    --artifact "windows-x86_64=http://127.0.0.1:$port/River-windows.zip=$work/www/River-windows.zip" > /dev/null
mv -f "$work/stage/manifest.json" "$work/www/manifest.json"
mv -f "$work/stage/manifest.json.sig" "$work/www/manifest.json.sig"
mv -f "$work/stage/manifest.json.sigset" "$work/www/manifest.json.sigset"
run_check -- 9.9.9
expect_fail "manifest missing macos-universal refused" 1 "macos-universal"

# 6. Artifact HEAD checks: 404 (draft release) caught even before cache max-age expires,
#    wrong Content-Length, conflicting duplicate Content-Length, allowed & disallowed redirects,
#    plus direct unit coverage of production GitHub redirect rules.
sign_release 9.9.9
set_headers '{"date": now, "last_modified": now - 10, "cache_control": "max-age=600", "status": {"/River-windows.zip": 404}}'
run_check -- 9.9.9
expect_fail "unpublished 404 artifact reported before waiting out cache max-age" 1 "windows-x86_64.*404|404.*windows-x86_64"

set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600", "files": {"/River-macos.zip": {"content_length": 999999}}}'
run_check -- 9.9.9
expect_fail "mismatched artifact Content-Length refused" 1 "macos-universal.*size|content-length"

set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600", "files": {"/River-macos.zip": {"extra_content_length": 999999}}}'
run_check -- 9.9.9
expect_fail "conflicting duplicate Content-Length headers refused" 1 "content-length"

cp "$work/www/River-linux.tar.gz" "$work/www/River-linux-real.tar.gz"
set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600", "redirects": {"/River-linux.tar.gz": "/River-linux-real.tar.gz"}}'
run_check -- 9.9.9
expect_ok "same-origin artifact redirect passes"

set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600", "redirects": {"/River-linux.tar.gz": "https://evil.example/River-linux.tar.gz"}}'
run_check -- 9.9.9
expect_fail "cross-origin redirect to non-allowlisted host refused" 1 "redirect"

# Direct table test on check-update-manifest.sh's embedded URL/redirect rules (catches mutations to
# github.com -> release-assets.githubusercontent.com allowlist without hitting the network).
if python3 -I - "$script" <<'PY' > "$work/out.log" 2>&1
import sys

src = open(sys.argv[1], encoding="utf-8").read()
marker = "<<'PY'\n"
start = src.index(marker) + len(marker)
end = src.rindex("\nPY\n")
py_code = src[start:end]

ns = {"__name__": "gate_unit_test"}
sys.argv = [
    "gate",
    "https://freenet.org/river/update/stable",
    "11" * 32,
    "test-pub",
    "stable",
    "1.0.0",
    "0",
    "0",
    "30",
    "5",
    "update_tool",
    "keyset",
    "recovery-keyset",
]
exec(compile(py_code, "check-update-manifest.py", "exec"), ns)
parse_origin = ns["parse_origin"]
redirect_allowed = ns["redirect_allowed"]
CheckFailure = ns["CheckFailure"]

gh = parse_origin("https://github.com/freenet/river/releases/download/river-desktop-v1.0.0/a.zip")
for asset_host in (
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
):
    dst = parse_origin(f"https://{asset_host}/blob")
    assert redirect_allowed(gh, dst), f"expected github.com -> {asset_host} allowed"

gl = parse_origin("https://gitlab.com/freenet/river/releases/download/v1.0.0/a.zip")
assert not redirect_allowed(gl, parse_origin("https://release-assets.githubusercontent.com/blob")), (
    "non-github.com host must not redirect to githubusercontent"
)
assert not redirect_allowed(gh, (False, "release-assets.githubusercontent.com", 80)), (
    "HTTPS -> HTTP downgrade must be refused"
)
assert not redirect_allowed(gh, (True, "release-assets.githubusercontent.com", 8443)), (
    "non-443 asset port must be refused"
)

for bad_url in (
    "http://github.com/a",
    "https://user@github.com/a",
    "https://[::1]/a",
    "https://github.com:99999/a",
    "ftp://github.com/a",
    "https://github.com/a\n",
):
    try:
        parse_origin(bad_url)
    except CheckFailure:
        pass
    else:
        raise AssertionError(f"expected parse_origin to reject {bad_url!r}")

for disallowed_gh_host in (
    "raw.githubusercontent.com",
    "gist.githubusercontent.com",
    "avatars.githubusercontent.com",
    "codeload.github.com",
):
    dst = parse_origin(f"https://{disallowed_gh_host}/blob")
    assert not redirect_allowed(gh, dst), f"expected github.com -> {disallowed_gh_host} refused"

parse_content_length = ns["parse_content_length"]

class FakeHeaders:
    def __init__(self, vals):
        self._vals = vals
    def get_all(self, _name):
        return self._vals

assert parse_content_length(FakeHeaders([]), "lbl", required=False) is None
assert parse_content_length(FakeHeaders(["14", "14"]), "lbl", required=True) == 14
assert parse_content_length(FakeHeaders(["14, 14"]), "lbl", required=True) == 14

for bad_cl in (
    ["14", "999"],
    ["14, 999"],
    [""],
    ["   "],
    ["14, , 14"],
    ["14,"],
    [",14"],
):
    try:
        parse_content_length(FakeHeaders(bad_cl), "lbl", required=False)
    except CheckFailure:
        pass
    else:
        raise AssertionError(f"expected parse_content_length to reject {bad_cl!r}")
print("url/redirect and Content-Length table checks passed")
PY
then
    code=0
else
    code=1
fi
expect_ok "production github.com -> githubusercontent redirect allowlist & Content-Length unit checks"

# 7. --wait mode:
#    a) times out cleanly on older live version while preserving the actual failure reason;
#    b) fails fast immediately when verified live manifest is already newer than requested;
#    c) aborts slow-drip body trickle promptly at --timeout deadline;
#    d) recovers from abrupt mid-request disconnect (RemoteDisconnected);
#    e) deterministically handles old version (even with RFC 9111 stale Date + Age) -> transient
#       .sig skew -> cache max-age countdown anchored to the latest pre-rollover poll;
#    f) deterministically anchors cache max-age countdown when --wait starts mid-rollover on .sig skew.
sign_release 9.9.8
set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600"}'
run_check -- --wait --interval 1 --timeout 1 9.9.9
expect_fail "--wait times out preserving actual older-version failure reason" 1 "timed out.*9\\.9\\.8"

sign_release 9.9.9
set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600"}'
set +e
timeout 5 env RIVER_MANIFEST_URL="http://127.0.0.1:$port" \
    RIVER_UPDATE_PUBKEY_FILE="$work/keys/pub" \
        RIVER_UPDATE_KEYSET_FILE="$work/keys/keyset" \
        RIVER_UPDATE_RECOVERY_KEYSET_FILE="$work/keys/recovery-keyset" \
        RIVER_UPDATE_TOOL="$tool" \
    RIVER_ALLOW_LOOPBACK_HTTP=1 \
    "$script" --wait --interval 5 --timeout 30 9.9.8 > "$work/out.log" 2>&1
code=$?
set -e
expect_fail "--wait fails fast when verified live manifest is already newer" 1 "already newer than requested 9\\.9\\.8"

set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600", "files": {"/manifest.json": {"drip_delay_ms": 150, "drip_max_bytes": 45}}}'
set +e
timeout 5 env RIVER_MANIFEST_URL="http://127.0.0.1:$port" \
    RIVER_UPDATE_PUBKEY_FILE="$work/keys/pub" \
        RIVER_UPDATE_KEYSET_FILE="$work/keys/keyset" \
        RIVER_UPDATE_RECOVERY_KEYSET_FILE="$work/keys/recovery-keyset" \
        RIVER_UPDATE_TOOL="$tool" \
    RIVER_ALLOW_LOOPBACK_HTTP=1 \
    "$script" --wait --interval 1 --timeout 2 9.9.9 > "$work/out.log" 2>&1
code=$?
set -e
expect_fail "--wait aborts slow-drip body trickle at deadline" 1 "timed out"

set_headers '{"date": now, "last_modified": now - 605, "cache_control": "max-age=600", "drop_first": 1}'
run_check -- --wait --interval 1 --timeout 10 9.9.9
expect_ok "--wait recovers cleanly from transient server disconnect" "9\\.9\\.9"

sign_release_into "$work/www/v998" 9.9.8
sign_release_into "$work/www/v999" 9.9.9
# Explicit server Date per poll makes Poll 3's elapsed math 100% deterministic (zero fractional-second
# race): Poll 1 serves 9.9.8 with stale RFC 9111 Date=now-300 + Age=300; Poll 2 serves 9.9.9 JSON with
# 9.9.8 .sig at Date=now+1 (advancing anchor to now+1); Poll 3 serves coherent 9.9.9 at Date=now+2
# with Last-Modified=now-20 and max-age=4 (so elapsed is deterministically (now+2)-(now+1)=1s, 3s remaining);
# Poll 4+ serves live Date so the 4s cache window completes naturally.
set_headers '{
    "phases": [
        {
            "up_to_poll": 1,
            "date": now - 300,
            "age": 300,
            "last_modified": now - 605,
            "cache_control": "max-age=600",
            "serve_from": {
                "/manifest.json": "v998/manifest.json",
                "/manifest.json.sig": "v998/manifest.json.sig",
                "/manifest.json.sigset": "v998/manifest.json.sigset"
            }
        },
        {
            "up_to_poll": 2,
            "date": now + 1,
            "last_modified": now - 20,
            "cache_control": "max-age=4",
            "serve_from": {
                "/manifest.json": "v999/manifest.json",
                "/manifest.json.sig": "v998/manifest.json.sig",
                "/manifest.json.sigset": "v998/manifest.json.sigset"
            }
        },
        {
            "up_to_poll": 3,
            "date": now + 2,
            "last_modified": now - 20,
            "cache_control": "max-age=4",
            "serve_from": {
                "/manifest.json": "v999/manifest.json",
                "/manifest.json.sig": "v999/manifest.json.sig",
                "/manifest.json.sigset": "v999/manifest.json.sigset"
            }
        },
        {
            "up_to_poll": None,
            "last_modified": now - 20,
            "cache_control": "max-age=4",
            "serve_from": {
                "/manifest.json": "v999/manifest.json",
                "/manifest.json.sig": "v999/manifest.json.sig",
                "/manifest.json.sigset": "v999/manifest.json.sigset"
            }
        }
    ]
}'
run_check -- --wait --interval 1 --timeout 20 9.9.9
expect_ok "--wait succeeds after deterministic .sig skew" "signature did not verify"
expect_ok "--wait anchors cache countdown to latest pre-rollover poll past earlier build Last-Modified" "CDN cache max-age=4s has 3s remaining \\(elapsed 1s"

# Starting --wait mid-rollover directly on .json/.sig skew (without ever seeing 9.9.8) must also anchor.
set_headers '{
    "phases": [
        {
            "up_to_poll": 1,
            "date": now,
            "last_modified": now - 20,
            "cache_control": "max-age=3",
            "serve_from": {
                "/manifest.json": "v999/manifest.json",
                "/manifest.json.sig": "v998/manifest.json.sig",
                "/manifest.json.sigset": "v998/manifest.json.sigset"
            }
        },
        {
            "up_to_poll": 2,
            "date": now + 1,
            "last_modified": now - 20,
            "cache_control": "max-age=3",
            "serve_from": {
                "/manifest.json": "v999/manifest.json",
                "/manifest.json.sig": "v999/manifest.json.sig",
                "/manifest.json.sigset": "v999/manifest.json.sigset"
            }
        },
        {
            "up_to_poll": None,
            "last_modified": now - 20,
            "cache_control": "max-age=3",
            "serve_from": {
                "/manifest.json": "v999/manifest.json",
                "/manifest.json.sig": "v999/manifest.json.sig",
                "/manifest.json.sigset": "v999/manifest.json.sigset"
            }
        }
    ]
}'
run_check -- --wait --interval 1 --timeout 20 9.9.9
expect_ok "--wait started mid-rollover on .sig skew anchors cache countdown" "CDN cache max-age=3s has 2s remaining \\(elapsed 1s"

# 8. CLI, pubkey (placeholder + small-order points), and openssl preflight fail fast with exit 2
#    even when --wait is passed.
run_check -- --wait --timeout 30 01.2.3
expect_fail "leading-zero version fails fast with exit 2" 2 "version"

run_check -- --wait --timeout 30 1.2.3-rc1
expect_fail "prerelease suffix version fails fast with exit 2" 2 "version"

printf '%064d\n' 0 > "$work/zero-pub"
run_check RIVER_UPDATE_PUBKEY_FILE="$work/zero-pub" -- --wait --timeout 30 9.9.9
expect_fail "all-zero placeholder pubkey fails fast with exit 2" 2 "placeholder|small-order|pubkey"

printf '01%062d\n' 0 > "$work/identity-pub"
run_check RIVER_UPDATE_PUBKEY_FILE="$work/identity-pub" -- --wait --timeout 30 9.9.9
expect_fail "small-order Ed25519 identity pubkey fails fast with exit 2" 2 "small-order|pubkey"

printf '02%062d\n' 0 > "$work/offcurve-pub"
run_check RIVER_UPDATE_PUBKEY_FILE="$work/offcurve-pub" -- --wait --timeout 3 9.9.9
expect_fail "off-curve Ed25519 pubkey fails fast with exit 2" 2 "curve|pubkey"

mkdir -p "$work/fakebin"
cat > "$work/fakebin/openssl" <<'FAKE'
#!/usr/bin/env bash
echo "fake LibreSSL: -rawin unsupported" >&2
exit 1
FAKE
chmod +x "$work/fakebin/openssl"
run_check PATH="$work/fakebin:$PATH" -- --wait --timeout 5 9.9.9
expect_fail "unsupported openssl fails preflight immediately with exit 2" 2 "openssl"

if [[ $fails -eq 0 ]]; then
    echo "check-update-manifest CI: PASS"
else
    echo "check-update-manifest CI: $fails FAILED"
    exit 1
fi
