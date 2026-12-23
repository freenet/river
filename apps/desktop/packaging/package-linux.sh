#!/bin/bash
# Package a built Linux `river` binary as River-<version>-linux-<arch>.tar.gz.
#
#   package-linux.sh <river binary> <version> <output dir>
#
# The tarball holds one directory with the binary, org.freenet.River.desktop, a 512 px icon,
# the licence and a README that says where to copy them. It does not install anything.
# Run by .github/workflows/release-desktop.yml; also fine to run locally.

set -euo pipefail

BIN="${1:?usage: package-linux.sh <river binary> <version> <output dir>}"
VERSION="${2:?version required}"
OUT_DIR="${3:?output dir required}"

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$HERE/../../.." && pwd)"

[[ -x "$BIN" ]] || { echo "package-linux.sh: $BIN is not an executable" >&2; exit 1; }

# The binary must be the version being released. --version needs no display or GPU.
reported="$("$BIN" --version)"
if [[ "$reported" != "river $VERSION" ]]; then
    echo "package-linux.sh: $BIN reports '$reported', expected 'river $VERSION'" >&2
    exit 1
fi

case "$(uname -m)" in
    x86_64) ARCH=x86_64 ;;
    aarch64) ARCH=aarch64 ;;
    *) echo "package-linux.sh: unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac

NAME="River-$VERSION-linux-$ARCH"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
DIR="$STAGE/$NAME"
mkdir -p "$DIR"

install -m 0755 "$BIN" "$DIR/river"
install -m 0644 "$HERE/linux/org.freenet.River.desktop" "$DIR/org.freenet.River.desktop"
install -m 0644 "$HERE/icons/river.png" "$DIR/river.png"
install -m 0644 "$REPO_ROOT/LICENSE" "$DIR/LICENSE"
cat > "$DIR/README.txt" <<EOF
River $VERSION for Linux ($ARCH)

Run ./river to start. River finds the Freenet node on this computer, or offers to
install it.

New users do not need River in the browser first: this preview sets up River's
storage on your Freenet node itself. The first time, the app asks Freenet for
permission: press the button in the app to open a page in your browser, on your
Freenet node's own address (not River), and choose Allow there.
If you used River in your web browser on this computer before, your rooms from
earlier versions come over by themselves. If some are missing, open Settings and
choose "Look for rooms"; this can also bring back rooms you left long ago. A few
very old rooms, and your earlier name in a room you have since rejoined, come back
only through River in the browser: open it on this computer and choose "Look for
rooms from older versions".

To add River to your applications menu:

  mkdir -p ~/.local/bin ~/.local/share/applications ~/.local/share/icons/hicolor/512x512/apps
  cp river ~/.local/bin/
  cp org.freenet.River.desktop ~/.local/share/applications/
  cp river.png ~/.local/share/icons/hicolor/512x512/apps/

~/.local/bin must be on your PATH for the menu entry to start it.

If you installed an earlier River, then after copying the files above remove its old menu
entry, which had another name and would show River twice:

  rm -f ~/.local/share/applications/river.desktop

River needs libxkbcommon (plus libxkbcommon-x11 on X11: package libxkbcommon-x11-0 on
Debian and Ubuntu, libxkbcommon-x11 on Fedora and Arch) and libwayland-client (installed
on most desktops) and a GPU driver with Vulkan support. It also loads libfontconfig.so.1
(package libfontconfig1 on Debian and Ubuntu, fontconfig on Fedora and Arch) to find your
system fonts; without it River still starts, with fewer fonts to fall back on.
Spellcheck uses installed system Hunspell dictionaries (such as hunspell-en-us on
Debian and Ubuntu, hunspell-en_us on Arch, or hunspell-en-US on Fedora, in /usr/share/hunspell or
~/.local/share/hunspell); without a dictionary River starts normally without spellcheck.

Source: https://github.com/freenet/river
EOF

# Fixed owner, order and timestamps, so the archive depends only on its contents.
mtime="${SOURCE_DATE_EPOCH:-$(git -C "$REPO_ROOT" log -1 --format=%ct)}"
mkdir -p "$OUT_DIR"
ARCHIVE="$(cd "$OUT_DIR" && pwd)/$NAME.tar.gz"
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$mtime" --mode=u+rwX,go+rX,go-w \
    -C "$STAGE" -cf - "$NAME" | gzip -n -9 > "$ARCHIVE"

# The newest glibc symbol version the binary needs is the oldest glibc it runs on.
glibc="$(objdump -T "$BIN" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -n1 || true)"
echo "Requires at least: ${glibc:-unknown glibc}"
echo "$ARCHIVE"
tar -tvzf "$ARCHIVE"
