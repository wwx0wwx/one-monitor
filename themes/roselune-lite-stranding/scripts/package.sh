#!/bin/sh
set -eu

short=$(node --input-type=module -e 'import theme from "./theme.json" with { type: "json" }; process.stdout.write(theme.short)')
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "release" "$stage/$short"
cp -R theme.json dist "$stage/$short/"
if [ -f preview.png ]; then cp preview.png "$stage/$short/"; fi
COPYFILE_DISABLE=1 tar -czf release/theme.tar.gz -C "$stage" "$short"
gzip -t release/theme.tar.gz
