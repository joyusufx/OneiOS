#!/bin/bash
# The AMDGPU renderer for the Xclipse 540, on the build hosts the fork has here: Linux x86_64 and macOS
# (the Windows path stays in build-amdgpu-android.ps1). Called by runtime/build.sh; not a reference fetch.
#
#   runtime/xnuhost/amdgpu/build-amdgpu-android.sh
#
# Outputs (git-ignored, the Makefile's AMDGPU_RENDERER_LIBS prerequisites):
#   runtime/xnuhost/build/android/liboneios-amdgpu.a   the renderer (virglrenderer src/drm/amdgpu/ at the pin)
#   runtime/xnuhost/build/android/libdrm_amdgpu.a      its libdrm dependencies (core + amdgpu, 2.4.133)
#
# Sources: external/virglrenderer (scripts/setup/get-references.sh virglrenderer; the pin already carries the
# OneiOS renderer: the response pool, the dmabuf names, the Samsung Xclipse idents) and libdrm 2.4.133,
# fetched from the release tarball into external/libdrm (git-ignored) when it is not there yet.
# The amdgpu.ids table is not needed on the phone: the fork's Mesa carries the Xclipse stubs
# (commit a4612a1), so the path below points at a file that is only read for the marketing name.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)
XH=$ROOT/runtime/xnuhost
V=$ROOT/external/virglrenderer
D=$ROOT/external/libdrm
OUT=$XH/build/android
VIRGL_PIN=7e17c8e814e963912fc1e4e737137a31b5efa027
LIBDRM_VER=2.4.133

case "$(uname -s)" in
  Darwin) NDK_HOST=darwin-x86_64; NDK_DEFAULT=$HOME/Library/Android/sdk/ndk/28.2.13676358 ;;
  *)      NDK_HOST=linux-x86_64;  NDK_DEFAULT=$HOME/Android/Sdk/ndk/28.2.13676358 ;;
esac
NDK=${NDK:-${ANDROID_NDK_HOME:-$NDK_DEFAULT}}
TOOLS=$NDK/toolchains/llvm/prebuilt/$NDK_HOST/bin
CC=$TOOLS/aarch64-linux-android30-clang
AR=$TOOLS/llvm-ar
[ -x "$CC" ] || { echo "amdgpu: no NDK at $NDK ($NDK_HOST)" >&2; exit 1; }
TARGET=aarch64-linux-android30

# The sources. virglrenderer at the pin (already carries the OneiOS renderer integration):
if [ ! -f "$V/src/drm/amdgpu/amdgpu_renderer.c" ]; then
  sh "$ROOT/scripts/setup/get-references.sh" virglrenderer
fi
if [ ! -f "$V/src/drm/amdgpu/amdgpu_renderer.c" ]; then
  echo "amdgpu: no renderer in $V (pin $VIRGL_PIN)" >&2; exit 1
fi
if [ "$(git -C "$V" rev-parse HEAD 2>/dev/null)" != "$VIRGL_PIN" ]; then
  echo "amdgpu: $V is not at the pin $VIRGL_PIN (scripts/setup/get-references.sh -l says when it differs)" >&2
  exit 1
fi
# libdrm from the release tarball (dri.freedesktop.org), unpacked and generated header in place:
if [ ! -f "$D/amdgpu/amdgpu.h" ]; then
  mkdir -p "$ROOT/external"
  echo "amdgpu: fetching libdrm $LIBDRM_VER from the release tarball into external/libdrm"
  TMP=$(mktemp -d)
  curl -sSL -o "$TMP/libdrm.tar.xz" "https://dri.freedesktop.org/libdrm/libdrm-$LIBDRM_VER.tar.xz"
  tar xf "$TMP/libdrm.tar.xz" -C "$ROOT/external"
  mv "$ROOT/external/libdrm-$LIBDRM_VER" "$D"
  rm -rf "$TMP"
fi
# The generated table of drm fourcc format modifiers (meson generates it; the tarball does not carry it):
if [ ! -f "$D/generated_static_table_fourcc.h" ]; then
  python3 "$D/gen_table_fourcc.py" "$D/include/drm/drm_fourcc.h" "$D/generated_static_table_fourcc.h"
fi

mkdir -p "$OUT"
WORK=$OUT/amdgpu-build
mkdir -p "$WORK/core" "$WORK/amdgpu"

# libdrm: the core xf86* files and the amdgpu library, static, no dlopen, the asic-id table's path compiled in.
CORE_FLAGS=(--target=$TARGET -std=gnu11 -O2 -D_GNU_SOURCE -DHAVE_LIBDRM_ATOMIC_PRIMITIVES -DMAJOR_IN_SYSMACROS
  -DAMDGPU_ASIC_ID_TABLE='"/system/etc/amdgpu.ids"' -I"$D" -I"$D/include/drm")
for f in xf86drm xf86drmHash xf86drmRandom xf86drmSL; do
  $CC "${CORE_FLAGS[@]}" -c "$D/$f.c" -o "$WORK/core/$f.o"
done
for f in "$D"/amdgpu/*.c; do
  $CC "${CORE_FLAGS[@]}" -I"$D/amdgpu" -c "$f" -o "$WORK/amdgpu/$(basename "$f" .c).o"
done
$AR rcs "$OUT/libdrm_amdgpu.a" "$WORK"/core/*.o "$WORK"/amdgpu/*.o

# The renderer, one file, the same flags as the ps1's (the response pool comes from xnuhost's gpu_pool.h).
$CC --target=$TARGET -std=gnu11 -O2 -D_GNU_SOURCE -DHAVE_CONFIG_H=1 -DENABLE_DRM_AMDGPU=1 \
  -imacros "$XH/drm2kgsl/config.h" \
  -I"$XH/src" -I"$XH/drm2kgsl" \
  -I"$V/src" -I"$V/src/drm" -I"$V/src/drm/drm-uapi" \
  -I"$V/src/mesa" -I"$V/src/mesa/util" -I"$V/src/mesa/compat" -I"$V/src/mesa/pipe" \
  -I"$V/src/gallium/include" -I"$V/src/gallium/auxiliary" -I"$V/src/gallium/auxiliary/util" \
  -I"$D" -I"$D/amdgpu" -I"$D/include/drm" \
  -c "$V/src/drm/amdgpu/amdgpu_renderer.c" -o "$WORK/amdgpu_renderer.o"
$AR rcs "$OUT/liboneios-amdgpu.a" "$WORK/amdgpu_renderer.o"

echo "amdgpu: $OUT/liboneios-amdgpu.a and $OUT/libdrm_amdgpu.a built"
