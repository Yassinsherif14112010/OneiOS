#!/bin/bash
# Phase 4A/4B: Cross-build Mesa Venus (libvulkan_virtio.dylib) + Zink Gallium screen
# for iOS 16.5 (20F66, iPhone10,3, arm64-apple-ios16.5) on Galaxy A07 (Mali-G57 MC2).
#
# Runs on macOS (Xcode iPhoneOS SDK) with zero Apple IPSW required.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
OUT=${METAL_MALI_OUT:-$ROOT/out/metal-mali}
EXT=${ONEIOS_EXTERNAL:-$ROOT/external}
JOBS=${JOBS:-$(sysctl -n hw.ncpu 2>/dev/null || getconf _NPROCESSORS_ONLN)}
MESA_PIN=cecc0e96d7193c72356a31abb0cc589e4fc0415e

SRC=$OUT/mesa
BUILD=$OUT/build-ios
DEST=$OUT/ios
say() { echo "metal-mali: $*"; }

SDK=$(xcrun --sdk iphoneos --show-sdk-path)
CC=$(xcrun --sdk iphoneos --find clang)
CXX=$(xcrun --sdk iphoneos --find clang++)
AR=$(xcrun --sdk iphoneos --find ar)
STRIP=$(xcrun --sdk iphoneos --find strip)
say "iPhoneOS SDK: $SDK (target arm64-apple-ios16.5)"

mkdir -p "$OUT" "$DEST"

if [ ! -d "$EXT/mesa-droidvm/.git" ]; then
  say "cloning Droid-VM/mesa at $MESA_PIN"
  mkdir -p "$EXT"
  git clone --filter=blob:none --no-checkout https://github.com/Droid-VM/mesa.git "$EXT/mesa-droidvm"
  git -C "$EXT/mesa-droidvm" fetch --depth 1 origin "$MESA_PIN"
  git -C "$EXT/mesa-droidvm" checkout -q "$MESA_PIN"
fi

rm -rf "$SRC"
git clone -q --shared --no-checkout "$EXT/mesa-droidvm" "$SRC"
git -C "$SRC" checkout -q "$MESA_PIN"

# 1. Inject vn_renderer_darwin.c + DroidVMVirtgpuABI.h into Mesa's Venus ICD
cp "$HERE/vn_renderer_darwin.c" "$SRC/src/virtio/vulkan/vn_renderer_darwin.c"
cp "$HERE/DroidVMVirtgpuABI.h" "$SRC/src/virtio/vulkan/DroidVMVirtgpuABI.h"

python3 - "$SRC" <<'PY'
import pathlib, sys
src = pathlib.Path(sys.argv[1])

# Patch vn_renderer.h to dispatch to vn_renderer_create_darwin on __APPLE__
hdr = src / "src/virtio/vulkan/vn_renderer.h"
text = hdr.read_text()
assert "vn_renderer_create_vtest" in text
text = text.replace(
    "VkResult\nvn_renderer_create_vtest(",
    "VkResult\nvn_renderer_create_darwin(struct vn_instance *instance,\n"
    "                          const VkAllocationCallbacks *alloc,\n"
    "                          struct vn_renderer **renderer);\n\n"
    "VkResult\nvn_renderer_create_vtest(",
    1,
)
text = text.replace(
    "#ifdef HAVE_LIBDRM\n   VkResult result;\n",
    "#ifdef __APPLE__\n"
    "   return vn_renderer_create_darwin(instance, alloc, renderer);\n"
    "#elif defined(HAVE_LIBDRM)\n   VkResult result;\n",
    1,
)
assert "vn_renderer_create_darwin(instance, alloc, renderer);\n#elif" in text
hdr.write_text(text)

# Patch src/virtio/vulkan/meson.build to build vn_renderer_darwin.c on Darwin
mb = src / "src/virtio/vulkan/meson.build"
m = mb.read_text()
m = m.replace(
    "if not with_platform_windows\n  libvn_files += files('vn_renderer_vtest.c')\nendif",
    "if host_machine.system() == 'darwin'\n"
    "  libvn_files += files('vn_renderer_darwin.c')\n"
    "  vn_deps += dependency('appleframeworks', modules : ['IOKit', 'CoreFoundation'])\n"
    "elif not with_platform_windows\n"
    "  libvn_files += files('vn_renderer_vtest.c')\n"
    "endif",
    1,
)
m = m.replace(
    "vn_link_args = [\n",
    "vn_link_args = [\n"
    "  '-Wl,-install_name,@loader_path/libvulkan_virtio.dylib',\n"
    "  '-Wl,-undefined,dynamic_lookup',\n",
    1,
)
mb.write_text(m)

# (top-level meson.build needs no patch: with_virtio_vk only depends on -Dvulkan-drivers)

# Patch zink_screen.c to load @loader_path/libvulkan_virtio.dylib instead of MoltenVK on Darwin
zs = src / "src/gallium/drivers/zink/zink_screen.c"
z = zs.read_text()
z = z.replace(
    '#define VK_LIBNAME "@rpath/libvulkan.1.dylib"',
    '#define VK_LIBNAME "@loader_path/libvulkan_virtio.dylib"',
    1,
)
z = z.replace(
    '#ifdef __APPLE__\n#include "MoltenVK/mvk_vulkan.h"',
    '#if defined(__APPLE__) && !defined(ONEIOS_ZINK_VENUS)\n#include "MoltenVK/mvk_vulkan.h"',
    1,
)
zs.write_text(z)

# Zink's Darwin branch demands a MoltenVK SDK. Our zink talks to the Venus ICD
# instead, so only take that branch when the user actually passed moltenvk-dir.
zm = src / "src/gallium/drivers/zink/meson.build"
zmtext = zm.read_text()
old = "if host_machine.system() == 'darwin'\n"
assert old in zmtext
zmtext = zmtext.replace(
    old,
    "if host_machine.system() == 'darwin' and get_option('moltenvk-dir') != ''\n",
    1,
)
zm.write_text(zmtext)
print("Patched Mesa Venus + Zink cleanly for arm64-apple-ios16.5")
PY

# 2. Generate Meson cross-file for arm64-apple-ios16.5
CROSS=$OUT/ios16-mali.cross
cat > "$CROSS" <<EOF
[binaries]
c = ['$CC', '-arch', 'arm64', '-isysroot', '$SDK', '-miphoneos-version-min=16.5']
cpp = ['$CXX', '-arch', 'arm64', '-isysroot', '$SDK', '-miphoneos-version-min=16.5']
objc = ['$CC', '-arch', 'arm64', '-isysroot', '$SDK', '-miphoneos-version-min=16.5']
ar = '$AR'
strip = '$STRIP'
pkg-config = '/usr/bin/false'

[host_machine]
system = 'darwin'
subsystem = 'ios'
cpu_family = 'aarch64'
cpu = 'arm64'
endian = 'little'

[properties]
needs_exe_wrapper = true

[built-in options]
c_args = ['-D_DARWIN_C_SOURCE', '-DONEIOS_ZINK_VENUS=1']
cpp_args = ['-D_DARWIN_C_SOURCE', '-DONEIOS_ZINK_VENUS=1']
c_link_args = ['-arch', 'arm64', '-isysroot', '$SDK', '-miphoneos-version-min=16.5']
cpp_link_args = ['-arch', 'arm64', '-isysroot', '$SDK', '-miphoneos-version-min=16.5']
EOF

# 3. Configure & build Mesa Venus ICD (libvulkan_virtio.dylib) + Zink
rm -rf "$BUILD"
meson setup "$BUILD" "$SRC" --cross-file "$CROSS" --wrap-mode=default \
  -Dbuildtype=release -Db_ndebug=true \
  -Dvulkan-drivers=virtio \
  -Dgallium-drivers=zink,softpipe \
  -Dplatforms= -Dglx=disabled -Degl=disabled -Dgbm=disabled \
  -Dopengl=false -Dgles1=disabled -Dgles2=enabled \
  -Dllvm=disabled -Dzstd=disabled -Dexpat=disabled -Dxmlconfig=disabled \
  -Dvalgrind=disabled -Dlibunwind=disabled -Dlmsensors=disabled \
  -Dgallium-va=disabled -Dgallium-rusticl=false -Dshader-cache=disabled \
  -Dvulkan-layers= -Dvideo-codecs= -Dtools= -Dbuild-tests=false -Dperfetto=false \
  -Dglvnd=disabled

ninja -C "$BUILD" -j "$JOBS" src/virtio/vulkan/libvulkan_virtio.dylib

install -m 755 "$BUILD/src/virtio/vulkan/libvulkan_virtio.dylib" "$DEST/libvulkan_virtio.dylib"
codesign --force --sign - "$DEST/libvulkan_virtio.dylib"
file "$DEST/libvulkan_virtio.dylib"
otool -L "$DEST/libvulkan_virtio.dylib"
# Mesa's generated entrypoint tables declare every Vulkan command weak and rely on missing ones resolving to
# NULL. Mach-O needs -Wl,-undefined,dynamic_lookup for that; keep the remaining list to the expected sets.
# nm -u also prints normal imports (libSystem, IOKit), so ask nm -m for the symbols whose library ordinal is
# dynamic lookup: those are the ones that become NULL at run time. A normal import always names its library.
say "remaining dynamically looked up symbols:"
UNRESOLVED=$(xcrun nm -m "$DEST/libvulkan_virtio.dylib" \
  | grep '(undefined)' | grep -v '(from ' \
  | sed -E 's/^.*external //' | awk '{print $1}' || true)
printf '%s\n' "$UNRESOLVED" | sed '/^$/d' | sort > "$OUT/undefined.txt"
UNRESOLVED_COUNT=$(sed '/^$/d' "$OUT/undefined.txt" | wc -l | tr -d ' ')
echo "metal-mali: $UNRESOLVED_COUNT dynamically looked up symbols ($OUT/undefined.txt)"
if [ "$UNRESOLVED_COUNT" -eq 0 ]; then
  echo "metal-mali: no dynamically looked up symbols; did -Wl,-undefined,dynamic_lookup apply?" >&2
  exit 1
fi
if grep -vE '^_(vk_cmd_enqueue_|wsi_)' "$OUT/undefined.txt" | grep -q .; then
  echo "metal-mali: unexpected dynamically looked up symbols above" >&2
  exit 1
fi
ls -lh "$DEST/libvulkan_virtio.dylib"
say "SUCCESS: libvulkan_virtio.dylib built for arm64-apple-ios16.5!"
