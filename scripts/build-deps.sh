#!/usr/bin/env bash
# Builds chiaki-ng's core library (libchiaki) on macOS, once.
# cargo build links the results; re-run this only after updating chiaki-ng.
#
#   scripts/build-deps.sh
#
# Needs Homebrew (https://brew.sh) and the Xcode Command Line Tools.

set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
tp="$root/third_party"
build="$tp/build/chiaki"

if ! command -v brew >/dev/null; then
	echo "Homebrew is needed: https://brew.sh" >&2
	exit 1
fi

echo '==> Homebrew: cmake ninja pkgconf protobuf openssl@3 json-c libevent miniupnpc opus'
brew install cmake ninja pkgconf protobuf openssl@3 json-c libevent miniupnpc opus

if [ ! -d "$tp/chiaki-ng" ]; then
	echo '==> cloning chiaki-ng'
	git clone --depth 1 --recurse-submodules --shallow-submodules \
		https://github.com/streetpea/chiaki-ng.git "$tp/chiaki-ng"
fi

# nanopb's generator (run during the build) needs Python's protobuf module
# and a protoc of the same version. grpcio-tools bundles both, matched; nanopb
# prefers it to Homebrew's protoc, which is often newer than the protobuf
# module the system Python can install. Keep them in a private virtualenv so
# the system Python stays untouched.
venv="$tp/venv"
if ! "$venv/bin/python3" -c 'import grpc_tools.protoc' 2>/dev/null; then
	echo '==> Python virtualenv with protobuf + grpcio-tools'
	python3 -m venv "$venv"
	"$venv/bin/pip" install --quiet --upgrade protobuf grpcio-tools
fi
export PATH="$venv/bin:$(brew --prefix protobuf)/bin:$PATH"

prefixes="$(brew --prefix openssl@3);$(brew --prefix json-c);$(brew --prefix libevent);$(brew --prefix miniupnpc);$(brew --prefix opus)"

# libchiaki only uses curl for plain HTTPS requests. Keep curl from picking up
# optional Homebrew libraries (HTTP/2, SSH, IDN…) it would then need at link time.
echo '==> configuring chiaki-ng'
cmake -S "$tp/chiaki-ng" -B "$build" -G Ninja \
	-DCMAKE_BUILD_TYPE=Release \
	-DCMAKE_OSX_DEPLOYMENT_TARGET=12.0 \
	"-DCMAKE_PREFIX_PATH=$prefixes" \
	"-DOPENSSL_ROOT_DIR=$(brew --prefix openssl@3)" \
	-DOPENSSL_USE_STATIC_LIBS=ON \
	"-DPython3_EXECUTABLE=$venv/bin/python3" \
	-DCHIAKI_ENABLE_TESTS=OFF -DCHIAKI_ENABLE_CLI=OFF -DCHIAKI_ENABLE_GUI=OFF \
	-DCHIAKI_ENABLE_SETSU=OFF -DCHIAKI_ENABLE_STEAMDECK_NATIVE=OFF \
	-DCHIAKI_ENABLE_SPEEX=OFF -DCHIAKI_ENABLE_FFMPEG_DECODER=OFF \
	-DCHIAKI_ENABLE_PI_DECODER=OFF -DCHIAKI_ENABLE_STEAM_SHORTCUT=OFF \
	-DCHIAKI_LIB_ENABLE_OPUS=ON \
	-DCURL_ZLIB=OFF -DCMAKE_DISABLE_FIND_PACKAGE_ZLIB=ON -DCURL_USE_LIBPSL=OFF \
	-DUSE_NGHTTP2=OFF -DCURL_USE_LIBSSH2=OFF -DUSE_LIBIDN2=OFF \
	-DCURL_BROTLI=OFF -DCURL_ZSTD=OFF

echo '==> building libchiaki'
cmake --build "$build" --target chiaki-lib --parallel

echo 'Done. Now run: cargo build --release   (then scripts/bundle-macos.sh for ConsoleCast.app)'
