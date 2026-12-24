/*
 * Copyright 2026 OneiOS contributors
 * SPDX-License-Identifier: MIT
 *
 * Darwin / iOS 16.5 (Galaxy A07 Mali-G57 MC2) Venus renderer backend for Mesa's
 * virtio Vulkan ICD (src/virtio/vulkan/libvulkan_virtio.dylib).
 *
 * Talks to hosted XNU's AGXDeviceUserClient (IOAcceleratorES, open type 0x4149,
 * CAPSET_VENUS = 4) over the DroidVMVirtgpuABI tunnel ({'NTNL', 0x7200 + op})
 * and bridges directly to xnuhost's liboneios_venus.a (Mali-G57 Vulkan 1.3).
 */

#include <errno.h>
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <CoreFoundation/CoreFoundation.h>
#include <IOKit/IOKitLib.h>
#include <IOSurface/IOSurfaceRef.h>
#include <mach/mach.h>
#include <os/log.h>
#include <stdarg.h>

#include "util/macros.h"
#include "util/u_math.h"
#include "virtio/virtio-gpu/venus_hw.h"

#include "vn_instance.h"
#include "vn_renderer.h"
#include "vn_renderer_internal.h"

#include "DroidVMVirtgpuABI.h"

#define VIRTGPU_CAPSET_VENUS 4
#define DARWIN_VENUS_MAX_RINGS 64
#define DARWIN_TUNNEL_MAGIC 0x4E544E4Cu /* 'NTNL' */

struct darwin_venus_bo {
   struct vn_renderer_bo base;
   uint32_t handle;
   uint32_t blob_flags;
   IOSurfaceRef surf;
};

struct darwin_venus_shmem {
   struct vn_renderer_shmem base;
   uint32_t handle;
};

struct darwin_venus_sync {
   struct vn_renderer_sync base;
   pthread_mutex_t lock;
   pthread_cond_t cond;
   uint64_t value;
   bool has_pending_fence;
   uint32_t pending_ring;
   uint64_t pending_fence;
   uint64_t pending_value;
};

struct darwin_venus {
   struct vn_renderer base;
   struct vn_instance *instance;
   io_connect_t conn;
   uint32_t context_id;
   struct virgl_renderer_capset_venus capset;
   struct vn_renderer_shmem_cache shmem_cache;
   pthread_mutex_t lock;
};

static IOReturn
darwin_virtgpu_call(io_connect_t conn,
                    uint32_t op,
                    const void *in_hdr,
                    size_t in_hdr_size,
                    const void *in_extra,
                    size_t in_extra_size,
                    void *out_buf,
                    size_t *out_size)
{
   size_t total_in = 8 + in_hdr_size + in_extra_size;
   uint8_t stack_buf[512];
   uint8_t *buf = total_in <= sizeof(stack_buf) ? stack_buf : malloc(total_in);
   if (!buf)
      return kIOReturnNoMemory;

   uint32_t header[2] = { DARWIN_TUNNEL_MAGIC, DROIDVM_VIRTGPU_METHOD + op };
   memcpy(buf, header, 8);
   if (in_hdr_size)
      memcpy(buf + 8, in_hdr, in_hdr_size);
   if (in_extra_size)
      memcpy(buf + 8 + in_hdr_size, in_extra, in_extra_size);

   IOReturn kr = IOConnectCallStructMethod(
      conn, 0, buf, total_in, out_buf, out_size);

   if (buf != stack_buf)
      free(buf);
   return kr;
}

/* Durable diagnostics: Mesa vn_log goes to stderr, lost inside iOS daemons.
 * Mirror failures to os_log (com.oneios.radeongl, category gl) so the
 * unified log keeps them. */
static os_log_t dv_oslog;
static pthread_once_t dv_oslog_once = PTHREAD_ONCE_INIT;

static void
dv_oslog_init(void)
{
   dv_oslog = os_log_create("com.oneios.radeongl", "gl");
}

static void
dv_log(const char *fmt, ...)
{
   char line[512];
   va_list ap;
   pthread_once(&dv_oslog_once, dv_oslog_init);
   va_start(ap, fmt);
   vsnprintf(line, sizeof(line), fmt, ap);
   va_end(ap);
   os_log_with_type(dv_oslog, OS_LOG_TYPE_ERROR, "%{public}s", line);
}

static void
darwin_venus_shmem_destroy_now(struct vn_renderer *renderer,
                               struct vn_renderer_shmem *shmem)
{
   struct darwin_venus *gpu = (struct darwin_venus *)renderer;
   struct darwin_venus_shmem *dshmem = (struct darwin_venus_shmem *)shmem;
   struct droidvm_virtgpu_handle req = { .handle = dshmem->handle, .pad = 0 };
   size_t out_sz = 0;
   darwin_virtgpu_call(
      gpu->conn, DROIDVM_VIRTGPU_GEM_CLOSE, &req, sizeof(req), NULL, 0, NULL, &out_sz);
   free(dshmem);
}

static void
darwin_venus_shmem_destroy(struct vn_renderer *renderer,
                           struct vn_renderer_shmem *shmem)
{
   struct darwin_venus *gpu = (struct darwin_venus *)renderer;
   if (vn_renderer_shmem_cache_add(&gpu->shmem_cache, shmem))
      return;
   darwin_venus_shmem_destroy_now(&gpu->base, shmem);
}

static struct vn_renderer_shmem *
darwin_venus_shmem_create(struct vn_renderer *renderer, size_t size)
{
   struct darwin_venus *gpu = (struct darwin_venus *)renderer;

   struct vn_renderer_shmem *cached =
      vn_renderer_shmem_cache_get(&gpu->shmem_cache, size);
   if (cached) {
      cached->refcount = VN_REFCOUNT_INIT(1);
      return cached;
   }

   size_t aligned = align64(size, 4096);
   struct droidvm_virtgpu_create_blob req = {
      .blob_mem = DROIDVM_VIRTGPU_BLOB_MEM_HOST3D_GUEST,
      .blob_flags = DROIDVM_VIRTGPU_BLOB_FLAG_MAPPABLE,
      .size = aligned,
      .blob_id = 0,
      .cmd_size = 0,
      .pad = 0,
   };
   struct droidvm_virtgpu_create_blob_reply reply = { 0 };
   size_t out_sz = sizeof(reply);
   IOReturn kr = darwin_virtgpu_call(
      gpu->conn, DROIDVM_VIRTGPU_CREATE_BLOB, &req, sizeof(req), NULL, 0, &reply, &out_sz);
   if (kr != kIOReturnSuccess || out_sz < sizeof(reply)) {
      dv_log("vn shmem create_blob kr=0x%x out=%zu/%zu size=%zu",
             kr, out_sz, sizeof(reply), aligned);
      return NULL;
   }

   struct droidvm_virtgpu_handle map_req = { .handle = reply.handle, .pad = 0 };
   struct droidvm_virtgpu_map_reply map_reply = { 0 };
   size_t map_out_sz = sizeof(map_reply);
   kr = darwin_virtgpu_call(
      gpu->conn, DROIDVM_VIRTGPU_MAP, &map_req, sizeof(map_req), NULL, 0, &map_reply, &map_out_sz);
   if (kr != kIOReturnSuccess || map_out_sz < sizeof(map_reply) || !map_reply.address) {
      dv_log("vn shmem map kr=0x%x out=%zu/%zu addr=0x%llx size=%zu",
             kr, map_out_sz, sizeof(map_reply),
             (unsigned long long)map_reply.address, aligned);
      size_t close_sz = 0;
      darwin_virtgpu_call(
         gpu->conn, DROIDVM_VIRTGPU_GEM_CLOSE, &map_req, sizeof(map_req), NULL, 0, NULL, &close_sz);
      return NULL;
   }

   struct darwin_venus_shmem *dshmem = calloc(1, sizeof(*dshmem));
   if (!dshmem) {
      size_t close_sz = 0;
      darwin_virtgpu_call(
         gpu->conn, DROIDVM_VIRTGPU_GEM_CLOSE, &map_req, sizeof(map_req), NULL, 0, NULL, &close_sz);
      return NULL;
   }

   dshmem->base = (struct vn_renderer_shmem){
      .refcount = VN_REFCOUNT_INIT(1),
      .res_id = reply.resource_id,
      .mmap_size = aligned,
      .mmap_ptr = (void *)(uintptr_t)map_reply.address,
   };
   dshmem->handle = reply.handle;
   return &dshmem->base;
}

static VkResult
darwin_venus_bo_create_from_device_memory(
   struct vn_renderer *renderer,
   struct vn_renderer_submit_batch *batch,
   VkDeviceSize size,
   vn_object_id mem_id,
   VkMemoryPropertyFlags flags,
   VkExternalMemoryHandleTypeFlags external_handles,
   struct vn_renderer_bo **out_bo)
{
   struct darwin_venus *gpu = (struct darwin_venus *)renderer;
   uint32_t blob_flags = DROIDVM_VIRTGPU_BLOB_FLAG_CREATE_GUEST_HANDLE;
   if (flags & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT)
      blob_flags |= DROIDVM_VIRTGPU_BLOB_FLAG_MAPPABLE;

   size_t aligned = align64(size, 4096);
   struct droidvm_virtgpu_create_blob req = {
      .blob_mem = DROIDVM_VIRTGPU_BLOB_MEM_HOST3D_GUEST,
      .blob_flags = blob_flags,
      .size = aligned,
      .blob_id = mem_id,
      .cmd_size = batch ? (uint32_t)batch->cs_size : 0,
      .pad = 0,
   };
   struct droidvm_virtgpu_create_blob_reply reply = { 0 };
   size_t out_sz = sizeof(reply);
   IOReturn kr = darwin_virtgpu_call(
      gpu->conn,
      DROIDVM_VIRTGPU_CREATE_BLOB,
      &req,
      sizeof(req),
      batch ? batch->cs_data : NULL,
      batch ? batch->cs_size : 0,
      &reply,
      &out_sz);
   if (kr != kIOReturnSuccess || out_sz < sizeof(reply)) {
      dv_log("vn create_blob(devmem) kr=0x%x out=%zu/%zu size=%llu flags=0x%x mem_id=%llu",
             kr, out_sz, sizeof(reply), (unsigned long long)size, blob_flags,
             (unsigned long long)mem_id);
      return VK_ERROR_OUT_OF_DEVICE_MEMORY;
   }

   struct darwin_venus_bo *dbo = calloc(1, sizeof(*dbo));
   if (!dbo) {
      struct droidvm_virtgpu_handle close_req = { .handle = reply.handle, .pad = 0 };
      size_t close_sz = 0;
      darwin_virtgpu_call(
         gpu->conn, DROIDVM_VIRTGPU_GEM_CLOSE, &close_req, sizeof(close_req), NULL, 0, NULL, &close_sz);
      return VK_ERROR_OUT_OF_HOST_MEMORY;
   }

   dbo->base = (struct vn_renderer_bo){
      .refcount = VN_REFCOUNT_INIT(1),
      .res_id = reply.resource_id,
      .mmap_size = aligned,
      .mmap_ptr = NULL,
   };
   dbo->handle = reply.handle;
   dbo->blob_flags = blob_flags;

   *out_bo = &dbo->base;
   return VK_SUCCESS;
}

static VkResult
darwin_venus_bo_create_from_dma_buf(struct vn_renderer *renderer,
                                    VkDeviceSize size,
                                    int fd,
                                    VkMemoryPropertyFlags flags,
                                    struct vn_renderer_bo **out_bo)
{
   struct darwin_venus *gpu = (struct darwin_venus *)renderer;
   if (fd <= 0)
      return VK_ERROR_INVALID_EXTERNAL_HANDLE;

   IOSurfaceRef surf = IOSurfaceLookup((IOSurfaceID)(uint32_t)fd);
   if (!surf) {
      dv_log("vn bo_import_iosurface lookup failed id=%d", fd);
      return VK_ERROR_INVALID_EXTERNAL_HANDLE;
   }

   void *base = IOSurfaceGetBaseAddress(surf);
   size_t alloc_size = IOSurfaceGetAllocSize(surf);
   if (!base || !alloc_size) {
      dv_log("vn bo_import_iosurface bad base=%p size=%zu id=%d", base, alloc_size, fd);
      CFRelease(surf);
      return VK_ERROR_INVALID_EXTERNAL_HANDLE;
   }

   uintptr_t addr = (uintptr_t)base;
   uintptr_t page_start = addr & ~(uintptr_t)4095;
   uintptr_t page_off = addr - page_start;
   size_t aligned = align64(page_off + alloc_size, 4096);
   if (size > aligned) {
      dv_log("vn bo_import_iosurface req_size=%llu > alloc=%zu id=%d",
             (unsigned long long)size, aligned, fd);
      CFRelease(surf);
      return VK_ERROR_INVALID_EXTERNAL_HANDLE;
   }

   struct darwin_venus_bo *dbo = calloc(1, sizeof(*dbo));
   if (!dbo) {
      CFRelease(surf);
      return VK_ERROR_OUT_OF_HOST_MEMORY;
   }

   struct droidvm_virtgpu_create_blob_user req = {
      .address = (uint64_t)page_start,
      .size = aligned,
      .blob_id = 1,
      .blob_flags = DROIDVM_VIRTGPU_BLOB_FLAG_MAPPABLE,
      .cmd_size = 0,
   };
   struct droidvm_virtgpu_create_blob_reply reply = { 0 };
   size_t out_sz = sizeof(reply);
   IOReturn kr = darwin_virtgpu_call(
      gpu->conn,
      DROIDVM_VIRTGPU_CREATE_BLOB_USER,
      &req,
      sizeof(req),
      NULL,
      0,
      &reply,
      &out_sz);
   if (kr != kIOReturnSuccess || out_sz < sizeof(reply)) {
      dv_log("vn bo_import_iosurface CREATE_BLOB_USER kr=0x%x id=%d base=%p size=%zu",
             kr, fd, base, aligned);
      free(dbo);
      CFRelease(surf);
      return VK_ERROR_INVALID_EXTERNAL_HANDLE;
   }

   dbo->base = (struct vn_renderer_bo){
      .refcount = VN_REFCOUNT_INIT(1),
      .res_id = reply.resource_id,
      .mmap_size = aligned,
      .mmap_ptr = base,
   };
   dbo->handle = reply.handle;
   dbo->blob_flags = DROIDVM_VIRTGPU_BLOB_FLAG_MAPPABLE;
   dbo->surf = surf;
   *out_bo = &dbo->base;
   return VK_SUCCESS;
}

static bool
darwin_venus_bo_destroy(struct vn_renderer *renderer,
                        struct vn_renderer_bo *bo)
{
   struct darwin_venus *gpu = (struct darwin_venus *)renderer;
   struct darwin_venus_bo *dbo = (struct darwin_venus_bo *)bo;
   struct droidvm_virtgpu_handle req = { .handle = dbo->handle, .pad = 0 };
   size_t out_sz = 0;
   darwin_virtgpu_call(
      gpu->conn, DROIDVM_VIRTGPU_GEM_CLOSE, &req, sizeof(req), NULL, 0, NULL, &out_sz);
   if (dbo->surf)
      CFRelease(dbo->surf);
   free(dbo);
   return true;
}

static int
darwin_venus_bo_export_dma_buf(struct vn_renderer *renderer,
                               struct vn_renderer_bo *bo)
{
   return -1;
}

static int
darwin_venus_bo_export_sync_file(struct vn_renderer *renderer,
                                 struct vn_renderer_bo *bo)
{
   return -1;
}

static void *
darwin_venus_bo_map(struct vn_renderer *renderer,
                    struct vn_renderer_bo *bo,
                    void *placed_addr)
{
   struct darwin_venus *gpu = (struct darwin_venus *)renderer;
   struct darwin_venus_bo *dbo = (struct darwin_venus_bo *)bo;
   if (dbo->base.mmap_ptr)
      return dbo->base.mmap_ptr;

   struct droidvm_virtgpu_handle req = { .handle = dbo->handle, .pad = 0 };
   struct droidvm_virtgpu_map_reply reply = { 0 };
   size_t out_sz = sizeof(reply);
   IOReturn kr = darwin_virtgpu_call(
      gpu->conn, DROIDVM_VIRTGPU_MAP, &req, sizeof(req), NULL, 0, &reply, &out_sz);
   if (kr != kIOReturnSuccess || out_sz < sizeof(reply)) {
      dv_log("vn bo map kr=0x%x out=%zu/%zu handle=%u res=%u",
             kr, out_sz, sizeof(reply), dbo->handle, dbo->base.res_id);
      return NULL;
   }

   dbo->base.mmap_ptr = (void *)(uintptr_t)reply.address;
   return dbo->base.mmap_ptr;
}

static void
darwin_arm64_cache_op(void *base, size_t mmap_size, VkDeviceSize offset, VkDeviceSize size, bool inv)
{
   if (!base || offset >= mmap_size)
      return;
   size_t avail = mmap_size - (size_t)offset;
   size_t len = (size == VK_WHOLE_SIZE || size > avail) ? avail : (size_t)size;
   uintptr_t start = ((uintptr_t)base + (uintptr_t)offset) & ~(uintptr_t)63;
   uintptr_t end = (uintptr_t)base + (uintptr_t)offset + len;
   __asm__ volatile("dsb ish" ::: "memory");
   for (uintptr_t p = start; p < end; p += 64) {
      if (inv)
         __asm__ volatile("dc civac, %0" :: "r"(p) : "memory");
      else
         __asm__ volatile("dc cvac, %0" :: "r"(p) : "memory");
   }
   __asm__ volatile("dsb ish" ::: "memory");
}

static void
darwin_venus_bo_flush(struct vn_renderer *renderer,
                      struct vn_renderer_bo *bo,
                      VkDeviceSize offset,
                      VkDeviceSize size)
{
   darwin_arm64_cache_op(bo->mmap_ptr, bo->mmap_size, offset, size, false);
}

static void
darwin_venus_bo_invalidate(struct vn_renderer *renderer,
                           struct vn_renderer_bo *bo,
                           VkDeviceSize offset,
                           VkDeviceSize size)
{
   darwin_arm64_cache_op(bo->mmap_ptr, bo->mmap_size, offset, size, true);
}

static VkResult
darwin_venus_sync_create(struct vn_renderer *renderer,
                         uint64_t initial_val,
                         struct vn_renderer_sync **out_sync)
{
   struct darwin_venus_sync *sync = calloc(1, sizeof(*sync));
   if (!sync)
      return VK_ERROR_OUT_OF_HOST_MEMORY;
   pthread_mutex_init(&sync->lock, NULL);
   pthread_cond_init(&sync->cond, NULL);
   sync->value = initial_val;
   *out_sync = &sync->base;
   return VK_SUCCESS;
}

static VkResult
darwin_venus_sync_create_from_syncobj(struct vn_renderer *renderer,
                                      int fd,
                                      bool sync_file,
                                      struct vn_renderer_sync **out_sync)
{
   return VK_ERROR_INVALID_EXTERNAL_HANDLE;
}

static void
darwin_venus_sync_destroy(struct vn_renderer *renderer,
                          struct vn_renderer_sync *sync)
{
   struct darwin_venus_sync *dsync = (struct darwin_venus_sync *)sync;
   pthread_cond_destroy(&dsync->cond);
   pthread_mutex_destroy(&dsync->lock);
   free(dsync);
}

static int
darwin_venus_sync_export_syncobj(struct vn_renderer *renderer,
                                 struct vn_renderer_sync *sync,
                                 bool sync_file)
{
   return -1;
}

static VkResult
darwin_venus_sync_reset(struct vn_renderer *renderer,
                        struct vn_renderer_sync *sync)
{
   struct darwin_venus_sync *dsync = (struct darwin_venus_sync *)sync;
   pthread_mutex_lock(&dsync->lock);
   dsync->value = 0;
   dsync->has_pending_fence = false;
   pthread_mutex_unlock(&dsync->lock);
   return VK_SUCCESS;
}

static VkResult
darwin_venus_sync_read(struct vn_renderer *renderer,
                       struct vn_renderer_sync *sync,
                       uint64_t *val)
{
   struct darwin_venus_sync *dsync = (struct darwin_venus_sync *)sync;
   pthread_mutex_lock(&dsync->lock);
   *val = dsync->value;
   pthread_mutex_unlock(&dsync->lock);
   return VK_SUCCESS;
}

static VkResult
darwin_venus_sync_write(struct vn_renderer *renderer,
                        struct vn_renderer_sync *sync,
                        uint64_t val)
{
   struct darwin_venus_sync *dsync = (struct darwin_venus_sync *)sync;
   pthread_mutex_lock(&dsync->lock);
   if (val > dsync->value)
      dsync->value = val;
   pthread_cond_broadcast(&dsync->cond);
   pthread_mutex_unlock(&dsync->lock);
   return VK_SUCCESS;
}

static VkResult
darwin_venus_submit(struct vn_renderer *renderer,
                    const struct vn_renderer_submit_batch *batch)
{
   struct darwin_venus *gpu = (struct darwin_venus *)renderer;
   if (!batch->cs_size || !batch->cs_data) {
      for (uint32_t i = 0; i < batch->sync_count; i++) {
         struct darwin_venus_sync *dsync =
            (struct darwin_venus_sync *)batch->syncs[i];
         pthread_mutex_lock(&dsync->lock);
         if (batch->sync_values[i] > dsync->value)
            dsync->value = batch->sync_values[i];
         pthread_cond_broadcast(&dsync->cond);
         pthread_mutex_unlock(&dsync->lock);
      }
      return VK_SUCCESS;
   }
   uint32_t flags = batch->sync_count > 0 ? DROIDVM_VIRTGPU_EXEC_FENCE : 0;

   struct droidvm_virtgpu_execbuffer req = {
      .flags = flags,
      .ring_idx = batch->ring_idx,
      .size = (uint32_t)batch->cs_size,
      .pad = 0,
   };
   struct droidvm_virtgpu_execbuffer_reply reply = { 0 };
   size_t out_sz = sizeof(reply);
   IOReturn kr = darwin_virtgpu_call(
      gpu->conn,
      DROIDVM_VIRTGPU_EXECBUFFER,
      &req,
      sizeof(req),
      batch->cs_data,
      batch->cs_size,
      &reply,
      &out_sz);
   if (kr != kIOReturnSuccess)
      return VK_ERROR_DEVICE_LOST;

   for (uint32_t i = 0; i < batch->sync_count; i++) {
      struct darwin_venus_sync *dsync =
         (struct darwin_venus_sync *)batch->syncs[i];
      pthread_mutex_lock(&dsync->lock);
      if (flags & DROIDVM_VIRTGPU_EXEC_FENCE) {
         dsync->has_pending_fence = true;
         dsync->pending_ring = batch->ring_idx;
         dsync->pending_fence = reply.fence;
         dsync->pending_value = batch->sync_values[i];
      } else if (batch->sync_values[i] > dsync->value) {
         dsync->value = batch->sync_values[i];
      }
      pthread_cond_broadcast(&dsync->cond);
      pthread_mutex_unlock(&dsync->lock);
   }
   return VK_SUCCESS;
}

static uint64_t
darwin_now_ns(void)
{
   struct timespec now;
   clock_gettime(CLOCK_REALTIME, &now);
   return (uint64_t)now.tv_sec * 1000000000ull + (uint64_t)now.tv_nsec;
}

static VkResult
darwin_venus_wait(struct vn_renderer *renderer,
                  const struct vn_renderer_wait *wait)
{
   struct darwin_venus *gpu = (struct darwin_venus *)renderer;
   const bool infinite = wait->timeout == UINT64_MAX;
   const uint64_t deadline = infinite ? UINT64_MAX : darwin_now_ns() + wait->timeout;

   for (uint32_t i = 0; i < wait->sync_count; i++) {
      struct darwin_venus_sync *dsync =
         (struct darwin_venus_sync *)wait->syncs[i];
      const uint64_t target = wait->sync_values[i];

      /* Re-check after every wake: another thread's submit (sync_write) or a newer
       * pending fence's completion may satisfy this wait between iterations. */
      for (;;) {
         pthread_mutex_lock(&dsync->lock);
         if (dsync->value >= target) {
            pthread_mutex_unlock(&dsync->lock);
            if (wait->wait_any)
               return VK_SUCCESS;
            break; /* next sync */
         }
         const bool has_fence = dsync->has_pending_fence;
         const uint32_t ring = dsync->pending_ring;
         const uint64_t fence = dsync->pending_fence;
         const uint64_t fence_val = dsync->pending_value;
         if (!has_fence) {
            /* Nothing in flight will raise the value except a future submit: wait on
             * the cond (until the deadline) instead of claiming success. */
            VkResult out = VK_SUCCESS;
            if (infinite) {
               pthread_cond_wait(&dsync->cond, &dsync->lock);
            } else {
               const uint64_t now = darwin_now_ns();
               if (now >= deadline) {
                  out = VK_TIMEOUT;
               } else {
                  struct timespec abstime = {
                     .tv_sec = (time_t)(deadline / 1000000000ull),
                     .tv_nsec = (long)(deadline % 1000000000ull),
                  };
                  const int rc = pthread_cond_timedwait(&dsync->cond, &dsync->lock, &abstime);
                  if (rc == ETIMEDOUT)
                     out = VK_TIMEOUT;
                  else if (rc != 0)
                     out = VK_ERROR_DEVICE_LOST;
               }
            }
            pthread_mutex_unlock(&dsync->lock);
            if (out == VK_TIMEOUT) {
               if (!wait->wait_any)
                  return VK_TIMEOUT;
               /* Another sync may have been satisfied meanwhile. */
               for (uint32_t j = 0; j < wait->sync_count; j++) {
                  struct darwin_venus_sync *other =
                     (struct darwin_venus_sync *)wait->syncs[j];
                  pthread_mutex_lock(&other->lock);
                  const bool done = other->value >= wait->sync_values[j];
                  pthread_mutex_unlock(&other->lock);
                  if (done)
                     return VK_SUCCESS;
               }
               return VK_TIMEOUT;
            }
            if (out != VK_SUCCESS)
               return out;
            continue;
         }
         pthread_mutex_unlock(&dsync->lock);

         uint64_t timeout_ns = UINT64_MAX;
         if (!infinite) {
            const uint64_t now = darwin_now_ns();
            if (now >= deadline)
               return VK_TIMEOUT;
            timeout_ns = deadline - now;
         }
         struct droidvm_virtgpu_wait_fence wreq = {
            .ring_idx = ring,
            .pad = 0,
            .fence = fence,
            .timeout_ns = timeout_ns,
         };
         size_t out_sz = 0;
         IOReturn kr = darwin_virtgpu_call(
            gpu->conn, DROIDVM_VIRTGPU_WAIT_FENCE, &wreq, sizeof(wreq), NULL, 0, NULL, &out_sz);
         if (kr == kIOReturnTimeout)
            return VK_TIMEOUT;
         if (kr != kIOReturnSuccess)
            return VK_ERROR_DEVICE_LOST;

         pthread_mutex_lock(&dsync->lock);
         if (fence_val > dsync->value)
            dsync->value = fence_val;
         /* Clear the pending fence only if it is still this one: a submit during the
          * ioctl may have queued a newer fence that must not be lost. */
         if (dsync->has_pending_fence && dsync->pending_fence == fence)
            dsync->has_pending_fence = false;
         pthread_mutex_unlock(&dsync->lock);
      }
   }
   return VK_SUCCESS;
}

static void
darwin_venus_destroy(struct vn_renderer *renderer,
                     const VkAllocationCallbacks *alloc)
{
   struct darwin_venus *gpu = (struct darwin_venus *)renderer;
   vn_renderer_shmem_cache_fini(&gpu->shmem_cache);
   if (gpu->conn)
      IOServiceClose(gpu->conn);
   pthread_mutex_destroy(&gpu->lock);
   vk_free(alloc, gpu);
}

static char g_darwin_venus_err[256] = "not_called";

const char *oneios_darwin_venus_last_error(void);

__attribute__((visibility("default"))) const char *
oneios_darwin_venus_last_error(void)
{
   return g_darwin_venus_err;
}

#define SET_ERR(fmt, ...) snprintf(g_darwin_venus_err, sizeof(g_darwin_venus_err), fmt, ##__VA_ARGS__)

VkResult
vn_renderer_create_darwin(struct vn_instance *instance,
                          const VkAllocationCallbacks *alloc,
                          struct vn_renderer **renderer)
{
   SET_ERR("enter");
   struct darwin_venus *gpu =
      vk_zalloc(alloc, sizeof(*gpu), VN_DEFAULT_ALIGN, VK_SYSTEM_ALLOCATION_SCOPE_INSTANCE);
   if (!gpu) {
      SET_ERR("oom");
      return VK_ERROR_OUT_OF_HOST_MEMORY;
   }

   gpu->instance = instance;
   pthread_mutex_init(&gpu->lock, NULL);

   io_service_t svc = IOServiceGetMatchingService(
      kIOMainPortDefault, IOServiceMatching("IOAcceleratorES"));
   if (!svc) {
      SET_ERR("IOAcceleratorES_not_found");
      vn_log(instance, "darwin-venus: IOAcceleratorES not found");
      vk_free(alloc, gpu);
      return VK_ERROR_INITIALIZATION_FAILED;
   }

   IOReturn kr = IOServiceOpen(svc, mach_task_self(), DROIDVM_VIRTGPU_OPEN_TYPE, &gpu->conn);
   IOObjectRelease(svc);
   if (kr != kIOReturnSuccess || !gpu->conn) {
      SET_ERR("IOServiceOpen_0x4149_kr=0x%x", kr);
      vn_log(instance, "darwin-venus: IOServiceOpen(0x4149) failed: 0x%x", kr);
      vk_free(alloc, gpu);
      return VK_ERROR_INITIALIZATION_FAILED;
   }

   struct droidvm_virtgpu_get_caps caps_req = {
      .capset_id = VIRTGPU_CAPSET_VENUS,
      .version = 0,
   };
   size_t caps_sz = sizeof(gpu->capset);
   kr = darwin_virtgpu_call(
      gpu->conn, DROIDVM_VIRTGPU_GET_CAPS, &caps_req, sizeof(caps_req), NULL, 0, &gpu->capset, &caps_sz);
   if (kr != kIOReturnSuccess || caps_sz < 16) {
      SET_ERR("GET_CAPS_kr=0x%x_sz=%zu_exp=%zu", kr, caps_sz, sizeof(gpu->capset));
      vn_log(instance, "darwin-venus: GET_CAPS(VENUS=4) failed: 0x%x (sz=%zu)", kr, caps_sz);
      IOServiceClose(gpu->conn);
      vk_free(alloc, gpu);
      return VK_ERROR_INITIALIZATION_FAILED;
   }

   struct droidvm_virtgpu_context_init ctx_req = {
      .capset_id = VIRTGPU_CAPSET_VENUS,
      .num_rings = DARWIN_VENUS_MAX_RINGS,
   };
   struct droidvm_virtgpu_context_init_reply ctx_reply = { 0 };
   size_t ctx_sz = sizeof(ctx_reply);
   kr = darwin_virtgpu_call(
      gpu->conn, DROIDVM_VIRTGPU_CONTEXT_INIT, &ctx_req, sizeof(ctx_req), NULL, 0, &ctx_reply, &ctx_sz);
   if (kr != kIOReturnSuccess) {
      SET_ERR("CTX_INIT_kr=0x%x_sz=%zu", kr, ctx_sz);
      vn_log(instance, "darwin-venus: CONTEXT_INIT(VENUS=4) failed: 0x%x", kr);
      IOServiceClose(gpu->conn);
      vk_free(alloc, gpu);
      return VK_ERROR_INITIALIZATION_FAILED;
   }
   gpu->context_id = ctx_reply.context_id;
   SET_ERR("ok_ctx=%u_wire=%u_caps=%zu", gpu->context_id, gpu->capset.wire_format_version, caps_sz);

   struct vn_renderer_info *info = &gpu->base.info;
   info->has_dma_buf_import = false;
   info->has_external_sync = false;
   info->has_timeline_sync = true;
   info->has_implicit_fencing = false;
   info->has_guest_handle = true;
   info->has_guest_vram = true;
   info->max_timeline_count = DARWIN_VENUS_MAX_RINGS;

   info->wire_format_version = gpu->capset.wire_format_version;
   info->vk_xml_version = gpu->capset.vk_xml_version;
   info->vk_ext_command_serialization_spec_version =
      gpu->capset.vk_ext_command_serialization_spec_version;
   info->vk_mesa_venus_protocol_spec_version =
      gpu->capset.vk_mesa_venus_protocol_spec_version;
   memcpy(info->vk_extension_mask,
          &gpu->capset.vk_extension_mask1,
          MIN2(sizeof(info->vk_extension_mask),
               sizeof(gpu->capset) - offsetof(struct virgl_renderer_capset_venus, vk_extension_mask1)));

   gpu->base.ops.destroy = darwin_venus_destroy;
   gpu->base.ops.submit = darwin_venus_submit;
   gpu->base.ops.wait = darwin_venus_wait;

   gpu->base.shmem_ops.create = darwin_venus_shmem_create;
   gpu->base.shmem_ops.destroy = darwin_venus_shmem_destroy;

   gpu->base.bo_ops.create_from_device_memory = darwin_venus_bo_create_from_device_memory;
   gpu->base.bo_ops.create_from_dma_buf = darwin_venus_bo_create_from_dma_buf;
   gpu->base.bo_ops.destroy = darwin_venus_bo_destroy;
   gpu->base.bo_ops.export_dma_buf = darwin_venus_bo_export_dma_buf;
   gpu->base.bo_ops.export_sync_file = darwin_venus_bo_export_sync_file;
   gpu->base.bo_ops.map = darwin_venus_bo_map;
   gpu->base.bo_ops.flush = darwin_venus_bo_flush;
   gpu->base.bo_ops.invalidate = darwin_venus_bo_invalidate;

   gpu->base.sync_ops.create = darwin_venus_sync_create;
   gpu->base.sync_ops.create_from_syncobj = darwin_venus_sync_create_from_syncobj;
   gpu->base.sync_ops.destroy = darwin_venus_sync_destroy;
   gpu->base.sync_ops.export_syncobj = darwin_venus_sync_export_syncobj;
   gpu->base.sync_ops.reset = darwin_venus_sync_reset;
   gpu->base.sync_ops.read = darwin_venus_sync_read;
   gpu->base.sync_ops.write = darwin_venus_sync_write;

   vn_renderer_shmem_cache_init(&gpu->shmem_cache, &gpu->base,
                                darwin_venus_shmem_destroy_now);
   *renderer = &gpu->base;
   return VK_SUCCESS;
}

extern VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL
vk_icdGetInstanceProcAddr(VkInstance instance, const char *pName);

extern VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL
vn_GetDeviceProcAddr(VkDevice device, const char *pName);

/* Zink dlopen(@loader_path/libvulkan_virtio.dylib) looks up vkGetInstanceProcAddr and vkGetDeviceProcAddr. */
__attribute__((visibility("default"))) VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL
vkGetInstanceProcAddr(VkInstance instance, const char *pName)
{
   return vk_icdGetInstanceProcAddr(instance, pName);
}

__attribute__((visibility("default"))) VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL
vkGetDeviceProcAddr(VkDevice device, const char *pName)
{
   return vn_GetDeviceProcAddr(device, pName);
}
