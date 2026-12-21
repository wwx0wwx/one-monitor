#!/bin/sh
set -eu

# Flat layout matching .github/workflows/release-theme.yml and hub/src/frontend.rs:
# dist/, theme.json and optional preview.png sit directly at archive root.
mkdir -p release
set -- dist theme.json
if [ -f preview.png ]; then
  set -- "$@" preview.png
fi
COPYFILE_DISABLE=1 tar -czf release/theme.tar.gz "$@"
gzip -t release/theme.tar.gz
