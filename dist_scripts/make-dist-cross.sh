#!/bin/bash
#
# Cross-compiles release archives for Windows (x64), macOS (universal: Intel +
# Apple Silicon) and Linux (arm64) on a Linux x86_64 host. No docker, no Xcode,
# no Apple SDK.
#
# Usage: dist_scripts/make-dist-cross.sh [windows] [macos] [linux-arm64]
#        (default: all of them)
#
# Archives are written to ./artifacts. Downloads are pinned by sha256, and cached
# in ./target/cross.
#
# Debian packages needed (Debian 13 or later):
#
#   sudo apt-get install curl gcc libc6-dev                 # always
#   sudo apt-get install zip gcc-mingw-w64-x86-64           # for windows
#   sudo apt-get install zip 7zip llvm perl                 # for macos
#   sudo apt-get install bzip2 clang lld pkg-config         # for linux-arm64
#
# Rust toolchain needed (must be from rustup, not Debian's rustc package):
#
#   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
#   rustup toolchain install stable
#   rustup target add x86_64-pc-windows-gnu                 # for windows
#   rustup target add x86_64-apple-darwin aarch64-apple-darwin   # for macos
#   rustup target add aarch64-unknown-linux-gnu             # for linux-arm64
#
# (This script runs the 'rustup target add' commands itself, if necessary.)
#
# How the macOS build works: everything we depend on is pure Rust, so no C
# compiler or Apple headers are needed, only a linker. Rustup's own rust-lld
# can link (and ad-hoc sign) Mach-O binaries. It just needs to know which
# symbols the system libraries export, which is what the .tbd files are for.
#
# How the linux-arm64 build works: we link with Debian 13's own arm64 libraries,
# unpacked into ./target/cross (nothing is installed on the host). This way the
# binaries run on Debian 13, even if the host has a newer glibc.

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

# Debian 13 arm64 packages: <sha256> <path>. From snapshot.debian.org, because
# the main Debian mirrors delete superseded package versions.
DEBIAN_URL=https://snapshot.debian.org/archive/debian/20261220T000000Z/pool/main
DEBIAN_PACKAGES="
0966fc3da1a26cc57647c68b5736f791b6e7eb498173a7993f63b6c89b4ed4f5 g/glibc/libc6_2.41-12+deb13u5_arm64.deb
ff13ef61799ef4a9526a9e9568a8b91311f25f4211ea2ab1dd63028c000b0451 g/glibc/libc6-dev_2.41-12+deb13u5_arm64.deb
1108bc87879833d6d9a145f22a4a15cddb34e065b4b5f4b97bee586adbac2851 g/gcc-14/libgcc-s1_14.2.0-19_arm64.deb
64b8ebc7182a69aa9525df6eab5e7eb849b947e350d821549f8a8a3e9b19e5ba g/gcc-14/libgcc-14-dev_14.2.0-19_arm64.deb
f861e182cab490e2a6ff20de414458a834394e4131c48080d903304f785c0b71 libs/libsdl3/libsdl3-0_3.2.10+ds-1_arm64.deb
6834f96979eaa590267e30496030ca8ebc5d4a81e22ea2ec6769b833bc1297f2 libs/libsdl3/libsdl3-dev_3.2.10+ds-1_arm64.deb
459b1c9c17cc3c586e90d13d2a991715d498c6eed6c046cabf321021167bc380 s/systemd/libudev1_257.13-1~deb13u1_arm64.deb
4f63c79e9eec01eadf4a450d8ef12e327b82cf49f5106abc9ac39a3353f04314 s/systemd/libudev-dev_257.13-1~deb13u1_arm64.deb
"

WIN_TARGET=x86_64-pc-windows-gnu
MAC_TARGETS=(x86_64-apple-darwin aarch64-apple-darwin)
LINUX_ARM64_TARGET=aarch64-unknown-linux-gnu

TARGET_DIR=$(realpath -m "${CARGO_TARGET_DIR:-target}")
WORK=$TARGET_DIR/cross
SDL_MINGW=$WORK/SDL3-$SDL_VERSION/x86_64-w64-mingw32
SDL_MAC=$WORK/sdl3-macos-$SDL_VERSION
MAC_SDK=$WORK/macos-sdk
MAC_LIBS=$WORK/macos-libs
LINUX_ARM64_SYSROOT=$WORK/debian13-arm64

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
	need zip zip
	need x86_64-w64-mingw32-gcc gcc-mingw-w64-x86-64

	local tarball=$WORK/SDL3-devel-$SDL_VERSION-mingw.tar.gz
	fetch "$SDL_URL/$(basename "$tarball")" $SDL_MINGW_SHA256 "$tarball"
	tar xzf "$tarball" -C "$WORK"

	export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-L$SDL_MINGW/lib"
}

setup_macos() {
	need zip zip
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

setup_linux_arm64() {
	need bzip2 bzip2
	need clang clang
	need dpkg-deb dpkg
	need pkg-config pkg-config

	rm -rf "$LINUX_ARM64_SYSROOT"
	mkdir -p "$LINUX_ARM64_SYSROOT/usr/lib" "$WORK/debs"
	ln -s usr/lib "$LINUX_ARM64_SYSROOT/lib"

	local sha256 path deb
	while read -r sha256 path; do
		[ -n "$path" ] || continue
		deb=$WORK/debs/$(basename "$path")
		fetch "$DEBIAN_URL/$path" "$sha256" "$deb"
		dpkg-deb --fsys-tarfile "$deb" | tar x --keep-directory-symlink -C "$LINUX_ARM64_SYSROOT"
	done <<<"$DEBIAN_PACKAGES"

	# These are target-specific variables, so don't affect the other builds
	local lib=$LINUX_ARM64_SYSROOT/usr/lib/aarch64-linux-gnu
	export PKG_CONFIG_ALLOW_CROSS_aarch64_unknown_linux_gnu=1
	export PKG_CONFIG_SYSROOT_DIR_aarch64_unknown_linux_gnu=$LINUX_ARM64_SYSROOT
	export PKG_CONFIG_LIBDIR_aarch64_unknown_linux_gnu=$lib/pkgconfig

	local flags="-Cstrip=symbols -L$lib -Clink-arg=-fuse-ld=lld"
	flags+=" -Clink-arg=--target=aarch64-linux-gnu -Clink-arg=--sysroot=$LINUX_ARM64_SYSROOT"
	export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang
	export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS=$flags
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

# finish_dist <zip|tar.bz2>: pack the dist directory into ./artifacts
finish_dist() {
	local name archive
	name=$(basename "$DIST")
	archive=artifacts/$name.$1

	mkdir -p artifacts
	rm -f "$archive"
	case $1 in
	zip) (cd "$WORK/dist" && zip -qr - "$name") >"$archive" ;;
	tar.bz2) tar cjf "$archive" -C "$WORK/dist" "$name" ;;
	esac
	BUILT+=("$archive")
}

dist_windows() {
	start_dist "fab-agon-emulator-$VERSION-windows-x64"
	cp "$TARGET_DIR/$WIN_TARGET/release/"{fab-agon-emulator,agon-cli-emulator}.exe "$DIST"
	cp "$SDL_MINGW/bin/SDL3.dll" "$DIST"
	x86_64-w64-mingw32-strip "$DIST"/*.exe "$DIST"/*.dll
	finish_dist zip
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
	finish_dist zip
}

dist_linux_arm64() {
	start_dist "fab-agon-emulator-$VERSION-debian13-aarch64"
	cp "$TARGET_DIR/$LINUX_ARM64_TARGET/release/"{fab-agon-emulator,agon-cli-emulator} "$DIST"
	finish_dist tar.bz2
}

[ $# -gt 0 ] || set -- windows macos linux-arm64

command -v rustup >/dev/null || die "'rustup' not found (see https://rustup.rs)"
need cc gcc
need curl curl
[ -n "$(ls sdcard)" ] || die "sdcard/ is empty (try: git submodule update --init)"
mkdir -p "$WORK"

SDCARD_EXTRAS=$(git -C sdcard status --short)
if [ -n "$SDCARD_EXTRAS" ]; then
	echo "WARNING: these uncommitted sdcard/ changes will be included in the archives:"
	echo "$SDCARD_EXTRAS"
fi

TARGETS=()
for platform in "$@"; do
	case $platform in
	windows) TARGETS+=($WIN_TARGET) ;;
	macos) TARGETS+=("${MAC_TARGETS[@]}") ;;
	linux-arm64) TARGETS+=($LINUX_ARM64_TARGET) ;;
	*) die "unknown platform '$platform' (expected: windows, macos, linux-arm64)" ;;
	esac
	setup_"${platform//-/_}"
done

rustup target add "${TARGETS[@]}"

# A single cargo invocation builds all targets in parallel
FORCE=1 cargo build -r --locked --workspace "${TARGETS[@]/#/--target=}"

VERSION=$(cargo tree --depth 0 | awk '{print $2}')
BUILT=()
for platform in "$@"; do
	dist_"${platform//-/_}"
done

echo
ls -lh "${BUILT[@]}"
