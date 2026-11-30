#!/bin/bash
# Builds target/VolumeWizard.app — a real menu-bar app you can double-click.
#
# Why a bundle: macOS only shows the "allow audio recording" prompt for an app
# that declares NSAudioCaptureUsageDescription. A bare binary gets no prompt
# and its taps receive pure silence (the app you adjust just goes quiet).
set -euo pipefail
cd "$(dirname "$0")"

if ! command -v cargo >/dev/null 2>&1; then
  export RUSTUP_HOME="$PWD/.toolchain/rustup" CARGO_HOME="$PWD/.toolchain/cargo"
  export PATH="$PWD/.toolchain/cargo/bin:$PATH"
fi
cargo build --release

APP="target/VolumeWizard.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp target/release/volumewizard "$APP/Contents/MacOS/volumewizard"

cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>VolumeWizard</string>
  <key>CFBundleDisplayName</key><string>VolumeWizard</string>
  <key>CFBundleIdentifier</key><string>local.volumewizard</string>
  <key>CFBundleExecutable</key><string>volumewizard</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSMinimumSystemVersion</key><string>14.2</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSAudioCaptureUsageDescription</key>
  <string>VolumeWizard passes an app's sound through itself so it can turn that app up or down.</string>
</dict>
</plist>
PLIST

# Ad-hoc signature so macOS can remember the permission for this build.
codesign --force --sign - "$APP" >/dev/null 2>&1 || echo "warning: codesign failed; permission may not stick"

echo "Built $APP"
echo "Run it with:  open $APP"
