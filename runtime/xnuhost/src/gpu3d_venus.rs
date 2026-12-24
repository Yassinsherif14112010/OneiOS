// SPDX-License-Identifier: MIT
//! virtio-gpu 3D Venus (Vulkan) host renderer for Mali-G57 MC2 (Galaxy A07, MT6789; docs/a07-gpu.md).
//!
//! Exposes `CAPSET_VENUS` (id 4, VirtIO GPU Venus protocol 1.0) behind the shared [`crate::gpu3d::Gpu3d`] trait.
//! Keeps the S24 Ultra (`drm2kgsl`) and Galaxy A56 (`gpu3d_amdgpu`) paths completely untouched.
//!
//! When built with `external/virglrenderer` (`venus_sys::AVAILABLE == true`), dispatches directly into
//! Droid-VM's in-process Venus renderer (`vkr_renderer_*` -> Android's `/vendor/lib64/hw/vulkan.mali.so`)
//! with zero-copy `/dev/udmabuf` DMA-BUF import (`vkr_renderer_import_resource`).

use crate::gpu3d::{
    self, Chunk, Entry, Errno, Gpu3d, LogFn, Retire, BLOB_GUEST, BLOB_HOST3D, BLOB_HOST3D_GUEST, CAPSET_VENUS,
    MAP_CACHE_CACHED,
};
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Mutex, OnceLock};
use xh_core::loge;

/// Venus wire protocol version advertised in `virgl_renderer_capset_venus`.
pub const VENUS_WIRE_FORMAT_VERSION: u32 = 1;
/// Size in bytes of the Venus capset payload (`struct virgl_renderer_capset_venus`).
pub const VENUS_CAPSET_SIZE: usize = 64;

/// Global retire callback bridge for C `vkr_renderer_retire_fence_callback_type`.
static VENUS_RETIRE: OnceLock<Mutex<Option<Retire>>> = OnceLock::new();
/// Global logger bridge for C `virgl_log_callback_type`.
static VENUS_LOG: OnceLock<LogFn> = OnceLock::new();

unsafe extern "C" fn vkr_retire_trampoline(ctx_id: u32, ring_idx: u32, fence_id: u64) {
    if let Some(lock) = VENUS_RETIRE.get() {
        let cb = lock.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(Arc::clone);
        if let Some(f) = cb {
            f(ctx_id, ring_idx, fence_id);
        }
    }
}

unsafe extern "C" fn vkr_log_trampoline(
    level: u32,
    message: *const std::ffi::c_char,
    _user_data: *mut std::ffi::c_void,
) {
    if message.is_null() {
        return;
    }
    if let Some(log) = VENUS_LOG.get() {
        // SAFETY: `message` is a valid NUL-terminated C string from virglrenderer.
        let s = unsafe { std::ffi::CStr::from_ptr(message) }.to_string_lossy();
        log(level.min(u8::MAX as u32) as u8, &format!("gpu: venus: vkr: {}", s.trim_end()));
    }
}

/// Wire layout of `virgl_renderer_capset_venus` (virglrenderer `src/venus/venus-protocol`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VenusCapset {
    pub wire_format_version: u32,
    pub vk_xml_version: u32,
    pub vk_ext_command_serialization_spec_version: u32,
    pub vk_mesa_venus_protocol_spec_version: u32,
    pub supports_blob_id_0: u32,
    pub vk_ext_command_serialization_spec_version_mask: u32,
    pub _reserved: [u32; 10],
}

impl VenusCapset {
    /// Serializes the capset in little-endian wire order into `out`, returning bytes written.
    pub fn encode(&self, out: &mut [u8]) -> usize {
        let words: [u32; 16] = [
            self.wire_format_version,
            self.vk_xml_version,
            self.vk_ext_command_serialization_spec_version,
            self.vk_mesa_venus_protocol_spec_version,
            self.supports_blob_id_0,
            self.vk_ext_command_serialization_spec_version_mask,
            self._reserved[0],
            self._reserved[1],
            self._reserved[2],
            self._reserved[3],
            self._reserved[4],
            self._reserved[5],
            self._reserved[6],
            self._reserved[7],
            self._reserved[8],
            self._reserved[9],
        ];
        let n = out.len().min(VENUS_CAPSET_SIZE);
        let full_words = n / 4;
        for (i, w) in words.iter().take(full_words).enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        full_words * 4
    }
}

struct VenusContext {
    _name: Vec<u8>,
    attached: HashSet<u32>,
}

enum BlobKind {
    Guest { _chunks: Vec<Chunk> },
    HostShmem { pool_offset: u64, _size: u64 },
    GuestDisplay,
}

struct VenusBlob {
    ctx: u32,
    _blob_id: u64,
    kind: BlobKind,
}

struct State {
    contexts: HashMap<u32, VenusContext>,
    blobs: HashMap<u32, VenusBlob>,
    pool_next: u64,
    retire: Option<Retire>,
}

/// Host Venus renderer backed by Android's Mali-G57 Vulkan ICD (`/vendor/lib64/hw/vulkan.mali.so`).
pub struct VenusRenderer {
    ram_fd: RawFd,
    ram_phys: u64,
    ram_size: u64,
    pool_pa: u64,
    pool_size: u64,
    capset: VenusCapset,
    vkr_active: bool,
    _log: LogFn,
    state: Mutex<State>,
}

impl VenusRenderer {
    /// Creates a Venus renderer instance using the host RAM memfd and shmem pool.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ram_fd: RawFd,
        ram_phys: u64,
        ram_size: u64,
        pool_pa: u64,
        pool_size: u64,
        vk_xml_version: u32,
        vkr_active: bool,
        log: LogFn,
    ) -> Self {
        let capset = VenusCapset {
            wire_format_version: VENUS_WIRE_FORMAT_VERSION,
            vk_xml_version,
            vk_ext_command_serialization_spec_version: 1,
            vk_mesa_venus_protocol_spec_version: 100_000,
            supports_blob_id_0: 1,
            vk_ext_command_serialization_spec_version_mask: 0,
            _reserved: [0; 10],
        };
        Self {
            ram_fd,
            ram_phys,
            ram_size,
            pool_pa,
            pool_size,
            capset,
            vkr_active,
            _log: log,
            state: Mutex::new(State { contexts: HashMap::new(), blobs: HashMap::new(), pool_next: 0, retire: None }),
        }
    }
}

/// Probes `libvulkan.so` dynamically to verify a Vulkan loader is present on the host.
pub fn probe_vulkan_loader() -> Result<&'static str, String> {
    for path in [c"libvulkan.so", c"libvulkan.so.1"] {
        // SAFETY: `path` is a valid static NUL-terminated C string.
        let h = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if !h.is_null() {
            // SAFETY: `h` is a valid dlopen handle and symbol is NUL-terminated.
            let sym = unsafe { libc::dlsym(h, c"vkGetInstanceProcAddr".as_ptr()) };
            // SAFETY: closing the handle we just opened.
            unsafe { libc::dlclose(h) };
            if !sym.is_null() {
                return Ok(path.to_str().unwrap_or("libvulkan.so"));
            }
        }
    }
    Err("libvulkan.so not found or missing vkGetInstanceProcAddr".to_owned())
}

/// Opens the Venus 3D renderer over the host Vulkan ICD and guest RAM memfd.
#[allow(clippy::too_many_arguments)]
pub fn open(
    ram_fd: RawFd,
    ram_phys: u64,
    ram_size: u64,
    _pool_host: *mut u8,
    pool_pa: u64,
    pool_size: u64,
    log: LogFn,
) -> Result<Box<dyn Gpu3d>, String> {
    let lib = probe_vulkan_loader()?;
    let mut vkr_active = false;
    if venus_sys::AVAILABLE {
        if std::env::var_os("VKR_DEBUG").is_none() {
            // Enable Virglrenderer's /dev/udmabuf allocator for Mali host-visible memory.
            // SAFETY: single-threaded startup before `vkr_renderer_init` spawns worker threads.
            unsafe { libc::setenv(c"VKR_DEBUG".as_ptr(), c"udmabuf".as_ptr(), 0) };
        }
        let _ = VENUS_LOG.set(log);
        static VKR_CBS: venus_sys::VkrRendererCallbacks = venus_sys::VkrRendererCallbacks {
            debug_logger: Some(vkr_log_trampoline),
            retire_fence: Some(vkr_retire_trampoline),
        };
        let flags = venus_sys::VKR_RENDERER_THREAD_SYNC | venus_sys::VKR_RENDERER_ASYNC_FENCE_CB;
        if venus_sys::renderer_init(flags, &VKR_CBS) {
            vkr_active = true;
            log(1, &format!("gpu: venus: initialized virglrenderer Venus over {lib} (CAPSET_VENUS active)"));
        } else {
            return Err(format!("vkr_renderer_init failed over {lib}"));
        }
    } else {
        log(1, &format!("gpu: venus: probed {lib} (venus-sys not linked; scaffold mode)"));
    }
    let vk_1_3 = (1 << 22) | (3 << 12);
    Ok(Box::new(VenusRenderer::new(ram_fd, ram_phys, ram_size, pool_pa, pool_size, vk_1_3, vkr_active, log)))
}

impl Gpu3d for VenusRenderer {
    fn capset_count(&self) -> u32 {
        1
    }

    fn capset_info(&self, index: u32) -> Option<(u32, u32, u32)> {
        (index == 0).then_some((CAPSET_VENUS, VENUS_WIRE_FORMAT_VERSION, VENUS_CAPSET_SIZE as u32))
    }

    fn capset(&self, id: u32, _version: u32, out: &mut [u8]) -> usize {
        if id != CAPSET_VENUS {
            return 0;
        }
        if self.vkr_active {
            let n = venus_sys::get_capset(out, venus_sys::VKR_RENDERER_THREAD_SYNC);
            if n > 0 {
                return n;
            }
        }
        self.capset.encode(out)
    }

    fn ctx_create(&self, ctx: u32, capset: u32, name: &[u8]) -> Result<(), Errno> {
        if capset != CAPSET_VENUS {
            return Err(Errno(libc::EINVAL));
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.contexts.contains_key(&ctx) {
            return Err(Errno(libc::EEXIST));
        }
        if self.vkr_active && !venus_sys::create_context(ctx, capset, name) {
            return Err(Errno(libc::EIO));
        }
        st.contexts.insert(ctx, VenusContext { _name: name.to_vec(), attached: HashSet::new() });
        Ok(())
    }

    fn ctx_destroy(&self, ctx: u32) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.contexts.remove(&ctx).is_some() && self.vkr_active {
            venus_sys::destroy_context(ctx);
        }
    }

    fn submit(&self, ctx: u32, commands: &[u8]) -> Result<(), Errno> {
        if commands.len() % 4 != 0 {
            return Err(Errno(libc::EINVAL));
        }
        let exists = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.contexts.contains_key(&ctx)
        };
        if !exists {
            return Err(Errno(libc::ENOENT));
        }
        if self.vkr_active && !venus_sys::submit_cmd(ctx, commands) {
            (self._log)(0, &format!("gpu: venus: submit_cmd failed (ctx={ctx}, len={})", commands.len()));
            return Err(Errno(libc::EIO));
        }
        Ok(())
    }

    fn submit_fence(&self, ctx: u32, ring: u32, fence: u64) -> Result<(), Errno> {
        let retire: Option<Retire> = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.contexts.contains_key(&ctx) {
                return Err(Errno(libc::ENOENT));
            }
            st.retire.as_ref().map(Arc::clone)
        };
        if self.vkr_active {
            if !venus_sys::submit_fence(ctx, 0, u64::from(ring), fence) {
                return Err(Errno(libc::EIO));
            }
            return Ok(());
        }
        if let Some(cb) = retire {
            cb(ctx, ring, fence);
        }
        Ok(())
    }

    fn create_blob(
        &self,
        ctx: u32,
        res: u32,
        blob_mem: u32,
        _flags: u32,
        blob_id: u64,
        size: u64,
        entries: &[Entry],
    ) -> Result<(), Errno> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.blobs.contains_key(&res) {
            return Err(Errno(libc::EEXIST));
        }
        let kind = match blob_mem {
            BLOB_GUEST => BlobKind::GuestDisplay,
            BLOB_HOST3D => {
                let aligned = (size + 4095) & !4095;
                if aligned == 0 || st.pool_next.saturating_add(aligned) > self.pool_size {
                    return Err(Errno(libc::ENOMEM));
                }
                let off = st.pool_next;
                st.pool_next += aligned;
                BlobKind::HostShmem { pool_offset: off, _size: aligned }
            }
            BLOB_HOST3D_GUEST => {
                if self.vkr_active {
                    // Venus imports ONE dma-buf per blob. Importing only the first chunk of a
                    // multi-chunk blob made vkr's allocation of the whole blob fail (`alloc FAIL`
                    // in xnuhost.log, then a CS error on the guest's bind, which aborts
                    // backboardd; phone, 2026-12-19): one list fd over all entries, whatever the
                    // adaptive chunk cap, and a refusal fails the blob cleanly here instead of
                    // importing a prefix of it.
                    let mut chunks = match gpu3d::udmabuf_one(self.ram_fd, self.ram_phys, self.ram_size, entries) {
                        Ok(c) => vec![c],
                        Err(e) => {
                            // No prefix import: a multi-chunk fallback imported only the
                            // first chunk as the blob's dma-buf and vkr then failed to
                            // allocate the whole blob (`alloc FAIL`, CS error, backboardd
                            // aborted; phone, 2026-12-19). The guest sees the error.
                            loge!(
                                "xnuhost: gpu: venus: create_blob udmabuf refused errno={} ctx={ctx} res={res} size={size}",
                                e.0
                            );
                            return Err(e);
                        }
                    };
                    let first = &chunks[0];
                    // SAFETY: dup'ing udmabuf fd (`import_dmabuf` takes ownership; `import_shm` only mmaps it).
                    let dup_fd = unsafe { libc::dup(first.fd.as_raw_fd()) };
                    if dup_fd < 0 {
                        loge!("xnuhost: gpu: venus: create_blob chunk_dup errno={}", xh_core::sys::errno());
                        return Err(Errno(libc::EIO));
                    }
                    let ok = if blob_id == 0 {
                        let res_ok = venus_sys::import_shm(ctx, res, dup_fd, first.size);
                        // SAFETY: `vkr_context_import_resource_from_shm` does not close `dup_fd`.
                        unsafe { libc::close(dup_fd) };
                        res_ok
                    } else {
                        let res_ok = venus_sys::import_dmabuf(ctx, res, dup_fd, first.size);
                        if !res_ok {
                            // SAFETY: closing dup_fd after failed import.
                            unsafe { libc::close(dup_fd) };
                        }
                        res_ok
                    };
                    if !ok {
                        loge!(
                            "xnuhost: gpu: venus: create_blob import errno={} ctx={ctx} res={res} size={}",
                            xh_core::sys::errno(),
                            first.size
                        );
                        return Err(Errno(libc::EIO));
                    }
                    let _ = &mut chunks;
                    BlobKind::Guest { _chunks: chunks }
                } else {
                    BlobKind::Guest { _chunks: gpu3d::udmabufs(self.ram_fd, self.ram_phys, self.ram_size, entries)? }
                }
            }
            _ => return Err(Errno(libc::EINVAL)),
        };
        st.blobs.insert(res, VenusBlob { ctx, _blob_id: blob_id, kind });
        Ok(())
    }

    fn map_blob(&self, res: u32) -> Result<(u64, u32), Errno> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match st.blobs.get(&res) {
            // The pool offset, not its address in the host's RAM: the device puts it in MAP_BLOB's
            // reply (u32) and the guest maps pool base + offset from its own device tree.
            Some(VenusBlob { kind: BlobKind::HostShmem { pool_offset, .. }, .. }) => {
                Ok((*pool_offset, MAP_CACHE_CACHED))
            }
            Some(_) => Err(Errno(libc::EINVAL)),
            None => Err(Errno(libc::ENOENT)),
        }
    }

    fn attach(&self, ctx: u32, res: u32, attach: bool) -> Result<(), Errno> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.blobs.contains_key(&res) {
            return Err(Errno(libc::ENOENT));
        }
        let Some(c) = st.contexts.get_mut(&ctx) else {
            return Err(Errno(libc::ENOENT));
        };
        if attach {
            c.attached.insert(res);
        } else {
            c.attached.remove(&res);
        }
        Ok(())
    }

    fn unref(&self, res: u32) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(blob) = st.blobs.remove(&res) {
            // Only an imported guest blob has a vkr resource, and only while its context
            // is alive: teardown destroys contexts before unreffing their blobs, and
            // vkr_destroy_context has already freed them by then.
            if self.vkr_active && matches!(blob.kind, BlobKind::Guest { .. }) && st.contexts.contains_key(&blob.ctx) {
                venus_sys::destroy_resource(blob.ctx, res);
            }
        }
        for c in st.contexts.values_mut() {
            c.attached.remove(&res);
        }
    }

    fn set_retire(&self, retire: Retire) {
        let lock = VENUS_RETIRE.get_or_init(|| Mutex::new(None));
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&retire));
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.retire = Some(retire);
    }

    fn shutdown(&self) {
        // Nothing to quiesce (no power holds on Venus). renderer_fini runs from Drop:
        // virtio_gpu::shutdown calls teardown (ctx_destroy/unref) after this, and its
        // worker threads may still be inside submit/create_blob; finalizing here would
        // free the vkr renderer under them (use-after-free on every clean stop).
    }
}

impl Drop for VenusRenderer {
    fn drop(&mut self) {
        if self.vkr_active {
            venus_sys::renderer_fini();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn noop_log(_: u8, _: &str) {}

    #[test]
    fn capset_wire_encoding_matches_venus_v1() {
        let r = VenusRenderer::new(-1, 0, 0, 0x8000_0000, 1 << 20, (1 << 22) | (3 << 12), false, noop_log);
        assert_eq!(r.capset_count(), 1);
        assert_eq!(r.capset_info(0), Some((CAPSET_VENUS, VENUS_WIRE_FORMAT_VERSION, VENUS_CAPSET_SIZE as u32)));
        assert_eq!(r.capset_info(1), None);

        let mut buf = [0u8; VENUS_CAPSET_SIZE];
        assert_eq!(r.capset(CAPSET_VENUS, 1, &mut buf), VENUS_CAPSET_SIZE);
        assert_eq!(u32::from_le_bytes(buf[0..4].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(buf[4..8].try_into().unwrap()), (1 << 22) | (3 << 12));
        assert_eq!(u32::from_le_bytes(buf[16..20].try_into().unwrap()), 1);
    }

    #[test]
    fn context_host_blob_and_fence_lifecycle() {
        let r = VenusRenderer::new(-1, 0, 0, 0x9000_0000, 64 * 1024, (1 << 22) | (3 << 12), false, noop_log);
        let retired = Arc::new(AtomicU64::new(0));
        let retired_cb = Arc::clone(&retired);
        r.set_retire(Arc::new(move |_ctx, _ring, fence| {
            retired_cb.store(fence, Ordering::SeqCst);
        }));

        assert!(r.ctx_create(1, 99, b"bad").is_err());
        assert!(r.ctx_create(1, CAPSET_VENUS, b"a07-venus").is_ok());
        assert!(r.create_blob(1, 10, BLOB_HOST3D, 0, 0, 4096, &[]).is_ok());
        // The pool offset (the device's MAP_BLOB reply is u32 pool-relative), not the pool's host address.
        assert_eq!(r.map_blob(10), Ok((0, MAP_CACHE_CACHED)));
        assert!(r.attach(1, 10, true).is_ok());
        assert!(r.submit(1, &[0u8; 8]).is_ok());
        assert!(r.submit_fence(1, 0, 42).is_ok());
        assert_eq!(retired.load(Ordering::SeqCst), 42);

        r.unref(10);
        assert!(r.map_blob(10).is_err());
        r.ctx_destroy(1);
        assert!(r.submit(1, &[0u8; 4]).is_err());
    }
}
