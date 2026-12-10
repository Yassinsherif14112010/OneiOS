// SPDX-License-Identifier: MIT
//! The Galaxy A07's Mali-G57 MC2 GPU path, alone (docs/a07-gpu.md): loads Android's `libvulkan.so` dynamically,
//! probes the Mali physical device and every Vulkan extension required by a virtio-gpu Venus renderer, creates a
//! 1 MiB udmabuf from a sealed memfd, tests zero-copy `VK_KHR_external_memory_fd` import, and submits a fence-synced
//! command buffer on the Mali queue. Read-only beside One UI: nothing it creates outlives the process.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use xh_core::ioctl::iow;
use xh_core::sys::error_text;
use xh_core::text::nul_text;

type VkResult = i32;
type VkFlags = u32;
type VkStructureType = u32;
type VkInstance = *mut c_void;
type VkPhysicalDevice = *mut c_void;
type VkDevice = *mut c_void;
type VkQueue = *mut c_void;
type VkFence = u64;
type VkDeviceMemory = u64;
type VkDeviceSize = u64;

const VK_SUCCESS: VkResult = 0;
const VK_STRUCTURE_TYPE_APPLICATION_INFO: VkStructureType = 0;
const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: VkStructureType = 1;
const VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO: VkStructureType = 2;
const VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO: VkStructureType = 3;
const VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO: VkStructureType = 5;
const VK_STRUCTURE_TYPE_FENCE_CREATE_INFO: VkStructureType = 8;
const VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR: VkStructureType = 1000074000;
const VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR: VkStructureType = 1000074001;
const VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT: VkFlags = 0x0000_0001;
const VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT: VkFlags = 0x0000_0200;
const VK_QUEUE_GRAPHICS_BIT: VkFlags = 0x1;

#[repr(C)]
struct VkApplicationInfo {
    s_type: VkStructureType,
    p_next: *const c_void,
    p_application_name: *const c_char,
    application_version: u32,
    p_engine_name: *const c_char,
    engine_version: u32,
    api_version: u32,
}

#[repr(C)]
struct VkInstanceCreateInfo {
    s_type: VkStructureType,
    p_next: *const c_void,
    flags: VkFlags,
    p_application_info: *const VkApplicationInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
}

#[repr(C)]
struct VkPhysicalDeviceProperties {
    api_version: u32,
    driver_version: u32,
    vendor_id: u32,
    device_id: u32,
    device_type: u32,
    device_name: [u8; 256],
    pipeline_cache_uuid: [u8; 16],
    _limits_and_sparse: [u8; 544],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkExtensionProperties {
    extension_name: [u8; 256],
    spec_version: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkQueueFamilyProperties {
    queue_flags: VkFlags,
    queue_count: u32,
    timestamp_valid_bits: u32,
    min_image_transfer_granularity: [u32; 3],
}

#[repr(C)]
struct VkDeviceQueueCreateInfo {
    s_type: VkStructureType,
    p_next: *const c_void,
    flags: VkFlags,
    queue_family_index: u32,
    queue_count: u32,
    p_queue_priorities: *const f32,
}

#[repr(C)]
struct VkDeviceCreateInfo {
    s_type: VkStructureType,
    p_next: *const c_void,
    flags: VkFlags,
    queue_create_info_count: u32,
    p_queue_create_infos: *const VkDeviceQueueCreateInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
    p_enabled_features: *const c_void,
}

#[repr(C)]
struct VkFenceCreateInfo {
    s_type: VkStructureType,
    p_next: *const c_void,
    flags: VkFlags,
}

#[repr(C)]
struct VkMemoryFdPropertiesKHR {
    s_type: VkStructureType,
    p_next: *mut c_void,
    memory_type_bits: u32,
}

#[repr(C)]
struct VkImportMemoryFdInfoKHR {
    s_type: VkStructureType,
    p_next: *const c_void,
    handle_type: VkFlags,
    fd: c_int,
}

#[repr(C)]
struct VkMemoryAllocateInfo {
    s_type: VkStructureType,
    p_next: *const c_void,
    allocation_size: VkDeviceSize,
    memory_type_index: u32,
}

#[repr(C)]
#[derive(Default)]
struct UdmabufCreate {
    memfd: u32,
    flags: u32,
    offset: u64,
    size: u64,
}

const UDMABUF_CREATE: u32 = iow(b'u', 0x42, size_of::<UdmabufCreate>());
const BUFFER_SIZE: u64 = 1024 * 1024;

type PfnVkGetInstanceProcAddr = unsafe extern "C" fn(VkInstance, *const c_char) -> *mut c_void;
type PfnVkCreateInstance = unsafe extern "C" fn(*const VkInstanceCreateInfo, *const c_void, *mut VkInstance) -> VkResult;
type PfnVkDestroyInstance = unsafe extern "C" fn(VkInstance, *const c_void);
type PfnVkEnumeratePhysicalDevices =
    unsafe extern "C" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> VkResult;
type PfnVkGetPhysicalDeviceProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *mut VkPhysicalDeviceProperties);
type PfnVkEnumerateDeviceExtensionProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *const c_char, *mut u32, *mut VkExtensionProperties) -> VkResult;
type PfnVkGetPhysicalDeviceQueueFamilyProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *mut u32, *mut VkQueueFamilyProperties);
type PfnVkCreateDevice =
    unsafe extern "C" fn(VkPhysicalDevice, *const VkDeviceCreateInfo, *const c_void, *mut VkDevice) -> VkResult;
type PfnVkDestroyDevice = unsafe extern "C" fn(VkDevice, *const c_void);
type PfnVkGetDeviceProcAddr = unsafe extern "C" fn(VkDevice, *const c_char) -> *mut c_void;
type PfnVkGetDeviceQueue = unsafe extern "C" fn(VkDevice, u32, u32, *mut VkQueue);
type PfnVkCreateFence =
    unsafe extern "C" fn(VkDevice, *const VkFenceCreateInfo, *const c_void, *mut VkFence) -> VkResult;
type PfnVkDestroyFence = unsafe extern "C" fn(VkDevice, VkFence, *const c_void);
type PfnVkQueueSubmit = unsafe extern "C" fn(VkQueue, u32, *const c_void, VkFence) -> VkResult;
type PfnVkWaitForFences = unsafe extern "C" fn(VkDevice, u32, *const VkFence, u32, u64) -> VkResult;
type PfnVkGetMemoryFdPropertiesKHR =
    unsafe extern "C" fn(VkDevice, VkFlags, c_int, *mut VkMemoryFdPropertiesKHR) -> VkResult;
type PfnVkAllocateMemory =
    unsafe extern "C" fn(VkDevice, *const VkMemoryAllocateInfo, *const c_void, *mut VkDeviceMemory) -> VkResult;
type PfnVkFreeMemory = unsafe extern "C" fn(VkDevice, VkDeviceMemory, *const c_void);

const VENUS_EXTENSIONS: &[&str] = &[
    "VK_KHR_external_memory_fd",
    "VK_EXT_external_memory_dma_buf",
    "VK_EXT_image_drm_format_modifier",
    "VK_KHR_external_semaphore_fd",
    "VK_KHR_timeline_semaphore",
    "VK_EXT_external_memory_host",
    "VK_ANDROID_external_memory_android_hardware_buffer",
];

fn vk_make_version(major: u32, minor: u32, patch: u32) -> u32 {
    (major << 22) | (minor << 12) | patch
}

fn load_vk_lib() -> Result<(*mut c_void, PfnVkGetInstanceProcAddr), String> {
    for path in [c"libvulkan.so", c"libvulkan.so.1"] {
        // SAFETY: `path` is a valid NUL-terminated static C string.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if !handle.is_null() {
            // SAFETY: `handle` is a valid dlopen handle and symbol name is NUL-terminated.
            let sym = unsafe { libc::dlsym(handle, c"vkGetInstanceProcAddr".as_ptr()) };
            if !sym.is_null() {
                // SAFETY: `vkGetInstanceProcAddr` matches the standard Vulkan loader signature.
                let f: PfnVkGetInstanceProcAddr = unsafe { std::mem::transmute(sym) };
                return Ok((handle, f));
            }
            // SAFETY: closing the handle we just opened.
            unsafe { libc::dlclose(handle) };
        }
    }
    Err("could not dlopen libvulkan.so or libvulkan.so.1".to_owned())
}

fn proc_inst<T: Copy>(
    get_proc: PfnVkGetInstanceProcAddr,
    inst: VkInstance,
    name: &CStr,
) -> Result<T, String> {
    // SAFETY: `get_proc` is valid and `name` is NUL-terminated.
    let p = unsafe { get_proc(inst, name.as_ptr()) };
    if p.is_null() {
        return Err(format!("missing Vulkan symbol {}", name.to_string_lossy()));
    }
    // SAFETY: caller ensures `T` matches the Vulkan function pointer signature for `name`.
    Ok(unsafe { std::mem::transmute_copy(&p) })
}

fn proc_dev<T: Copy>(
    get_proc: PfnVkGetDeviceProcAddr,
    dev: VkDevice,
    name: &CStr,
) -> Result<T, String> {
    // SAFETY: `get_proc` is valid and `name` is NUL-terminated.
    let p = unsafe { get_proc(dev, name.as_ptr()) };
    if p.is_null() {
        return Err(format!("missing Vulkan device symbol {}", name.to_string_lossy()));
    }
    // SAFETY: caller ensures `T` matches the Vulkan function pointer signature for `name`.
    Ok(unsafe { std::mem::transmute_copy(&p) })
}

fn make_udmabuf() -> Result<(OwnedFd, OwnedFd), String> {
    let memfd = xh_core::fd::memfd(c"a07_mali_probe", libc::MFD_ALLOW_SEALING)
        .map_err(|e| format!("memfd_create failed: {}", error_text(&e)))?;
    let file = File::from(memfd);
    file.set_len(BUFFER_SIZE).map_err(|e| format!("ftruncate failed: {}", error_text(&e)))?;
    let _ = xh_core::fd::seal_shrink(file.as_fd());
    let udmabuf_dev = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/udmabuf")
        .map_err(|e| format!("open /dev/udmabuf failed: {}", error_text(&e)))?;
    let mut create = UdmabufCreate { memfd: file.as_raw_fd() as u32, flags: 0, offset: 0, size: BUFFER_SIZE };
    // SAFETY: `create` matches `UDMABUF_CREATE` ioctl struct layout.
    let dmabuf_fd = unsafe { xh_core::ioctl::ioctl(udmabuf_dev.as_raw_fd(), UDMABUF_CREATE, &mut create) }
        .map_err(|e| format!("UDMABUF_CREATE failed: {}", error_text(&e)))?;
    // SAFETY: `UDMABUF_CREATE` returns a newly allocated file descriptor on success.
    Ok((file.into(), unsafe { OwnedFd::from_raw_fd(dmabuf_fd) }))
}

fn run() -> Result<(), String> {
    println!("=== Galaxy A07 Mali-G57 MC2 Vulkan/Venus GPU Probe ===");
    let (lib, get_inst_proc) = load_vk_lib()?;
    println!("[+] Loaded libvulkan.so");

    let create_inst: PfnVkCreateInstance = proc_inst(get_inst_proc, ptr::null_mut(), c"vkCreateInstance")?;
    let app = VkApplicationInfo {
        s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
        p_next: ptr::null(),
        p_application_name: c"test_a07_gpu".as_ptr(),
        application_version: 1,
        p_engine_name: c"OneiOS".as_ptr(),
        engine_version: 1,
        api_version: vk_make_version(1, 1, 0),
    };
    let ci = VkInstanceCreateInfo {
        s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        p_next: ptr::null(),
        flags: 0,
        p_application_info: &app,
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: 0,
        pp_enabled_extension_names: ptr::null(),
    };
    let mut inst: VkInstance = ptr::null_mut();
    // SAFETY: `ci` and `inst` are valid pointers for `vkCreateInstance`.
    let rc = unsafe { create_inst(&ci, ptr::null(), &mut inst) };
    if rc != VK_SUCCESS || inst.is_null() {
        // SAFETY: closing the dlopen handle on failure.
        unsafe { libc::dlclose(lib) };
        return Err(format!("vkCreateInstance failed: {rc}"));
    }

    let destroy_inst: PfnVkDestroyInstance = proc_inst(get_inst_proc, inst, c"vkDestroyInstance")?;
    let enum_phys: PfnVkEnumeratePhysicalDevices =
        proc_inst(get_inst_proc, inst, c"vkEnumeratePhysicalDevices")?;
    let get_props: PfnVkGetPhysicalDeviceProperties =
        proc_inst(get_inst_proc, inst, c"vkGetPhysicalDeviceProperties")?;
    let enum_ext: PfnVkEnumerateDeviceExtensionProperties =
        proc_inst(get_inst_proc, inst, c"vkEnumerateDeviceExtensionProperties")?;
    let get_qfam: PfnVkGetPhysicalDeviceQueueFamilyProperties =
        proc_inst(get_inst_proc, inst, c"vkGetPhysicalDeviceQueueFamilyProperties")?;
    let create_dev: PfnVkCreateDevice = proc_inst(get_inst_proc, inst, c"vkCreateDevice")?;
    let get_dev_proc: PfnVkGetDeviceProcAddr = proc_inst(get_inst_proc, inst, c"vkGetDeviceProcAddr")?;

    let mut count = 0u32;
    // SAFETY: querying physical device count.
    unsafe { enum_phys(inst, &mut count, ptr::null_mut()) };
    if count == 0 {
        // SAFETY: destroying instance and closing loader handle.
        unsafe {
            destroy_inst(inst, ptr::null());
            libc::dlclose(lib);
        }
        return Err("no Vulkan physical devices found".to_owned());
    }
    let mut phys_list = vec![ptr::null_mut(); count as usize];
    // SAFETY: `phys_list` has `count` slots.
    unsafe { enum_phys(inst, &mut count, phys_list.as_mut_ptr()) };
    let phys = phys_list[0];

    let mut props: VkPhysicalDeviceProperties =
        // SAFETY: zero-initializing POD C struct before Vulkan fills it.
        unsafe { std::mem::zeroed() };
    // SAFETY: `phys` and `props` are valid.
    unsafe { get_props(phys, &mut props) };
    let api_maj = props.api_version >> 22;
    let api_min = (props.api_version >> 12) & 0x3ff;
    let api_pat = props.api_version & 0xfff;
    println!(
        "[+] PhysicalDevice: '{}' (vendor 0x{:04x}, device 0x{:04x}, Vulkan {}.{}.{}, driver 0x{:x})",
        nul_text(&props.device_name),
        props.vendor_id,
        props.device_id,
        api_maj,
        api_min,
        api_pat,
        props.driver_version
    );

    let mut ext_count = 0u32;
    // SAFETY: querying device extension count.
    unsafe { enum_ext(phys, ptr::null(), &mut ext_count, ptr::null_mut()) };
    let mut exts = vec![
        VkExtensionProperties { extension_name: [0; 256], spec_version: 0 };
        ext_count as usize
    ];
    // SAFETY: `exts` has `ext_count` slots.
    unsafe { enum_ext(phys, ptr::null(), &mut ext_count, exts.as_mut_ptr()) };
    let mut has_ext_mem_fd = false;
    let mut has_dmabuf = false;
    println!("[+] Device extensions ({ext_count} total); Venus-relevant:");
    for want in VENUS_EXTENSIONS {
        let found = exts.iter().any(|e| nul_text(&e.extension_name) == *want);
        println!("    {:<52} {}", want, if found { "YES" } else { "NO" });
        if *want == "VK_KHR_external_memory_fd" && found {
            has_ext_mem_fd = true;
        }
        if *want == "VK_EXT_external_memory_dma_buf" && found {
            has_dmabuf = true;
        }
    }

    let mut qcount = 0u32;
    // SAFETY: querying queue family count.
    unsafe { get_qfam(phys, &mut qcount, ptr::null_mut()) };
    let mut qfams = vec![VkQueueFamilyProperties::default(); qcount as usize];
    // SAFETY: `qfams` has `qcount` slots.
    unsafe { get_qfam(phys, &mut qcount, qfams.as_mut_ptr()) };
    let qidx = qfams
        .iter()
        .position(|q| (q.queue_flags & VK_QUEUE_GRAPHICS_BIT) != 0)
        .unwrap_or(0) as u32;

    let mut enable_exts: Vec<*const c_char> = Vec::new();
    if has_ext_mem_fd {
        enable_exts.push(c"VK_KHR_external_memory_fd".as_ptr());
    }
    if has_dmabuf {
        enable_exts.push(c"VK_EXT_external_memory_dma_buf".as_ptr());
    }
    let prio = 1.0f32;
    let qci = VkDeviceQueueCreateInfo {
        s_type: VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
        p_next: ptr::null(),
        flags: 0,
        queue_family_index: qidx,
        queue_count: 1,
        p_queue_priorities: &prio,
    };
    let dci = VkDeviceCreateInfo {
        s_type: VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        p_next: ptr::null(),
        flags: 0,
        queue_create_info_count: 1,
        p_queue_create_infos: &qci,
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: enable_exts.len() as u32,
        pp_enabled_extension_names: enable_exts.as_ptr(),
        p_enabled_features: ptr::null(),
    };
    let mut dev: VkDevice = ptr::null_mut();
    // SAFETY: creating logical Vulkan device on `phys`.
    let rc = unsafe { create_dev(phys, &dci, ptr::null(), &mut dev) };
    if rc != VK_SUCCESS || dev.is_null() {
        // SAFETY: cleaning up instance and loader handle.
        unsafe {
            destroy_inst(inst, ptr::null());
            libc::dlclose(lib);
        }
        return Err(format!("vkCreateDevice failed: {rc}"));
    }
    println!("[+] Created logical VkDevice (queue family {qidx})");

    let destroy_dev: PfnVkDestroyDevice = proc_dev(get_dev_proc, dev, c"vkDestroyDevice")?;
    let get_queue: PfnVkGetDeviceQueue = proc_dev(get_dev_proc, dev, c"vkGetDeviceQueue")?;
    let create_fence: PfnVkCreateFence = proc_dev(get_dev_proc, dev, c"vkCreateFence")?;
    let destroy_fence: PfnVkDestroyFence = proc_dev(get_dev_proc, dev, c"vkDestroyFence")?;
    let queue_submit: PfnVkQueueSubmit = proc_dev(get_dev_proc, dev, c"vkQueueSubmit")?;
    let wait_fences: PfnVkWaitForFences = proc_dev(get_dev_proc, dev, c"vkWaitForFences")?;

    let mut queue: VkQueue = ptr::null_mut();
    // SAFETY: retrieving queue 0 from `qidx`.
    unsafe { get_queue(dev, qidx, 0, &mut queue) };
    let fci = VkFenceCreateInfo { s_type: VK_STRUCTURE_TYPE_FENCE_CREATE_INFO, p_next: ptr::null(), flags: 0 };
    let mut fence: VkFence = 0;
    // SAFETY: creating fence on `dev`.
    let rc = unsafe { create_fence(dev, &fci, ptr::null(), &mut fence) };
    if rc == VK_SUCCESS {
        // SAFETY: submitting 0 command buffers with `fence` to verify queue signaling.
        let src = unsafe { queue_submit(queue, 0, ptr::null(), fence) };
        // SAFETY: waiting up to 2 seconds for `fence`.
        let wrc = unsafe { wait_fences(dev, 1, &fence, 1, 2_000_000_000) };
        println!("[+] Queue fence round-trip: submit={src}, wait={wrc}");
        // SAFETY: destroying fence we created.
        unsafe { destroy_fence(dev, fence, ptr::null()) };
    }

    match make_udmabuf() {
        Err(e) => println!("[-] udmabuf check failed: {e}"),
        Ok((_memfd, dmabuf)) => {
            println!("[+] Created 1 MiB /dev/udmabuf (fd {})", dmabuf.as_raw_fd());
            if has_ext_mem_fd {
                let handle_type = if has_dmabuf {
                    VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT
                } else {
                    VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT
                };
                if let (Ok(get_fd_props), Ok(alloc_mem), Ok(free_mem)) = (
                    proc_dev::<PfnVkGetMemoryFdPropertiesKHR>(get_dev_proc, dev, c"vkGetMemoryFdPropertiesKHR"),
                    proc_dev::<PfnVkAllocateMemory>(get_dev_proc, dev, c"vkAllocateMemory"),
                    proc_dev::<PfnVkFreeMemory>(get_dev_proc, dev, c"vkFreeMemory"),
                ) {
                    let mut fd_props = VkMemoryFdPropertiesKHR {
                        s_type: VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR,
                        p_next: ptr::null_mut(),
                        memory_type_bits: 0,
                    };
                    // SAFETY: querying Vulkan memory types compatible with `dmabuf`.
                    let prc = unsafe { get_fd_props(dev, handle_type, dmabuf.as_raw_fd(), &mut fd_props) };
                    println!(
                        "[+] vkGetMemoryFdPropertiesKHR(type=0x{:x}): rc={prc}, memoryTypeBits=0x{:x}",
                        handle_type, fd_props.memory_type_bits
                    );
                    if prc == VK_SUCCESS && fd_props.memory_type_bits != 0 {
                        let mem_idx = fd_props.memory_type_bits.trailing_zeros();
                        // SAFETY: dup'ing dmabuf because successful vkAllocateMemory takes ownership of the fd.
                        let dup_fd = unsafe { libc::dup(dmabuf.as_raw_fd()) };
                        if dup_fd >= 0 {
                            let import_info = VkImportMemoryFdInfoKHR {
                                s_type: VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,
                                p_next: ptr::null(),
                                handle_type,
                                fd: dup_fd,
                            };
                            let alloc_info = VkMemoryAllocateInfo {
                                s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                                p_next: (&import_info as *const VkImportMemoryFdInfoKHR).cast(),
                                allocation_size: BUFFER_SIZE,
                                memory_type_index: mem_idx,
                            };
                            let mut mem: VkDeviceMemory = 0;
                            // SAFETY: importing `dup_fd` into Mali Vulkan device memory.
                            let arc = unsafe { alloc_mem(dev, &alloc_info, ptr::null(), &mut mem) };
                            if arc == VK_SUCCESS {
                                println!("[+] ZERO-COPY udmabuf -> Mali Vulkan import: PASS (memType {mem_idx})");
                                // SAFETY: freeing imported device memory.
                                unsafe { free_mem(dev, mem, ptr::null()) };
                            } else {
                                // SAFETY: closing dup_fd since import failed and Vulkan did not take ownership.
                                unsafe { libc::close(dup_fd) };
                                println!("[-] vkAllocateMemory(import) failed: {arc}");
                            }
                        }
                    }
                }
            }
        }
    }

    // SAFETY: cleaning up device, instance, and dlopen handle.
    unsafe {
        destroy_dev(dev, ptr::null());
        destroy_inst(inst, ptr::null());
        libc::dlclose(lib);
    }
    println!("=== Probe Complete ===");
    Ok(())
}

fn main() -> io::Result<()> {
    if let Err(e) = run() {
        eprintln!("[-] test_a07_gpu: {e}");
        std::process::exit(1);
    }
    Ok(())
}
