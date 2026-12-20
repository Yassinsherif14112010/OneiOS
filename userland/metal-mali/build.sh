#!/bin/bash
# Phase 4A/4B: Cross-build Mesa Venus (libvulkan_virtio.dylib), OpenGL ES
# (OneiOSMaliGL.bundle over Zink), and Metal (OneiOSMaliMetal.bundle + libOneiOSMaliAir.dylib)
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
TARGET_ID="iPhone10,3 20F66"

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

# oneios-tool ios sign needs codesign_allocate; on a Mac it is /usr/bin/codesign_allocate.
if [ -z "${IOS_CODESIGN_ALLOCATE:-}" ] && [ -x /usr/bin/codesign_allocate ]; then
  export IOS_CODESIGN_ALLOCATE=/usr/bin/codesign_allocate
fi

mkdir -p "$OUT" "$DEST"

if [ ! -d "$EXT/mesa-droidvm/.git" ]; then
  say "cloning Droid-VM/mesa at $MESA_PIN"
  mkdir -p "$EXT/mesa-droidvm"
  git -C "$EXT/mesa-droidvm" init -q
  git -C "$EXT/mesa-droidvm" remote add origin https://github.com/Droid-VM/mesa.git
  git -C "$EXT/mesa-droidvm" fetch --depth 1 origin "$MESA_PIN"
  git -C "$EXT/mesa-droidvm" checkout -q FETCH_HEAD
fi

rm -rf "$SRC"
cp -R "$EXT/mesa-droidvm" "$SRC"

# 1. Inject Venus ICD, AIR compiler frontend, and OneiOSMaliGL frontend into Mesa
cp "$HERE/vn_renderer_darwin.c" "$SRC/src/virtio/vulkan/vn_renderer_darwin.c"
cp "$HERE/DroidVMVirtgpuABI.h" "$SRC/src/virtio/vulkan/DroidVMVirtgpuABI.h"

mkdir -p "$SRC/src/compiler/air"
cp "$ROOT"/userland/metal-amd/air/*.c "$ROOT"/userland/metal-amd/air/*.h "$ROOT/userland/metal-amd/air/meson.build" "$SRC/src/compiler/air/"
git -C "$SRC" apply "$ROOT/userland/metal-amd/patches/mesa/5001-air-frontend.patch"

mkdir -p "$SRC/src/gallium/targets/oneios-gl"
(cd "$ROOT/userland/metal-amd/gl" && tar cf - --exclude=build.sh --exclude=host-test.sh --exclude=patches --exclude=NOTICE .) |
  tar xf - -C "$SRC/src/gallium/targets/oneios-gl"
cp "$HERE/oneios_mali_screen.c" "$HERE/oneios_mali_screen.h" "$SRC/src/gallium/targets/oneios-gl/"
git -C "$SRC" apply "$ROOT/userland/metal-amd/gl/patches/mesa/5101-oneios-gl-target.patch"

mkdir -p "$SRC/src/gallium/targets/air-metal"
cp "$HERE/oneios_mali_screen.c" "$HERE/oneios_mali_screen.h" "$SRC/src/gallium/targets/air-metal/"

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
    "  vn_deps += [dependency('appleframeworks', modules : ['IOKit', 'CoreFoundation', 'IOSurface']), idep_vtn]\n"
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
old_fp = """      if (screen->info.have_KHR_format_feature_flags2 || screen->info.have_vulkan13) {
         screen->format_props[pformat].linearTilingFeatures = props3.linearTilingFeatures;"""
new_fp = """      if ((screen->info.have_KHR_format_feature_flags2 || screen->info.have_vulkan13) &&
          (props3.linearTilingFeatures || props3.optimalTilingFeatures || props3.bufferFeatures)) {
         screen->format_props[pformat].linearTilingFeatures = props3.linearTilingFeatures;"""
assert old_fp in z, "zink_init_format_props props3 snippet not found"
z = z.replace(old_fp, new_fp, 1)
zs.write_text(z)

# Guard unchecked nir_tex_instr_src_index(..., nir_tex_src_texture_deref) == -1 in zink_compiler.c
zc = src / "src/gallium/drivers/zink/zink_compiler.c"
zct = zc.read_text()
old_td = "   var = nir_deref_instr_get_variable(nir_def_as_deref(tex->src[nir_tex_instr_src_index(tex, nir_tex_src_texture_deref)].src.ssa));"
new_td = (
    "   int deref_idx = nir_tex_instr_src_index(tex, nir_tex_src_texture_deref);\n"
    "   if (deref_idx < 0)\n"
    "      return false;\n"
    "   var = nir_deref_instr_get_variable(nir_def_as_deref(tex->src[deref_idx].src.ssa));"
)
assert zct.count(old_td) >= 1, "zink_compiler.c texture_deref snippet not found"
zct = zct.replace(old_td, new_td)

# Guard NULL var in get_bo_var() before nir_variable_clone(var, shader) in zink_compiler.c
old_bo = """      var = nir_variable_clone(var, shader);"""
new_bo = """      if (!var) {
         for (unsigned b = 0; b < 5 && !var; b++)
            var = ssbo ? bo->ssbo[b] : (idx ? bo->ubo[b] : bo->uniforms[b]);
      }
      if (!var)
         return NULL;
      var = nir_variable_clone(var, shader);"""
assert old_bo in zct, "zink_compiler.c get_bo_var snippet not found"
zct = zct.replace(old_bo, new_bo, 1)

old_atomic = """   nir_variable *var = get_bo_var(b->shader, bo, true, src,
                                  intr->def.bit_size);
   nir_deref_instr *deref_var = nir_build_deref_var(b, var);"""
new_atomic = """   nir_variable *var = get_bo_var(b->shader, bo, true, src,
                                  intr->def.bit_size);
   if (!var)
      return;
   nir_deref_instr *deref_var = nir_build_deref_var(b, var);"""
assert old_atomic in zct, "zink_compiler.c rewrite_atomic_ssbo_instr snippet not found"
zct = zct.replace(old_atomic, new_atomic, 1)

old_rm_bo = """   assert(var);
   assert(offset);"""
new_rm_bo = """   if (!var)
      return false;
   assert(offset);"""
assert old_rm_bo in zct, "zink_compiler.c remove_bo_access_instr assert(var) not found"
zct = zct.replace(old_rm_bo, new_rm_bo, 1)

old_bound_bo = """   unsigned offset_bytes = nir_src_as_const_value(offset_src)->u32;
   const struct glsl_type *strct_type = glsl_get_array_element(var->type);"""
new_bound_bo = """   unsigned offset_bytes = nir_src_as_const_value(offset_src)->u32;
   if (!var)
      return false;
   const struct glsl_type *strct_type = glsl_get_array_element(var->type);"""
assert old_bound_bo in zct, "zink_compiler.c bound_bo_access_instr var->type not found"
zct = zct.replace(old_bound_bo, new_bound_bo, 1)

zc.write_text(zct)

# OneiOS Mali diagnostics: zink_resource.c failures log via mesa_loge to
# stderr, which iOS daemons lose. Mirror them to os_log on failure only.
zr = src / "src/gallium/drivers/zink/zink_resource.c"
zrt = zr.read_text()
old_zinc = '#include "frontend/winsys_handle.h"'
new_zinc = old_zinc + """
#ifdef __APPLE__
/* OneiOS Mali: mesa_loge goes to stderr, lost inside iOS daemons. Mirror
 * resource-create failures to os_log so the unified log keeps them. */
#include <os/log.h>
#include <pthread.h>
#include <stdarg.h>
static os_log_t zink_oneios_oslog;
static pthread_once_t zink_oneios_oslog_once = PTHREAD_ONCE_INIT;
static void
zink_oneios_oslog_init(void)
{
   zink_oneios_oslog = os_log_create("com.oneios.radeongl", "gl");
}
static void
zink_oneios_log(const char *fmt, ...)
{
   char line[512];
   va_list ap;
   pthread_once(&zink_oneios_oslog_once, zink_oneios_oslog_init);
   va_start(ap, fmt);
   vsnprintf(line, sizeof(line), fmt, ap);
   va_end(ap);
   os_log_with_type(zink_oneios_oslog, OS_LOG_TYPE_ERROR, "%{public}s", line);
}
#else
#define zink_oneios_log(...)
#endif
"""
assert zrt.count(old_zinc) == 1, "zink_resource.c winsys_handle snippet not found"
zrt = zrt.replace(old_zinc, new_zinc, 1)

# Zero-copy IOSurface import via WINSYS_HANDLE_TYPE_FD (handle = IOSurfaceID) on Darwin:
# enable ZINK_USE_DMABUF on __APPLE__ and pass IOSurfaceID without dup()/close().
old_dmabuf_def = "#if !defined(__APPLE__)\n#define ZINK_USE_DMABUF\n#endif"
new_dmabuf_def = "#define ZINK_USE_DMABUF"
assert old_dmabuf_def in zrt, "zink_resource.c ZINK_USE_DMABUF guard not found"
zrt = zrt.replace(old_dmabuf_def, new_dmabuf_def, 1)

old_close_obj = "#if defined(ZINK_USE_DMABUF) && !defined(_WIN32)\n      close(obj->handle);\n#endif"
new_close_obj = "#if defined(ZINK_USE_DMABUF) && !defined(_WIN32) && !defined(__APPLE__)\n      close(obj->handle);\n#endif"
assert old_close_obj in zrt, "zink_resource.c close(obj->handle) not found"
zrt = zrt.replace(old_close_obj, new_close_obj, 1)

old_dup_imfi = "      imfi.fd = os_dupfd_cloexec(alloc_info->whandle->handle);"
new_dup_imfi = "#ifdef __APPLE__\n      imfi.fd = (int)alloc_info->whandle->handle;\n#else\n      imfi.fd = os_dupfd_cloexec(alloc_info->whandle->handle);\n#endif"
assert old_dup_imfi in zrt, "zink_resource.c imfi.fd dup not found"
zrt = zrt.replace(old_dup_imfi, new_dup_imfi, 1)

old_dup_obj = "      obj->handle = os_dupfd_cloexec(alloc_info->whandle->handle);"
new_dup_obj = "#ifdef __APPLE__\n      obj->handle = (int)alloc_info->whandle->handle;\n#else\n      obj->handle = os_dupfd_cloexec(alloc_info->whandle->handle);\n#endif"
assert old_dup_obj in zrt, "zink_resource.c obj->handle dup not found"
zrt = zrt.replace(old_dup_obj, new_dup_obj, 1)

old_dup_memobj = "   memobj->whandle.handle = os_dupfd_cloexec(whandle->handle);"
new_dup_memobj = "#ifdef __APPLE__\n   memobj->whandle.handle = whandle->handle;\n#else\n   memobj->whandle.handle = os_dupfd_cloexec(whandle->handle);\n#endif"
assert old_dup_memobj in zrt, "zink_resource.c memobj dup not found"
zrt = zrt.replace(old_dup_memobj, new_dup_memobj, 1)

old_close_memobj = "   close(memobj->whandle.handle);"
new_close_memobj = "#ifndef __APPLE__\n   close(memobj->whandle.handle);\n#endif"
assert old_close_memobj in zrt, "zink_resource.c memobj close not found"
zrt = zrt.replace(old_close_memobj, new_close_memobj, 1)

# Patch vn_device_memory.c: on __APPLE__, imported fd is an IOSurfaceID, never close() it.
vdm = src / "src/virtio/vulkan/vn_device_memory.c"
vdmt = vdm.read_text()
old_vdm_close = "   close(fd);\n   mem->base_bo = bo;"
new_vdm_close = "#ifndef __APPLE__\n   close(fd);\n#endif\n   mem->base_bo = bo;"
assert old_vdm_close in vdmt, "vn_device_memory.c close(fd) not found"
vdmt = vdmt.replace(old_vdm_close, new_vdm_close, 1)
vdm.write_text(vdmt)

old_alloc = """   return obj->bo ? roc_success : roc_fail_and_cleanup_object;"""
new_alloc = """   if (!obj->bo)
      zink_oneios_log("zink allocate_bo failed size=%llu heap=%d fmt=%d %ux%u bind=0x%x",
                      (unsigned long long)reqs->size, (int)heap, (int)templ->format,
                      templ->width0, templ->height0, templ->bind);
   return obj->bo ? roc_success : roc_fail_and_cleanup_object;"""
assert zrt.count(old_alloc) == 1, "zink_resource.c allocate_bo snippet not found"
zrt = zrt.replace(old_alloc, new_alloc, 1)

old_bind2 = """      if (VKSCR(BindImageMemory2)(screen->dev, num_planes, infos) != VK_SUCCESS) {
         mesa_loge("ZINK: vkBindImageMemory2 failed");
         return roc_fail_and_cleanup_all;
      }"""
new_bind2 = """      VkResult bind2_result = VKSCR(BindImageMemory2)(screen->dev, num_planes, infos);
      if (bind2_result != VK_SUCCESS) {
         mesa_loge("ZINK: vkBindImageMemory2 failed");
         zink_oneios_log("zink vkBindImageMemory2 %s planes=%u fmt=%d %ux%u",
                         vk_Result_to_str(bind2_result), num_planes, (int)templ->format,
                         templ->width0, templ->height0);
         return roc_fail_and_cleanup_all;
      }"""
assert zrt.count(old_bind2) == 1, "zink_resource.c vkBindImageMemory2 snippet not found"
zrt = zrt.replace(old_bind2, new_bind2, 1)

old_bind = """         if (VKSCR(BindImageMemory)(screen->dev, obj->image,
                                    zink_bo_get_mem(obj->bo), obj->offset) != VK_SUCCESS) {
            mesa_loge("ZINK: vkBindImageMemory failed");
            return roc_fail_and_cleanup_all;
         }"""
new_bind = """         VkResult bind_result = VKSCR(BindImageMemory)(screen->dev, obj->image,
                                    zink_bo_get_mem(obj->bo), obj->offset);
         if (bind_result != VK_SUCCESS) {
            mesa_loge("ZINK: vkBindImageMemory failed");
            zink_oneios_log("zink vkBindImageMemory %s offset=%llu fmt=%d %ux%u",
                            vk_Result_to_str(bind_result), (unsigned long long)obj->offset,
                            (int)templ->format, templ->width0, templ->height0);
            return roc_fail_and_cleanup_all;
         }"""
assert zrt.count(old_bind) == 1, "zink_resource.c vkBindImageMemory snippet not found"
zrt = zrt.replace(old_bind, new_bind, 1)

old_ci = """   VkResult result = VKSCR(CreateImage)(screen->dev, &ici, NULL, &obj->image);
   if (result != VK_SUCCESS) {
      mesa_loge("ZINK: vkCreateImage failed (%s)", vk_Result_to_str(result));
      return roc_fail_and_free_object;
   }"""
new_ci = """   VkResult result = VKSCR(CreateImage)(screen->dev, &ici, NULL, &obj->image);
   if (result != VK_SUCCESS) {
      mesa_loge("ZINK: vkCreateImage failed (%s)", vk_Result_to_str(result));
      zink_oneios_log("zink vkCreateImage %s fmt=%d %ux%ux%u tiling=%d usage=0x%x",
                      vk_Result_to_str(result), (int)ici.format, ici.extent.width,
                      ici.extent.height, ici.extent.depth, (int)ici.tiling, ici.usage);
      return roc_fail_and_free_object;
   }"""
assert zrt.count(old_ci) == 1, "zink_resource.c vkCreateImage snippet not found"
zrt = zrt.replace(old_ci, new_ci, 1)

old_exp = """   if (!get_export_flags(screen, templ, &alloc_info)) {
      /* can't export anything, fail early */
      return NULL;
   }"""
new_exp = """   if (!get_export_flags(screen, templ, &alloc_info)) {
      /* can't export anything, fail early */
      zink_oneios_log("zink get_export_flags failed target=%d fmt=%d %ux%u bind=0x%x",
                      (int)templ->target, (int)templ->format, templ->width0,
                      templ->height0, templ->bind);
      return NULL;
   }"""
assert zrt.count(old_exp) == 1, "zink_resource.c get_export_flags snippet not found"
zrt = zrt.replace(old_exp, new_exp, 1)

old_roc = """   case roc_fail_and_free_object:
      FREE(obj);
      return NULL;"""
new_roc = """   case roc_fail_and_free_object:
      zink_oneios_log("zink resource_object_create failed result=%d target=%d fmt=%d %ux%u usage=%d bind=0x%x",
                      (int)create_result, (int)templ->target, (int)templ->format,
                      templ->width0, templ->height0, (int)templ->usage, templ->bind);
      FREE(obj);
      return NULL;"""
assert zrt.count(old_roc) == 1, "zink_resource.c resource_object_create snippet not found"
zrt = zrt.replace(old_roc, new_roc, 1)

zr.write_text(zrt)
print("Patched zink_resource.c with OneiOS os_log failure diagnostics")

# Guard MoltenVK/mvk_vulkan.h in zink_instance.py (and any other zink templates/sources)
patched_mvk = 0
for p in sorted((src / "src/gallium/drivers/zink").glob("*")):
    if p.suffix not in (".c", ".h", ".py"):
        continue
    txt = p.read_text()
    new_txt = txt
    new_txt = new_txt.replace(
        '#ifdef __APPLE__\n#include "MoltenVK/mvk_vulkan.h"',
        '#if defined(__APPLE__) && !defined(ONEIOS_ZINK_VENUS)\n#include "MoltenVK/mvk_vulkan.h"',
    )
    if '#include "MoltenVK/mvk_vulkan.h"' in new_txt and "ONEIOS_ZINK_VENUS" not in new_txt:
        new_txt = new_txt.replace(
            '#include "MoltenVK/mvk_vulkan.h"',
            '#if !defined(ONEIOS_ZINK_VENUS)\n#include "MoltenVK/mvk_vulkan.h"\n#endif',
        )
    if '#include "MoltenVK/mvk_config.h"' in new_txt and "ONEIOS_ZINK_VENUS" not in new_txt:
        new_txt = new_txt.replace(
            '#include "MoltenVK/mvk_config.h"',
            '#if !defined(ONEIOS_ZINK_VENUS)\n#include "MoltenVK/mvk_config.h"\n#endif',
        )
    if '#include "MoltenVK/mvk_config.h"' in new_txt and "ONEIOS_ZINK_VENUS" not in new_txt:
        new_txt = new_txt.replace(
            '#include "MoltenVK/mvk_config.h"',
            '#if !defined(ONEIOS_ZINK_VENUS)\n#include "MoltenVK/mvk_config.h"\n#endif',
        )
    if 'libvulkan.1.dylib' in new_txt and '@loader_path/libvulkan_virtio.dylib' not in new_txt:
        new_txt = new_txt.replace('@rpath/libvulkan.1.dylib', '@loader_path/libvulkan_virtio.dylib')
        new_txt = new_txt.replace('"libvulkan.1.dylib"', '"@loader_path/libvulkan_virtio.dylib"')
    if new_txt != txt:
        p.write_text(new_txt)
        patched_mvk += 1
        print(f"Patched MoltenVK/VK_LIBNAME in {p.name}")
assert patched_mvk > 0, "MoltenVK/mvk_vulkan.h not found in src/gallium/drivers/zink"

# Zink's Darwin branch demands a MoltenVK SDK. Our zink talks to the Venus ICD instead.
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

# Fix Mesa inline_sw_helper.h: declare zink_create_screen when GALLIUM_ZINK is enabled
ish = src / "src/gallium/auxiliary/target-helpers/inline_sw_helper.h"
isht = ish.read_text()
assert "GALLIUM_SOFTPIPE" in isht
if "zink/zink_public.h" not in isht:
    isht = isht.replace(
        "#ifdef GALLIUM_SOFTPIPE\n#include \"softpipe/sp_public.h\"\n#endif\n",
        "#ifdef GALLIUM_SOFTPIPE\n#include \"softpipe/sp_public.h\"\n#endif\n\n#ifdef GALLIUM_ZINK\n#include \"zink/zink_public.h\"\n#endif\n",
        1,
    )
    ish.write_text(isht)
    print("Patched inline_sw_helper.h for zink/zink_public.h")

# Add oneios-air / oneios-air-screen options and target for libOneiOSMaliAir.dylib
opt = src / "meson.options"
opt.write_text(opt.read_text() + """
option(
  'oneios-air',
  type : 'boolean',
  value : false,
  description : 'OneiOS: build AIR Metal compiler library target',
)
option(
  'oneios-air-screen',
  type : 'combo',
  value : 'none',
  choices : ['none', 'zink'],
  description : 'OneiOS: Gallium screen for air-metal',
)
""")

top = src / "meson.build"
t = top.read_text()
anchor = "with_gfx_compute = [\n"
assert anchor in t
t = t.replace(anchor, anchor + "  get_option('oneios-air'),\n", 1)
top.write_text(t)

gm = src / "src/gallium/meson.build"
gm.write_text(gm.read_text() + """
if get_option('oneios-air') and fs.is_dir('../compiler/air')
  subdir('targets/air-metal')
endif
""")

(src / "src/gallium/targets/air-metal/meson.build").write_text("""
air_metal_c_args = []
air_metal_sources = files('../../../compiler/air/air_metal.c')
air_metal_incs = [
  include_directories('.'),
  inc_include, inc_src, inc_gallium, inc_gallium_aux,
  inc_gallium_winsys_sw, inc_gallium_winsys, inc_gallium_drivers,
]
air_metal_deps = [dep_m, dep_thread, idep_air, idep_nir, idep_mesautil, idep_xmlconfig, driver_softpipe]
air_metal_link_args = []
if get_option('oneios-air-screen') == 'zink'
  if not with_gallium_zink
    error('oneios-air-screen=zink needs zink in -Dgallium-drivers')
  endif
  air_metal_c_args += '-DONEIOS_AIR_MALI=1'
  air_metal_sources += files('oneios_mali_screen.c')
  air_metal_deps += driver_zink
endif
if host_machine.system() == 'darwin'
  air_metal_link_args += '-Wl,-install_name,@loader_path/libOneiOSMaliAir.dylib'
endif

libair_metal = shared_library(
  'OneiOSMaliAir',
  air_metal_sources,
  c_args : air_metal_c_args,
  include_directories : air_metal_incs,
  dependencies : air_metal_deps,
  link_with : [libgallium, libgalliumvl_stub, libws_null],
  link_args : air_metal_link_args,
  build_by_default : false,
  install : false,
)
""")
print("Patched Mesa Venus + Zink + AIR Metal + OneiOS GL cleanly for arm64-apple-ios16.5")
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

# 3. Configure & build Venus ICD, OneiOSMaliGL.bin, and libOneiOSMaliAir.dylib
rm -rf "$BUILD"
meson setup "$BUILD" "$SRC" --cross-file "$CROSS" --wrap-mode=default \
  -Dbuildtype=release -Db_ndebug=true \
  -Dvulkan-drivers=virtio \
  -Dgallium-drivers=zink,softpipe \
  -Doneios-air=true -Doneios-air-screen=zink \
  -Dplatforms= -Dglx=disabled -Degl=disabled -Dgbm=disabled \
  -Dopengl=false -Dgles1=disabled -Dgles2=enabled \
  -Dllvm=disabled -Dzstd=disabled -Dexpat=disabled -Dxmlconfig=disabled \
  -Dvalgrind=disabled -Dlibunwind=disabled -Dlmsensors=disabled \
  -Dgallium-va=disabled -Dgallium-rusticl=false -Dshader-cache=disabled \
  -Dvulkan-layers= -Dvideo-codecs= -Dtools= -Dbuild-tests=false -Dperfetto=false \
  -Dglvnd=disabled

ninja -C "$BUILD" -j "$JOBS" \
  src/virtio/vulkan/libvulkan_virtio.dylib \
  src/gallium/targets/oneios-gl/OneiOSRadeonGL.bin \
  src/gallium/targets/air-metal/libOneiOSMaliAir.dylib

xcrun nm -gU "$BUILD/src/virtio/vulkan/libvulkan_virtio.dylib" | grep -q '_vkGetInstanceProcAddr' || {
  echo "metal-mali: libvulkan_virtio.dylib missing exported _vkGetInstanceProcAddr" >&2
  exit 1
}
xcrun nm -gU "$BUILD/src/virtio/vulkan/libvulkan_virtio.dylib" | grep -q '_vkGetDeviceProcAddr' || {
  echo "metal-mali: libvulkan_virtio.dylib missing exported _vkGetDeviceProcAddr" >&2
  exit 1
}

UNRESOLVED=$(xcrun nm -m "$BUILD/src/virtio/vulkan/libvulkan_virtio.dylib" \
  | grep '(undefined)' | grep -v '(from ' \
  | sed -E 's/^.*external //' | awk '{print $1}' || true)
printf '%s\n' "$UNRESOLVED" | sed '/^$/d' | sort > "$OUT/undefined.txt"
UNRESOLVED_COUNT=$(sed '/^$/d' "$OUT/undefined.txt" | wc -l | tr -d ' ')
echo "metal-mali: $UNRESOLVED_COUNT dynamically looked up symbols in libvulkan_virtio.dylib"
if [ "$UNRESOLVED_COUNT" -eq 0 ]; then
  echo "metal-mali: no dynamically looked up symbols; did -Wl,-undefined,dynamic_lookup apply?" >&2
  exit 1
fi
grep -vE '^_(vk_|vn_|wsi_)' "$OUT/undefined.txt" > "$OUT/unexpected.txt" || true
if [ -s "$OUT/unexpected.txt" ]; then
  echo "metal-mali: unexpected dynamically looked up symbols (first 30):" >&2
  head -n 30 "$OUT/unexpected.txt" >&2
  exit 1
fi

install -m 755 "$BUILD/src/virtio/vulkan/libvulkan_virtio.dylib" "$DEST/libvulkan_virtio.dylib"
"$STRIP" -x "$DEST/libvulkan_virtio.dylib"
codesign --force --sign - "$DEST/libvulkan_virtio.dylib"

# 4. Synthesize local Metal.tbd with private _MTLDevice so OneiOSMaliMetal can subclass it
SDK_TBD=$OUT/sdk-tbd
rm -rf "$SDK_TBD"
mkdir -p "$SDK_TBD/Metal.framework"
python3 - "$SDK/System/Library/Frameworks/Metal.framework/Metal.tbd" "$SDK_TBD/Metal.framework/Metal.tbd" <<'PY'
import pathlib, sys
src = pathlib.Path(sys.argv[1]).read_text()
assert "objc-classes:" in src, "unexpected Metal.tbd format"
# Insert _MTLDevice into every objc-classes list (handles inline `[ A, B ]` or multiline `- A`)
lines = src.splitlines()
out = []
for i, line in enumerate(lines):
    if "objc-classes:" in line and "[" in line:
        line = line.replace("[", "[ _MTLDevice,", 1)
    elif line.strip() == "objc-classes:":
        out.append(line)
        indent = " " * (len(lines[i + 1]) - len(lines[i + 1].lstrip())) if i + 1 < len(lines) else "      "
        out.append(f"{indent}- _MTLDevice")
        continue
    out.append(line)
pathlib.Path(sys.argv[2]).write_text("\n".join(out) + "\n")
print("Patched local Metal.tbd with _MTLDevice")
PY
for sub in Headers Modules PrivateHeaders; do
  [ -e "$SDK/System/Library/Frameworks/Metal.framework/$sub" ] && \
    ln -sfn "$SDK/System/Library/Frameworks/Metal.framework/$sub" "$SDK_TBD/Metal.framework/$sub"
done

# 5. Prepare ObjC Metal driver sources for OneiOSMaliMetal and compile bundle
PLUG_SRC=$OUT/plugin-src
rm -rf "$PLUG_SRC"
mkdir -p "$PLUG_SRC"
cp "$ROOT/userland/metal-amd/plugin/redwoodmetal.m" "$ROOT/userland/metal-amd/plugin/m2m.h" \
   "$ROOT/userland/metal-amd/plugin/redwood_drawable.h" "$ROOT/userland/metal-amd/plugin/metal_argument_indices.h" \
   "$PLUG_SRC/"
python3 - "$PLUG_SRC/redwoodmetal.m" "$PLUG_SRC/m2m.h" <<'PY'
import pathlib, sys
rm = pathlib.Path(sys.argv[1])
t = rm.read_text()
t = t.replace("OneiOSRadeonMetalDevice", "OneiOSMaliMetalDevice")
t = t.replace("OneiOSRadeonMetal", "OneiOSMaliMetal")
t = t.replace("libOneiOSRadeonAir.dylib", "libOneiOSMaliAir.dylib")
rm.write_text(t)

m2m = pathlib.Path(sys.argv[2])
m2m.write_text(m2m.read_text().replace("com.oneios.radeonmetal", "com.oneios.malimetal"))
PY

# Locate oneios-tool (built in CI or already present)
ONEIOS_TOOL=${ONEIOS_TOOL:-}
if [ -z "$ONEIOS_TOOL" ]; then
  if [ -x "$ROOT/tools/oneios-tool/target/release/oneios-tool" ]; then
    ONEIOS_TOOL="$ROOT/tools/oneios-tool/target/release/oneios-tool"
  fi
fi

# 6. Assemble OneiOSMaliGL.bundle
GL_BUNDLE=$DEST/OneiOSMaliGL.bundle
rm -rf "$GL_BUNDLE"
mkdir -p "$GL_BUNDLE"
python3 - "$ROOT/userland/metal-amd/gl/plugin/Info.plist" "$GL_BUNDLE/Info.plist" <<'PY'
import pathlib, sys
t = pathlib.Path(sys.argv[1]).read_text()
t = t.replace("OneiOSRadeonGL", "OneiOSMaliGL").replace("com.oneios.radeongl", "com.oneios.maligl")
pathlib.Path(sys.argv[2]).write_text(t)
PY
printf '%s\n' "$TARGET_ID" > "$GL_BUNDLE/oneios-target"
cp "$BUILD/src/gallium/targets/oneios-gl/OneiOSRadeonGL.bin" "$GL_BUNDLE/OneiOSMaliGL"
"$STRIP" -x "$GL_BUNDLE/OneiOSMaliGL"
cp "$DEST/libvulkan_virtio.dylib" "$GL_BUNDLE/libvulkan_virtio.dylib"

# 7. Assemble OneiOSMaliMetal.bundle
METAL_BUNDLE=$DEST/OneiOSMaliMetal.bundle
rm -rf "$METAL_BUNDLE"
mkdir -p "$METAL_BUNDLE"
python3 - "$ROOT/userland/metal-amd/plugin/metal_plugin.plist" "$METAL_BUNDLE/Info.plist" <<'PY'
import pathlib, sys
t = pathlib.Path(sys.argv[1]).read_text()
t = t.replace("OneiOSRadeonMetalDevice", "OneiOSMaliMetalDevice")
t = t.replace("OneiOSRadeonMetal", "OneiOSMaliMetal")
t = t.replace("com.oneios.radeonmetal", "com.oneios.malimetal")
pathlib.Path(sys.argv[2]).write_text(t)
PY
printf '%s\n' "$TARGET_ID" > "$METAL_BUNDLE/oneios-target"

"$CC" -arch arm64 -isysroot "$SDK" -miphoneos-version-min=16.5 \
  -F "$SDK_TBD" -O2 -g -fno-objc-arc -Wall -Wno-unused-function -Wno-deprecated-declarations \
  -Wno-unguarded-availability-new -bundle -Wl,-fixup_chains \
  -framework Foundation -framework IOKit -framework Metal -framework IOSurface -lobjc \
  -o "$METAL_BUNDLE/OneiOSMaliMetal" "$PLUG_SRC/redwoodmetal.m"
"$STRIP" -x "$METAL_BUNDLE/OneiOSMaliMetal"

cp "$BUILD/src/gallium/targets/air-metal/libOneiOSMaliAir.dylib" "$METAL_BUNDLE/libOneiOSMaliAir.dylib"
"$STRIP" -x "$METAL_BUNDLE/libOneiOSMaliAir.dylib"
cp "$DEST/libvulkan_virtio.dylib" "$METAL_BUNDLE/libvulkan_virtio.dylib"

if [ -n "$ONEIOS_TOOL" ]; then
  for f in "$GL_BUNDLE/OneiOSMaliGL" "$GL_BUNDLE/libvulkan_virtio.dylib" \
           "$METAL_BUNDLE/OneiOSMaliMetal" "$METAL_BUNDLE/libOneiOSMaliAir.dylib" "$METAL_BUNDLE/libvulkan_virtio.dylib"; do
    "$ONEIOS_TOOL" ios sign "$f"
  done
  for bin in "$METAL_BUNDLE/libOneiOSMaliAir.dylib" "$GL_BUNDLE/OneiOSMaliGL" "$METAL_BUNDLE/OneiOSMaliMetal"; do
    UNBOUND=$(xcrun nm -m "$bin" | grep '(undefined)' | grep -v '(from ' || true)
    if [ -n "$UNBOUND" ]; then
      echo "metal-mali: unbound symbols in $(basename "$bin"):" >&2
      printf '%s\n' "$UNBOUND" >&2
      exit 1
    fi
  done
  ("$ONEIOS_TOOL" ios macho-check --arch arm64 --sdk --local "$METAL_BUNDLE/libOneiOSMaliAir.dylib" \
    "$METAL_BUNDLE/libOneiOSMaliAir.dylib" "$GL_BUNDLE/OneiOSMaliGL" 2>&1 || true) | tee "$DEST/OneiOSMali.check.txt"
  otool -L "$METAL_BUNDLE/OneiOSMaliMetal" | tee -a "$DEST/OneiOSMali.check.txt"
  ("$ONEIOS_TOOL" ios macho-check --arch arm64 --sdk "$METAL_BUNDLE/libvulkan_virtio.dylib" 2>&1 || true) | tee -a "$DEST/OneiOSMali.check.txt"
  "$ONEIOS_TOOL" ios addon "$DEST/OneiOSMaliMetal.gpuaddon" --metal "$METAL_BUNDLE" --gl "$GL_BUNDLE"
else
  for f in "$GL_BUNDLE/OneiOSMaliGL" "$GL_BUNDLE/libvulkan_virtio.dylib" \
           "$METAL_BUNDLE/OneiOSMaliMetal" "$METAL_BUNDLE/libOneiOSMaliAir.dylib" "$METAL_BUNDLE/libvulkan_virtio.dylib"; do
    codesign --force --sign - "$f"
  done
fi

ls -lh "$GL_BUNDLE" "$METAL_BUNDLE" "$DEST"/OneiOSMaliMetal.gpuaddon* 2>/dev/null || true
say "SUCCESS: Mali-G57 GL, Metal, and gpuaddon built for arm64-apple-ios16.5!"
