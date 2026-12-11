/*
 * Copyright 2026 OneiOS contributors
 * SPDX-License-Identifier: MIT
 *
 * Galaxy A07 Mali-G57 MC2 Gallium screen entry point: creates a Mesa Zink
 * struct pipe_screen backed by Mesa Venus (@loader_path/libvulkan_virtio.dylib)
 * over hosted XNU's CAPSET_VENUS (0x4149) tunnel.
 *
 * Shared by both OneiOSMaliGL.bundle (OpenGL ES) and OneiOSMaliMetal.bundle
 * (AIR -> NIR -> Gallium Metal plug-in).
 */
#ifndef ONEIOS_MALI_SCREEN_H
#define ONEIOS_MALI_SCREEN_H

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

struct pipe_screen;

struct pipe_screen *oneios_mali_screen_create(char *why, size_t why_size);

#ifdef __cplusplus
}
#endif

#endif
