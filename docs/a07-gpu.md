# Galaxy A07 (SM-A075F, MT6789 / Mali-G57 MC2) GPU Acceleration Plan

This document tracks the experimental **Mali-G57 MC2** 3D GPU acceleration stack for the Samsung Galaxy A07 (`SM-A075F`, MediaTek MT6789 / Helio G99, 4 GB RAM, Android 16 / Linux 6.12) running **iOS 16.5 (`20F66`)**.

## 1. Verified On-Device Hardware Facts (2026-12-10)

Probed directly on `SM-A075F` (`Linux 6.12.69-android16-6-abA075FXXU7DZJ5-4k`, aarch64):

- **GPU device node**: `/dev/mali0` (`crw-rw-rw-`, Arm proprietary Mali kbase driver — not DRM/Panfrost, not KGSL, not amdgpu).
- **Zero-copy guest RAM**: `/dev/udmabuf` (`crw-rw-rw-`) and `/dev/dma_heap/system` are present and usable.
- **Android Vulkan ICD**: `/vendor/lib64/hw/mt6789/vulkan.mali.so` → `/vendor/lib64/egl/mt6789/libGLES_mali.so` (49 MB, Vulkan 1.3+).
- **Confirmed Venus-relevant extensions in `libGLES_mali.so`**:
  - `VK_KHR_external_memory_capabilities`
  - `VK_KHR_external_memory_fd`
  - `VK_EXT_image_drm_format_modifier`
  - `VK_ANDROID_external_memory_android_hardware_buffer`
  - `VK_KHR_external_semaphore_capabilities`
  - `VK_KHR_maintenance6`

## 2. Target Architecture (VirtIO-GPU Venus)

Because Android's Mali driver is proprietary kbase (`/dev/mali0`), a native DRM context (like `drm2kgsl` or `gpu3d_amdgpu`) is not applicable. Instead, the A07 targets **VirtIO-GPU Venus (`CAPSET_VENUS = 4`)**:

```
iOS 16.5 process (backboardd / apps)
   -> OneiOSMaliGL.bundle (Mesa Zink OpenGL ES) / OneiOSMaliMetal.bundle (metal2vulkan-rt or AIR)
   -> Mesa Venus Vulkan driver (arm64 Darwin, over virtio-gpu CAPSET_VENUS)
   -> Hosted XNU: DroidVMVirtioGpu3D.cpp (CAPSET_VENUS = 4) + OneiOSMali accelerator
   -> virtio-mmio /arm-io/virtio-gpu
   -> xnuhost: runtime/xnuhost/src/gpu3d_venus.rs (virglrenderer Venus -> Android libvulkan.so)
   -> /vendor/lib64/hw/vulkan.mali.so + /dev/udmabuf -> Mali-G57 MC2
```

## 3. Staged Roadmap

| Phase | Component | Status |
|---|---|---|
| **Phase 1** | `runtime/package/src/bin/test_a07_gpu.rs` (on-device Mali Vulkan + `/dev/udmabuf` zero-copy import + queue fence probe) & `runtime/xnuhost/src/gpu3d_venus.rs` (`CAPSET_VENUS = 4` `Gpu3d` trait scaffold + unit tests) | Implemented (host-tested) |
| **Phase 2** | Link `virglrenderer` (`-Dvenus=true`) for `aarch64-linux-android` in CI and dispatch Venus ring commands in `gpu3d_venus.rs` | Planned |
| **Phase 3** | Hosted XNU `CAPSET_VENUS` support in `DroidVMVirtioGpu3D.cpp` + `OneiOSMali` accelerator publishing | Planned |
| **Phase 4** | Cross-compile Mesa Venus + Zink (`OneiOSMaliGL.bundle`) and Metal (`OneiOSMaliMetal.bundle`) for `arm64` iOS 16.5 (`20F66`) and package into `gpuaddon` | Planned |

## 4. Running the Phase 1 Probe

```sh
cargo test --manifest-path runtime/Cargo.toml -p xnuhost gpu3d_venus
cargo build --release --manifest-path runtime/Cargo.toml -p oneios-package-tools --bin test_a07_gpu
```

## 5. Venus diagnostics and surface eviction fix (2026-12-19)

On the A07 phone (`gpu=venus`) Zink renders, but backboardd eventually fails
`resource_create` after 128 surfaces and logs `RG E SURF ... copy failed`, then
crashes. Mesa's own `vn_log`/`mesa_loge` output goes to stderr and is lost in
iOS daemons, so the failing call was invisible in the unified log. Fixes:

- `userland/metal-amd/gl/surface.c`: `surf_get` calls `surf_evict()` before
  creating a surface when `nsurfs >= SURF_MAX` (the old check ran only after a
  successful creation and was `> SURF_MAX`, so no room was ever freed at the
  cap); a NULL `resource_create` is logged via `ngl_logc('E', "SURF", ...)`
  (first 16 failures).
- `userland/metal-mali/vn_renderer_darwin.c`: `darwin_venus_bo_create_from_device_memory`,
  `darwin_venus_shmem_create` (create blob and map) and `darwin_venus_bo_map`
  log ioctl failures with `kr`, output size and request fields to `os_log`
  (`com.oneios.radeongl`, category `gl`).
- `userland/metal-mali/build.sh`: the inline patch for Mesa `zink_resource.c`
  adds `zink_oneios_log` and logs failures only: `allocate_bo`,
  `vkCreateImage`, `vkBindImageMemory(2)`, `get_export_flags` and the
  `resource_object_create` failure cases, with the failing `VkResult`.
- `runtime/xnuhost/src/gpu3d_venus.rs`: `create_blob` logs `dup` failure and
  `import_dmabuf`/`import_shm` failure with errno, `ctx`, `res` and `size` via
  `xh_core` `loge!` instead of returning silent `EIO`.

To read them: `/data/local/tmp/oneios/session/xnuhost.log` (host) and the iOS
unified log for subsystem `com.oneios.radeongl` category `gl` (guest).

## 6. Multi-chunk Venus blob import fix (2026-12-19, phone session)

First phone boot with section 5 built (host `3760b21`, guest `78fceb7`):
`GATE preflight PASS`, `GLI first frame drawn`, `guest ready`; no SURF/zink/vn
failure lines in either log. backboardd nevertheless died with
`EXC_CRASH` (type `0xa`, code `0x6000000`) about 340 s after its first frame,
right after a touch swipe, and respawned (SpringBoard was terminated with it).
The host log at that instant shows the chain:

```
xnuhost: gpu: udmabuf: the kernel refused a 64 MiB udmabuf (ENOMEM ...); udmabufs of at most 32 MiB from now on
... 32 -> 16 -> 8 MiB ...
xnuhost: gpu: venus: multi-chunk blob ctx=16 res=206 chunks=3 first=8388608 total=24211456
xnuhost: gpu: venus: vkr: alloc FAIL ctx=16 memType=1 size=24211264 fsz=8388608 ... ret=-1000072003
xnuhost: gpu: venus: vkr: failed to look up object 1986 of type 8
xnuhost: gpu: venus: vkr: vkBindImageMemory2 resulted in CS error
xnuhost: gpu: venus: vkr: ring_submit_cmd: vn_dispatch_command failed
... backboardd EXC_CRASH ...
```

Root cause: `udmabufs()` had adaptively shrunk its chunk cap to 8 MiB after
transient ENOMEM refusals (persistent for the process), so a 24 MiB guest blob
became 3 chunks; `gpu3d_venus::create_blob` imported only the first chunk
(8 MiB) as the blob's dma-buf, and vkr's allocation of the full 24 MiB from
that fd failed, the guest's bind died with a CS error, and Mesa aborted the
process (no guest-side diagnostic fires: the abort is inside the vn dispatch).

Fix (`runtime/xnuhost/src/gpu3d.rs`, `gpu3d_venus.rs`): the Venus path imports
ONE dma-buf per blob via the new `gpu3d::udmabuf_one` (one `UDMABUF_CREATE_LIST`
over all entries, ignoring the adaptive chunk cap); if the kernel refuses it,
`create_blob` fails cleanly with that errno (logged via `loge!`) instead of
importing a prefix. The KGSL path keeps multi-chunk blobs (chunks bound in a
row). Test: `gpu3d::udmabuf_one_is_one_list_over_all_entries_and_propagates_refusal`
(fake CREATE_LIST hook: one call for the whole blob; ENOMEM propagates).
