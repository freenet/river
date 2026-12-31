#!/usr/bin/env bash
# Check that River desktop's live signed update manifest offers <version> and has aged past its
# CDN Cache-Control window so every installed copy can see the update.
#
# Usage:
#   apps/scripts/check-update-manifest.sh [--wait] [--timeout <secs>] [--interval <secs>] <version>
#
# <version> may be MAJOR.MINOR.PATCH, vMAJOR.MINOR.PATCH, or river-desktop-vMAJOR.MINOR.PATCH.
#
# Exit codes:
#   0  Live manifest.json verifies under apps/desktop/update-keyset.hex or
#      update-recovery-keyset.hex (manifest.json.sigset, what installed copies check) and under
#      update-pubkey.hex (manifest.json.sig, what copies older than freenet/river#1161 check),
#      match <version> in canonical form on the expected channel, are not expired, list all three
#      desktop platforms (linux-x86_64, macos-universal, windows-x86_64) with reachable HTTP 200
#      artifacts of the declared Content-Length (status and size only, not SHA-256), and have aged
#      past Cache-Control max-age / s-maxage (+ stale-while-revalidate) since Last-Modified.
#   1  Not yet visible or failed verification (or --wait timed out).
#   2  Usage error, missing/unsupported tool (OpenSSL 3.0+ required), invalid env override, or
#      invalid/placeholder/small-order/off-curve local public key file.
#
# Environment overrides (for tests):
#   RIVER_MANIFEST_URL         Base directory URL (default: https://freenet.org/river/update/stable)
#   RIVER_UPDATE_PUBKEY_FILE   Hex Ed25519 pubkey file (default: apps/desktop/update-pubkey.hex)
#   RIVER_UPDATE_KEYSET_FILE   Hex release key set (default: apps/desktop/update-keyset.hex)
#   RIVER_UPDATE_RECOVERY_KEYSET_FILE  Hex recovery key set (default: apps/desktop/update-recovery-keyset.hex)
#   RIVER_UPDATE_TOOL          A built update_tool (default: build it with cargo)
#   RIVER_UPDATE_CHANNEL       Expected channel (default: stable)
#   RIVER_ALLOW_LOOPBACK_HTTP  Set to 1 to permit http://127.0.0.1 and http://localhost in tests
set -euo pipefail

apps_dir="$(cd "$(dirname "$0")/.." && pwd)"
manifest_base="${RIVER_MANIFEST_URL:-https://freenet.org/river/update/stable}"
manifest_base="${manifest_base%/}"
pubkey_file="${RIVER_UPDATE_PUBKEY_FILE:-$apps_dir/desktop/update-pubkey.hex}"
keyset_file="${RIVER_UPDATE_KEYSET_FILE:-$apps_dir/desktop/update-keyset.hex}"
recovery_keyset_file="${RIVER_UPDATE_RECOVERY_KEYSET_FILE:-$apps_dir/desktop/update-recovery-keyset.hex}"
update_tool="${RIVER_UPDATE_TOOL:-}"
channel="${RIVER_UPDATE_CHANNEL:-stable}"
allow_loopback_http="${RIVER_ALLOW_LOOPBACK_HTTP:-0}"

wait_mode=0
timeout_secs=1800
interval_secs=30
raw_version=""

usage() {
    cat <<'USAGE'
Usage: apps/scripts/check-update-manifest.sh [--wait] [--timeout <secs>] [--interval <secs>] <version>

Verify that the live signed River desktop update manifest serves <version>, all three platform
artifacts are reachable with matching sizes, and the HTTP Cache-Control max-age window since
Last-Modified has elapsed. Requires python3, OpenSSL 3.0+ and cargo (or RIVER_UPDATE_TOOL).
USAGE
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        -h|--help)
            usage
            exit 0
            ;;
        --wait)
            wait_mode=1
            shift
            ;;
        --timeout)
            [[ $# -ge 2 ]] || { echo "check-update-manifest: --timeout requires seconds" >&2; exit 2; }
            timeout_secs="$2"
            shift 2
            ;;
        --interval)
            [[ $# -ge 2 ]] || { echo "check-update-manifest: --interval requires seconds" >&2; exit 2; }
            interval_secs="$2"
            shift 2
            ;;
        -*)
            echo "check-update-manifest: unknown flag: $1" >&2
            exit 2
            ;;
        *)
            if [[ -n "$raw_version" ]]; then
                echo "check-update-manifest: unexpected extra argument: $1" >&2
                exit 2
            fi
            raw_version="$1"
            shift
            ;;
    esac
done

if [[ -z "$raw_version" ]]; then
    usage >&2
    exit 2
fi

if [[ ! "$timeout_secs" =~ ^[1-9][0-9]*$ ]]; then
    echo "check-update-manifest: --timeout must be a positive integer, got '$timeout_secs'" >&2
    exit 2
fi
if [[ ! "$interval_secs" =~ ^[1-9][0-9]*$ ]]; then
    echo "check-update-manifest: --interval must be a positive integer, got '$interval_secs'" >&2
    exit 2
fi

version="$raw_version"
if [[ "$version" == river-desktop-v* ]]; then
    version="${version#river-desktop-v}"
elif [[ "$version" == v* ]]; then
    version="${version#v}"
fi

# Match apps/desktop/src/release.rs::parse_version (three numeric parts, 1..9 digits, no leading 0).
part_re='(0|[1-9][0-9]{0,8})'
if [[ ! "$version" =~ ^${part_re}\.${part_re}\.${part_re}$ ]]; then
    echo "check-update-manifest: invalid desktop version '$raw_version' (expected MAJOR.MINOR.PATCH)" >&2
    exit 2
fi

for cmd in openssl python3; do
    command -v "$cmd" > /dev/null 2>&1 || {
        echo "check-update-manifest: required command '$cmd' not found" >&2
        exit 2
    }
done

if [[ ! -f "$pubkey_file" ]]; then
    echo "check-update-manifest: pubkey file not found: $pubkey_file" >&2
    exit 2
fi
pubkey_hex="$(tr -d '\r\n' < "$pubkey_file")"
if [[ ! "$pubkey_hex" =~ ^[0-9a-f]{64}$ ]]; then
    echo "check-update-manifest: invalid pubkey in $pubkey_file (expected 64 lowercase hex digits)" >&2
    exit 2
fi

# OpenSSL before 3.5 cannot check ML-DSA, so the signature set is checked by the app's own code.
if [[ -z "$update_tool" ]]; then
    (cd "$apps_dir" && cargo build --locked --quiet -p river-desktop --example update_tool) || {
        echo "check-update-manifest: could not build update_tool" >&2
        exit 2
    }
    target_dir="${CARGO_TARGET_DIR:-$apps_dir/target}"
    update_tool="$target_dir/debug/examples/update_tool"
fi
for f in "$keyset_file" "$recovery_keyset_file"; do
    "$update_tool" check-keyset "$f" || {
        echo "check-update-manifest: invalid key set in $f" >&2
        exit 2
    }
done

exec python3 -I -u - \
    "$manifest_base" \
    "$pubkey_hex" \
    "$pubkey_file" \
    "$channel" \
    "$version" \
    "$allow_loopback_http" \
    "$wait_mode" \
    "$timeout_secs" \
    "$interval_secs" \
    "$update_tool" \
    "$keyset_file" \
    "$recovery_keyset_file" <<'PY'
import email.utils
import http.client
import json
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

(
    manifest_base,
    pubkey_hex,
    pubkey_label,
    expected_channel,
    want_version,
    allow_loopback_raw,
    wait_mode_raw,
    timeout_raw,
    interval_raw,
    update_tool,
    keyset_file,
    recovery_keyset_file,
) = sys.argv[1:13]

allow_loopback_http = allow_loopback_raw == "1"
wait_mode = wait_mode_raw == "1"
timeout_secs = int(timeout_raw)
interval_secs = int(interval_raw)

SIGN_DOMAIN = b"river-update-manifest-v1\n"
MAX_MANIFEST_BYTES = 64 * 1024
SIGNATURE_BYTES = 64
MAX_SIGSET_BYTES = 256 * 1024
MAX_ARTIFACT_BYTES = 256 * 1024 * 1024
MAX_FUTURE_SKEW_SECS = 24 * 60 * 60
MAX_REDIRECTS = 3
HTTP_TIMEOUT_SECS = 30
READ_CHUNK_BYTES = 16 * 1024
DEFAULT_CACHE_TTL = 600
ED25519_FIELD_PRIME = (1 << 255) - 19
REQUIRED_PLATFORMS = ("linux-x86_64", "macos-universal", "windows-x86_64")

# All 32-byte encodings (canonical and non-canonical) of the 8 torsion / small-order Ed25519
# points, including the all-zero placeholder key. OpenSSL pkeyutl accepts non-zero small-order
# keys on forged S=0 signatures, whereas river-desktop uses ed25519-dalek verify_strict.
SMALL_ORDER_PUBKEYS = frozenset(
    (
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0000000000000000000000000000000000000000000000000000000000000080",
        "0100000000000000000000000000000000000000000000000000000000000000",
        "0100000000000000000000000000000000000000000000000000000000000080",
        "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05",
        "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc85",
        "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a",
        "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    )
)

# RFC 8032 Section 7.1 Test Vector 2 (1-byte message 0x72; OpenSSL pkeyutl -rawin rejects 0-byte inputs).
RFC8032_TV2_PUB_HEX = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c"
RFC8032_TV2_MSG = b"\x72"
RFC8032_TV2_SIG = bytes.fromhex(
    "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da"
    "085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00"
)

GITHUB_ASSET_HOSTS = frozenset(
    (
        "objects.githubusercontent.com",
        "release-assets.githubusercontent.com",
        "github-releases.githubusercontent.com",
    )
)
MANIFEST_KEYS = [
    "format",
    "channel",
    "version",
    "sequence",
    "released_at",
    "expires_at",
    "min_supported",
    "notes",
    "artifacts",
]
ARTIFACT_KEYS = ["url", "sha256", "size"]
VERSION_RE = re.compile(r"\A(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\Z")
CHANNEL_RE = re.compile(r"\A[a-z]{1,32}\Z")
PLATFORM_RE = re.compile(r"\A[a-z0-9_-]{1,32}\Z")
SHA256_RE = re.compile(r"\A[0-9a-f]{64}\Z")
HOST_RE = re.compile(r"\A[a-z0-9.-]+\Z")
DIGITS_RE = re.compile(r"\A[0-9]+\Z")


ED25519_D = (-121665 * pow(121666, ED25519_FIELD_PRIME - 2, ED25519_FIELD_PRIME)) % ED25519_FIELD_PRIME
ED25519_SQRT_M1 = pow(2, (ED25519_FIELD_PRIME - 1) // 4, ED25519_FIELD_PRIME)


class CheckFailure(Exception):
    def __init__(self, message, retry_hint=None, observed_at=None):
        super().__init__(message)
        self.retry_hint = retry_hint
        self.observed_at = observed_at


class PermanentCheckFailure(CheckFailure):
    pass


class NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


OPENER = urllib.request.build_opener(NoRedirectHandler())


def validate_pubkey_hex(hex_str, label):
    if hex_str in SMALL_ORDER_PUBKEYS:
        raise ValueError(f"{label} holds a placeholder or small-order Ed25519 public key")
    raw = bytes.fromhex(hex_str)
    y = int.from_bytes(raw, "little") & ((1 << 255) - 1)
    if y >= ED25519_FIELD_PRIME:
        raise ValueError(f"{label} holds a non-canonical Ed25519 public key (y >= p)")
    sign = (raw[31] >> 7) & 1
    u = (y * y - 1) % ED25519_FIELD_PRIME
    v = (ED25519_D * y * y + 1) % ED25519_FIELD_PRIME
    x = (
        u
        * pow(v, 3, ED25519_FIELD_PRIME)
        * pow(
            u * pow(v, 7, ED25519_FIELD_PRIME),
            (ED25519_FIELD_PRIME - 5) // 8,
            ED25519_FIELD_PRIME,
        )
    ) % ED25519_FIELD_PRIME
    vx2 = (v * x * x) % ED25519_FIELD_PRIME
    if vx2 == u:
        pass
    elif vx2 == (-u) % ED25519_FIELD_PRIME:
        x = (x * ED25519_SQRT_M1) % ED25519_FIELD_PRIME
    else:
        raise ValueError(f"{label} does not encode a valid Ed25519 curve point")
    if x == 0 and sign == 1:
        raise ValueError(f"{label} holds a non-canonical Ed25519 public key (x = -0)")


def run_openssl_ed25519_verify(key_hex, signed_bytes, sig_bytes):
    spki_der = bytes.fromhex("302a300506032b6570032100" + key_hex)
    with tempfile.TemporaryDirectory() as tmp:
        pub_path = f"{tmp}/pub.der"
        msg_path = f"{tmp}/signed"
        sig_path = f"{tmp}/sig"
        with open(pub_path, "wb") as f:
            f.write(spki_der)
        with open(msg_path, "wb") as f:
            f.write(signed_bytes)
        with open(sig_path, "wb") as f:
            f.write(sig_bytes)
        return subprocess.run(
            [
                "openssl",
                "pkeyutl",
                "-verify",
                "-pubin",
                "-inkey",
                pub_path,
                "-keyform",
                "DER",
                "-rawin",
                "-in",
                msg_path,
                "-sigfile",
                sig_path,
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )


def preflight_openssl():
    ok_res = run_openssl_ed25519_verify(RFC8032_TV2_PUB_HEX, RFC8032_TV2_MSG, RFC8032_TV2_SIG)
    if ok_res.returncode != 0:
        detail = ok_res.stderr.decode("utf-8", errors="replace").strip()
        suffix = f": {detail}" if detail else ""
        raise RuntimeError(
            f"openssl pkeyutl -rawin Ed25519 preflight failed (OpenSSL 3.0+ required){suffix}"
        )
    bad_sig = bytearray(RFC8032_TV2_SIG)
    bad_sig[0] ^= 0x01
    bad_res = run_openssl_ed25519_verify(RFC8032_TV2_PUB_HEX, RFC8032_TV2_MSG, bytes(bad_sig))
    if bad_res.returncode == 0:
        raise RuntimeError("openssl Ed25519 preflight accepted a corrupted test signature")


def parse_version(text):
    m = VERSION_RE.fullmatch(text)
    if not m:
        raise CheckFailure(f"malformed version {text!r}")
    return tuple(int(part) for part in m.groups())


def parse_origin(url):
    if not url.isascii() or any(ord(c) <= 0x20 or ord(c) == 0x7F or c == "\\" for c in url):
        raise CheckFailure(f"not an acceptable URL: {url!r}")
    if url.startswith("https://"):
        https = True
        rest = url[len("https://") :]
    elif url.startswith("http://"):
        https = False
        rest = url[len("http://") :]
    else:
        raise CheckFailure(f"not an acceptable URL scheme: {url!r}")

    authority = re.split(r"[/?#]", rest, maxsplit=1)[0]
    if not authority or "@" in authority or authority.startswith("["):
        raise CheckFailure(f"not an acceptable URL authority: {url!r}")

    if ":" in authority:
        host_part, port_part = authority.split(":", 1)
        if not DIGITS_RE.fullmatch(port_part):
            raise CheckFailure(f"non-numeric port in URL: {url!r}")
        port = int(port_part)
        if port < 1 or port > 65535:
            raise CheckFailure(f"out-of-range port in URL: {url!r}")
    else:
        host_part = authority
        port = 443 if https else 80

    host = host_part.lower()
    if not host or not HOST_RE.fullmatch(host):
        raise CheckFailure(f"not an acceptable host in URL: {url!r}")

    if not https and not (allow_loopback_http and host in ("127.0.0.1", "localhost")):
        raise CheckFailure(f"{url!r} is not HTTPS")

    return (https, host, port)


def redirect_allowed(from_origin, to_origin):
    from_https, from_host, _ = from_origin
    to_https, to_host, to_port = to_origin
    if from_https and not to_https:
        return False
    if from_origin == to_origin:
        return True
    return (
        from_https
        and to_https
        and from_host == "github.com"
        and to_port == 443
        and to_host in GITHUB_ASSET_HOSTS
    )


def resolve_location(base_url, base_origin, location):
    if not location.isascii() or any(
        ord(c) <= 0x20 or ord(c) == 0x7F or c == "\\" for c in location
    ):
        raise CheckFailure(f"malformed redirect Location from {base_url}: {location!r}")
    if location.startswith("https://") or location.startswith("http://"):
        return location
    if location.startswith("/") and not location.startswith("//"):
        https, host, port = base_origin
        scheme = "https" if https else "http"
        default_port = 443 if https else 80
        port_suffix = "" if port == default_port else f":{port}"
        return f"{scheme}://{host}{port_suffix}{location}"
    raise CheckFailure(f"redirect from {base_url} to disallowed relative location {location!r}")


def parse_content_length(headers, label, required):
    raw_values = headers.get_all("Content-Length") or []
    if not raw_values:
        if required:
            raise CheckFailure(f"{label}: HEAD response missing numeric Content-Length")
        return None
    tokens = []
    for raw in raw_values:
        for piece in raw.split(","):
            tok = piece.strip()
            if not tok or not DIGITS_RE.fullmatch(tok):
                raise CheckFailure(f"{label}: malformed Content-Length {raw!r}")
            tokens.append(int(tok))
    if len(set(tokens)) > 1:
        raise CheckFailure(f"{label}: conflicting duplicate Content-Length values {tokens!r}")
    return tokens[0]


def http_request(url, method, max_bytes=None, deadline_mono=None):
    current = url
    origin = parse_origin(current)
    for _ in range(MAX_REDIRECTS + 1):
        now_mono = time.monotonic()
        req_deadline = now_mono + HTTP_TIMEOUT_SECS
        if deadline_mono is not None:
            req_deadline = min(req_deadline, deadline_mono)
        remaining_req = req_deadline - now_mono
        if remaining_req <= 0:
            raise CheckFailure(f"{current}: request timed out")
        sock_timeout = max(0.05, remaining_req)

        req = urllib.request.Request(
            current,
            method=method,
            headers={"User-Agent": "river-check-update-manifest/1"},
        )
        try:
            with OPENER.open(req, timeout=sock_timeout) as resp:
                status = resp.status
                headers = resp.headers
                body = b""
                if method != "HEAD":
                    cl_val = parse_content_length(headers, current, required=False)
                    if cl_val is not None and max_bytes is not None and cl_val > max_bytes:
                        raise CheckFailure(f"{current}: Content-Length exceeds {max_bytes} bytes")
                    read_fn = getattr(resp, "read1", None) or resp.read
                    chunks = []
                    total = 0
                    limit = (max_bytes + 1) if max_bytes is not None else None
                    while not resp.isclosed():
                        rem = req_deadline - time.monotonic()
                        if rem <= 0:
                            raise CheckFailure(f"{current}: request timed out while reading body")
                        cur_sock = getattr(
                            getattr(getattr(resp, "fp", None), "raw", None), "_sock", None
                        )
                        if cur_sock is not None:
                            try:
                                cur_sock.settimeout(max(0.05, rem))
                            except (OSError, ValueError):
                                pass
                        want = READ_CHUNK_BYTES
                        if limit is not None:
                            want = min(want, limit - total)
                            if want <= 0:
                                break
                        chunk = read_fn(want)
                        if not chunk:
                            break
                        chunks.append(chunk)
                        total += len(chunk)
                    body = b"".join(chunks)
        except urllib.error.HTTPError as err:
            status = err.code
            headers = err.headers
            err.close()
            if 300 <= status < 400:
                location = headers.get("Location") if headers is not None else None
                if not location:
                    raise CheckFailure(f"{current}: HTTP {status} redirect without Location")
                next_url = resolve_location(current, origin, location)
                next_origin = parse_origin(next_url)
                if not redirect_allowed(origin, next_origin):
                    raise CheckFailure(
                        f"redirect from {current} to disallowed address {next_url}"
                    )
                current = next_url
                origin = next_origin
                continue
            raise CheckFailure(f"{current}: server answered HTTP {status}")
        except urllib.error.URLError as err:
            raise CheckFailure(f"{current}: could not reach server: {err.reason}")
        except TimeoutError:
            raise CheckFailure(f"{current}: request timed out")
        except (http.client.HTTPException, OSError) as err:
            raise CheckFailure(f"{current}: connection failed: {err}")

        if status != 200:
            raise CheckFailure(f"{current}: server answered HTTP {status}")

        if method != "HEAD" and max_bytes is not None and len(body) > max_bytes:
            raise CheckFailure(f"{current}: response body exceeds {max_bytes} bytes")

        return headers, body

    raise CheckFailure(f"{url}: too many redirects (more than {MAX_REDIRECTS})")


def verify_ed25519(manifest_bytes, sig_bytes, observed_ref_ts):
    if len(sig_bytes) != SIGNATURE_BYTES:
        raise CheckFailure(
            f"manifest.json.sig is {len(sig_bytes)} bytes, expected {SIGNATURE_BYTES}",
            observed_at=observed_ref_ts,
        )
    res = run_openssl_ed25519_verify(pubkey_hex, SIGN_DOMAIN + manifest_bytes, sig_bytes)
    if res.returncode != 0:
        raise CheckFailure("live manifest signature did not verify", observed_at=observed_ref_ts)


def verify_sigset(manifest_bytes, sigset_bytes, observed_ref_ts):
    with tempfile.TemporaryDirectory() as tmp:
        for name, data in (("manifest", manifest_bytes), ("sigset", sigset_bytes)):
            with open(f"{tmp}/{name}", "wb") as f:
                f.write(data)
        res = subprocess.run(
            [
                update_tool, "verify", "--keyset", keyset_file,
                "--recovery-keyset", recovery_keyset_file,
                "--manifest", f"{tmp}/manifest", "--sigset", f"{tmp}/sigset",
            ],
            capture_output=True, text=True, timeout=30,
        )
    if res.returncode != 0:
        raise CheckFailure(
            f"live manifest.json.sigset did not verify ({res.stderr.strip()}); installed copies "
            "would refuse this update",
            observed_at=observed_ref_ts,
        )


def parse_no_dups(pairs):
    obj = {}
    for k, v in pairs:
        if k in obj:
            raise CheckFailure(f"manifest JSON contains duplicate key {k!r}")
        obj[k] = v
    return obj


def parse_and_validate_manifest(manifest_bytes, now_ts, observed_ref_ts):
    if not manifest_bytes:
        raise CheckFailure("manifest.json is empty")
    try:
        text = manifest_bytes.decode("utf-8")
    except UnicodeDecodeError as err:
        raise CheckFailure(f"manifest.json is not valid UTF-8: {err}")

    try:
        m = json.loads(text, object_pairs_hook=parse_no_dups)
    except json.JSONDecodeError as err:
        raise CheckFailure(f"manifest.json is not valid JSON: {err}")

    if not isinstance(m, dict):
        raise CheckFailure("manifest.json root is not an object")
    if list(m.keys()) != MANIFEST_KEYS:
        raise CheckFailure("manifest.json is not in canonical form (top-level keys)")

    artifacts = m["artifacts"]
    if not isinstance(artifacts, dict):
        raise CheckFailure("manifest.json artifacts is not an object")
    artifact_names = list(artifacts.keys())
    if artifact_names != sorted(artifact_names):
        raise CheckFailure("manifest.json is not in canonical form (unsorted artifacts)")
    for name, art in artifacts.items():
        if not isinstance(art, dict) or list(art.keys()) != ARTIFACT_KEYS:
            raise CheckFailure(f"manifest.json artifact {name!r} is not in canonical form")

    canonical = json.dumps(m, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    if canonical != manifest_bytes:
        raise CheckFailure("manifest.json is not in canonical form")

    if type(m["format"]) is not int or m["format"] != 1:
        raise CheckFailure(f"unexpected manifest format {m['format']!r}")
    if not isinstance(m["channel"], str) or not CHANNEL_RE.fullmatch(m["channel"]):
        raise CheckFailure(f"malformed manifest channel {m['channel']!r}")
    if m["channel"] != expected_channel:
        raise CheckFailure(
            f"manifest channel is {m['channel']!r}, expected {expected_channel!r}"
        )

    got_ver_str = m["version"]
    if not isinstance(got_ver_str, str):
        raise CheckFailure("manifest version is not a string")
    got_ver = parse_version(got_ver_str)
    want_ver = parse_version(want_version)

    min_sup_str = m["min_supported"]
    if not isinstance(min_sup_str, str):
        raise CheckFailure("manifest min_supported is not a string")
    min_sup = parse_version(min_sup_str)
    if min_sup > got_ver:
        raise CheckFailure(
            f"manifest min_supported ({min_sup_str}) is newer than version ({got_ver_str})"
        )

    for int_field in ("sequence", "released_at", "expires_at"):
        val = m[int_field]
        if type(val) is not int or val < 0 or val >= 2**64:
            raise CheckFailure(f"manifest {int_field} is not a u64: {val!r}")

    if m["expires_at"] <= m["released_at"]:
        raise CheckFailure("manifest expires_at is not after released_at")
    if now_ts > m["expires_at"]:
        raise CheckFailure(f"manifest has expired (expires_at={m['expires_at']}, now={now_ts})")
    if m["released_at"] > now_ts + MAX_FUTURE_SKEW_SECS:
        raise CheckFailure("manifest released_at is more than 24h in the future")
    if m["sequence"] > now_ts + MAX_FUTURE_SKEW_SECS:
        raise CheckFailure("manifest sequence is more than 24h in the future")

    if not isinstance(m["notes"], str) or len(m["notes"].encode("utf-8")) > 8 * 1024:
        raise CheckFailure("manifest notes exceed 8 KiB")

    if not (1 <= len(artifacts) <= 16):
        raise CheckFailure(f"unexpected artifact count {len(artifacts)}")
    for name, art in artifacts.items():
        if not PLATFORM_RE.fullmatch(name):
            raise CheckFailure(f"malformed platform key {name!r}")
        url = art["url"]
        sha = art["sha256"]
        size = art["size"]
        if not isinstance(url, str) or not (1 <= len(url) <= 2048):
            raise CheckFailure(f"artifact {name}: bad URL length")
        parse_origin(url)
        if not isinstance(sha, str) or not SHA256_RE.fullmatch(sha):
            raise CheckFailure(f"artifact {name}: malformed sha256")
        if type(size) is not int or not (1 <= size <= MAX_ARTIFACT_BYTES):
            raise CheckFailure(f"artifact {name}: invalid size {size!r}")

    if got_ver < want_ver:
        raise CheckFailure(
            f"live manifest version is {got_ver_str}, waiting for {want_version}",
            observed_at=observed_ref_ts,
        )
    if got_ver > want_ver:
        raise PermanentCheckFailure(
            f"live manifest version is {got_ver_str}, which is already newer than requested {want_version}"
        )

    missing_platforms = [p for p in REQUIRED_PLATFORMS if p not in artifacts]
    if missing_platforms:
        raise CheckFailure(
            f"manifest {want_version} is missing required platform(s): {', '.join(missing_platforms)}"
        )

    return m


def parse_http_date(headers, header_name, label, required, pick="min"):
    values = headers.get_all(header_name) or []
    if not values:
        if required:
            raise CheckFailure(f"{label}: missing {header_name} header")
        return None
    parsed = []
    for raw_val in values:
        raw = raw_val.strip()
        try:
            dt = email.utils.parsedate_to_datetime(raw)
        except (TypeError, ValueError) as err:
            raise CheckFailure(f"{label}: malformed {header_name} header {raw!r}: {err}")
        if dt is None or dt.tzinfo is None:
            raise CheckFailure(f"{label}: {header_name} header lacks timezone: {raw!r}")
        parsed.append(int(dt.timestamp()))
    return max(parsed) if pick == "max" else min(parsed)


def split_cache_control(raw_header, label):
    parts = []
    buf = []
    in_quotes = False
    escape = False
    for ch in raw_header:
        if escape:
            buf.append(ch)
            escape = False
            continue
        if in_quotes and ch == "\\":
            buf.append(ch)
            escape = True
            continue
        if ch == '"':
            in_quotes = not in_quotes
            buf.append(ch)
            continue
        if ch == "," and not in_quotes:
            parts.append("".join(buf))
            buf = []
            continue
        buf.append(ch)
    if in_quotes or escape:
        raise CheckFailure(
            f"{label}: malformed Cache-Control header (unclosed quote): {raw_header!r}"
        )
    parts.append("".join(buf))
    return parts


def parse_cache_ttl(headers, label):
    values = headers.get_all("Cache-Control") or []
    if not values:
        return DEFAULT_CACHE_TTL

    ttls = []
    swrs = []
    explicit_uncached = False
    for raw_header in values:
        for part in split_cache_control(raw_header, label):
            token = part.strip()
            if not token:
                continue
            if "=" in token:
                k, v = token.split("=", 1)
                k = k.strip().lower()
                v = v.strip()
                if len(v) >= 2 and v[0] == '"' and v[-1] == '"':
                    v = v[1:-1]
                if k in ("max-age", "s-maxage"):
                    if not DIGITS_RE.fullmatch(v):
                        raise CheckFailure(
                            f"{label}: malformed Cache-Control {k}={v!r}"
                        )
                    ttls.append(int(v))
                elif k == "stale-while-revalidate":
                    if not DIGITS_RE.fullmatch(v):
                        raise CheckFailure(
                            f"{label}: malformed Cache-Control {k}={v!r}"
                        )
                    swrs.append(int(v))
            else:
                if token.lower() in ("no-store", "no-cache"):
                    explicit_uncached = True

    swr_extra = max(swrs) if swrs else 0
    if ttls:
        return max(ttls) + swr_extra
    if explicit_uncached:
        return 0
    return DEFAULT_CACHE_TTL + swr_extra


def compute_now_ref(json_headers, sig_headers, local_now, require_dates):
    date_json = parse_http_date(
        json_headers, "Date", "manifest.json", require_dates, pick="min"
    )
    date_sig = parse_http_date(
        sig_headers, "Date", "manifest.json.sig", require_dates, pick="min"
    )
    now_candidates = [local_now]
    if date_json is not None:
        now_candidates.append(date_json)
    if date_sig is not None:
        now_candidates.append(date_sig)
    return min(now_candidates)


def check_cache_freshness(
    json_headers, sig_headers, local_now, min_deployed_at=None, sig_name="manifest.json.sig"
):
    ttl_json = parse_cache_ttl(json_headers, "manifest.json")
    ttl_sig = parse_cache_ttl(sig_headers, sig_name)
    cache_ttl = max(ttl_json, ttl_sig)

    require_dates = cache_ttl > 0
    now_ref = compute_now_ref(json_headers, sig_headers, local_now, require_dates)
    lm_json = parse_http_date(
        json_headers, "Last-Modified", "manifest.json", require_dates, pick="max"
    )
    lm_sig = parse_http_date(
        sig_headers, "Last-Modified", sig_name, require_dates, pick="max"
    )

    lm_candidates = [x for x in (lm_json, lm_sig) if x is not None]
    header_deployed_at = max(lm_candidates) if lm_candidates else None
    if header_deployed_at is not None and header_deployed_at > now_ref + 60:
        raise CheckFailure(
            f"Last-Modified ({header_deployed_at}) is ahead of reference clock ({now_ref})"
        )

    effective_candidates = list(lm_candidates)
    if min_deployed_at is not None:
        effective_candidates.append(min_deployed_at)
    deployed_at = max(effective_candidates) if effective_candidates else None

    if cache_ttl > 0:
        elapsed = now_ref - deployed_at
        if elapsed < cache_ttl:
            remaining = cache_ttl - elapsed
            raise CheckFailure(
                f"manifest {want_version} is live, but CDN cache max-age={cache_ttl}s has "
                f"{remaining}s remaining (elapsed {elapsed}s since deploy/Last-Modified)",
                retry_hint=max(1, remaining),
            )
        return cache_ttl, elapsed

    elapsed = (now_ref - deployed_at) if deployed_at is not None else 0
    return 0, elapsed


def verify_artifacts_reachable(artifacts, deadline_mono=None):
    for platform, art in artifacts.items():
        try:
            headers, _ = http_request(art["url"], "HEAD", deadline_mono=deadline_mono)
        except CheckFailure as err:
            raise CheckFailure(f"artifact {platform}: {err}")
        got_size = parse_content_length(headers, f"artifact {platform}", required=True)
        if got_size != art["size"]:
            raise CheckFailure(
                f"artifact {platform}: HEAD Content-Length {got_size} != manifest size {art['size']}"
            )


def parse_nonneg_age(headers):
    values = headers.get_all("Age") or []
    best = 0
    for raw in values:
        tok = raw.strip()
        if DIGITS_RE.fullmatch(tok):
            best = max(best, int(tok))
    return best


def compute_observed_ref(json_headers, sig_headers, post_local_now):
    # For pre-rollover observations (old signed version or .json/.sig rollover skew), a larger
    # timestamp is more conservative (waits longer). RFC 9111 caches keep origin Date and increment
    # Age (Date + Age == server_now), while Fastly rewrites Date to server_now and also sends Age
    # (Date + Age > server_now); clamping to post_local_now handles both accurately.
    candidates = []
    for hdrs, lbl in ((json_headers, "manifest.json"), (sig_headers, "manifest.json.sig")):
        try:
            d = parse_http_date(hdrs, "Date", lbl, False, pick="max")
        except CheckFailure:
            d = None
        if d is not None:
            candidates.append(d + parse_nonneg_age(hdrs))
    if not candidates:
        return post_local_now
    return min(post_local_now, max(candidates))


def check_once(deadline_mono=None, min_deployed_at=None):
    json_headers, manifest_bytes = http_request(
        f"{manifest_base}/manifest.json",
        "GET",
        max_bytes=MAX_MANIFEST_BYTES,
        deadline_mono=deadline_mono,
    )
    sig_headers, sig_bytes = http_request(
        f"{manifest_base}/manifest.json.sig",
        "GET",
        max_bytes=SIGNATURE_BYTES,
        deadline_mono=deadline_mono,
    )
    sigset_headers, sigset_bytes = http_request(
        f"{manifest_base}/manifest.json.sigset",
        "GET",
        max_bytes=MAX_SIGSET_BYTES,
        deadline_mono=deadline_mono,
    )
    local_now = int(time.time())
    observed_ref = compute_observed_ref(json_headers, sig_headers, local_now)
    verify_ed25519(manifest_bytes, sig_bytes, observed_ref)
    manifest = parse_and_validate_manifest(manifest_bytes, local_now, observed_ref)
    verify_sigset(manifest_bytes, sigset_bytes, observed_ref)
    verify_artifacts_reachable(manifest["artifacts"], deadline_mono=deadline_mono)
    check_cache_freshness(
        json_headers,
        sigset_headers,
        local_now,
        min_deployed_at=min_deployed_at,
        sig_name="manifest.json.sigset",
    )
    cache_ttl, elapsed = check_cache_freshness(
        json_headers, sig_headers, local_now, min_deployed_at=min_deployed_at
    )
    return manifest, cache_ttl, elapsed


def main():
    try:
        validate_pubkey_hex(pubkey_hex, pubkey_label)
    except ValueError as err:
        print(f"check-update-manifest: {err}", file=sys.stderr)
        sys.exit(2)

    if not CHANNEL_RE.fullmatch(expected_channel):
        print(
            f"check-update-manifest: invalid channel {expected_channel!r} (expected 1..32 lowercase ASCII letters)",
            file=sys.stderr,
        )
        sys.exit(2)

    try:
        parse_origin(f"{manifest_base}/manifest.json")
    except CheckFailure as err:
        print(f"check-update-manifest: invalid RIVER_MANIFEST_URL: {err}", file=sys.stderr)
        sys.exit(2)

    try:
        preflight_openssl()
    except RuntimeError as err:
        print(f"check-update-manifest: {err}", file=sys.stderr)
        sys.exit(2)

    deadline = time.monotonic() + timeout_secs if wait_mode else None
    last_old_seen_at = None
    last_reason = None
    while True:
        try:
            manifest, cache_ttl, elapsed = check_once(
                deadline_mono=deadline, min_deployed_at=last_old_seen_at
            )
            print(
                f"ok: River desktop v{want_version} is visible on {manifest_base}/manifest.json "
                f"(sequence={manifest['sequence']}, cache max-age={cache_ttl}s elapsed={elapsed}s, "
                f"platforms={','.join(manifest['artifacts'].keys())})"
            )
            sys.exit(0)
        except CheckFailure as err:
            if err.observed_at is not None:
                if last_old_seen_at is None or err.observed_at > last_old_seen_at:
                    last_old_seen_at = err.observed_at
            if not wait_mode or isinstance(err, PermanentCheckFailure):
                print(f"check-update-manifest: {err}", file=sys.stderr)
                sys.exit(1)
            err_text = str(err)
            left = deadline - time.monotonic()
            if left <= 0.05:
                detail = err_text
                if last_reason and last_reason not in detail:
                    detail = f"{detail} (previous: {last_reason})"
                print(
                    f"check-update-manifest: timed out after {timeout_secs}s waiting for "
                    f"v{want_version}: {detail}",
                    file=sys.stderr,
                )
                sys.exit(1)
            last_reason = err_text
            sleep_for = min(interval_secs, left)
            if err.retry_hint is not None:
                sleep_for = min(sleep_for, err.retry_hint)
            print(
                f"check-update-manifest: waiting ({err_text}); next check in {sleep_for:.0f}s",
                file=sys.stderr,
            )
            time.sleep(sleep_for)
            if deadline - time.monotonic() <= 0.05:
                print(
                    f"check-update-manifest: timed out after {timeout_secs}s waiting for "
                    f"v{want_version}: {last_reason}",
                    file=sys.stderr,
                )
                sys.exit(1)


if __name__ == "__main__":
    main()
PY
