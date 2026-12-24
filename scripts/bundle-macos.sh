#!/usr/bin/env bash
# Wraps the release build in target/release/ConsoleCast.app.
#
#   cargo build --release && scripts/bundle-macos.sh         the app
#   cargo build --release && scripts/bundle-macos.sh --dmg   and a .dmg to share
#
# If scripts/build-ffmpeg-macos.sh was run, its ffmpeg goes into the app.
#
# The bundle is ad-hoc signed: it runs on the Mac that built it. On other Macs
# people have to allow it once in System Settings → Privacy & Security, unless
# you sign it with a Developer ID and notarize it.

set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
bin="$root/target/release/consolecast"
app="$root/target/release/ConsoleCast.app"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)"

[ -x "$bin" ] || { echo "Build first: cargo build --release" >&2; exit 1; }

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin" "$app/Contents/MacOS/ConsoleCast"
cp "$root/LICENSE" "$app/Contents/Resources/LICENSE.txt"
cp "$root/installer/THIRD-PARTY.txt" "$app/Contents/Resources/"
ffmpeg="$root/target/ffmpeg/ffmpeg"
if [ -x "$ffmpeg" ]; then
	cp "$ffmpeg" "$app/Contents/MacOS/ffmpeg"
	codesign --force --sign - "$app/Contents/MacOS/ffmpeg"
fi

# Icon: .icns from the 256 px PNG.
iconset="$(mktemp -d)/ConsoleCast.iconset"
mkdir -p "$iconset"
for s in 16 32 64 128 256; do
	sips -z $s $s "$root/assets/consolecast-256.png" --out "$iconset/icon_${s}x${s}.png" >/dev/null
done
cp "$iconset/icon_32x32.png" "$iconset/icon_16x16@2x.png"
cp "$iconset/icon_64x64.png" "$iconset/icon_32x32@2x.png"
cp "$iconset/icon_256x256.png" "$iconset/icon_128x128@2x.png"
rm "$iconset/icon_64x64.png"
iconutil -c icns "$iconset" -o "$app/Contents/Resources/ConsoleCast.icns"

cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key><string>ConsoleCast</string>
	<key>CFBundleDisplayName</key><string>ConsoleCast</string>
	<key>CFBundleIdentifier</key><string>io.github.devsyd11.consolecast</string>
	<key>CFBundleExecutable</key><string>ConsoleCast</string>
	<key>CFBundleIconFile</key><string>ConsoleCast</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleVersion</key><string>$version</string>
	<key>CFBundleShortVersionString</key><string>$version</string>
	<key>LSMinimumSystemVersion</key><string>${MIN_MACOS:-12.0}</string>
	<key>NSHighResolutionCapable</key><true/>
	<key>LSApplicationCategoryType</key><string>public.app-category.video</string>
	<!-- No App Nap: macOS would slow ConsoleCast down whenever its window is
	     hidden (e.g. behind Live Producer), stalling Remote Play and the stream. -->
	<key>NSAppSleepDisabled</key><true/>
	<key>NSLocalNetworkUsageDescription</key>
	<string>ConsoleCast connects to your PS5 or PS4 on your home network with Remote Play.</string>
	<key>NSCameraUsageDescription</key>
	<string>ConsoleCast puts your webcam, in a frame, over the game on your stream.</string>
	<key>NSMicrophoneUsageDescription</key>
	<string>ConsoleCast mixes your microphone into the game audio on your stream.</string>
</dict>
</plist>
EOF

codesign --force --sign - "$app"
codesign --verify --deep --strict "$app"
echo "Made $app"

if [ "${1:-}" = --dmg ]; then
	case "$(uname -m)" in arm64) arch=Apple-silicon ;; *) arch=Intel ;; esac
	dmg="$root/target/release/ConsoleCast-$version-Mac-$arch.dmg"
	folder="$(mktemp -d)"
	cp -R "$app" "$folder/"
	ln -s /Applications "$folder/Applications"
	# hdiutil sometimes says "Resource busy" for a moment.
	for try in 1 2 3 4 5; do
		hdiutil create -volname ConsoleCast -srcfolder "$folder" -fs HFS+ -format UDZO -ov "$dmg" && break
		[ "$try" = 5 ] && exit 1
		sleep 5
	done
	echo "Made $dmg"
fi
