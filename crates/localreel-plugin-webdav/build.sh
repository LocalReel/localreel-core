#!/bin/sh
# Builds the WebDAV plugin and stages an old-format .lrplug package directory in pkg/.
set -e
cd "$(dirname "$0")"
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  case "$CARGO_TARGET_DIR" in
    /*) ;;
    *) CARGO_TARGET_DIR="$PWD/$CARGO_TARGET_DIR"; export CARGO_TARGET_DIR ;;
  esac
fi
target_dir="${CARGO_TARGET_DIR:-target}"
cargo build --release --locked --offline -j 1 -p localreel-plugin-webdav
mkdir -p pkg/bin
cp manifest.json pkg/manifest.json
cp "$target_dir/release/webdav-plugin" pkg/bin/webdav-plugin
# The committed manifest targets Windows (bin/webdav-plugin.exe); on Unix the
# staged manifest names the extensionless binary.
sed -i 's#bin/webdav-plugin\.exe#bin/webdav-plugin#' pkg/manifest.json
echo "plugin staged in pkg/"
