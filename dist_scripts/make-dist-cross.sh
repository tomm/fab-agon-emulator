#!/bin/bash
#
# Cross-compiles Windows (x64) and macOS (universal: Intel + Apple Silicon)
# release zips on a Linux host. No docker, no Xcode, no Apple SDK.
#
# Usage: dist_scripts/make-dist-cross.sh [windows] [macos]     (default: both)
#
# Zips are written to ./artifacts. Downloads are pinned by sha256, and cached
# in ./target/cross.
#
# Debian packages needed (Debian 13 or later):
#
#   sudo apt-get install curl zip gcc libc6-dev             # always
#   sudo apt-get install gcc-mingw-w64-x86-64               # for windows
#   sudo apt-get install 7zip llvm perl                     # for macos
#
# Rust toolchain needed (must be from rustup, not Debian's rustc package):
#
#   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
#   rustup toolchain install stable
#   rustup target add x86_64-pc-windows-gnu                 # for windows
#   rustup target add x86_64-apple-darwin aarch64-apple-darwin   # for macos
#
# (This script runs the 'rustup target add' commands itself, if necessary.)
#
# How the macOS build works: everything we depend on is pure Rust, so no C
# compiler or Apple headers are needed, only a linker. Rustup's own rust-lld
# can link (and ad-hoc sign) Mach-O binaries. It just needs to know which
# symbols the system libraries export, which is what the .tbd files are for.

set -euo pipefail
cd "$(dirname "$0")/.."

SDL_VERSION=3.2.28
SDL_URL=https://github.com/libsdl-org/SDL/releases/download/release-$SDL_VERSION
SDL_MINGW_SHA256=a907ad1bbae159929e6ce280fbdd1752e712b9fd1db25291ef3a98fb747cbfbc
SDL_DMG_SHA256=4040be448846cae5584613afe84070bde6e49dfdfca94b97be955ac89a0a386a

# Zig maintains a complete list of libSystem's exported symbols
LIBSYSTEM_URL=https://raw.githubusercontent.com/ziglang/zig/0.15.2/lib/libc/darwin/libSystem.tbd
LIBSYSTEM_SHA256=4f96f1402e1950b1764ac6accd0d2b9c1ca197b7783caae5e838fd0a4b474028

# Symbols we use from other macOS system libraries. If a dependency update
# causes "undefined symbol: _CFSomething" when linking, add it here.
COREFOUNDATION_SYMBOLS="_CFRelease, _CFStringGetBytes, _CFStringGetCStringPtr,
  _CFStringGetLength, _CFTimeZoneCopySystem, _CFTimeZoneGetName"
IOKIT_SYMBOLS=""
ICONV_SYMBOLS="_iconv, _iconv_close, _iconv_open"

WIN_TARGET=x86_64-pc-windows-gnu
MAC_TARGETS=(x86_64-apple-darwin aarch64-apple-darwin)

TARGET_DIR=$(realpath -m "${CARGO_TARGET_DIR:-target}")
WORK=$TARGET_DIR/cross
SDL_MINGW=$WORK/SDL3-$SDL_VERSION/x86_64-w64-mingw32
SDL_MAC=$WORK/sdl3-macos-$SDL_VERSION
MAC_SDK=$WORK/macos-sdk
MAC_LIBS=$WORK/macos-libs

die() {
	echo "make-dist-cross.sh: $*" >&2
	exit 1
}

need() {
	command -v "$1" >/dev/null || die "'$1' not found (try: apt install $2)"
}

# fetch <url> <sha256> <destination>
fetch() {
	if ! echo "$2  $3" | sha256sum --check --status 2>/dev/null; then
		echo "Downloading $1"
		curl -fsSL -o "$3.part" "$1"
		echo "$2  $3.part" | sha256sum --check --quiet || die "bad checksum: $1"
		mv -f "$3.part" "$3"
	fi
}

# write_tbd <file> <install name> <symbols>
write_tbd() {
	mkdir -p "$(dirname "$1")"
	cat >"$1" <<-EOF
		--- !tapi-tbd
		tbd-version: 4
		targets: [ x86_64-macos, arm64-macos ]
		install-name: '$2'
		exports:
		  - targets: [ x86_64-macos, arm64-macos ]
		    symbols: [ $3 ]
		...
	EOF
}

setup_windows() {
	need x86_64-w64-mingw32-gcc gcc-mingw-w64-x86-64

	local tarball=$WORK/SDL3-devel-$SDL_VERSION-mingw.tar.gz
	fetch "$SDL_URL/$(basename "$tarball")" $SDL_MINGW_SHA256 "$tarball"
	tar xzf "$tarball" -C "$WORK"

	export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-L$SDL_MINGW/lib"
}

setup_macos() {
	need 7z 7zip
	need perl perl

	# Debian only provides versioned names, unless the 'llvm' package is installed
	LIPO=$(compgen -c llvm-lipo | sort -V | tail -1) || true
	[ -n "$LIPO" ] || die "'llvm-lipo' not found (try: apt install llvm)"

	local dmg=$WORK/SDL3-$SDL_VERSION.dmg
	fetch "$SDL_URL/$(basename "$dmg")" $SDL_DMG_SHA256 "$dmg"
	mkdir -p "$SDL_MAC" "$MAC_LIBS" "$MAC_SDK/usr/lib"
	7z e -y -o"$SDL_MAC" "$dmg" \
		SDL3/SDL3.xcframework/macos-arm64_x86_64/SDL3.framework/Versions/A/SDL3 >/dev/null

	# Binaries look for SDL3 wherever the library they were linked with says it
	# lives. So link with a copy that says it is next to the executable. We
	# distribute the original, as this edit invalidates the code signature.
	cp -f "$SDL_MAC/SDL3" "$MAC_LIBS/libSDL3.dylib"
	perl -0777 -pi -e '
		my $old = "\@rpath/SDL3.framework/Versions/A/SDL3";
		my $new = "\@executable_path/libSDL3.0.dylib";
		$new .= "\0" x (length($old) - length($new));
		my $count = s/\Q$old\E/$new/g;
		die "expected 2 install names in SDL3, found " . ($count || 0) . "\n" unless $count == 2;
	' "$MAC_LIBS/libSDL3.dylib"

	local lib=$MAC_SDK/usr/lib
	local frameworks=System/Library/Frameworks
	fetch $LIBSYSTEM_URL $LIBSYSTEM_SHA256 "$lib/libSystem.tbd"
	ln -sf libSystem.tbd "$lib/libc.tbd"
	ln -sf libSystem.tbd "$lib/libm.tbd"
	write_tbd "$lib/libiconv.tbd" /usr/lib/libiconv.2.dylib "$ICONV_SYMBOLS"
	write_tbd "$MAC_SDK/$frameworks/CoreFoundation.framework/CoreFoundation.tbd" \
		/$frameworks/CoreFoundation.framework/Versions/A/CoreFoundation "$COREFOUNDATION_SYMBOLS"
	write_tbd "$MAC_SDK/$frameworks/IOKit.framework/IOKit.tbd" \
		/$frameworks/IOKit.framework/Versions/A/IOKit "$IOKIT_SYMBOLS"

	# 10.13 is the oldest macOS supported by the SDL3 binary (11.0 for arm64)
	export SDKROOT=$MAC_SDK
	export MACOSX_DEPLOYMENT_TARGET=10.13

	local flags="-Clinker-flavor=ld64.lld -L$MAC_LIBS"
	export CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER=rust-lld
	export CARGO_TARGET_X86_64_APPLE_DARWIN_RUSTFLAGS=$flags
	export CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=rust-lld
	export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS=$flags
}

# start_dist <name>: create a dist directory with the platform-independent files
start_dist() {
	DIST=$WORK/dist/$1
	rm -rf "$DIST"
	mkdir -p "$DIST/THIRD-PARTY-LICENSES" "$DIST/sdcard"

	cp -r firmware LICENSE README.md "$DIST"
	cp dist_scripts/THIRD-PARTY-LICENSES/*.txt "$DIST/THIRD-PARTY-LICENSES"
	cp -r sdcard/* "$DIST/sdcard"
}

finish_dist() {
	local name
	name=$(basename "$DIST")
	local zip=$PWD/artifacts/$name.zip

	mkdir -p artifacts
	rm -f "$zip"
	(cd "$WORK/dist" && zip -qr "$zip" "$name")
	BUILT+=("artifacts/$name.zip")
}

dist_windows() {
	start_dist "fab-agon-emulator-$VERSION-windows-x64"
	cp "$TARGET_DIR/$WIN_TARGET/release/"{fab-agon-emulator,agon-cli-emulator}.exe "$DIST"
	cp "$SDL_MINGW/bin/SDL3.dll" "$DIST"
	x86_64-w64-mingw32-strip "$DIST"/*.exe "$DIST"/*.dll
	finish_dist
}

dist_macos() {
	start_dist "fab-agon-emulator-$VERSION-macos"

	local bin
	for bin in fab-agon-emulator agon-cli-emulator; do
		"$LIPO" -create -output "$DIST/$bin" \
			"$TARGET_DIR/x86_64-apple-darwin/release/$bin" \
			"$TARGET_DIR/aarch64-apple-darwin/release/$bin"
	done

	cp "$SDL_MAC/SDL3" "$DIST/libSDL3.0.dylib"
	chmod 755 "$DIST"/{fab-agon-emulator,agon-cli-emulator,libSDL3.0.dylib}
	finish_dist
}

[ $# -gt 0 ] || set -- windows macos

command -v rustup >/dev/null || die "'rustup' not found (see https://rustup.rs)"
need cc gcc
need curl curl
need zip zip
[ -n "$(ls sdcard)" ] || die "sdcard/ is empty (try: git submodule update --init)"
mkdir -p "$WORK"

SDCARD_EXTRAS=$(git -C sdcard status --short)
if [ -n "$SDCARD_EXTRAS" ]; then
	echo "WARNING: these uncommitted sdcard/ changes will be included in the zips:"
	echo "$SDCARD_EXTRAS"
fi

TARGETS=()
for platform in "$@"; do
	case $platform in
	windows) TARGETS+=($WIN_TARGET) ;;
	macos) TARGETS+=("${MAC_TARGETS[@]}") ;;
	*) die "unknown platform '$platform' (expected: windows, macos)" ;;
	esac
	setup_"$platform"
done

rustup target add "${TARGETS[@]}"

# A single cargo invocation builds all targets in parallel
FORCE=1 cargo build -r --locked --workspace "${TARGETS[@]/#/--target=}"

VERSION=$(cargo tree --depth 0 | awk '{print $2}')
BUILT=()
for platform in "$@"; do
	dist_"$platform"
done

echo
ls -lh "${BUILT[@]}"
