#!/bin/sh
# Builds the suites of nxdk_pgraph_tests as a library for the golden example.
# Usage: build.sh NXDK_PGRAPH_TESTS_SOURCE WORK_DIRECTORY
# Needs git, python3, clang++, SDL2 and SDL2_image (their include and library
# directories in SDL_CFLAGS and SDL_LIBS). Downloads the libraries that the
# tests use at the commits they are pinned to.
set -eu
tests=$(cd "$1" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$2"
work=$(cd "$2" && pwd)
cd "$work"

fetch() { # name url commit
  [ -d "$1/.git" ] && return
  git init -q "$1"
  git -C "$1" fetch -q --depth 1 "$2" "$3"
  git -C "$1" checkout -q FETCH_HEAD
}
pinned() { git -C "$tests" rev-parse "HEAD:third_party/$1"; }
fetch pbkitplusplus https://github.com/abaire/pbkitplusplus "$(pinned pbkitplusplus)"
fetch printf https://github.com/mpaland/printf "$(pinned printf)"
fetch nxdk https://github.com/abaire/nxdk "$(pinned nxdk)"
fetch xbox_math3d https://github.com/abaire/xbox_math3d main
fetch xbox-swizzle https://github.com/abaire/xbox-swizzle main
[ -x venv/bin/nv2avsh ] || { python3 -m venv venv && venv/bin/pip -q install "nv2a-vsh>=0.1.12"; }

mkdir -p gen/nxdk obj
# The tests read a few of PGRAPH's registers at their fixed addresses, and
# keep a pointer in 32 bits.
rm -rf gen/src
cp -Rp "$tests/src" gen/src
grep -rlE "PGRAPH_REGISTER_BASE|NV2A_MMIO_BASE|\(void \*\)(kInnerTextureMemory|demo_memory)" gen/src | while read -r f; do
  sed -E 's/reinterpret_cast<volatile uint32_t ?\*>\(PGRAPH_REGISTER_BASE/golden_video_register((uint32_t)PGRAPH_REGISTER_BASE/
s/reinterpret_cast<(volatile )?uint32_t ?\*>\((PGRAPH_ADDR)/(uint32_t*)golden_video_register(\2/
    s/\(void \*\)(kInnerTextureMemory|demo_memory)/golden_pointer(\1)/
    s/^void pb_fetch_pgraph_registers\(.*\) \{/&\n  return;/' "$f" > gen/new
  touch -r "$f" gen/new
  mv gen/new "$f"
done
sed -i.orig -E 's/reinterpret_cast<(const )?uint32_t \*>\((color_addr|kZeta)\)/(uint32_t*)golden_pointer(\2)/' gen/src/tests/surface_pitch_tests.cpp
ln -sfn "$work/nxdk/lib/pbkit" gen/nxdk/pbkit
for root in "$work/gen/src/shaders" "$work/pbkitplusplus/src/shaders"; do
  (cd "$root" && find . -name "*.vsh") | while read -r f; do
    out="gen/shaders/${f%.vsh}.vshinc"
    [ -f "$out" ] || { mkdir -p "$(dirname "$out")"; venv/bin/nv2avsh "$root/$f" "$out"; }
  done
done
sed 's/#cmakedefine .*//; s/@DEFAULT_DELAY_MILLISECONDS_BEFORE_EXIT@/0/' "$tests/src/configure.h.in" > gen/configure.h
skip='attribute_explicit_setter|dma_corruption|pvideo|image_blit|context_switch'
grep '^#include "tests/' "$tests/src/main.cpp" | grep -Ev "$skip" > gen/suite_headers.inc
grep '^ *REG_TEST(.*)$' "$tests/src/main.cpp" | grep -Ev 'AttributeExplicitSetter|DMACorruption|Pvideo|ImageBlit|ContextSwitch' > gen/suite_list.inc

sed -i.bak 's/{ __asm bsf eax, val }/{ return __builtin_ctz(val); }/' pbkitplusplus/src/texture_stage.cpp
# The tests read and write textures while earlier drawing may still use them.
grep -q 'pb_busy();' pbkitplusplus/src/nv2astate.h || sed -i.bak 's/^    return texture_memory_ + /    pb_busy();\n&/' pbkitplusplus/src/nv2astate.h
grep -q 'pb_busy();' pbkitplusplus/src/nv2astate.cpp || sed -i.bak 's/^  return texture_stage_\[stage\]\.Set[A-Za-z]*Texture(/  pb_busy();\n&/' pbkitplusplus/src/nv2astate.cpp
# x86 wraps a negative float where ARM gives 0.
sed -i.bak 's/((uint32_t)((float_vals)/((uint32_t)(int32_t)((float_vals)/g' pbkitplusplus/src/vertex_buffer.h

flags="-O1 -w -include xboxkrnl/xboxkrnl.h -fms-extensions -fno-strict-aliasing -D_USE_MATH_DEFINES -DDBG_SHIM -ferror-limit=8
  -I$here/shim -I$work/gen -I$work/gen/shaders -I$work/gen/src -I$work/pbkitplusplus/src -I$work -I$work/gen/nxdk
  -I$work/xbox_math3d/src -I$work/xbox-swizzle/src -I$work/xbox-swizzle/src/xbox-swizzle ${SDL_CFLAGS:-}"
{
  find "$work/gen/src" -name "*.cpp" | grep -Ev "/(main|menu_item|test_driver|runtime_config|ftp_logger|debug_output|file_util|pvideo_control)\.cpp|$skip"
  find "$work/pbkitplusplus/src" -name "*.cpp" | grep -Ev "gpu_m2m|pbkpp_assert"
  find "$work/xbox_math3d/src" -name "*.cpp"
  echo "$work/printf/printf.c"
  echo "$work/xbox-swizzle/src/xbox-swizzle/swizzle.c"
  for f in draw print pushbuffer; do echo "$work/nxdk/lib/pbkit/pbkit_$f.c"; done
  echo "$here/shim/shim.cpp"
  echo "$here/shim/suites.cpp"
} > sources
export flags
while read -r f; do echo "$f obj/$(echo "$f" | shasum | cut -c1-12).o"; done < sources > jobs
xargs -P 8 -n 2 sh -c '
  if [ "$2" -nt "$1" ] && [ "$2" -nt "$0" ] && [ -z "${FORCE:-}" ]; then exit 0; fi
  case "$1" in *.c) std=c11 ;; *) std=c++20 ;; esac
  clang++ $([ $std = c11 ] && echo "-x c") -std=$std $flags -c "$1" -o "$2" 2> "$2.log" || { echo "FAILED $1"; cat "$2.log"; exit 1; }' "$here/build.sh" < jobs
clang++ -dynamiclib -o libgolden.dylib $(cut -d" " -f2 jobs) ${SDL_LIBS:-} -lSDL2 -lSDL2_image
echo "$work/libgolden.dylib"
