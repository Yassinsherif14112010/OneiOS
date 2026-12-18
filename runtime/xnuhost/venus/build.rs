// SPDX-License-Identifier: MIT
//! Builds Droid-VM virglrenderer's in-process Venus (`src/venus/vkr_*.c`) renderer into `liboneios_venus.a`.
//!
//! When `external/virglrenderer/src/venus/vkr_renderer.c` is absent (minimal checkout without references),
//! `cfg(venus)` stays unset and `venus_sys::AVAILABLE` is `false` so host builds stay green.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

const VENUS_SOURCES: &[&str] = &[
    "src/venus/vkr_acceleration_structure.c",
    "src/venus/vkr_allocator.c",
    "src/venus/vkr_buffer.c",
    "src/venus/vkr_command_buffer.c",
    "src/venus/vkr_common.c",
    "src/venus/vkr_context.c",
    "src/venus/vkr_cs.c",
    "src/venus/vkr_descriptor_heap.c",
    "src/venus/vkr_descriptor_set.c",
    "src/venus/vkr_device.c",
    "src/venus/vkr_device_memory.c",
    "src/venus/vkr_host_copy.c",
    "src/venus/vkr_image.c",
    "src/venus/vkr_instance.c",
    "src/venus/vkr_library.c",
    "src/venus/vkr_physical_device.c",
    "src/venus/vkr_pipeline.c",
    "src/venus/vkr_query_pool.c",
    "src/venus/vkr_queue.c",
    "src/venus/vkr_render_pass.c",
    "src/venus/vkr_renderer.c",
    "src/venus/vkr_ring.c",
    "src/venus/vkr_transport.c",
];

const INCLUDES: &[&str] = &[
    "src",
    "src/drm/drm-uapi",
    "src/venus",
    "src/venus/venus-protocol",
    "src/mesa",
    "src/mesa/util",
    "src/mesa/compat",
    "src/mesa/pipe",
    "src/gallium/include",
    "src/gallium/auxiliary",
    "src/gallium/auxiliary/util",
];

struct Toolchain {
    cc: PathBuf,
    ar: PathBuf,
    host: bool,
}

fn toolchain(manifest: &Path, target: &str) -> Toolchain {
    if target.contains("android") {
        let darwin = cfg!(target_os = "macos");
        let home = env::var("HOME").unwrap_or_default();
        let default = if darwin {
            format!("{home}/Library/Android/sdk/ndk/28.2.13676358")
        } else {
            format!("{home}/Android/Sdk/ndk/28.2.13676358")
        };
        let ndk = env::var("NDK").or_else(|_| env::var("ANDROID_NDK_HOME")).unwrap_or(default);
        let host = if darwin { "darwin-x86_64" } else { "linux-x86_64" };
        let bin = Path::new(&ndk).join("toolchains/llvm/prebuilt").join(host).join("bin");
        Toolchain { cc: manifest.join("../../ndk-cc"), ar: bin.join("llvm-ar"), host: false }
    } else {
        let cc = env::var("CC").unwrap_or_else(|_| "cc".into());
        let ar = env::var("AR").unwrap_or_else(|_| "ar".into());
        Toolchain { cc: cc.into(), ar: ar.into(), host: true }
    }
}

fn run(cmd: &mut Command, what: &str) {
    let status = cmd.status().unwrap_or_else(|e| panic!("venus-sys: {what}: {e}"));
    assert!(status.success(), "venus-sys: {what} failed ({status})");
}

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let target = env::var("TARGET").unwrap();
    println!("cargo:rustc-check-cfg=cfg(venus)");
    println!("cargo:rerun-if-env-changed=VIRGL");
    println!("cargo:rerun-if-env-changed=NDK");
    println!("cargo:rerun-if-env-changed=ANDROID_NDK_HOME");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-changed=config.h");

    let virgl =
        env::var("VIRGL").map(PathBuf::from).unwrap_or_else(|_| manifest.join("../../../external/virglrenderer"));
    let entry = virgl.join("src/venus/vkr_renderer.c");
    println!("cargo:rerun-if-changed={}", entry.display());
    if !entry.is_file() {
        println!(
            "cargo:warning=venus-sys: {} is missing (scripts/setup/get-references.sh virglrenderer): Venus disabled",
            entry.display()
        );
        return;
    }

    let tc = toolchain(&manifest, &target);
    let gen_dir = out.join("gen");
    fs::create_dir_all(&gen_dir).unwrap();
    run(
        Command::new("python3")
            .arg(virgl.join("src/venus/vkr_device_object.py"))
            .arg("-o")
            .arg(&gen_dir)
            .arg(virgl.join("src/venus/vkr_device_object.json")),
        "vkr_device_object.py codegen",
    );

    let d2k_dir = manifest.join("../drm2kgsl");
    let mut flags: Vec<String> = vec![
        "-std=gnu11".into(),
        "-g".into(),
        "-fPIC".into(),
        "-imacros".into(),
        manifest.join("config.h").display().to_string(),
        "-DHAVE_CONFIG_H=1".into(),
        "-D_GNU_SOURCE".into(),
        "-Wno-unused-parameter".into(),
        "-Wno-missing-field-initializers".into(),
        "-Wno-sign-compare".into(),
        format!("-I{}", manifest.display()),
        format!("-I{}", gen_dir.display()),
    ];
    flags.extend(INCLUDES.iter().map(|i| format!("-I{}", virgl.join(i).display())));
    if tc.host {
        flags.extend(["-O1".into(), "-U_FORTIFY_SOURCE".into(), "-include".into()]);
        flags.push(d2k_dir.join("host_c11.h").display().to_string());
    } else {
        flags.push("-O2".into());
    }

    let mut objects = Vec::new();
    let mut jobs: Vec<(String, Child)> = Vec::new();
    for s in VENUS_SOURCES {
        let src = virgl.join(s);
        if !src.is_file() {
            continue;
        }
        println!("cargo:rerun-if-changed={}", src.display());
        let stem = src.file_stem().unwrap().to_string_lossy().into_owned();
        let obj = out.join(format!("{stem}.o"));
        let mut src_to_compile = src.clone();
        if stem == "vkr_image" {
            let txt = fs::read_to_string(&src).unwrap();
            let needle = "   vkr_image_create_and_add(dispatch->data, args);";
            let repl = "   VkImageCreateInfo *ci = (VkImageCreateInfo *)args->pCreateInfo;\n\
   VkExternalMemoryImageCreateInfo local_ext = {\n\
      .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,\n\
      .pNext = ci->pNext,\n\
      .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,\n\
   };\n\
   bool added_ext = !vkr_find_struct(ci->pNext, VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO);\n\
   struct vn_command_vkCreateImage saved_args = *args;\n\
   VkImageTiling orig_tiling = ci->tiling;\n\
   if (added_ext)\n\
      ci->pNext = &local_ext;\n\
   if (!vkr_image_create_and_add(dispatch->data, args) && added_ext) {\n\
      bool ok_lin = false;\n\
      if (orig_tiling == VK_IMAGE_TILING_OPTIMAL) {\n\
         *args = saved_args;\n\
         ci = (VkImageCreateInfo *)args->pCreateInfo;\n\
         ci->tiling = VK_IMAGE_TILING_LINEAR;\n\
         ci->pNext = &local_ext;\n\
         if (vkr_image_create_and_add(dispatch->data, args)) {\n\
            ok_lin = true;\n\
         } else {\n\
            vkr_log(\"vkCreateImage linear+ext failed ret=%d fmt=%d usage=0x%x, retrying optimal without ext\", args->ret, ci->format, ci->usage);\n\
         }\n\
      }\n\
      if (!ok_lin) {\n\
         *args = saved_args;\n\
         ci = (VkImageCreateInfo *)args->pCreateInfo;\n\
         ci->tiling = orig_tiling;\n\
         ci->pNext = local_ext.pNext;\n\
         vkr_image_create_and_add(dispatch->data, args);\n\
      }\n\
   }";
            let patched = txt.replacen(needle, repl, 1);
            assert!(patched != txt, "venus-sys: vkr_image patch needle not found");
            let diag_src = out.join("vkr_image_patched.c");
            fs::write(&diag_src, patched).unwrap();
            src_to_compile = diag_src;
        }
        if stem == "vkr_device_memory" {
            let txt = fs::read_to_string(&src).unwrap();
            let needle = "   struct vkr_device_memory *mem = vkr_device_memory_create_and_add(ctx, args);";
            let repl = "   if (res_info && local_import_info.fd >= 0) {\n\
      VkMemoryFdPropertiesKHR fd_props = { .sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR };\n\
      if (dev->proc_table.GetMemoryFdPropertiesKHR(dev->base.handle.device, local_import_info.handleType, local_import_info.fd, &fd_props) == VK_SUCCESS &&\n\
          fd_props.memoryTypeBits && !(fd_props.memoryTypeBits & (1u << alloc_info->memoryTypeIndex))) {\n\
         vkr_log(\"alloc remap ctx=%u memType %u -> %u (fdBits=0x%x)\", ctx->ctx_id, alloc_info->memoryTypeIndex, __builtin_ctz(fd_props.memoryTypeBits), fd_props.memoryTypeBits);\n\
         alloc_info->memoryTypeIndex = (uint32_t)__builtin_ctz(fd_props.memoryTypeBits);\n\
      }\n\
   }\n\
   struct vkr_device_memory *mem = vkr_device_memory_create_and_add(ctx, args);\n\
   if (!mem) {\n\
      VkMemoryFdPropertiesKHR fp = { .sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR };\n\
      VkResult fdr = (local_import_info.fd >= 0) ? dev->proc_table.GetMemoryFdPropertiesKHR(dev->base.handle.device, local_import_info.handleType, local_import_info.fd, &fp) : -1;\n\
      off_t fsz = (local_import_info.fd >= 0) ? lseek(local_import_info.fd, 0, SEEK_END) : -1;\n\
      VkMemoryDedicatedAllocateInfo *ded = vkr_find_struct(alloc_info->pNext, VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO);\n\
      vkr_log(\"alloc FAIL ctx=%u memType=%u size=%llu fsz=%lld fdr=%d fdBits=0x%x dedImg=%p dedBuf=%p ret=%d\", ctx->ctx_id, alloc_info->memoryTypeIndex, (unsigned long long)alloc_info->allocationSize, (long long)fsz, fdr, fp.memoryTypeBits, ded ? (void*)ded->image : NULL, ded ? (void*)ded->buffer : NULL, args->ret);\n\
   } else if (ctx->ctx_id == 16) {\n\
      vkr_log(\"alloc ctx=%u memType=%u props=0x%x size=%llu import=%d -> ret=%d ok=%d\", ctx->ctx_id, alloc_info->memoryTypeIndex, property_flags, (unsigned long long)alloc_info->allocationSize, res_info != NULL, args->ret, mem != NULL);\n\
   }";
            let patched = txt.replacen(needle, repl, 1);
            assert!(patched != txt, "venus-sys: vkr_device_memory patch needle not found");
            let diag_src = out.join("vkr_device_memory_diag.c");
            fs::write(&diag_src, patched).unwrap();
            src_to_compile = diag_src;
        }
        let mut cmd = Command::new(&tc.cc);
        cmd.args(&flags);
        if stem == "vkr_renderer" {
            // Allow VIRGL_RESOURCE_FD_SHM via vkr_renderer_import_resource for udmabuf-backed guest shmem.
            cmd.arg("-DNDEBUG");
        }
        let child = cmd
            .arg("-c")
            .arg(&src_to_compile)
            .arg("-o")
            .arg(&obj)
            .spawn()
            .unwrap_or_else(|e| panic!("venus-sys: spawn cc for {stem}: {e}"));
        objects.push(obj);
        jobs.push((stem, child));
    }
    for (stem, mut child) in jobs {
        let status = child.wait().unwrap_or_else(|e| panic!("venus-sys: wait {stem}: {e}"));
        assert!(status.success(), "venus-sys: compile {stem} failed ({status})");
    }

    let lib = out.join("liboneios_venus.a");
    let _ = fs::remove_file(&lib);
    run(Command::new(&tc.ar).arg("rcs").arg(&lib).args(&objects), "archive liboneios_venus.a");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=oneios_venus");
    println!("cargo:rustc-link-lib=dl");
    println!("cargo:rustc-cfg=venus");
}
