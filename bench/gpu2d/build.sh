#!/usr/bin/env bash
# Builds gpu2d.exe and packs it on a CD image as target/gpu2d/gpu2d.iso.
# Needs zig in PATH (nix shell nixpkgs#zig).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=$here/../../target/gpu2d
rm -rf "$out/cd"
mkdir -p "$out/cd"
printf 'LIBRARY msvcrt.dll\nEXPORTS\nsprintf\nmemcpy\nmemset\n' >"$out/msvcrt.def"
zig dlltool -m i386 -d "$out/msvcrt.def" -l "$out/libmsvcrt.a"
zig cc -target x86-windows.xp-gnu -mcpu=pentium4 -O1 -fno-stack-protector -fno-builtin -nostdlib -Wno-everything -isystem "$(dirname "$(readlink -f "$(command -v zig)")")/../lib/zig/libc/include/any-windows-any" \
	-Wl,--entry=start -Wl,--subsystem,windows "$here/gpu2d.c" -o "$out/cd/gpu2d.exe" -ld3d9 -lgdi32 -lkernel32 -luser32 -L "$out" -lmsvcrt
rm -f "$out/gpu2d.iso"
hdiutil makehybrid -quiet -iso -joliet -o "$out/gpu2d.iso" "$out/cd"
echo "$out/gpu2d.iso"
