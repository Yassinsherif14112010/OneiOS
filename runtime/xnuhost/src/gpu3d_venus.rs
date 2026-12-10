// SPDX-License-Identifier: MIT
//! virtio-gpu 3D Venus (Vulkan) host renderer scaffold for Mali-G57 MC2 (Galaxy A07, MT6789; docs/a07-gpu.md).
//!
//! Exposes `CAPSET_VENUS` (id 4, VirtIO GPU Venus protocol 1.0) behind the shared [`crate::gpu3d::Gpu3d`] trait.
//! Keeps the S24 Ultra (`drm2kgsl`) and Galaxy A56 (`gpu3d_amdgpu`) paths completely untouched.
//!
//! Phase 1 (this module):
//! - Capset advertisement (`virgl_renderer_capset_venus` wire layout, 64 bytes).
//! - Context lifecycle (`ctx_create`, `ctx_destroy`), guest/host blob tracking via `/dev/udmabuf`,
//!   host-pool shmem carving, and per-ring fence retirement.
//! - Dynamic `libvulkan.so` physical-device probe (no build-time Vulkan SDK link dependency).
//!
//! Phase 2 will link `virglrenderer` (`-Dvenus=true`) or dispatch Venus ring commands directly into
//! Android's `/vendor/lib64/hw/vulkan.mali.so` ICD.

use crate::gpu3d::{
    self, Chunk, Entry, Errno, Gpu3d, LogFn, Retire, BLOB_GUEST, BLOB_HOST3D, BLOB_HOST3D_GUEST,
    CAPSET_VENUS, MAP_CACHE_CACHED,
};
use std::collections::{HashMap, HashSet};
use std::os::fd::RawFd;
use std::sync::{Arc, Mutex};

/// Venus wire protocol version advertised in `virgl_renderer_capset_venus`.
pub const VENUS_WIRE_FORMAT_VERSION: u32 = 1;
/// Size in bytes of the Venus capset payload (`struct virgl_renderer_capset_venus`).
pub const VENUS_CAPSET_SIZE: usize = 64;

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
    _ctx: u32,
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
            _log: log,
            state: Mutex::new(State {
                contexts: HashMap::new(),
                blobs: HashMap::new(),
                pool_next: 0,
                retire: None,
            }),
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
    log(1, &format!("gpu: venus: probed host Vulkan loader ({lib}); CAPSET_VENUS scaffold ready"));
    // Advertise Vulkan 1.3.0 XML baseline (matches Mali-G57 MC2 Android 16 ICD).
    let vk_1_3 = (1 << 22) | (3 << 12);
    Ok(Box::new(VenusRenderer::new(ram_fd, ram_phys, ram_size, pool_pa, pool_size, vk_1_3, log)))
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
        st.contexts.insert(ctx, VenusContext { _name: name.to_vec(), attached: HashSet::new() });
        Ok(())
    }

    fn ctx_destroy(&self, ctx: u32) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.contexts.remove(&ctx);
    }

    fn submit(&self, ctx: u32, commands: &[u8]) -> Result<(), Errno> {
        if commands.len() % 4 != 0 {
            return Err(Errno(libc::EINVAL));
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.contexts.contains_key(&ctx) {
            return Err(Errno(libc::ENOENT));
        }
        // Phase 2: forward Venus command stream to virglrenderer / Mali Vulkan ring decoder.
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
                let chunks = gpu3d::udmabufs(self.ram_fd, self.ram_phys, self.ram_size, entries)?;
                BlobKind::Guest { _chunks: chunks }
            }
            _ => return Err(Errno(libc::EINVAL)),
        };
        st.blobs.insert(res, VenusBlob { _ctx: ctx, _blob_id: blob_id, kind });
        Ok(())
    }

    fn map_blob(&self, res: u32) -> Result<(u64, u32), Errno> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match st.blobs.get(&res) {
            Some(VenusBlob { kind: BlobKind::HostShmem { pool_offset, .. }, .. }) => {
                Ok((self.pool_pa + *pool_offset, MAP_CACHE_CACHED))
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
        st.blobs.remove(&res);
        for c in st.contexts.values_mut() {
            c.attached.remove(&res);
        }
    }

    fn set_retire(&self, retire: Retire) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.retire = Some(retire);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn noop_log(_: u8, _: &str) {}

    #[test]
    fn capset_wire_encoding_matches_venus_v1() {
        let r = VenusRenderer::new(-1, 0, 0, 0x8000_0000, 1 << 20, (1 << 22) | (3 << 12), noop_log);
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
        let r = VenusRenderer::new(-1, 0, 0, 0x9000_0000, 64 * 1024, (1 << 22) | (3 << 12), noop_log);
        let retired = Arc::new(AtomicU64::new(0));
        let retired_cb = Arc::clone(&retired);
        r.set_retire(Arc::new(move |_ctx, _ring, fence| {
            retired_cb.store(fence, Ordering::SeqCst);
        }));

        assert!(r.ctx_create(1, 99, b"bad").is_err());
        assert!(r.ctx_create(1, CAPSET_VENUS, b"a07-venus").is_ok());
        assert!(r.create_blob(1, 10, BLOB_HOST3D, 0, 0, 4096, &[]).is_ok());
        assert_eq!(r.map_blob(10), Ok((0x9000_0000, MAP_CACHE_CACHED)));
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
