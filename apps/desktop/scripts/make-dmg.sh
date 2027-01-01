#!/bin/bash
# make-dmg.sh <app> <out.dmg> — the installer disk image, built from an app that is already stapled
# (DBSYNC-130).
#
# Tauri builds its .dmg at build time, before notarization, so the app inside it carries no ticket of
# its own: dragged out and opened on a Mac with no network, Gatekeeper cannot check it and warns. This
# image is made after `stapler staple`, so the app inside is the stapled one. It holds the app and an
# /Applications link, nothing else. It does not sign the image: the caller signs, notarizes and
# staples it, which keeps this script testable without an identity.
set -euo pipefail

if [ "$#" -ne 2 ]; then
  echo "usage: make-dmg.sh <app> <out.dmg>" >&2
  exit 2
fi
APP=$1
OUT=$2

case "$APP" in
  *.app | *.app/) ;;
  *) echo "make-dmg: $APP is not a .app bundle" >&2; exit 1 ;;
esac
APP=${APP%/}
if [ ! -d "$APP/Contents" ]; then
  echo "make-dmg: $APP is not an app bundle (no Contents folder)" >&2
  exit 1
fi
case "$OUT" in
  *.dmg) ;;
  *) echo "make-dmg: $OUT does not end in .dmg" >&2; exit 1 ;;
esac
# Never replace an image: the caller decides which file is the installer, and a stale one left in
# place would be signed and shipped as if it were new.
if [ -e "$OUT" ]; then
  echo "make-dmg: $OUT already exists" >&2
  exit 1
fi

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
# ditto, not cp: it keeps the bundle's symlinks, extended attributes and the stapled ticket.
ditto "$APP" "$STAGE/$(basename "$APP")"
ln -s /Applications "$STAGE/Applications"

# hdiutil sometimes fails on CI runners with "Resource busy"; a retry is what Tauri's own bundler does.
for attempt in 1 2 3; do
  if hdiutil create -quiet -volname DropboxSyncDesktop -srcfolder "$STAGE" -fs HFS+ \
       -format UDZO "$OUT"; then
    echo "make-dmg: $OUT"
    exit 0
  fi
  rm -f "$OUT"
  echo "make-dmg: hdiutil create failed (attempt $attempt of 3)" >&2
  sleep $((attempt * 5))
done
exit 1
