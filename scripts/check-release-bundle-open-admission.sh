#!/usr/bin/env bash
#
# Build the UI the way `publish-river` does (`cargo make build-ui`: release
# profile, UI_FEATURES = "", default features) and fail unless the bundle
# contains the create-room "Anyone can join" checkbox, i.e. unless
# `open-admission-ui` reached the published shape. Run from the repository root.
# Run it AFTER anything that serves target/dx/river-ui/release/web/public,
# because it replaces that output.

set -euo pipefail

PUBLIC=target/dx/river-ui/release/web/public
# The test id exists only in the create-room control, which `open-admission-ui`
# gates, so a build without the feature drops it. The visible label text cannot
# be the marker: the edit modal uses the same words for closing an already open
# room, which is never gated, so it is in every build.
LABEL='create-room-anyone-can-join-checkbox'

rm -rf "$PUBLIC"
cargo make build-ui
# The build edits ui/Dioxus.toml for the publish base path; put it back.
git checkout -- ui/Dioxus.toml

# Only the UI's own wasm counts: the contract/delegate wasm under contracts/ is
# not the UI, and a grep over the whole directory could match an unrelated file.
mapfile -t ui_wasm < <(find "$PUBLIC" -type f -name 'river-ui*.wasm')
if [ "${#ui_wasm[@]}" -ne 1 ] || [ ! -s "${ui_wasm[0]}" ]; then
  echo "ERROR: expected exactly one nonempty river-ui*.wasm under $PUBLIC, found ${#ui_wasm[@]}: ${ui_wasm[*]:-}" >&2
  exit 1
fi
echo "checking ${ui_wasm[0]} ($(stat -c %s "${ui_wasm[0]}") bytes)"
if grep -qaF "$LABEL" "${ui_wasm[0]}"; then
  echo "ok: the publish-shaped bundle contains \"$LABEL\""
else
  echo "ERROR: the publish-shaped bundle does not contain \"$LABEL\"; open-admission-ui is not in the published build" >&2
  exit 1
fi
