#!/bin/sh
# River desktop installer for Linux.
# Usage: curl -fsSL https://freenet.org/river/install.sh | sh
#
# Installs River for the current user, with no root needed:
#   ~/.local/bin/river                                       the app
#   ~/.local/share/applications/org.freenet.River.desktop    the menu entry
#   ~/.local/share/icons/hicolor/512x512/apps/river.png      its icon
# ~/.local/bin/river is where the app's self-updater expects to find and replace
# the binary, so River keeps itself current after this. Running the script again
# upgrades in place.
#
# How the download is checked
#   1. The current version, tarball URL, SHA-256 and size come from River's update
#      manifest (https://freenet.org/river/update/stable/manifest.json).
#   2. The same release's SHA256SUMS.txt (next to the tarball on GitHub) is fetched,
#      and its hash for the tarball must equal the manifest's hash.
#   3. The downloaded tarball must match that size and hash.
#   The script does NOT verify the manifest's signature: only the app does that
#   (and it re-checks every update it applies). The cross-check in step 2 is this
#   script's integrity check. The tarball URL must be exactly
#   https://github.com/freenet/river/releases/download/river-desktop-v<VERSION>/River-<VERSION>-linux-x86_64.tar.gz
#   for the manifest's X.Y.Z version, so freenet.org cannot point the script at
#   another repository; a bad file gets through only if both freenet.org (the
#   manifest) and the river-desktop-v<VERSION> release on GitHub (the tarball and
#   SHA256SUMS.txt) are compromised. Download is HTTPS-only.
#
# Options (environment variables):
#   XDG_DATA_HOME      base for the menu entry and icon (default: ~/.local/share).
#   RIVER_INSTALL_DIR  directory for the binary (default: ~/.local/bin). The
#                      self-updater only works for the binary where it lives.
#   RIVER_ALLOW_ROOT   set to 1 to install as root anyway (into root's HOME).
#
# NOTE: This file is mirrored at hugo-site/static/river/install.sh in
# freenet/web (served from https://freenet.org/river/install.sh). The canonical
# copy is apps/desktop/packaging/install.sh in freenet/river. The two must match
# byte for byte: copy this file over the web one whenever it changes.
# TODO: a CI check that the web copy equals this file.
#
# Unlike Freenet's install.sh this script never prompts, so it does not need
# the $0 + /dev/tty handling that `curl | sh` prompting needs. If you add a
# prompt, read the answer from /dev/tty, because stdin is the script itself.
#
# Testing only: RIVER_MANIFEST_URL points at another manifest, and
# RIVER_INSTALL_TEST_HTTP=1 allows http://, with RIVER_DOWNLOAD_BASE replacing
# https://github.com/freenet/river/releases/download
# (see apps/scripts/install-sh-test.sh).

set -eu

MANIFEST_URL="${RIVER_MANIFEST_URL:-https://freenet.org/river/update/stable/manifest.json}"
TEST_HTTP="${RIVER_INSTALL_TEST_HTTP:-0}"
DOWNLOAD_BASE="https://github.com/freenet/river/releases/download"
if [ "$TEST_HTTP" = "1" ] && [ -n "${RIVER_DOWNLOAD_BASE:-}" ]; then
    DOWNLOAD_BASE="$RIVER_DOWNLOAD_BASE"
fi

if [ -t 1 ]; then
    RED='\033[0;31m'
    GREEN='\033[0;32m'
    YELLOW='\033[1;33m'
    BLUE='\033[0;34m'
    NC='\033[0m'
else
    RED=''
    GREEN=''
    YELLOW=''
    BLUE=''
    NC=''
fi

info() { printf "${BLUE}info:${NC} %s\n" "$1"; }
success() { printf "${GREEN}success:${NC} %s\n" "$1"; }
warn() { printf "${YELLOW}warning:${NC} %s\n" "$1" >&2; }
error() { printf "${RED}error:${NC} %s\n" "$1" >&2; }
die() { error "$1"; exit 1; }

has_cmd() { command -v "$1" >/dev/null 2>&1; }

TMP=""
STAGED=""
DESKTOP_TMP=""
ICON_TMP=""
cleanup() {
    if [ -n "$TMP" ]; then
        rm -rf "$TMP"
    fi
    # Half-written staging files from an interrupted install.
    for f in "$STAGED" "$DESKTOP_TMP" "$ICON_TMP"; do
        if [ -n "$f" ]; then
            rm -f "$f"
        fi
    done
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

main() {
    # --- Platform checks ---------------------------------------------------------

    os=$(uname -s)
    if [ "$os" != "Linux" ]; then
        die "This installer is for Linux only (this is $os). On macOS and Windows, download River from https://freenet.org/river/"
    fi

    arch=$(uname -m)
    case "$arch" in
        x86_64|amd64) ;;
        *) die "River desktop is only built for x86_64 Linux (this is $arch). There is no $arch build yet." ;;
    esac

    # River is a per-user app. Under sudo, HOME is often still the user's but the
    # files would end up owned by root, and the self-updater (which runs as the
    # user) could not replace them.
    if [ "$(id -u)" = "0" ] && [ "${RIVER_ALLOW_ROOT:-0}" != "1" ]; then
        error "Do not run this installer as root or with sudo: River installs into your own home directory."
        if [ -n "${SUDO_USER:-}" ]; then
            error "Run it as yourself instead:  curl -fsSL https://freenet.org/river/install.sh | sh"
        else
            error "Log in as the user who will run River. To install into root's home anyway, set RIVER_ALLOW_ROOT=1."
        fi
        exit 1
    fi

    if [ -z "${HOME:-}" ] || [ ! -d "$HOME" ]; then
        die "HOME is not set to a directory, so there is nowhere to install."
    fi

    BIN_DIR="${RIVER_INSTALL_DIR:-$HOME/.local/bin}"
    case "$BIN_DIR" in
        /*) ;;
        *) die "RIVER_INSTALL_DIR must be an absolute path (got '$BIN_DIR')." ;;
    esac
    DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}"
    case "$DATA_DIR" in
        /*) ;;
        *) die "XDG_DATA_HOME must be an absolute path (got '$DATA_DIR')." ;;
    esac
    APP_DIR="$DATA_DIR/applications"
    ICON_DIR="$DATA_DIR/icons/hicolor/512x512/apps"

    # --- Tools -------------------------------------------------------------------

    for tool in curl tar gzip sha256sum wc sed awk tr grep mktemp mv cp chmod mkdir; do
        has_cmd "$tool" || die "Required tool '$tool' not found."
    done

    if [ "$TEST_HTTP" = "1" ]; then
        CURL_PROTO='=https,http'
    else
        CURL_PROTO='=https'
    fi

    # fetch <url> <output file> [max bytes]
    fetch() {
        # curl only: wget's --https-only does not stop plain http URLs or https->http
        # redirects outside recursive mode, and GitHub release downloads redirect.
        curl --proto "$CURL_PROTO" --proto-redir "$CURL_PROTO" --tlsv1.2 -fsSL --retry 2 \
            --max-filesize "${3:-1048576}" -o "$2" "$1"
    }

    TMP=$(mktemp -d "${TMPDIR:-/tmp}/river-install.XXXXXX")

    # --- Manifest ----------------------------------------------------------------

    info "Fetching the River release manifest..."
    fetch "$MANIFEST_URL" "$TMP/manifest.json" || die "Could not download $MANIFEST_URL"

    # The manifest is flat JSON with no commas or braces inside values. Put each
    # field on its own line (whitespace removed) and pick out what is needed.
    # shellcheck disable=SC2020  # three one-character mappings, written out for clarity
    tr -d ' \t\r\n' < "$TMP/manifest.json" | tr '{},' '\n\n\n' > "$TMP/manifest.lines"

    VERSION=$(sed -n 's/^"version":"\([^"]*\)"$/\1/p' "$TMP/manifest.lines" | head -n 1)
    artifact_field() {
        awk -v key="$1" '
            $0 == "\"linux-x86_64\":" { inart = 1; next }
            inart && $0 == "" { exit }
            inart && index($0, "\"" key "\":") == 1 {
                v = substr($0, length(key) + 4)
                gsub(/^"|"$/, "", v)
                print v
                exit
            }' "$TMP/manifest.lines"
    }
    URL=$(artifact_field url)
    SHA=$(artifact_field sha256)
    SIZE=$(artifact_field size)

    if [ -z "$VERSION" ] || [ -z "$URL" ] || [ -z "$SHA" ] || [ -z "$SIZE" ]; then
        die "The manifest has no linux-x86_64 release (version, url, sha256 and size are all needed)."
    fi

    case "$VERSION" in
        ""|*[!0-9A-Za-z.+-]*) die "The manifest's version '$VERSION' is not valid." ;;
    esac
    case "$SHA" in
        *[!0-9a-f]*) die "The manifest's sha256 is not lowercase hex." ;;
    esac
    [ "${#SHA}" = "64" ] || die "The manifest's sha256 is not 64 characters."
    case "$SIZE" in
        ""|*[!0-9]*) die "The manifest's size '$SIZE' is not a number." ;;
    esac
    # Build the one URL the tarball may have from the validated version, and require
    # equality. Anything else (other host, other repo, dot segments) is refused.
    if ! printf '%s\n' "$VERSION" | grep -qE '^[0-9]+\.[0-9]+\.[0-9]+$'; then
        die "The manifest's version '$VERSION' is not X.Y.Z."
    fi
    TARBALL_NAME="River-$VERSION-linux-x86_64.tar.gz"
    RELEASE_URL="$DOWNLOAD_BASE/river-desktop-v$VERSION"
    EXPECTED_URL="$RELEASE_URL/$TARBALL_NAME"
    if [ "$URL" != "$EXPECTED_URL" ]; then
        die "The manifest's download URL is not $EXPECTED_URL: $URL"
    fi
    SUMS_URL="$RELEASE_URL/SHA256SUMS.txt"

    # --- Cross-check against SHA256SUMS.txt --------------------------------------

    info "Fetching SHA256SUMS.txt to cross-check the checksum..."
    fetch "$SUMS_URL" "$TMP/SHA256SUMS.txt" || die "Could not download $SUMS_URL"
    SUMS_HASH=$(awk -v name="$TARBALL_NAME" '$2 == name || $2 == "*" name { print $1; exit }' "$TMP/SHA256SUMS.txt")
    [ -n "$SUMS_HASH" ] || die "SHA256SUMS.txt has no entry for $TARBALL_NAME."
    if [ "$SUMS_HASH" != "$SHA" ]; then
        die "The manifest and SHA256SUMS.txt disagree about $TARBALL_NAME ($SHA vs $SUMS_HASH). Not installing."
    fi

    # --- Download and verify -----------------------------------------------------

    info "Downloading River $VERSION..."
    fetch "$URL" "$TMP/$TARBALL_NAME" "$SIZE" || die "Could not download $URL"

    ACTUAL_SIZE=$(wc -c < "$TMP/$TARBALL_NAME" | tr -d ' ')
    [ "$ACTUAL_SIZE" = "$SIZE" ] || die "Downloaded $ACTUAL_SIZE bytes, expected $SIZE. Not installing."
    ACTUAL_SHA=$(sha256sum "$TMP/$TARBALL_NAME" | awk '{print $1}')
    [ "$ACTUAL_SHA" = "$SHA" ] || die "The download's SHA-256 ($ACTUAL_SHA) does not match $SHA. Not installing."
    success "Checksum verified."

    # --- Unpack ------------------------------------------------------------------

    mkdir "$TMP/unpacked"
    # Refuse archives with absolute or parent-relative paths before extracting.
    tar -tzf "$TMP/$TARBALL_NAME" > "$TMP/members" || die "The tarball cannot be read."
    if grep -qE '(^/|(^|/)\.\.(/|$))' "$TMP/members"; then
        die "The tarball contains unsafe paths. Not installing."
    fi
    tar -xzf "$TMP/$TARBALL_NAME" -C "$TMP/unpacked" || die "Could not unpack the tarball."

    SRC="$TMP/unpacked/River-$VERSION-linux-x86_64"
    for f in river org.freenet.River.desktop river.png; do
        if [ ! -f "$SRC/$f" ] || [ -L "$SRC/$f" ]; then
            die "The tarball is missing $f."
        fi
    done

    chmod 755 "$SRC/river"
    reported=$("$SRC/river" --version 2>&1) \
        || die "The downloaded river could not run (a missing system library?): $reported"
    [ "$reported" = "river $VERSION" ] || die "The downloaded binary reports '$reported', expected 'river $VERSION'."

    # --- Install -----------------------------------------------------------------

    # The desktop entry's Exec line cannot carry these characters in a path safely.
    case "$BIN_DIR" in
        *[\"\`\$\\%]*) die "The install directory '$BIN_DIR' contains one of \" \` \$ \\ %, which a desktop entry cannot hold. Choose another RIVER_INSTALL_DIR." ;;
    esac

    mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"

    # Stage next to the target, then rename: replacing a running river is safe and
    # an interrupted install never leaves a half-written binary. (This is also how
    # the app's self-updater replaces it.)
    STAGED="$BIN_DIR/.river-install-$$"
    cp "$SRC/river" "$STAGED"
    chmod 755 "$STAGED"
    mv -f "$STAGED" "$BIN_DIR/river"

    # The menu launcher may not have ~/.local/bin on its PATH, so name the binary
    # by its full path.
    DESKTOP_TMP="$APP_DIR/.org.freenet.River.desktop.$$"
    while IFS= read -r line || [ -n "$line" ]; do
        case "$line" in
            Exec=river) printf 'Exec="%s"\n' "$BIN_DIR/river" ;;
            *) printf '%s\n' "$line" ;;
        esac
    done < "$SRC/org.freenet.River.desktop" > "$DESKTOP_TMP"
    chmod 644 "$DESKTOP_TMP"
    mv -f "$DESKTOP_TMP" "$APP_DIR/org.freenet.River.desktop"

    ICON_TMP="$ICON_DIR/.river.png.$$"
    cp "$SRC/river.png" "$ICON_TMP"
    chmod 644 "$ICON_TMP"
    mv -f "$ICON_TMP" "$ICON_DIR/river.png"

    if has_cmd update-desktop-database; then
        update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
    fi
    if has_cmd gtk-update-icon-cache; then
        gtk-update-icon-cache -q -t "$DATA_DIR/icons/hicolor" >/dev/null 2>&1 || true
    fi

    success "River $VERSION installed to $BIN_DIR/river"

    # --- Follow-ups --------------------------------------------------------------

    case ":$PATH:" in
        *":$BIN_DIR:"*) ;;
        *)
            warn "$BIN_DIR is not on your PATH, so typing 'river' will not find it."
            echo "  Add it with:  export PATH=\"$BIN_DIR:\$PATH\""
            echo "  (put that line in your shell's startup file to keep it)"
            ;;
    esac

    if has_cmd ldconfig; then
        if ! ldconfig -p 2>/dev/null | grep -q 'libfontconfig\.so\.1'; then
            warn "libfontconfig.so.1 was not found. River still starts, with fewer fonts."
            echo "  Install it with your package manager: libfontconfig1 (Debian, Ubuntu) or fontconfig (Fedora, Arch)."
        fi
    fi

    echo
    echo "Start River from your applications menu, or run:  $BIN_DIR/river"
    echo "River needs a Freenet node on this computer; it offers to install one if none is running."
    echo "To upgrade later, River updates itself, or run this installer again."
}

# Everything is inside main so a truncated download runs nothing.
main "$@"
