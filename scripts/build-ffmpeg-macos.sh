#!/usr/bin/env bash
# Builds a small ffmpeg for ConsoleCast.app at target/ffmpeg/ffmpeg. Everything
# that isn't part of macOS is linked in, so it runs on Macs without Homebrew.
#
#   scripts/build-ffmpeg-macos.sh && scripts/bundle-macos.sh
#
# Needs Homebrew (https://brew.sh) and the Xcode Command Line Tools.

set -euo pipefail
version=8.1.4
sha256=8155bdaf6640bfcec206d543a152832d1737a225eb64edf7d9e4f912f0f04bac

root="$(cd "$(dirname "$0")/.." && pwd)"
work="$root/target/ffmpeg"
static="$work/static"
out="$work/ffmpeg"

echo '==> Homebrew: x264 lame mpg123 opus nasm pkgconf'
brew install x264 lame mpg123 opus nasm pkgconf

# Only the static archives: given a choice, the linker prefers the dylibs,
# which other Macs don't have.
rm -rf "$static"
mkdir -p "$static/pkgconfig"
for f in x264:libx264 lame:libmp3lame mpg123:libmpg123 opus:libopus; do
	cp "$(brew --prefix "${f%%:*}")/lib/${f##*:}.a" "$static/"
done
for f in x264 opus; do
	sed "s|^libdir=.*|libdir=$static|" "$(brew --prefix "$f")/lib/pkgconfig/$f.pc" >"$static/pkgconfig/$f.pc"
done

cd "$work"
curl -fsSL --retry 3 -o ffmpeg.tar.xz "https://ffmpeg.org/releases/ffmpeg-$version.tar.xz"
echo "$sha256  ffmpeg.tar.xz" | shasum -a 256 -c -
rm -rf "ffmpeg-$version"
tar xf ffmpeg.tar.xz
cd "ffmpeg-$version"

echo '==> configuring ffmpeg'
PKG_CONFIG_LIBDIR="$static/pkgconfig" ./configure \
	--disable-autodetect --disable-doc --disable-debug --disable-ffplay --disable-ffprobe \
	--enable-gpl --enable-libx264 --enable-libmp3lame --enable-libopus \
	--enable-videotoolbox --enable-audiotoolbox --enable-avfoundation --enable-securetransport --enable-zlib \
	--pkg-config-flags=--static \
	--extra-cflags="-I$(brew --prefix lame)/include" --extra-ldflags="-L$static" \
	--extra-libs=-lmpg123 `# LAME 4.1 uses it` \
	|| { tail -40 ffbuild/config.log; exit 1; }
echo '==> building ffmpeg'
make -j"$(sysctl -n hw.ncpu)" ffmpeg >/dev/null
cp ffmpeg "$out"

if otool -L "$out" | tail -n +2 | grep -vE '^[[:space:]]+(/usr/lib/|/System/)'; then
	echo 'ffmpeg needs libraries that other Macs do not have (above)' >&2
	exit 1
fi
# What ConsoleCast asks of it on a Mac.
for need in encoders:libx264 encoders:h264_videotoolbox encoders:libmp3lame encoders:libopus encoders:aac \
	devices:avfoundation protocols:rtmps filters:afftdn filters:overlay filters:alimiter; do
	list="$("$out" -hide_banner "-${need%%:*}" 2>/dev/null)"
	grep -w "${need##*:}" <<<"$list" >/dev/null || { echo "ffmpeg is missing ${need##*:}" >&2; exit 1; }
done
echo "Made $out"
