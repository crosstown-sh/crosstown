#!/bin/sh
# Rebuild the checked-in bundle resources and documentation previews on macOS.
set -eu
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
tool="$(xcode-select -p)/../Applications/Icon Composer.app/Contents/Executables/ictool"
source_icon=assets/Crosstown.icon
xcrun actool --compile "$work" --platform macosx --minimum-deployment-target 13.0 \
  --target-device mac --app-icon Crosstown --output-partial-info-plist "$work/Info.plist" \
  --output-format human-readable-text --warnings --errors --notices "$source_icon"
for appearance in Default Dark; do
  "$tool" "$source_icon" --export-image --platform macOS --rendition "$appearance" \
    --width 256 --height 256 --scale 1 --output-file "$work/$appearance.png"
done
cp "$work/Crosstown.icns" "$work/Assets.car" assets/
cp "$work/Default.png" docs/images/icon-light.png
cp "$work/Dark.png" docs/images/icon-dark.png
