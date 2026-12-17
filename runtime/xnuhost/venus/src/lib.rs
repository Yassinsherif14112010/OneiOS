// SPDX-License-Identifier: MIT
//! FFI bindings and safe wrappers to Droid-VM virglrenderer's in-process Venus (Vulkan) renderer
//! (`src/venus/vkr_renderer.h`).

use std::ffi::{c_char, c_int, c_void};

/// Whether `liboneios_venus.a` was compiled into this build (requires `external/virglrenderer`).
pub const AVAILABLE: bool = cfg!(venus);

pub const VKR_RENDERER_THREAD_SYNC: u32 = 1 << 0;
pub const VKR_RENDERER_ASYNC_FENCE_CB: u32 = 1 << 1;

pub const VIRGL_RESOURCE_FD_DMABUF: u32 = 0;
pub const VIRGL_RESOURCE_FD_OPAQUE: u32 = 1;
pub const VIRGL_RESOURCE_FD_SHM: u32 = 2;
pub const VIRGL_RESOURCE_FD_INVALID: u32 = 3;

pub type VirglLogCallback = Option<unsafe extern "C" fn(level: u32, message: *const c_char, user_data: *mut c_void)>;
pub type VkrRetireFenceCallback = Option<unsafe extern "C" fn(ctx_id: u32, ring_idx: u32, fence_id: u64)>;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkrRendererCallbacks {
    pub debug_logger: VirglLogCallback,
    pub retire_fence: VkrRetireFenceCallback,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VirglResourceVulkanInfo {
    pub allocation_size: u64,
    pub memory_type_index: u32,
    pub _pad: u32,
}

#[cfg(venus)]
extern "C" {
    pub fn vkr_get_capset(capset: *mut c_void, flags: u32) -> usize;
    pub fn vkr_renderer_init(flags: u32, cbs: *const VkrRendererCallbacks) -> bool;
    pub fn virgl_log_set_handler(
        cb: VirglLogCallback,
        user_data: *mut c_void,
        free_user_data_cb: *const c_void,
    );
    pub fn virgl_set_log_level(log_level: u32);
    pub fn vkr_renderer_fini();
    pub fn vkr_renderer_create_context(ctx_id: u32, ctx_flags: u32, nlen: u32, name: *const c_char) -> bool;
    pub fn vkr_renderer_destroy_context(ctx_id: u32);
    pub fn vkr_renderer_submit_cmd(ctx_id: u32, cmd: *mut c_void, size: u32) -> bool;
    pub fn vkr_renderer_submit_fence(ctx_id: u32, flags: u32, ring_idx: u64, fence_id: u64) -> bool;
    pub fn vkr_renderer_create_resource(
        ctx_id: u32,
        res_id: u32,
        blob_id: u64,
        blob_size: u64,
        blob_flags: u32,
        out_fd_type: *mut u32,
        out_res_fd: *mut c_int,
        out_map_info: *mut u32,
        out_vulkan_info: *mut VirglResourceVulkanInfo,
        out_map_ptr: *mut *mut c_void,
        out_fd_offset: *mut u64,
    ) -> bool;
    pub fn vkr_renderer_import_resource(ctx_id: u32, res_id: u32, fd_type: u32, fd: c_int, size: u64) -> bool;
    pub fn vkr_renderer_destroy_resource(ctx_id: u32, res_id: u32);
}

/// Queries the Venus capset payload into `out`, returning bytes written (`0` if Venus is not linked).
pub fn get_capset(out: &mut [u8], flags: u32) -> usize {
    #[cfg(venus)]
    {
        // SAFETY: `out` is a valid writable buffer; `vkr_get_capset` writes `sizeof(virgl_renderer_capset_venus)` (64 bytes).
        if out.len() < 64 {
            return 0;
        }
        // SAFETY: `out` is a valid writable buffer of at least 64 bytes; `vkr_get_capset` writes `sizeof(virgl_renderer_capset_venus)` (64 bytes) into it and never dereferences `out` beyond that.
        unsafe { vkr_get_capset(out.as_mut_ptr().cast(), flags) }
    }
    #[cfg(not(venus))]
    {
        let _ = (out, flags);
        0
    }
}

/// Initializes the in-process Venus renderer with the given flags and callbacks.
pub fn renderer_init(flags: u32, cbs: &VkrRendererCallbacks) -> bool {
    #[cfg(venus)]
    {
        // SAFETY: `cbs` points to a valid `VkrRendererCallbacks` struct for the duration of the call.
        unsafe {
            if cbs.debug_logger.is_some() {
                virgl_set_log_level(1); // VIRGL_LOG_LEVEL_INFO
                virgl_log_set_handler(cbs.debug_logger, std::ptr::null_mut(), std::ptr::null());
            }
            vkr_renderer_init(flags, cbs)
        }
    }
    #[cfg(not(venus))]
    {
        let _ = (flags, cbs);
        false
    }
}

/// Shuts down the in-process Venus renderer.
pub fn renderer_fini() {
    #[cfg(venus)]
    {
        // SAFETY: shutting down previously initialized Venus renderer.
        unsafe { vkr_renderer_fini() }
    }
}

/// Creates a Venus rendering context.
pub fn create_context(ctx_id: u32, ctx_flags: u32, name: &[u8]) -> bool {
    #[cfg(venus)]
    {
        // SAFETY: `name` slice pointer and length are valid for the duration of the call.
        unsafe { vkr_renderer_create_context(ctx_id, ctx_flags, name.len() as u32, name.as_ptr().cast()) }
    }
    #[cfg(not(venus))]
    {
        let _ = (ctx_id, ctx_flags, name);
        false
    }
}

/// Destroys a Venus rendering context.
pub fn destroy_context(ctx_id: u32) {
    #[cfg(venus)]
    {
        // SAFETY: destroying context `ctx_id`.
        unsafe { vkr_renderer_destroy_context(ctx_id) }
    }
    #[cfg(not(venus))]
    {
        let _ = ctx_id;
    }
}

/// Submits a Venus command buffer to `ctx_id`.
pub fn submit_cmd(ctx_id: u32, cmd: &[u8]) -> bool {
    #[cfg(venus)]
    {
        let mut copy = cmd.to_vec();
        // SAFETY: `copy` is a valid mutable buffer of `copy.len()` bytes.
        unsafe { vkr_renderer_submit_cmd(ctx_id, copy.as_mut_ptr().cast(), copy.len() as u32) }
    }
    #[cfg(not(venus))]
    {
        let _ = (ctx_id, cmd);
        false
    }
}

/// Submits a fence on `(ctx_id, ring_idx)` with `fence_id`.
pub fn submit_fence(ctx_id: u32, flags: u32, ring_idx: u64, fence_id: u64) -> bool {
    #[cfg(venus)]
    {
        // SAFETY: valid scalar parameters for `vkr_renderer_submit_fence`.
        unsafe { vkr_renderer_submit_fence(ctx_id, flags, ring_idx, fence_id) }
    }
    #[cfg(not(venus))]
    {
        let _ = (ctx_id, flags, ring_idx, fence_id);
        false
    }
}

/// Imports a DMA-BUF fd into Venus context `ctx_id` as resource `res_id`.
pub fn import_dmabuf(ctx_id: u32, res_id: u32, dmabuf_fd: c_int, size: u64) -> bool {
    #[cfg(venus)]
    {
        // SAFETY: `dmabuf_fd` is a valid DMA-BUF file descriptor.
        unsafe { vkr_renderer_import_resource(ctx_id, res_id, VIRGL_RESOURCE_FD_DMABUF, dmabuf_fd, size) }
    }
    #[cfg(not(venus))]
    {
        let _ = (ctx_id, res_id, dmabuf_fd, size);
        false
    }
}

/// Imports a mappable fd (`udmabuf`/`memfd`) as SHM (`VIRGL_RESOURCE_FD_SHM`) into `ctx_id`.
/// Note: `virglrenderer` mmaps `shm_fd` and does not take ownership of the fd.
pub fn import_shm(ctx_id: u32, res_id: u32, shm_fd: c_int, size: u64) -> bool {
    #[cfg(venus)]
    {
        // SAFETY: `shm_fd` is a valid mmap-able file descriptor.
        unsafe { vkr_renderer_import_resource(ctx_id, res_id, VIRGL_RESOURCE_FD_SHM, shm_fd, size) }
    }
    #[cfg(not(venus))]
    {
        let _ = (ctx_id, res_id, shm_fd, size);
        false
    }
}

/// Destroys a Venus resource in `ctx_id`.
pub fn destroy_resource(ctx_id: u32, res_id: u32) {
    #[cfg(venus)]
    {
        // SAFETY: valid context and resource IDs.
        unsafe { vkr_renderer_destroy_resource(ctx_id, res_id) }
    }
    #[cfg(not(venus))]
    {
        let _ = (ctx_id, res_id);
    }
}
