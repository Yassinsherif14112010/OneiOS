// SPDX-License-Identifier: MIT
//! Android Fast Message Queue (FMQ) and `BINDER_TYPE_FD` AIDL parcel support, written from AOSP
//! `system/libfmq` (`MQDescriptorBase.h`, `MessageQueueBase.h`, `AidlMQDescriptorShimBase.h`, `EventFlag.cpp`)
//! and `frameworks/native/libs/binder/Parcel.cpp` (Apache 2.0).
//!
//! Used on SM8750+ where `android.hardware.sensors.ISensors/default` replaces or backs up direct QRTR access:
//! `initialize()` exchanges two synchronized FMQs (`MQDescriptor<Event, SynchronizedReadWrite>` and
//! `MQDescriptor<i32, SynchronizedReadWrite>`) whose shared ring counters and futex `EventFlag` words live in
//! mmap'd shared memory passed over Binder as `NativeHandle { fds: ParcelFileDescriptor[], ints: int[] }`.

use crate::hal::{aidl, binder};
use std::ffi::CStr;
#[cfg(not(any(target_os = "android", target_os = "linux")))]
use std::fs::OpenOptions;
use std::io;
#[cfg(target_os = "android")]
use std::os::fd::FromRawFd;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use xh_core::bytes::ne;
#[cfg(target_os = "android")]
use xh_core::ioctl::{ioc, ioctl, WRITE as IOC_WRITE};

/// `BINDER_TYPE_FD` (`B_PACK_CHARS('f', 'd', '*', 0x85)`): a file descriptor object in a binder parcel.
pub const TYPE_FD: u32 = 0x6664_2a85;

/// `MQFlavor::kSynchronizedReadWrite`: single-reader / single-writer lock-free ring, never overflows.
pub const FLAVOR_SYNC: i32 = 1;
/// `MQFlavor::kUnsynchronizedWrite`: single-writer / multi-reader ring.
pub const FLAVOR_UNSYNC: i32 = 2;

/// Grantor indices in `MQDescriptor::grantors` (`MQDescriptorBase.h`).
pub const READ_PTR_POS: usize = 0;
pub const WRITE_PTR_POS: usize = 1;
pub const DATA_PTR_POS: usize = 2;
pub const EV_FLAG_WORD_POS: usize = 3;

const MIN_GRANTORS: usize = DATA_PTR_POS + 1;
const EV_FLAG_GRANTORS: usize = EV_FLAG_WORD_POS + 1;

const FUTEX_WAIT_BITSET: libc::c_int = 9;
const FUTEX_WAKE_BITSET: libc::c_int = 10;

/// Align `length` up to a 64-bit word boundary (`MQDescriptorBase.h::alignToWordBoundary`).
pub fn align_to_word(length: usize) -> Option<usize> {
    length.checked_add(7).map(|n| n & !7)
}

/// Page size cached from `sysconf(_SC_PAGESIZE)` (clamped to >= 4096).
pub fn page_size() -> usize {
    // SAFETY: `sysconf(_SC_PAGESIZE)` reads no pointers and is thread-safe.
    let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if n >= 4096 {
        n as usize
    } else {
        4096
    }
}

fn align_up(value: usize, align: usize) -> Option<usize> {
    if align == 0 || !align.is_power_of_two() {
        return None;
    }
    value.checked_add(align - 1).map(|n| n & !(align - 1))
}

/// Errors from FMQ construction, mapping, ring reads/writes, or `EventFlag` waits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FmqError {
    InvalidArgument(&'static str),
    Io(i32),
    PointerCorruption { read: u64, write: u64, ring_bytes: usize },
    MisalignedPointer { read: u64, write: u64, quantum: usize },
    TimedOut,
    WouldBlock,
    NoEventFlag,
}

impl std::fmt::Display for FmqError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FmqError::InvalidArgument(msg) => write!(f, "invalid FMQ argument: {msg}"),
            FmqError::Io(rc) => write!(f, "FMQ I/O error (errno {rc})"),
            FmqError::PointerCorruption { read, write, ring_bytes } => {
                write!(f, "FMQ pointer corruption (read={read}, write={write}, ring_bytes={ring_bytes})")
            }
            FmqError::MisalignedPointer { read, write, quantum } => {
                write!(f, "FMQ pointer misaligned (read={read}, write={write}, quantum={quantum})")
            }
            FmqError::TimedOut => write!(f, "FMQ wait timed out"),
            FmqError::WouldBlock => write!(f, "FMQ wait would block / interrupted"),
            FmqError::NoEventFlag => write!(f, "FMQ has no EventFlag word configured"),
        }
    }
}

impl std::error::Error for FmqError {}

impl From<io::Error> for FmqError {
    fn from(e: io::Error) -> Self {
        FmqError::Io(e.raw_os_error().unwrap_or(libc::EIO))
    }
}

// ---- AIDL parcelable models for MQDescriptor ------------------------------------------------------------

/// `android.hardware.common.fmq.GrantorDescriptor` (`@VintfStability`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrantorDescriptor {
    pub fd_index: i32,
    pub offset: i32,
    pub extent: i64,
}

/// `android.hardware.common.NativeHandle` (`@VintfStability`).
/// `fds` borrows open descriptors for parcel serialization or holds indices returned by parcel reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeHandle {
    pub fds: Vec<RawFd>,
    pub ints: Vec<i32>,
}

/// `android.hardware.common.fmq.MQDescriptor<T, Flavor>` (`@VintfStability`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MQDescriptor {
    pub grantors: Vec<GrantorDescriptor>,
    pub handle: NativeHandle,
    pub quantum: i32,
    pub flags: i32,
}

/// An outgoing AIDL parcel supporting `BINDER_TYPE_FD` alongside standard AIDL scalars, strings,
/// parcelables, and binder objects (`aidl::Parcel` keeps its buffers private; `FdParcel` implements
/// `binder::Outgoing` with identical encoding plus `put_fd` / `put_parcel_fd`).
#[derive(Clone, Default)]
pub struct FdParcel {
    data: Vec<u8>,
    offsets: Vec<u64>,
    overflow: bool,
    limit: usize,
}

impl FdParcel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_token(descriptor: &str) -> Self {
        let mut p = Self::new();
        p.put_token(descriptor);
        p
    }

    pub fn set_limit(&mut self, bytes: usize) {
        self.limit = bytes.max(aidl::PARCEL_DATA);
    }

    fn max_len(&self) -> usize {
        if self.limit == 0 {
            aidl::PARCEL_DATA
        } else {
            self.limit
        }
    }

    pub fn size(&self) -> usize {
        self.data.len()
    }

    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn object_offsets(&self) -> &[u64] {
        &self.offsets
    }

    pub fn is_overflow(&self) -> bool {
        self.overflow
    }

    fn room(&mut self, length: usize) -> Option<usize> {
        let padded = (length + 3) & !3;
        if self.overflow || padded > self.max_len().saturating_sub(self.data.len()) {
            self.overflow = true;
            return None;
        }
        let at = self.data.len();
        self.data.resize(at + padded, 0);
        Some(at)
    }

    pub fn put_i32(&mut self, value: i32) {
        if let Some(at) = self.room(4) {
            self.data[at..at + 4].copy_from_slice(&value.to_ne_bytes());
        }
    }

    pub fn put_u32(&mut self, value: u32) {
        self.put_i32(value as i32);
    }

    pub fn put_f32(&mut self, value: f32) {
        self.put_u32(value.to_bits());
    }

    pub fn put_i64(&mut self, value: i64) {
        self.put_u32(value as u32);
        self.put_u32((value as u64 >> 32) as u32);
    }

    pub fn put_f64(&mut self, value: f64) {
        self.put_i64(value.to_bits() as i64);
    }

    pub fn put_string(&mut self, text: Option<&str>) {
        let Some(text) = text else {
            self.put_i32(-1);
            return;
        };
        let n = text.len();
        self.put_i32(n as i32);
        if let Some(at) = self.room((n + 1) * 2) {
            for (i, b) in text.bytes().enumerate() {
                self.data[at + 2 * i] = b;
            }
        }
    }

    pub fn put_str(&mut self, text: &str) {
        self.put_string(Some(text));
    }

    pub fn put_token(&mut self, descriptor: &str) {
        self.put_token_header(descriptor, aidl::HEADER_SYST);
    }

    pub fn put_token_header(&mut self, descriptor: &str, header: u32) {
        self.put_u32(0x8000_0000);
        self.put_i32(-1);
        self.put_u32(header);
        self.put_str(descriptor);
    }

    fn put_binder_object(&mut self, o: aidl::FlatObject, stability: Option<i32>, listed: bool) {
        if listed && self.offsets.len() == aidl::PARCEL_OBJECTS {
            self.overflow = true;
            return;
        }
        let Some(at) = self.room(aidl::FlatObject::SIZE) else {
            return;
        };
        self.data[at..at + aidl::FlatObject::SIZE].copy_from_slice(&o.to_bytes());
        if listed {
            self.offsets.push(at as u64);
        }
        if let Some(level) = stability {
            self.put_i32(level);
        }
    }

    /// One of our local AIDL binder objects (with VINTF stability word).
    pub fn put_local(&mut self, object: u64) {
        let o = aidl::FlatObject {
            kind: aidl::TYPE_BINDER,
            flags: aidl::LOCAL_FLAGS,
            binder_or_handle: object,
            cookie: object,
        };
        self.put_binder_object(o, Some(aidl::STABILITY_VINTF), true);
    }

    /// Someone's binder handle (with VINTF stability word).
    pub fn put_handle(&mut self, handle: u32) {
        let o = aidl::FlatObject {
            kind: aidl::TYPE_HANDLE,
            flags: 0x100 | 0x13,
            binder_or_handle: handle as u64,
            cookie: 0,
        };
        self.put_binder_object(o, Some(aidl::STABILITY_VINTF), true);
    }

    pub fn put_null_binder(&mut self) {
        let o = aidl::FlatObject { kind: aidl::TYPE_BINDER, flags: 0x13, ..Default::default() };
        self.put_binder_object(o, Some(0), false);
    }

    /// Writes a raw `BINDER_TYPE_FD` `flat_binder_object` (`Parcel::writeFileDescriptor` in AOSP `Parcel.cpp`:
    /// `flags = 0`, `binder = 0`, `handle = fd`, `cookie = 1`, and NO stability word).
    /// The caller must keep `fd` open until `Binder::transact()` completes.
    pub fn put_fd(&mut self, fd: RawFd) {
        if fd < 0 {
            self.overflow = true;
            return;
        }
        let o = aidl::FlatObject { kind: TYPE_FD, flags: 0, binder_or_handle: (fd as u32) as u64, cookie: 1 };
        self.put_binder_object(o, None, true);
    }

    /// Writes an AIDL `ParcelFileDescriptor` (`AParcel_writeParcelFileDescriptor` in AOSP `ndk/parcel.cpp`):
    /// non-null marker `1` + `hasComm = 0` + `BINDER_TYPE_FD`, or `0` when `None`.
    pub fn put_parcel_fd(&mut self, fd: Option<RawFd>) {
        match fd {
            Some(fd) if fd >= 0 => {
                self.put_i32(1);
                self.put_i32(0);
                self.put_fd(fd);
            }
            None => self.put_i32(0),
            Some(_) => self.overflow = true,
        }
    }

    /// Writes a non-null structured AIDL parcelable (marker `1`, 4-byte total size, body).
    pub fn put_parcelable(&mut self, body: impl FnOnce(&mut FdParcel)) {
        self.put_i32(1);
        let at = self.data.len();
        self.put_i32(0);
        body(self);
        if !self.overflow {
            let size = (self.data.len() - at) as i32;
            self.data[at..at + 4].copy_from_slice(&size.to_ne_bytes());
        }
    }

    pub fn put_grantor(&mut self, g: &GrantorDescriptor) {
        self.put_parcelable(|p| {
            p.put_i32(g.fd_index);
            p.put_i32(g.offset);
            p.put_i64(g.extent);
        });
    }

    pub fn put_native_handle(&mut self, h: &NativeHandle) {
        self.put_parcelable(|p| {
            p.put_i32(h.fds.len() as i32);
            for &fd in &h.fds {
                p.put_parcel_fd(Some(fd));
            }
            p.put_i32(h.ints.len() as i32);
            for &v in &h.ints {
                p.put_i32(v);
            }
        });
    }

    pub fn put_mq_descriptor(&mut self, desc: &MQDescriptor) {
        self.put_parcelable(|p| {
            p.put_i32(desc.grantors.len() as i32);
            for g in &desc.grantors {
                p.put_grantor(g);
            }
            p.put_native_handle(&desc.handle);
            p.put_i32(desc.quantum);
            p.put_i32(desc.flags);
        });
    }

    pub fn reader(&self) -> aidl::Reader<'_> {
        aidl::Reader::new(&self.data, binder::offsets_bytes(&self.offsets))
    }
}

impl binder::Outgoing for FdParcel {
    fn data(&self) -> &[u8] {
        &self.data
    }

    fn offsets(&self) -> &[u64] {
        &self.offsets
    }

    fn overflow(&self) -> bool {
        self.overflow
    }
}

/// Cursor over raw parcel bytes + binder object offsets, used by [`MQDescriptor::read_from_bytes`] and tests.
pub struct RawReader<'a> {
    data: &'a [u8],
    offsets: &'a [u8],
    pos: usize,
    bad: bool,
}

impl<'a> RawReader<'a> {
    pub fn new(data: &'a [u8], offsets: &'a [u8]) -> Self {
        Self { data, offsets, pos: 0, bad: false }
    }

    pub fn is_bad(&self) -> bool {
        self.bad
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let padded = len.checked_add(3).map(|n| n & !3)?;
        if self.bad || padded > self.data.len().saturating_sub(self.pos) {
            self.bad = true;
            return None;
        }
        let s = &self.data[self.pos..self.pos + len];
        self.pos += padded;
        Some(s)
    }

    pub fn i32(&mut self) -> i32 {
        self.take(4).map_or(0, |b| ne::i32(b, 0))
    }

    pub fn u32(&mut self) -> u32 {
        self.i32() as u32
    }

    pub fn i64(&mut self) -> i64 {
        let lo = self.u32() as u64;
        let hi = self.u32() as u64;
        (hi << 32 | lo) as i64
    }

    pub fn parcelable(&mut self) -> Option<usize> {
        if self.i32() != 1 || self.bad {
            self.bad = true;
            return None;
        }
        let start = self.pos;
        let size = self.i32();
        if self.bad || size < 4 || size as usize > self.data.len().saturating_sub(start) {
            self.bad = true;
            return None;
        }
        Some(start + size as usize)
    }

    /// Reads an AIDL `ParcelFileDescriptor`, returning `Some(fd)` or marking `bad` if malformed/null.
    pub fn parcel_fd(&mut self) -> Option<RawFd> {
        let non_null = self.i32();
        if self.bad || non_null != 1 {
            if non_null != 0 {
                self.bad = true;
            }
            return None;
        }
        let has_comm = self.i32();
        let fd = self.raw_fd()?;
        if has_comm != 0 {
            let _comm = self.raw_fd()?;
        }
        Some(fd)
    }

    fn raw_fd(&mut self) -> Option<RawFd> {
        let at = self.pos as u64;
        let bytes = self.take(aidl::FlatObject::SIZE)?;
        let o = aidl::FlatObject::parse(bytes);
        let listed = (0..self.offsets.len() / 8).any(|i| binder::offset_at(self.offsets, i) == Some(at));
        if !listed || o.kind != TYPE_FD {
            self.bad = true;
            return None;
        }
        Some((o.binder_or_handle as u32) as i32)
    }
}

impl MQDescriptor {
    /// Decodes an `MQDescriptor` from raw parcel bytes and `offsets` starting at `pos = 0` or a given cursor.
    pub fn read_from(r: &mut RawReader<'_>) -> Option<Self> {
        let end = r.parcelable()?;
        let n_grantors = r.i32();
        if r.is_bad() || !(0..=32).contains(&n_grantors) {
            return None;
        }
        let mut grantors = Vec::with_capacity(n_grantors as usize);
        for _ in 0..n_grantors {
            let g_end = r.parcelable()?;
            let fd_index = r.i32();
            let offset = r.i32();
            let extent = r.i64();
            if r.is_bad() || r.position() > g_end {
                return None;
            }
            r.pos = g_end;
            grantors.push(GrantorDescriptor { fd_index, offset, extent });
        }
        let h_end = r.parcelable()?;
        let n_fds = r.i32();
        if r.is_bad() || !(0..=32).contains(&n_fds) {
            return None;
        }
        let mut fds = Vec::with_capacity(n_fds as usize);
        for _ in 0..n_fds {
            fds.push(r.parcel_fd()?);
        }
        let n_ints = r.i32();
        if r.is_bad() || !(0..=256).contains(&n_ints) {
            return None;
        }
        let mut ints = Vec::with_capacity(n_ints as usize);
        for _ in 0..n_ints {
            ints.push(r.i32());
        }
        if r.is_bad() || r.position() > h_end {
            return None;
        }
        r.pos = h_end;
        let quantum = r.i32();
        let flags = r.i32();
        if r.is_bad() || r.position() > end {
            return None;
        }
        r.pos = end;
        Some(MQDescriptor { grantors, handle: NativeHandle { fds, ints }, quantum, flags })
    }
}

// ---- Shared memory allocation and mmap ------------------------------------------------------------------

struct MappedRegion {
    ptr: NonNull<u8>,
    len: usize,
    fd: OwnedFd,
}

// SAFETY: Shared memory mapped with `MAP_SHARED` backs atomic counters, ring slots, and futex word.
unsafe impl Send for MappedRegion {}
// SAFETY: Synchronization across threads is explicit via acquire/release atomics and futex syscalls.
unsafe impl Sync for MappedRegion {}

impl MappedRegion {
    fn map_fd(fd: OwnedFd, map_offset: usize, map_len: usize, write: bool) -> Result<Self, FmqError> {
        if map_len == 0 {
            return Err(FmqError::InvalidArgument("mmap length is zero"));
        }
        let prot = if write { libc::PROT_READ | libc::PROT_WRITE } else { libc::PROT_READ };
        // SAFETY: `fd` is an open descriptor, `map_len > 0`, and `map_offset` is page-aligned.
        let addr = unsafe {
            libc::mmap(ptr::null_mut(), map_len, prot, libc::MAP_SHARED, fd.as_raw_fd(), map_offset as libc::off_t)
        };
        if addr == libc::MAP_FAILED {
            return Err(FmqError::from(io::Error::last_os_error()));
        }
        let Some(ptr) = NonNull::new(addr.cast::<u8>()) else {
            return Err(FmqError::Io(libc::ENOMEM));
        };
        Ok(Self { ptr, len: map_len, fd })
    }

    fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }
}

impl Drop for MappedRegion {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` come from a successful `mmap` of exact size `self.len`.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

#[cfg(target_os = "android")]
fn create_ashmem(name: &CStr, size: usize) -> io::Result<OwnedFd> {
    const ASHMEM_SET_NAME: libc::c_uint = ioc(IOC_WRITE, 0x77, 1, 256);
    const ASHMEM_SET_SIZE: libc::c_uint = ioc(IOC_WRITE, 0x77, 3, std::mem::size_of::<usize>());

    // SAFETY: opening `/dev/ashmem` with `O_RDWR | O_CLOEXEC`.
    let raw = unsafe { libc::open(c"/dev/ashmem".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: newly opened file descriptor owned by this function.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };

    let mut name_buf = [0u8; 256];
    let bytes = name.to_bytes_with_nul();
    let copy_len = bytes.len().min(name_buf.len());
    name_buf[..copy_len].copy_from_slice(&bytes[..copy_len]);
    name_buf[255] = 0;
    // SAFETY: `ASHMEM_SET_NAME` takes a 256-byte NUL-terminated buffer; `ASHMEM_SET_SIZE` takes `size` by value.
    unsafe {
        ioctl(fd.as_raw_fd(), ASHMEM_SET_NAME, name_buf.as_mut_ptr())?;
        ioctl(fd.as_raw_fd(), ASHMEM_SET_SIZE, size as *mut libc::c_void)?;
    }
    Ok(fd)
}

#[cfg(any(target_os = "android", target_os = "linux"))]
fn create_memfd_sized(name: &CStr, size: usize) -> io::Result<OwnedFd> {
    let fd = xh_core::fd::memfd(name, libc::MFD_CLOEXEC)?;
    // SAFETY: `fd` is writable and newly created.
    if unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
fn create_host_anon_fd(size: usize) -> io::Result<OwnedFd> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let pid = std::process::id();
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("oneios-fmq-{pid}-{seq}.shm"));
    let file = OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
    let _ = std::fs::remove_file(&path);
    file.set_len(size as u64)?;
    Ok(file.into())
}

fn create_shared_fd(name: &CStr, size: usize) -> io::Result<OwnedFd> {
    #[cfg(target_os = "android")]
    {
        if let Ok(fd) = create_ashmem(name, size) {
            return Ok(fd);
        }
        create_memfd_sized(name, size)
    }
    #[cfg(target_os = "linux")]
    {
        create_memfd_sized(name, size)
    }
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    {
        let _ = name;
        create_host_anon_fd(size)
    }
}

// ---- EventFlag (Linux/Android SYS_futex bitset, host atomic fallback) -----------------------------------

/// Bitset-based `EventFlag` matching AOSP `system/libfmq/EventFlag.cpp` (`FUTEX_WAIT_BITSET` /
/// `FUTEX_WAKE_BITSET` with `CLOCK_MONOTONIC` on Linux/Android, atomic polling fallback on macOS host tests).
#[derive(Clone)]
pub struct EventFlag {
    region: Arc<MappedRegion>,
    offset: usize,
}

impl EventFlag {
    fn from_region(region: Arc<MappedRegion>, offset: usize) -> Result<Self, FmqError> {
        let end = offset
            .checked_add(std::mem::size_of::<u32>())
            .ok_or(FmqError::InvalidArgument("EventFlag offset overflow"))?;
        if offset % std::mem::align_of::<AtomicU32>() != 0 || end > region.len {
            return Err(FmqError::InvalidArgument("EventFlag word misaligned or out of bounds"));
        }
        Ok(Self { region, offset })
    }

    fn word(&self) -> &AtomicU32 {
        // SAFETY: `offset` is 4-byte aligned and verified inside the live `MappedRegion` allocation.
        unsafe { &*(self.region.as_ptr().add(self.offset) as *const AtomicU32) }
    }

    /// Reads the current bits without clearing them.
    pub fn peek(&self) -> u32 {
        self.word().load(Ordering::Acquire)
    }

    /// Atomically clears `bitmask` and returns whichever of those bits were set.
    pub fn try_take(&self, bitmask: u32) -> u32 {
        if bitmask == 0 {
            return 0;
        }
        self.word().fetch_and(!bitmask, Ordering::SeqCst) & bitmask
    }

    /// Sets `bitmask` in the futex word and wakes any waiter whose mask overlaps `bitmask` (`EventFlag::wake`).
    pub fn wake(&self, bitmask: u32) -> Result<(), FmqError> {
        if bitmask == 0 {
            return Ok(());
        }
        let old = self.word().fetch_or(bitmask, Ordering::SeqCst);
        if (!old & bitmask) != 0 {
            #[cfg(any(target_os = "android", target_os = "linux"))]
            {
                let word_ptr = self.word() as *const AtomicU32 as *const u32;
                // SAFETY: `word_ptr` points to a 4-byte aligned 32-bit futex word in shared memory.
                let rc = unsafe {
                    libc::syscall(
                        libc::SYS_futex,
                        word_ptr,
                        FUTEX_WAKE_BITSET,
                        i32::MAX as libc::c_int,
                        ptr::null::<libc::timespec>(),
                        ptr::null::<u32>(),
                        bitmask,
                    )
                };
                if rc < 0 {
                    return Err(FmqError::from(io::Error::last_os_error()));
                }
            }
        }
        Ok(())
    }

    /// Waits until any bit in `bitmask` is set (returning the matched bits and clearing them) or `timeout_ns`
    /// elapses (`0` means wait indefinitely without timeout, matching `EventFlag::wait`).
    pub fn wait(&self, bitmask: u32, timeout_ns: u64) -> Result<u32, FmqError> {
        if bitmask == 0 {
            return Err(FmqError::InvalidArgument("EventFlag wait bitmask is zero"));
        }
        let deadline = (timeout_ns > 0).then(|| Instant::now() + Duration::from_nanos(timeout_ns));
        #[cfg(any(target_os = "android", target_os = "linux"))]
        {
            self.wait_futex(bitmask, timeout_ns, deadline)
        }
        #[cfg(not(any(target_os = "android", target_os = "linux")))]
        {
            let _ = timeout_ns;
            self.wait_host_fallback(bitmask, deadline)
        }
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    fn wait_futex(&self, bitmask: u32, timeout_ns: u64, deadline: Option<Instant>) -> Result<u32, FmqError> {
        let abs_ts = if timeout_ns > 0 {
            let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: valid `timespec` pointer for `CLOCK_MONOTONIC` (matches `EventFlag.cpp`).
            if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
                return Err(FmqError::from(io::Error::last_os_error()));
            }
            const NS_PER_SEC: u64 = 1_000_000_000;
            let total_ns = (ts.tv_nsec as u64) + (timeout_ns % NS_PER_SEC);
            ts.tv_sec += (timeout_ns / NS_PER_SEC + total_ns / NS_PER_SEC) as libc::time_t;
            ts.tv_nsec = (total_ns % NS_PER_SEC) as libc::c_long;
            Some(ts)
        } else {
            None
        };

        loop {
            let old = self.word().fetch_and(!bitmask, Ordering::SeqCst);
            let set_bits = old & bitmask;
            if set_bits != 0 {
                return Ok(set_bits);
            }
            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    return Err(FmqError::TimedOut);
                }
            }
            let expected = old & !bitmask;
            let word_ptr = self.word() as *const AtomicU32 as *const u32;
            let ts_ptr = abs_ts.as_ref().map_or(ptr::null(), |t| t as *const libc::timespec);
            // SAFETY: `word_ptr` points to the 32-bit futex word; `ts_ptr` is NULL or a valid monotonic deadline.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    word_ptr,
                    FUTEX_WAIT_BITSET,
                    expected,
                    ts_ptr,
                    ptr::null::<u32>(),
                    bitmask,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
                if err == libc::ETIMEDOUT {
                    let tail = self.try_take(bitmask);
                    return if tail != 0 { Ok(tail) } else { Err(FmqError::TimedOut) };
                }
                if err != libc::EAGAIN && err != libc::EINTR {
                    return Err(FmqError::Io(err));
                }
                continue;
            }
            let got = self.try_take(bitmask);
            if got != 0 {
                return Ok(got);
            }
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    fn wait_host_fallback(&self, bitmask: u32, deadline: Option<Instant>) -> Result<u32, FmqError> {
        let mut spins = 0u32;
        loop {
            let got = self.try_take(bitmask);
            if got != 0 {
                return Ok(got);
            }
            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    return Err(FmqError::TimedOut);
                }
            }
            if spins < 16 {
                std::thread::yield_now();
                spins += 1;
            } else {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }
}

// ---- Synchronized MessageQueue --------------------------------------------------------------------------

/// A mapped `kSynchronizedReadWrite` AIDL Fast Message Queue (`AidlMessageQueue<T, SynchronizedReadWrite>`).
/// Holds shared-memory mappings and descriptor file descriptors for the lifetime of the queue.
pub struct MessageQueue {
    quantum: usize,
    ring_bytes: usize,
    capacity: usize,
    flavor: i32,
    regions: Vec<Arc<MappedRegion>>,
    grantors: Vec<GrantorDescriptor>,
    read_ptr: *const AtomicU64,
    write_ptr: *const AtomicU64,
    ring_ptr: *mut u8,
    ev_flag: Option<EventFlag>,
}

// SAFETY: Accesses to shared memory go through `AtomicU64`/`EventFlag` atomics and synchronized ring slots.
unsafe impl Send for MessageQueue {}
// SAFETY: Shared memory access follows single-reader / single-writer acquire/release ordering.
unsafe impl Sync for MessageQueue {}

impl MessageQueue {
    /// Allocates a new shared-memory synchronized FMQ holding `num_elements` slots of `quantum` bytes each.
    pub fn new(num_elements: usize, quantum: usize, with_event_flag: bool) -> Result<Self, FmqError> {
        if num_elements == 0 || quantum == 0 {
            return Err(FmqError::InvalidArgument("num_elements and quantum must be non-zero"));
        }
        let ring_bytes = num_elements.checked_mul(quantum).ok_or(FmqError::InvalidArgument("queue size overflow"))?;
        let data_offset = 2 * std::mem::size_of::<u64>();
        let ev_offset =
            align_to_word(data_offset.checked_add(ring_bytes).ok_or(FmqError::InvalidArgument("offset overflow"))?)
                .ok_or(FmqError::InvalidArgument("alignment overflow"))?;
        let raw_total = if with_event_flag {
            ev_offset.checked_add(std::mem::size_of::<u32>()).ok_or(FmqError::InvalidArgument("total overflow"))?
        } else {
            ev_offset
        };
        if raw_total > i32::MAX as usize {
            return Err(FmqError::InvalidArgument("queue exceeds AIDL 32-bit offset range"));
        }
        let page = page_size();
        let alloc_bytes = align_up(raw_total, page).ok_or(FmqError::InvalidArgument("page alignment overflow"))?;

        let fd = create_shared_fd(c"MessageQueue", alloc_bytes)?;
        let region = Arc::new(MappedRegion::map_fd(fd, 0, alloc_bytes, true)?);

        // SAFETY: `region` spans `alloc_bytes >= raw_total`; zero-init metadata counters & EventFlag word.
        unsafe {
            ptr::write_bytes(region.as_ptr(), 0, raw_total.min(alloc_bytes));
        }

        let mut grantors = Vec::with_capacity(if with_event_flag { EV_FLAG_GRANTORS } else { MIN_GRANTORS });
        grantors.push(GrantorDescriptor { fd_index: 0, offset: 0, extent: 8 });
        grantors.push(GrantorDescriptor { fd_index: 0, offset: 8, extent: 8 });
        grantors.push(GrantorDescriptor { fd_index: 0, offset: data_offset as i32, extent: ring_bytes as i64 });
        if with_event_flag {
            grantors.push(GrantorDescriptor { fd_index: 0, offset: ev_offset as i32, extent: 4 });
        }

        // SAFETY: all offsets are 8-byte aligned and verified inside `[0..raw_total]`.
        let (read_ptr, write_ptr, ring_ptr) = unsafe {
            (
                region.as_ptr().add(0) as *const AtomicU64,
                region.as_ptr().add(8) as *const AtomicU64,
                region.as_ptr().add(data_offset),
            )
        };
        let ev_flag =
            if with_event_flag { Some(EventFlag::from_region(Arc::clone(&region), ev_offset)?) } else { None };

        Ok(Self {
            quantum,
            ring_bytes,
            capacity: num_elements,
            flavor: FLAVOR_SYNC,
            regions: vec![region],
            grantors,
            read_ptr,
            write_ptr,
            ring_ptr,
            ev_flag,
        })
    }

    /// Maps an existing `MQDescriptor` backed by `fds` (used when receiving a remote descriptor or in tests).
    pub fn from_descriptor(desc: &MQDescriptor, fds: Vec<OwnedFd>, reset_pointers: bool) -> Result<Self, FmqError> {
        if desc.quantum <= 0 || desc.flags != FLAVOR_SYNC || desc.grantors.len() < MIN_GRANTORS {
            return Err(FmqError::InvalidArgument("unsupported or invalid MQDescriptor"));
        }
        let quantum = desc.quantum as usize;
        let data_g = desc.grantors[DATA_PTR_POS];
        if data_g.extent <= 0 || (data_g.extent as usize) % quantum != 0 {
            return Err(FmqError::InvalidArgument("invalid data grantor extent"));
        }
        let ring_bytes = data_g.extent as usize;

        for (i, g) in desc.grantors.iter().enumerate() {
            if g.fd_index < 0 || (g.fd_index as usize) >= fds.len() || g.offset < 0 || (g.offset as usize) % 8 != 0 {
                return Err(FmqError::InvalidArgument("grantor fdIndex or offset invalid"));
            }
            let min_extent = match i {
                READ_PTR_POS | WRITE_PTR_POS => 8,
                EV_FLAG_WORD_POS => 4,
                _ => 0,
            };
            if g.extent < min_extent || g.extent > (i32::MAX as i64) {
                return Err(FmqError::InvalidArgument("grantor extent below minimum"));
            }
        }

        let page = page_size();
        // Map each grantor separately using its page-aligned offset so non-contiguous grantors work identically to libfmq.
        let fd_slots: Vec<Option<OwnedFd>> = fds.into_iter().map(Some).collect();
        let mut owned_dups: Vec<OwnedFd> = Vec::with_capacity(desc.grantors.len());
        for g in &desc.grantors {
            let slot = g.fd_index as usize;
            let borrowed = fd_slots[slot].as_ref().ok_or(FmqError::InvalidArgument("missing fd"))?;
            let dup = borrowed.try_clone()?;
            owned_dups.push(dup);
        }
        drop(fd_slots);

        let mut regions = Vec::with_capacity(desc.grantors.len());
        let mut ptrs: Vec<(*mut u8, usize)> = Vec::with_capacity(desc.grantors.len());
        for (g, dup_fd) in desc.grantors.iter().zip(owned_dups) {
            let off = g.offset as usize;
            let ext = g.extent as usize;
            let map_off = (off / page) * page;
            let intra = off - map_off;
            let map_len = intra.checked_add(ext).ok_or(FmqError::InvalidArgument("mmap size overflow"))?;
            let reg = Arc::new(MappedRegion::map_fd(dup_fd, map_off, map_len, true)?);
            // SAFETY: `intra <= map_len` inside freshly mapped region.
            let base = unsafe { reg.as_ptr().add(intra) };
            regions.push(reg);
            ptrs.push((base, intra));
        }

        let read_ptr = ptrs[READ_PTR_POS].0 as *const AtomicU64;
        let write_ptr = ptrs[WRITE_PTR_POS].0 as *const AtomicU64;
        let ring_ptr = ptrs[DATA_PTR_POS].0;
        let ev_flag = if desc.grantors.len() > EV_FLAG_WORD_POS {
            Some(EventFlag::from_region(Arc::clone(&regions[EV_FLAG_WORD_POS]), ptrs[EV_FLAG_WORD_POS].1)?)
        } else {
            None
        };

        if reset_pointers {
            // SAFETY: pointers verified valid and 8-byte aligned.
            unsafe {
                (*read_ptr).store(0, Ordering::Release);
                (*write_ptr).store(0, Ordering::Release);
            }
        }

        Ok(Self {
            quantum,
            ring_bytes,
            capacity: ring_bytes / quantum,
            flavor: desc.flags,
            regions,
            grantors: desc.grantors.clone(),
            read_ptr,
            write_ptr,
            ring_ptr,
            ev_flag,
        })
    }

    /// Returns an `MQDescriptor` borrowing this queue's live open descriptor(s) for AIDL IPC.
    pub fn descriptor(&self) -> MQDescriptor {
        let fds = if self.grantors.iter().all(|g| g.fd_index == 0) && !self.regions.is_empty() {
            vec![self.regions[0].fd.as_raw_fd()]
        } else {
            self.regions.iter().map(|r| r.fd.as_raw_fd()).collect()
        };
        MQDescriptor {
            grantors: self.grantors.clone(),
            handle: NativeHandle { fds, ints: Vec::new() },
            quantum: self.quantum as i32,
            flags: self.flavor,
        }
    }

    pub fn quantum(&self) -> usize {
        self.quantum
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn ring_bytes(&self) -> usize {
        self.ring_bytes
    }

    pub fn event_flag(&self) -> Option<EventFlag> {
        self.ev_flag.clone()
    }

    pub fn read_ptr(&self) -> u64 {
        // SAFETY: `self.read_ptr` remains valid for `self`'s lifetime inside `self.regions`.
        unsafe { (*self.read_ptr).load(Ordering::Acquire) }
    }

    pub fn write_ptr(&self) -> u64 {
        // SAFETY: `self.write_ptr` remains valid for `self`'s lifetime inside `self.regions`.
        unsafe { (*self.write_ptr).load(Ordering::Acquire) }
    }

    fn counters(&self) -> Result<(u64, u64), FmqError> {
        let write = self.write_ptr();
        let read = self.read_ptr();
        let q = self.quantum as u64;
        if write % q != 0 || read % q != 0 {
            return Err(FmqError::MisalignedPointer { read, write, quantum: self.quantum });
        }
        let used = write.wrapping_sub(read);
        if write < read || used > self.ring_bytes as u64 {
            return Err(FmqError::PointerCorruption { read, write, ring_bytes: self.ring_bytes });
        }
        Ok((read, write))
    }

    pub fn available_to_read(&self) -> Result<usize, FmqError> {
        let (read, write) = self.counters()?;
        Ok(((write - read) as usize) / self.quantum)
    }

    pub fn available_to_write(&self) -> Result<usize, FmqError> {
        let used = self.available_to_read()?;
        Ok(self.capacity - used)
    }

    /// Splits a contiguous byte transfer of `bytes` starting at monotonic cursor `pos` into up to two
    /// ring-buffer slices `(first_off, first_len), (0, second_len)`.
    fn ring_chunks(&self, pos: u64, bytes: usize) -> ((usize, usize), (usize, usize)) {
        let start = (pos % self.ring_bytes as u64) as usize;
        let first = bytes.min(self.ring_bytes - start);
        let second = bytes - first;
        ((start, first), (0, second))
    }

    /// Non-blocking read of up to `dst.len() / quantum` elements. Returns the number of elements read.
    pub fn read_items(&self, dst: &mut [u8]) -> Result<usize, FmqError> {
        let max_items = dst.len() / self.quantum;
        if max_items == 0 {
            return Ok(0);
        }
        let (read, write) = self.counters()?;
        let avail = ((write - read) as usize) / self.quantum;
        let n = max_items.min(avail);
        if n == 0 {
            return Ok(0);
        }
        let bytes = n * self.quantum;
        let ((s1, l1), (s2, l2)) = self.ring_chunks(read, bytes);
        // SAFETY: `write` was loaded with `Acquire` and confirms producer has committed `[read .. read + bytes]`.
        unsafe {
            ptr::copy_nonoverlapping(self.ring_ptr.add(s1), dst.as_mut_ptr(), l1);
            if l2 > 0 {
                ptr::copy_nonoverlapping(self.ring_ptr.add(s2), dst.as_mut_ptr().add(l1), l2);
            }
            (*self.read_ptr).store(read + bytes as u64, Ordering::Release);
        }
        Ok(n)
    }

    /// Non-blocking synchronized write of `src.len() / quantum` whole elements. Fails with `WouldBlock` if
    /// fewer slots are free than requested.
    pub fn write_items(&self, src: &[u8]) -> Result<usize, FmqError> {
        if src.len() % self.quantum != 0 {
            return Err(FmqError::InvalidArgument("write buffer length is not a multiple of quantum"));
        }
        let count = src.len() / self.quantum;
        if count == 0 {
            return Ok(0);
        }
        if count > self.capacity {
            return Err(FmqError::InvalidArgument("write exceeds queue capacity"));
        }
        let (read, write) = self.counters()?;
        let avail = self.capacity - (((write - read) as usize) / self.quantum);
        if avail < count {
            return Err(FmqError::WouldBlock);
        }
        let bytes = count * self.quantum;
        let ((s1, l1), (s2, l2)) = self.ring_chunks(write, bytes);
        // SAFETY: `read` loaded with `Acquire` proves `ring[write .. write + bytes]` is free; `store(Release)` publishes data.
        unsafe {
            ptr::copy_nonoverlapping(src.as_ptr(), self.ring_ptr.add(s1), l1);
            if l2 > 0 {
                ptr::copy_nonoverlapping(src.as_ptr().add(l1), self.ring_ptr.add(s2), l2);
            }
            (*self.write_ptr).store(write + bytes as u64, Ordering::Release);
        }
        Ok(count)
    }

    /// Drains ready elements, or blocks on `wait_mask` (e.g., `EVENT_QUEUE_FLAG_BITS_READ_AND_PROCESS | stop_bit`)
    /// until data arrives or `stop_mask` fires or `timeout_ns` expires. When items are read and `read_notify != 0`,
    /// wakes the producer via `EventFlag::wake(read_notify)`.
    pub fn read_blocking_with_stop(
        &self,
        dst: &mut [u8],
        read_notify: u32,
        write_notify: u32,
        stop_mask: u32,
        timeout_ns: u64,
    ) -> Result<(usize, bool), FmqError> {
        let got = self.read_items(dst)?;
        if got > 0 {
            if read_notify != 0 {
                if let Some(ef) = &self.ev_flag {
                    ef.wake(read_notify)?;
                }
            }
            return Ok((got, false));
        }

        let Some(ef) = &self.ev_flag else {
            return Err(FmqError::NoEventFlag);
        };
        if write_notify == 0 {
            return Err(FmqError::InvalidArgument("write_notify bitmask cannot be zero"));
        }
        let deadline = (timeout_ns > 0).then(|| Instant::now() + Duration::from_nanos(timeout_ns));

        loop {
            let rem_ns = match deadline {
                Some(dl) => {
                    let Some(left) = dl.checked_duration_since(Instant::now()) else {
                        let tail = self.read_items(dst)?;
                        if tail > 0 && read_notify != 0 {
                            ef.wake(read_notify)?;
                        }
                        return if tail > 0 { Ok((tail, false)) } else { Err(FmqError::TimedOut) };
                    };
                    left.as_nanos().min(u64::MAX as u128).max(1) as u64
                }
                None => 0,
            };

            let bits = ef.wait(write_notify | stop_mask, rem_ns)?;
            if (bits & stop_mask) != 0 {
                let tail = self.read_items(dst)?;
                if tail > 0 && read_notify != 0 {
                    ef.wake(read_notify)?;
                }
                return Ok((tail, true));
            }
            if (bits & write_notify) != 0 {
                let n = self.read_items(dst)?;
                if n > 0 {
                    if read_notify != 0 {
                        ef.wake(read_notify)?;
                    }
                    return Ok((n, false));
                }
            }
        }
    }

    /// Writes `src` and wakes `write_notify` on the queue's `EventFlag`.
    pub fn write_and_wake(&self, src: &[u8], write_notify: u32) -> Result<usize, FmqError> {
        let n = self.write_items(src)?;
        if n > 0 && write_notify != 0 {
            if let Some(ef) = &self.ev_flag {
                ef.wake(write_notify)?;
            }
        }
        Ok(n)
    }

    pub fn borrowed_fds(&self) -> Vec<BorrowedFd<'_>> {
        self.regions
            .iter()
            .map(|r| {
                // SAFETY: `r.fd` is owned by `self.regions` for the returned `'self` borrow lifetime.
                unsafe { BorrowedFd::borrow_raw(r.fd.as_raw_fd()) }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn fd_parcel_matches_aidl_wire_and_roundtrips_mq_descriptor() {
        let q = MessageQueue::new(16, 96, true).expect("allocate queue");
        let desc = q.descriptor();
        assert_eq!(desc.quantum, 96);
        assert_eq!(desc.flags, FLAVOR_SYNC);
        assert_eq!(desc.grantors.len(), 4);
        assert_eq!(desc.grantors[READ_PTR_POS], GrantorDescriptor { fd_index: 0, offset: 0, extent: 8 });
        assert_eq!(desc.grantors[WRITE_PTR_POS], GrantorDescriptor { fd_index: 0, offset: 8, extent: 8 });
        assert_eq!(desc.grantors[DATA_PTR_POS], GrantorDescriptor { fd_index: 0, offset: 16, extent: 1536 });
        assert_eq!(desc.grantors[EV_FLAG_WORD_POS], GrantorDescriptor { fd_index: 0, offset: 1552, extent: 4 });

        let mut p = FdParcel::with_token("android.hardware.sensors.ISensors");
        let token_len = p.size();
        p.put_mq_descriptor(&desc);
        p.put_local(0x42);

        let mut ref_p = aidl::Parcel::with_token("android.hardware.sensors.ISensors");
        assert_eq!(&p.bytes()[..token_len], ref_p.bytes(), "interface token bytes must match hal::aidl");
        assert_eq!(p.object_offsets().len(), 2, "expected 1 TYPE_FD and 1 TYPE_BINDER offset");

        // Verify the FD object has BINDER_TYPE_FD and NO trailing stability word before quantum/flags.
        let fd_off = p.object_offsets()[0] as usize;
        let flat = aidl::FlatObject::parse(&p.bytes()[fd_off..fd_off + aidl::FlatObject::SIZE]);
        assert_eq!(flat.kind, TYPE_FD);
        assert_eq!(flat.flags, 0);
        assert_eq!(flat.binder_or_handle as i32, desc.handle.fds[0]);
        assert_eq!(flat.cookie, 1);

        // Parse back MQDescriptor + trailing binder object.
        let mut r = RawReader::new(&p.bytes()[token_len..], binder::offsets_bytes(p.object_offsets()));
        // Rebase raw offsets relative to token_len by adjusting RawReader over full buffer.
        let _ = &mut r;
        let mut full = RawReader::new(p.bytes(), binder::offsets_bytes(p.object_offsets()));
        full.pos = token_len;
        let parsed = MQDescriptor::read_from(&mut full).expect("decode MQDescriptor");
        assert_eq!(parsed, desc);
        assert!(!full.is_bad());

        ref_p.put_local(0x42);
        let ref_obj_len = ref_p.size() - token_len;
        let fd_parcel_tail = &p.bytes()[full.position()..];
        assert_eq!(fd_parcel_tail, &ref_p.bytes()[token_len..token_len + ref_obj_len], "local binder tail matches");
    }

    #[test]
    fn ring_wraparound_and_corruption_checks() {
        let q = MessageQueue::new(4, 8, false).expect("4x8 queue");
        assert_eq!(q.available_to_write().unwrap(), 4);
        assert_eq!(q.available_to_read().unwrap(), 0);

        let batch1: [u8; 24] = (1u8..=24).collect::<Vec<_>>().try_into().unwrap();
        assert_eq!(q.write_items(&batch1).unwrap(), 3);
        assert_eq!(q.available_to_read().unwrap(), 3);
        assert_eq!(q.available_to_write().unwrap(), 1);

        let mut out1 = [0u8; 16];
        assert_eq!(q.read_items(&mut out1).unwrap(), 2);
        assert_eq!(out1, batch1[..16]);

        // Now read_ptr=16, write_ptr=24; writing 3 items wraps past 32 back to 0..16.
        let batch2: [u8; 24] = (101u8..=124).collect::<Vec<_>>().try_into().unwrap();
        assert_eq!(q.write_items(&batch2).unwrap(), 3);
        assert_eq!(q.available_to_read().unwrap(), 4);
        assert_eq!(q.write_items(&[0u8; 8]), Err(FmqError::WouldBlock));

        let mut out2 = [0u8; 32];
        assert_eq!(q.read_items(&mut out2).unwrap(), 4);
        assert_eq!(&out2[..8], &batch1[16..24]);
        assert_eq!(&out2[8..], &batch2);
        assert_eq!(q.available_to_read().unwrap(), 0);
    }

    #[test]
    fn event_flag_blocking_wake_and_stop() {
        let q = Arc::new(MessageQueue::new(8, 96, true).expect("blocking queue"));
        let ef = q.event_flag().expect("event flag");
        let q_prod = Arc::clone(&q);
        let ef_prod = ef.clone();

        let h = thread::spawn(move || {
            let mut slot = [0u8; 96];
            slot[0..8].copy_from_slice(&123_456i64.to_ne_bytes());
            q_prod.write_items(&slot).expect("write");
            ef_prod.wake(1).expect("wake");
        });

        let mut buf = [0u8; 96 * 4];
        let (n, stopped) = q.read_blocking_with_stop(&mut buf, 2, 1, 0x8000, 2_000_000_000).expect("blocking read");
        assert!(!stopped);
        assert_eq!(n, 1);
        assert_eq!(i64::from_ne_bytes(buf[0..8].try_into().unwrap()), 123_456);
        assert_eq!(ef.try_take(2), 2, "read_notify bit 2 should have been set");
        h.join().unwrap();

        // Now verify shutdown bit interrupts a blocked reader promptly without data.
        let ef_stop = ef.clone();
        let h2 = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            ef_stop.wake(0x8000).expect("stop wake");
        });
        let (n2, stopped2) = q.read_blocking_with_stop(&mut buf, 2, 1, 0x8000, 2_000_000_000).expect("stop read");
        assert!(stopped2);
        assert_eq!(n2, 0);
        h2.join().unwrap();
    }

    #[test]
    fn foreign_descriptor_remapping_shares_memory() {
        let owner = MessageQueue::new(4, 16, true).expect("owner");
        let desc = owner.descriptor();
        let dup_fds = owner.borrowed_fds().into_iter().map(|b| b.try_clone_to_owned().expect("dup")).collect();
        let peer = MessageQueue::from_descriptor(&desc, dup_fds, false).expect("peer map");

        let mut msg = [0u8; 16];
        msg.copy_from_slice(b"OneiOS-FMQ-Test!");
        owner.write_and_wake(&msg, 1).expect("owner write");

        let mut rx = [0u8; 16];
        let (n, stopped) = peer.read_blocking_with_stop(&mut rx, 2, 1, 4, 1_000_000_000).expect("peer read");
        assert!(!stopped);
        assert_eq!(n, 1);
        assert_eq!(&rx, &msg);
        assert_eq!(owner.read_ptr(), 16);
    }
}
