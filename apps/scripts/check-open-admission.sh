#!/usr/bin/env bash
#
# Fail unless the desktop binary given has the open-room ("Anyone can join") controls: the
# create dialog's checkbox and the room details toggle. The desktop counterpart of
# scripts/check-release-bundle-open-admission.sh, which checks the web UI's published bundle.
# The markers are the two checkboxes' element keys, which no other key contains (the visible label
# text is not used: other strings could carry the same words). It shows the keys are compiled in,
# not that the controls are reachable; the river-app view tests check that.
#
# Usage: apps/scripts/check-open-admission.sh <path to the river binary>

set -euo pipefail

BIN=${1:?usage: $0 <path to the river binary>}
if [ ! -s "$BIN" ]; then
  echo "ERROR: $BIN is missing or empty" >&2
  exit 1
fi

status=0
for marker in room-anyone-can-join-checkbox details-anyone-can-join-checkbox; do
  if grep -qaF "$marker" "$BIN"; then
    echo "ok: $BIN contains \"$marker\""
  else
    echo "ERROR: $BIN does not contain \"$marker\"; the desktop app lost an Anyone can join control" >&2
    status=1
  fi
done
exit $status
