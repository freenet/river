#!/usr/bin/env bash
# Check that River desktop's live signed update manifest offers <version> and has aged past its
# CDN Cache-Control window so every installed copy can see the update (freenet/river#455).
#
# Usage:
#   apps/scripts/check-update-manifest.sh [--wait] [--timeout <secs>] [--interval <secs>] <version>
#
# <version> may be MAJOR.MINOR.PATCH, vMAJOR.MINOR.PATCH, or river-desktop-vMAJOR.MINOR.PATCH.
#
# Exit codes:
#   0  Live manifest.json + manifest.json.sig verify under apps/desktop/update-pubkey.hex,
#      match <version> in canonical form on the expected channel, are not expired, list all three
#      desktop platforms (linux-x86_64, macos-universal, windows-x86_64) with reachable HTTP 200
#      artifacts of the declared Content-Length, and have aged past Cache-Control max-age /
#      s-maxage since Last-Modified.
#   1  Not yet visible or failed verification (or --wait timed out).
#   2  Usage error, missing tool, or invalid local public key file.
#
# Environment overrides (for tests):
#   RIVER_MANIFEST_URL         Base directory URL (default: https://freenet.org/river/update/stable)
#   RIVER_UPDATE_PUBKEY_FILE   Hex Ed25519 pubkey file (default: apps/desktop/update-pubkey.hex)
#   RIVER_UPDATE_CHANNEL       Expected channel (default: stable)
#   RIVER_ALLOW_LOOPBACK_HTTP  Set to 1 to permit http://127.0.0.1 and http://localhost in tests
set -euo pipefail

apps_dir="$(cd "$(dirname "$0")/.." && pwd)"
manifest_base="${RIVER_MANIFEST_URL:-https://freenet.org/river/update/stable}"
manifest_base="${manifest_base%/}"
pubkey_file="${RIVER_UPDATE_PUBKEY_FILE:-$apps_dir/desktop/update-pubkey.hex}"
channel="${RIVER_UPDATE_CHANNEL:-stable}"
allow_loopback_http="${RIVER_ALLOW_LOOPBACK_HTTP:-0}"

wait_mode=0
timeout_secs=1800
interval_secs=30
raw_version=""

usage() {
    cat <<'EOF'
Usage: apps/scripts/check-update-manifest.sh [--wait] [--timeout <secs>] [--interval <secs>] <version>

Verify that the live signed River desktop update manifest serves <version>, all three platform
artifacts are reachable with matching sizes, and the HTTP Cache-Control max-age window since
Last-Modified has elapsed.
EOF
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
if [[ "$pubkey_hex" =~ ^0+$ ]]; then
    echo "check-update-manifest: $pubkey_file holds the all-zero placeholder key" >&2
    exit 2
fi

exec python3 -I -u - \
    "$manifest_base" \
    "$pubkey_hex" \
    "$channel" \
    "$version" \
    "$allow_loopback_http" \
    "$wait_mode" \
    "$timeout_secs" \
    "$interval_secs" <<'PY'
import email.utils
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
    expected_channel,
    want_version,
    allow_loopback_raw,
    wait_mode_raw,
    timeout_raw,
    interval_raw,
) = sys.argv[1:9]

allow_loopback_http = allow_loopback_raw == "1"
wait_mode = wait_mode_raw == "1"
timeout_secs = int(timeout_raw)
interval_secs = int(interval_raw)

SIGN_DOMAIN = b"river-update-manifest-v1\n"
MAX_MANIFEST_BYTES = 64 * 1024
SIGNATURE_BYTES = 64
MAX_ARTIFACT_BYTES = 256 * 1024 * 1024
MAX_FUTURE_SKEW_SECS = 24 * 60 * 60
MAX_REDIRECTS = 3
HTTP_TIMEOUT_SECS = 30
DEFAULT_CACHE_TTL = 600
REQUIRED_PLATFORMS = ("linux-x86_64", "macos-universal", "windows-x86_64")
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
VERSION_RE = re.compile(r"^(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})$")
CHANNEL_RE = re.compile(r"^[a-z]{1,32}$")
PLATFORM_RE = re.compile(r"^[a-z0-9_-]{1,32}$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
HOST_RE = re.compile(r"^[a-z0-9.-]+$")
DIGITS_RE = re.compile(r"^[0-9]+$")


class CheckFailure(Exception):
    def __init__(self, message, retry_hint=None):
        super().__init__(message)
        self.retry_hint = retry_hint


class NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


OPENER = urllib.request.build_opener(NoRedirectHandler())


def parse_version(text):
    m = VERSION_RE.match(text)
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
        if not DIGITS_RE.match(port_part):
            raise CheckFailure(f"non-numeric port in URL: {url!r}")
        port = int(port_part)
        if port < 1 or port > 65535:
            raise CheckFailure(f"out-of-range port in URL: {url!r}")
    else:
        host_part = authority
        port = 443 if https else 80

    host = host_part.lower()
    if not host or not HOST_RE.match(host):
        raise CheckFailure(f"not an acceptable host in URL: {url!r}")

    if not https and not (allow_loopback_http and host in ("127.0.0.1", "localhost")):
        raise CheckFailure(f"{url!r} is not HTTPS")

    return (https, host, port)


def redirect_allowed(from_origin, to_origin):
    from_https, from_host, _from_port = from_origin
    to_https, to_host, to_port = to_origin
    if from_https and not to_https:
        return False
    if from_origin == to_origin:
        return True
    return (
        from_https
        and to_https
        and to_port == 443
        and from_host == "github.com"
        and to_host in GITHUB_ASSET_HOSTS
    )


def resolve_location(base_url, base_origin, location):
    if location.startswith("https://") or location.startswith("http://"):
        return location
    if location.startswith("/") and not location.startswith("//"):
        https, host, port = base_origin
        scheme = "https" if https else "http"
        default_port = 443 if https else 80
        port_suffix = "" if port == default_port else f":{port}"
        return f"{scheme}://{host}{port_suffix}{location}"
    raise CheckFailure(f"redirect from {base_url} to disallowed relative location {location!r}")


def http_request(url, method, max_bytes=None):
    current = url
    origin = parse_origin(current)
    for _ in range(MAX_REDIRECTS + 1):
        req = urllib.request.Request(
            current,
            method=method,
            headers={"User-Agent": "river-check-update-manifest/1"},
        )
        try:
            resp = OPENER.open(req, timeout=HTTP_TIMEOUT_SECS)
            status = resp.status
            headers = resp.headers
            body = b""
            if method != "HEAD":
                cl_raw = headers.get("Content-Length")
                if cl_raw is not None:
                    if not DIGITS_RE.match(cl_raw.strip()):
                        resp.close()
                        raise CheckFailure(f"{current}: malformed Content-Length {cl_raw!r}")
                    if max_bytes is not None and int(cl_raw.strip()) > max_bytes:
                        resp.close()
                        raise CheckFailure(f"{current}: Content-Length exceeds {max_bytes} bytes")
                limit = (max_bytes + 1) if max_bytes is not None else None
                body = resp.read(limit) if limit is not None else resp.read()
            resp.close()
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

        if 300 <= status < 400:
            location = headers.get("Location")
            if not location:
                raise CheckFailure(f"{current}: HTTP {status} redirect without Location")
            next_url = resolve_location(current, origin, location)
            next_origin = parse_origin(next_url)
            if not redirect_allowed(origin, next_origin):
                raise CheckFailure(f"redirect from {current} to disallowed address {next_url}")
            current = next_url
            origin = next_origin
            continue

        if status != 200:
            raise CheckFailure(f"{current}: server answered HTTP {status}")

        if method != "HEAD" and max_bytes is not None and len(body) > max_bytes:
            raise CheckFailure(f"{current}: response body exceeds {max_bytes} bytes")

        return headers, body

    raise CheckFailure(f"{url}: too many redirects (more than {MAX_REDIRECTS})")


def verify_ed25519(manifest_bytes, sig_bytes):
    if len(sig_bytes) != SIGNATURE_BYTES:
        raise CheckFailure(
            f"manifest.json.sig is {len(sig_bytes)} bytes, expected {SIGNATURE_BYTES}"
        )
    spki_der = bytes.fromhex("302a300506032b6570032100" + pubkey_hex)
    with tempfile.TemporaryDirectory() as tmp:
        pub_path = f"{tmp}/pub.der"
        msg_path = f"{tmp}/signed"
        sig_path = f"{tmp}/sig"
        with open(pub_path, "wb") as f:
            f.write(spki_der)
        with open(msg_path, "wb") as f:
            f.write(SIGN_DOMAIN + manifest_bytes)
        with open(sig_path, "wb") as f:
            f.write(sig_bytes)
        res = subprocess.run(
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
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        if res.returncode != 0:
            raise CheckFailure("live manifest signature did not verify")


def parse_no_dups(pairs):
    obj = {}
    for k, v in pairs:
        if k in obj:
            raise CheckFailure(f"manifest JSON contains duplicate key {k!r}")
        obj[k] = v
    return obj


def parse_and_validate_manifest(manifest_bytes, now_ts):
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
    if not isinstance(m["channel"], str) or not CHANNEL_RE.match(m["channel"]):
        raise CheckFailure(f"malformed manifest channel {m['channel']!r}")
    if m["channel"] != expected_channel:
        raise CheckFailure(
            f"manifest channel is {m['channel']!r}, expected {expected_channel!r}"
        )

    got_ver_str = m["version"]
    if not isinstance(got_ver_str, str):
        raise CheckFailure("manifest version is not a string")
    got_ver = parse_version(got_ver_str)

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
        if not PLATFORM_RE.match(name):
            raise CheckFailure(f"malformed platform key {name!r}")
        url = art["url"]
        sha = art["sha256"]
        size = art["size"]
        if not isinstance(url, str) or not (1 <= len(url) <= 2048):
            raise CheckFailure(f"artifact {name}: bad URL length")
        parse_origin(url)
        if not isinstance(sha, str) or not SHA256_RE.match(sha):
            raise CheckFailure(f"artifact {name}: malformed sha256")
        if type(size) is not int or not (1 <= size <= MAX_ARTIFACT_BYTES):
            raise CheckFailure(f"artifact {name}: invalid size {size!r}")

    if got_ver_str != want_version:
        raise CheckFailure(
            f"live manifest version is {got_ver_str}, waiting for {want_version}"
        )

    missing_platforms = [p for p in REQUIRED_PLATFORMS if p not in artifacts]
    if missing_platforms:
        raise CheckFailure(
            f"manifest {want_version} is missing required platform(s): {', '.join(missing_platforms)}"
        )

    return m


def parse_http_date(headers, header_name, label, required):
    values = headers.get_all(header_name) or []
    if not values:
        if required:
            raise CheckFailure(f"{label}: missing {header_name} header")
        return None
    raw = values[-1].strip()
    try:
        dt = email.utils.parsedate_to_datetime(raw)
    except (TypeError, ValueError) as err:
        raise CheckFailure(f"{label}: malformed {header_name} header {raw!r}: {err}")
    if dt is None or dt.tzinfo is None:
        raise CheckFailure(f"{label}: {header_name} header lacks timezone: {raw!r}")
    return int(dt.timestamp())


def parse_cache_ttl(headers, label):
    values = headers.get_all("Cache-Control") or []
    if not values:
        return DEFAULT_CACHE_TTL

    ttls = []
    explicit_uncached = False
    for raw_header in values:
        for part in raw_header.split(","):
            token = part.strip().lower()
            if not token:
                continue
            if "=" in token:
                k, v = token.split("=", 1)
                k = k.strip()
                v = v.strip()
                if len(v) >= 2 and v[0] == '"' and v[-1] == '"':
                    v = v[1:-1]
                if k in ("max-age", "s-maxage"):
                    if not DIGITS_RE.match(v):
                        raise CheckFailure(
                            f"{label}: malformed Cache-Control {k}={v!r}"
                        )
                    ttls.append(int(v))
            else:
                if token in ("no-store", "no-cache"):
                    explicit_uncached = True

    if ttls:
        return max(ttls)
    if explicit_uncached:
        return 0
    return DEFAULT_CACHE_TTL


def check_cache_freshness(json_headers, sig_headers, local_now):
    ttl_json = parse_cache_ttl(json_headers, "manifest.json")
    ttl_sig = parse_cache_ttl(sig_headers, "manifest.json.sig")
    cache_ttl = max(ttl_json, ttl_sig)

    require_dates = cache_ttl > 0
    date_json = parse_http_date(json_headers, "Date", "manifest.json", require_dates)
    date_sig = parse_http_date(sig_headers, "Date", "manifest.json.sig", require_dates)
    lm_json = parse_http_date(
        json_headers, "Last-Modified", "manifest.json", require_dates
    )
    lm_sig = parse_http_date(
        sig_headers, "Last-Modified", "manifest.json.sig", require_dates
    )

    now_candidates = [local_now]
    if date_json is not None:
        now_candidates.append(date_json)
    if date_sig is not None:
        now_candidates.append(date_sig)
    now_ref = min(now_candidates)

    lm_candidates = [x for x in (lm_json, lm_sig) if x is not None]
    deployed_at = max(lm_candidates) if lm_candidates else None
    if deployed_at is not None and deployed_at > now_ref + 60:
        raise CheckFailure(
            f"Last-Modified ({deployed_at}) is ahead of reference clock ({now_ref})"
        )

    if cache_ttl > 0:
        elapsed = now_ref - deployed_at
        if elapsed < cache_ttl:
            remaining = cache_ttl - elapsed
            raise CheckFailure(
                f"manifest {want_version} is live, but CDN cache max-age={cache_ttl}s has "
                f"{remaining}s remaining (elapsed {elapsed}s since Last-Modified)",
                retry_hint=max(1, remaining),
            )
        return cache_ttl, elapsed

    elapsed = (now_ref - deployed_at) if deployed_at is not None else 0
    return 0, elapsed


def verify_artifacts_reachable(artifacts):
    for platform, art in artifacts.items():
        try:
            headers, _ = http_request(art["url"], "HEAD")
        except CheckFailure as err:
            raise CheckFailure(f"artifact {platform}: {err}")
        cl_raw = headers.get("Content-Length")
        if cl_raw is None or not DIGITS_RE.match(cl_raw.strip()):
            raise CheckFailure(
                f"artifact {platform}: HEAD response missing numeric Content-Length"
            )
        got_size = int(cl_raw.strip())
        if got_size != art["size"]:
            raise CheckFailure(
                f"artifact {platform}: HEAD Content-Length {got_size} != manifest size {art['size']}"
            )


def check_once():
    local_now = int(time.time())
    json_headers, manifest_bytes = http_request(
        f"{manifest_base}/manifest.json", "GET", max_bytes=MAX_MANIFEST_BYTES
    )
    sig_headers, sig_bytes = http_request(
        f"{manifest_base}/manifest.json.sig", "GET", max_bytes=SIGNATURE_BYTES
    )
    verify_ed25519(manifest_bytes, sig_bytes)
    manifest = parse_and_validate_manifest(manifest_bytes, local_now)
    cache_ttl, elapsed = check_cache_freshness(json_headers, sig_headers, local_now)
    verify_artifacts_reachable(manifest["artifacts"])
    return manifest, cache_ttl, elapsed


deadline = time.monotonic() + timeout_secs
attempt = 0
while True:
    attempt += 1
    try:
        manifest, cache_ttl, elapsed = check_once()
        print(
            f"ok: River desktop v{want_version} is visible on {manifest_base}/manifest.json "
            f"(sequence={manifest['sequence']}, cache max-age={cache_ttl}s elapsed={elapsed}s, "
            f"platforms={','.join(manifest['artifacts'].keys())})"
        )
        sys.exit(0)
    except CheckFailure as err:
        if not wait_mode:
            print(f"check-update-manifest: {err}", file=sys.stderr)
            sys.exit(1)
        left = deadline - time.monotonic()
        if left <= 0:
            print(
                f"check-update-manifest: timed out after {timeout_secs}s waiting for "
                f"v{want_version}: {err}",
                file=sys.stderr,
            )
            sys.exit(1)
        sleep_for = min(interval_secs, left)
        if err.retry_hint is not None:
            sleep_for = min(sleep_for, err.retry_hint)
        print(
            f"check-update-manifest: waiting ({err}); next check in {sleep_for:.0f}s",
            file=sys.stderr,
        )
        time.sleep(sleep_for)
PY
