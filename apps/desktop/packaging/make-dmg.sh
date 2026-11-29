#!/bin/bash
# Build River-<version>.dmg: River.app plus an /Applications link, so a user opens the
# image and drags River into Applications (the same install Freenet.dmg gives).
#
#   make-dmg.sh <River.app> <version> <output dir>
#
# With CODESIGN_IDENTITY, EXPECTED_TEAM_ID, ASC_API_KEY_PATH, ASC_API_KEY_ID and
# ASC_API_ISSUER_ID all set, it also signs the image, notarizes it, staples it and checks
# it the way Gatekeeper will. With none of them set it writes an unsigned image (used by
# pull requests and dry runs, so the packaging is rehearsed without secrets). Setting only
# some of them is an error.
#
# Pass an already signed, notarized and stapled River.app when signing: the app is copied
# into the image as is, and the image is checked to hold a bundle with the same signature.
# Plain hdiutil, as in freenet-core's scripts/package-macos.sh but without create-dmg: the
# image has no background or window layout.
#
# The image is a compressed (UDZO) HFS+ volume. The update zip
# (River-<version>-macos-universal.zip) is a separate asset and is not touched here.

set -euo pipefail

APP="${1:?usage: make-dmg.sh <River.app> <version> <output dir>}"
VERSION="${2:?version required}"
OUT_DIR="${3:?output dir required}"
[[ -d "$APP" ]] || { echo "make-dmg.sh: $APP is not a directory" >&2; exit 1; }
[[ "$(basename "$APP")" == "River.app" ]] || { echo "make-dmg.sh: expected a bundle named River.app" >&2; exit 1; }

signing_vars=(CODESIGN_IDENTITY EXPECTED_TEAM_ID ASC_API_KEY_PATH ASC_API_KEY_ID ASC_API_ISSUER_ID)
set_count=0
for v in "${signing_vars[@]}"; do
    if [[ -n "${!v:-}" ]]; then set_count=$((set_count + 1)); fi
done
if [[ "$set_count" -ne 0 && "$set_count" -ne "${#signing_vars[@]}" ]]; then
    echo "make-dmg.sh: ${signing_vars[*]} must all be set or all unset" >&2
    exit 1
fi
SIGN=false
if [[ "$set_count" -ne 0 ]]; then
    SIGN=true
    [[ -f "$ASC_API_KEY_PATH" ]] || { echo "make-dmg.sh: $ASC_API_KEY_PATH not found" >&2; exit 1; }
fi

WORK="$(mktemp -d)"
MOUNT="$WORK/mount"
attached=false
cleanup() {
    if [[ "$attached" == true ]]; then
        # Forced: the image is read-only, so no data is at risk, and a busy detach must not
        # fail a release whose image just passed the checks.
        hdiutil detach -force "$MOUNT" > /dev/null 2>&1 || echo "make-dmg.sh: could not detach $MOUNT" >&2
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

mkdir -p "$OUT_DIR"
DMG="$OUT_DIR/River-$VERSION.dmg"
rm -f "$DMG"

echo ">> Staging River.app and the Applications link"
STAGE="$WORK/stage"
mkdir -p "$STAGE"
# ditto keeps the signature's extended attributes and the executable bit.
ditto "$APP" "$STAGE/River.app"
ln -s /Applications "$STAGE/Applications"

echo ">> Creating $DMG"
hdiutil create -volname "River" -srcfolder "$STAGE" -fs HFS+ -format UDZO -ov "$DMG"

if [[ "$SIGN" == true ]]; then
    echo ">> Signing the DMG"
    codesign --force --timestamp --sign "$CODESIGN_IDENTITY" "$DMG"
    codesign --verify --strict --verbose=2 "$DMG"
    info="$(codesign --display --verbose=4 "$DMG" 2>&1)"
    echo "$info"
    grep -qxF "TeamIdentifier=$EXPECTED_TEAM_ID" <<<"$info" \
        || { echo "make-dmg.sh: the DMG is not signed by team $EXPECTED_TEAM_ID" >&2; exit 1; }
    grep -qxF "Authority=$CODESIGN_IDENTITY" <<<"$info" \
        || { echo "make-dmg.sh: the DMG is not signed by '$CODESIGN_IDENTITY'" >&2; exit 1; }

    echo ">> Notarizing the DMG"
    xcrun notarytool submit "$DMG" \
        --key "$ASC_API_KEY_PATH" --key-id "$ASC_API_KEY_ID" --issuer "$ASC_API_ISSUER_ID" \
        --wait --output-format json > "$WORK/notary.json"
    cat "$WORK/notary.json"
    echo
    status="$(plutil -extract status raw -o - "$WORK/notary.json")"
    id="$(plutil -extract id raw -o - "$WORK/notary.json")"
    if [[ "$status" != "Accepted" ]]; then
        echo "make-dmg.sh: notarization status is '$status'; the log says why:" >&2
        xcrun notarytool log "$id" \
            --key "$ASC_API_KEY_PATH" --key-id "$ASC_API_KEY_ID" --issuer "$ASC_API_ISSUER_ID" >&2 || true
        exit 1
    fi

    echo ">> Stapling the DMG"
    xcrun stapler staple "$DMG"
    xcrun stapler validate "$DMG"

    echo ">> Gatekeeper assessment of the DMG"
    assessment="$(spctl -a -t open --context context:primary-signature -v "$DMG" 2>&1)"
    echo "$assessment"
    grep -q 'source=Notarized Developer ID' <<<"$assessment" \
        || { echo "make-dmg.sh: Gatekeeper does not accept $DMG as a notarized Developer ID image" >&2; exit 1; }
fi

# Check what users will open: the contents, and (when signing) that the app's signature
# survived the copy into the image.
echo ">> Checking the image contents"
mkdir -p "$MOUNT"
hdiutil attach -nobrowse -readonly -mountpoint "$MOUNT" "$DMG" > /dev/null
attached=true
[[ -d "$MOUNT/River.app" ]] || { echo "make-dmg.sh: River.app is missing from the image" >&2; exit 1; }
[[ -L "$MOUNT/Applications" && "$(readlink "$MOUNT/Applications")" == "/Applications" ]] \
    || { echo "make-dmg.sh: the Applications link is missing or wrong" >&2; exit 1; }
[[ -x "$MOUNT/River.app/Contents/MacOS/river" ]] \
    || { echo "make-dmg.sh: the app executable is missing or not executable in the image" >&2; exit 1; }
if [[ "$SIGN" == true ]]; then
    codesign --verify --deep --strict --verbose=2 "$MOUNT/River.app"
    xcrun stapler validate "$MOUNT/River.app"
    info="$(codesign --display --verbose=4 "$MOUNT/River.app" 2>&1)"
    grep -qxF "TeamIdentifier=$EXPECTED_TEAM_ID" <<<"$info" \
        || { echo "make-dmg.sh: the app in the image is not signed by team $EXPECTED_TEAM_ID" >&2; exit 1; }
fi
echo ">> $DMG"
