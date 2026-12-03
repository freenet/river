#!/usr/bin/env bash
#
# Build the UI the way `publish-river` does (`cargo make build-ui`: release
# profile, UI_FEATURES = "", default features) and fail unless the bundle
# contains the "Anyone can join (needs moderation)" control, i.e. unless
# `open-admission-ui` reached the published shape. Run from the repository root.
# Run it AFTER anything that serves target/dx/river-ui/release/web/public,
# because it replaces that output.

set -euo pipefail

PUBLIC=target/dx/river-ui/release/web/public
LABEL='Anyone can join (needs moderation)'

rm -rf "$PUBLIC"
cargo make build-ui
# The build edits ui/Dioxus.toml for the publish base path; put it back.
git checkout -- ui/Dioxus.toml

if [ -z "$(find "$PUBLIC" -type f -name '*.wasm' -print -quit 2>/dev/null)" ]; then
  echo "ERROR: the publish-shaped build wrote no .wasm under $PUBLIC" >&2
  exit 1
fi
if grep -rqF "$LABEL" "$PUBLIC"; then
  echo "ok: the publish-shaped bundle contains \"$LABEL\""
else
  echo "ERROR: the publish-shaped bundle does not contain \"$LABEL\"; open-admission-ui is not in the published build" >&2
  exit 1
fi
