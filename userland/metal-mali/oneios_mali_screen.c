/*
 * Copyright 2026 OneiOS contributors
 * SPDX-License-Identifier: MIT
 *
 * Creates a Mesa Zink Gallium screen over the co-located Venus Vulkan ICD
 * (@loader_path/libvulkan_virtio.dylib) for iOS 16.5 on Galaxy A07 (Mali-G57 MC2).
 */
#include "oneios_mali_screen.h"

#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "pipe/p_screen.h"
#include "zink/zink_public.h"

struct pipe_screen *
oneios_mali_screen_create(char *why, size_t why_size)
{
   setenv("MESA_GLES_VERSION_OVERRIDE", "3.0", 0);
   struct pipe_screen *screen = zink_create_screen(NULL, NULL);
   if (!screen) {
      if (why && why_size) {
         const char *(*fn)(void) = (const char *(*)(void))dlsym(RTLD_DEFAULT, "oneios_darwin_venus_last_error");
         if (!fn) {
            void *h = dlopen("@loader_path/libvulkan_virtio.dylib", RTLD_NOLOAD);
            if (h) fn = (const char *(*)(void))dlsym(h, "oneios_darwin_venus_last_error");
         }
         snprintf(why, why_size, "zink_create_screen failed (venus=%s)", fn ? fn() : "no_sym");
      }
      return NULL;
   }
   return screen;
}
