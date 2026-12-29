#!/bin/bash
# Release gate (DBSYNC-95, DBSYNC-123): the app bundle ships exactly one appex.
#
#   check-bundle-appexes.sh <path-to-.app>
#
# Exits 0 only when Contents/PlugIns holds one entry, DropboxSyncFileProvider.appex, as a real directory.
# Anything else fails: a hidden entry, another spelling of the name, a non-appex bundle or a symlink.
# Runs under the macOS /bin/bash (3.2). release.yml and ci.yml call it; check-bundle-appexes.test.mjs tests it.
set -euo pipefail

REQUIRED="DropboxSyncFileProvider.appex"

if [ $# -ne 1 ] || [ -z "$1" ]; then
  echo "::error::usage: check-bundle-appexes.sh <path-to-.app>"
  exit 2
fi
PLUGINS="$1/Contents/PlugIns"

if [ -L "$PLUGINS" ]; then
  echo "::error::$PLUGINS is a symlink; it must be a real directory"
  exit 1
fi
if [ ! -d "$PLUGINS" ]; then
  echo "::error::$PLUGINS does not exist or is not a directory; $REQUIRED is missing"
  exit 1
fi

# dotglob: a plain glob skips hidden names. Names are compared as strings below, because the macOS file
# system is usually case-insensitive and `-d` would accept another spelling.
shopt -s nullglob dotglob
ENTRIES=("$PLUGINS"/*)

FOUND=0
FAILED=0
# The "+" form: on Bash 3.2, expanding an empty array under `set -u` is an unbound-variable error.
for ENTRY in "${ENTRIES[@]+"${ENTRIES[@]}"}"; do
  NAME=${ENTRY##*/}
  if [ "$NAME" = "$REQUIRED" ]; then
    FOUND=1
  else
    echo "::error::unexpected entry $NAME in $PLUGINS; only $REQUIRED ships"
    FAILED=1
  fi
done

if [ "$FOUND" -ne 1 ]; then
  echo "::error::required appex $REQUIRED is missing from $PLUGINS"
  FAILED=1
elif [ -L "$PLUGINS/$REQUIRED" ]; then
  echo "::error::$REQUIRED in $PLUGINS is a symlink; it must be a real directory"
  FAILED=1
elif [ ! -d "$PLUGINS/$REQUIRED" ]; then
  echo "::error::$REQUIRED in $PLUGINS is not a directory"
  FAILED=1
fi

if [ "$FAILED" -ne 0 ]; then
  exit 1
fi
echo "bundle-appexes: OK"
