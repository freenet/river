#!/usr/bin/env bash
# Test of desktop/packaging/install.sh, run from anywhere:
#
#   scripts/install-sh-test.sh
#
# Serves a fake manifest, SHA256SUMS.txt and tarball from python3's http.server on a free
# port, runs the installer with HOME set to a temp dir, and checks:
#   - the binary, desktop entry (Exec rewritten to the full path) and icon are installed;
#   - running it again upgrades in place;
#   - a tarball whose SHA-256 differs from the manifest's is refused, nothing installed;
#   - a manifest and SHA256SUMS.txt that disagree are refused;
#   - a wrong size is refused;
#   - running as root is refused (only checked when this test itself runs as root).
# The tarball holds a shell script standing in for `river`, so no build is needed.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
installer="$here/../desktop/packaging/install.sh"
packaging="$here/../desktop/packaging"

work="$(mktemp -d)"
server_pid=""
cleanup() { [[ -n "$server_pid" ]] && kill "$server_pid" 2>/dev/null; rm -rf "$work"; }
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

port=""
for candidate in 40410 40411 40412 40413; do
    if python3 -I -c 'import socket,sys; socket.socket().bind(("127.0.0.1", int(sys.argv[1])))' "$candidate" 2>/dev/null; then
        port="$candidate"; break
    fi
done
[[ -n "$port" ]] || { echo "no free port among 40410-40413"; exit 2; }
base="http://127.0.0.1:$port"
mkdir -p "$work/www"

# shellcheck disable=SC2016  # the single-quoted printf formats are written into scripts
# make_release <version>: writes www/River-<v>-linux-x86_64.tar.gz, SHA256SUMS.txt, manifest.json
make_release() {
    local v="$1" name stage
    name="River-$v-linux-x86_64"
    stage="$work/stage-$v"
    rm -rf "$stage"; mkdir -p "$stage/$name"
    printf '#!/bin/sh\nif [ "$1" = "--version" ]; then echo "river %s"; fi\n' "$v" > "$stage/$name/river"
    chmod 755 "$stage/$name/river"
    cp "$packaging/linux/org.freenet.River.desktop" "$stage/$name/"
    cp "$packaging/icons/river.png" "$stage/$name/"
    mkdir -p "$work/www/river-desktop-v$v"
    tar -C "$stage" -czf "$work/www/river-desktop-v$v/$name.tar.gz" "$name"
    local sha size
    sha="$(sha256sum "$work/www/river-desktop-v$v/$name.tar.gz" | cut -d' ' -f1)"
    size="$(wc -c < "$work/www/river-desktop-v$v/$name.tar.gz" | tr -d ' ')"
    printf '%s  %s\n' "$sha" "$name.tar.gz" > "$work/www/river-desktop-v$v/SHA256SUMS.txt"
    write_manifest "$v" "$sha" "$size"
}
write_manifest() { # version sha size [url dir]
    cat > "$work/www/manifest.json" <<JSON
{"format":1,"channel":"stable","version":"$1","sequence":1,"released_at":1,"expires_at":2,"min_supported":"0.0.0","notes":"River desktop $1","artifacts":{"linux-x86_64":{"url":"${4:-$base/river-desktop-v$1}/River-$1-linux-x86_64.tar.gz","sha256":"$2","size":$3},"macos-universal":{"url":"$base/x.zip","sha256":"$(printf '0%.0s' $(seq 64))","size":1}}}
JSON
}

python3 -I -m http.server "$port" --bind 127.0.0.1 --directory "$work/www" > "$work/http.log" 2>&1 &
server_pid=$!
for _ in $(seq 50); do curl -fs "$base/" >/dev/null 2>&1 && break; sleep 0.1; done

# run_install <home>: runs the installer, output in $work/out.
run_install() {
    HOME="$1" RIVER_MANIFEST_URL="$base/manifest.json" RIVER_INSTALL_TEST_HTTP=1 RIVER_DOWNLOAD_BASE="$base" \
        PATH="$PATH" sh "$installer" > "$work/out" 2>&1
}

# --- good install ---
make_release 1.2.3
home="$work/home1"; mkdir -p "$home"
run_install "$home" || { cat "$work/out"; fail "install failed"; }
[[ -x "$home/.local/bin/river" ]] || fail "binary not installed executable"
[[ "$("$home/.local/bin/river" --version)" == "river 1.2.3" ]] || fail "wrong binary installed"
desktop="$home/.local/share/applications/org.freenet.River.desktop"
[[ -f "$desktop" ]] || fail "desktop entry missing"
grep -qxF "Exec=\"$home/.local/bin/river\"" "$desktop" || fail "Exec not rewritten to the full path"
grep -qxF "Icon=river" "$desktop" || fail "Icon line changed"
cmp -s "$packaging/icons/river.png" "$home/.local/share/icons/hicolor/512x512/apps/river.png" || fail "icon differs"
grep -q "not on your PATH" "$work/out" || fail "no PATH warning"
for stray in "$home"/.local/bin/.river-install*; do [[ -e "$stray" ]] && fail "staging file left behind"; done

# --- upgrade in place ---
make_release 1.2.4
run_install "$home" || { cat "$work/out"; fail "upgrade failed"; }
[[ "$("$home/.local/bin/river" --version)" == "river 1.2.4" ]] || fail "upgrade did not replace binary"

# --- bad SHA-256 (tarball replaced after the manifest and SHA256SUMS.txt were made) ---
make_release 2.0.0
home="$work/home2"; mkdir -p "$home"
printf 'tampered' >> "$work/www/river-desktop-v2.0.0/River-2.0.0-linux-x86_64.tar.gz"
if run_install "$home"; then fail "tampered tarball was accepted"; fi
[[ ! -e "$home/.local/bin/river" ]] || fail "binary installed despite a bad tarball"
grep -qE "Downloaded [0-9]+ bytes|does not match|Could not download" "$work/out" || { cat "$work/out"; fail "no integrity message"; }

# --- same size, different content: the SHA-256 check itself ---
make_release 2.0.1
f="$work/www/river-desktop-v2.0.1/River-2.0.1-linux-x86_64.tar.gz"
size="$(wc -c < "$f" | tr -d ' ')"
head -c "$size" /dev/zero | tr '\0' 'x' > "$f"
if run_install "$home"; then fail "wrong-hash tarball was accepted"; fi
grep -q "does not match" "$work/out" || { cat "$work/out"; fail "SHA-256 mismatch not reported"; }
[[ ! -e "$home/.local/bin/river" ]] || fail "binary installed despite a bad hash"

# --- manifest and SHA256SUMS.txt disagree ---
make_release 2.1.0
printf '%064d  River-2.1.0-linux-x86_64.tar.gz\n' 0 > "$work/www/river-desktop-v2.1.0/SHA256SUMS.txt"
if run_install "$home"; then fail "disagreeing checksums were accepted"; fi
grep -q "disagree" "$work/out" || { cat "$work/out"; fail "disagreement not reported"; }
[[ ! -e "$home/.local/bin/river" ]] || fail "binary installed despite disagreeing checksums"

# --- wrong size in the manifest ---
make_release 2.2.0
f="$work/www/river-desktop-v2.2.0/River-2.2.0-linux-x86_64.tar.gz"
write_manifest 2.2.0 "$(sha256sum "$f" | cut -d' ' -f1)" 7
if run_install "$home"; then fail "wrong size was accepted"; fi
grep -qE "expected 7|Could not download" "$work/out" || { cat "$work/out"; fail "size mismatch not reported"; }

# --- download URL must be exactly the release's tarball URL ---
make_release 2.3.0
f="$work/www/river-desktop-v2.3.0/River-2.3.0-linux-x86_64.tar.gz"
sha="$(sha256sum "$f" | cut -d' ' -f1)"; size="$(wc -c < "$f" | tr -d ' ')"
# dot segments that resolve to a valid file elsewhere under the server
write_manifest 2.3.0 "$sha" "$size" "$base/river-desktop-v2.3.0/../river-desktop-v2.3.0"
if run_install "$home"; then fail "traversal URL accepted"; fi
grep -q "download URL is not" "$work/out" || { cat "$work/out"; fail "traversal URL not refused at the URL check"; }
# a different (existing) release tag than the manifest's version
make_release 2.3.1
write_manifest 2.3.0 "$sha" "$size" "$base/river-desktop-v2.3.1"
if run_install "$home"; then fail "mismatched tag accepted"; fi
grep -q "download URL is not" "$work/out" || { cat "$work/out"; fail "mismatched tag not refused at the URL check"; }
# a non-X.Y.Z version
make_release 2.3.2
write_manifest 2.3.2-rc1 "$sha" "$size"
if run_install "$home"; then fail "non X.Y.Z version accepted"; fi
grep -q "not X.Y.Z" "$work/out" || { cat "$work/out"; fail "version shape not refused"; }
# http:// is refused without the test switch
if HOME="$home" RIVER_MANIFEST_URL="$base/manifest.json" sh "$installer" > "$work/out" 2>&1; then
    fail "http manifest URL accepted without the test switch"
fi
# an install dir an Exec line cannot hold
make_release 2.3.3
if RIVER_INSTALL_DIR="$work/bad%dir" run_install "$home"; then fail "unsafe install dir accepted"; fi
grep -q "desktop entry cannot hold" "$work/out" || { cat "$work/out"; fail "unsafe install dir not refused"; }

# --- XDG_DATA_HOME honoured; relative refused ---
make_release 2.3.5
xhome="$work/home-xdg"; mkdir -p "$xhome"
XDG_DATA_HOME="$work/xdg-data" run_install "$xhome" || { cat "$work/out"; fail "install with XDG_DATA_HOME failed"; }
[[ -f "$work/xdg-data/applications/org.freenet.River.desktop" ]] || fail "desktop entry not under XDG_DATA_HOME"
[[ -f "$work/xdg-data/icons/hicolor/512x512/apps/river.png" ]] || fail "icon not under XDG_DATA_HOME"
[[ ! -e "$xhome/.local/share" ]] || fail "files written under ~/.local/share despite XDG_DATA_HOME"
if XDG_DATA_HOME="rel/data" run_install "$xhome"; then fail "relative XDG_DATA_HOME accepted"; fi
grep -q "XDG_DATA_HOME must be an absolute" "$work/out" || { cat "$work/out"; fail "relative XDG_DATA_HOME not refused"; }

# --- relative install dir refused ---
make_release 2.3.4
if RIVER_INSTALL_DIR="rel/bin" run_install "$home"; then fail "relative install dir accepted"; fi
grep -q "must be an absolute path" "$work/out" || { cat "$work/out"; fail "relative install dir not refused"; }

# --- no curl: refused, no wget fallback ---
mkdir -p "$work/nocurl"
for t in sh uname id tar gzip sha256sum wc sed awk tr grep mktemp mv cp chmod mkdir rm head cat; do
    ln -sf "$(command -v "$t")" "$work/nocurl/$t"
done
if HOME="$home" PATH="$work/nocurl" RIVER_MANIFEST_URL="$base/manifest.json" RIVER_INSTALL_TEST_HTTP=1 \
    "$work/nocurl/sh" "$installer" > "$work/out" 2>&1; then fail "install without curl succeeded"; fi
grep -q "'curl' not found" "$work/out" || { cat "$work/out"; fail "missing curl not reported"; }

# --- root refused ---
if [[ "$(id -u)" == "0" ]]; then
    make_release 2.4.0
    if RIVER_ALLOW_ROOT=0 HOME="$home" RIVER_MANIFEST_URL="$base/manifest.json" RIVER_INSTALL_TEST_HTTP=1 RIVER_DOWNLOAD_BASE="$base" sh "$installer" > "$work/out" 2>&1; then
        fail "root install was accepted"
    fi
    grep -q "Do not run this installer as root" "$work/out" || fail "root refusal not reported"
fi

# --- non-x86_64 refused (stub uname) ---
mkdir -p "$work/bin"
# shellcheck disable=SC2016
printf '#!/bin/sh\nif [ "$1" = "-m" ]; then echo aarch64; else echo Linux; fi\n' > "$work/bin/uname"
chmod +x "$work/bin/uname"
if PATH="$work/bin:$PATH" HOME="$home" sh "$installer" > "$work/out" 2>&1; then fail "aarch64 accepted"; fi
grep -q "only built for x86_64" "$work/out" || fail "aarch64 refusal not reported"

echo "install-sh-test: all checks passed"
