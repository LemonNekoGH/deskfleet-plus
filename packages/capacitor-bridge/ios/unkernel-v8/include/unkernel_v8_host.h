// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
#ifndef UNKERNEL_V8_HOST_H
#define UNKERNEL_V8_HOST_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct unkernel_v8_vm unkernel_v8_vm_t;

typedef struct {
    uint32_t    memory_mib;            // Guest RAM in MiB (e.g. 512 or 1024)
    uint32_t    code_range_mib;        // V8 TXM CodeRange size in MiB (0 = default 192)
    bool        enable_trap_handler;   // Enable V8 Wasm trap handler (requires extended-virtual-addressing)
    bool        detach_jit_after_init; // Detach TXM debugger via brk #0xf00d (x16=0) once CodeRange is blessed
    bool        enable_network;        // Enable kwnet userland TCP/UDP/DNS stack
    const char* kernel_wasm_path;      // Standalone Guest/unkernel.wasm path (required)
    const char* distro_disk_path;      // Read-only distro erofs/ext4 (/dev/wda, LABEL=kwroot)
    const char* data_disk_path;        // Persistent writable ext4 (/dev/wdb, LABEL=kwdata, created if missing)
    const char* console_log_path;      // Optional hvc0 console log file path
} unkernel_v8_config_t;

/// Starts an embedded V8 TXM-JIT + unkernel (Linux aarch64 over Wasm) guest on a background thread.
unkernel_v8_vm_t* unkernel_v8_start(
    const unkernel_v8_config_t* config,
    char*                       error_buf,
    size_t                      error_buf_len
);

/// Returns true while the VM thread and Linux kernel are running.
bool unkernel_v8_is_running(unkernel_v8_vm_t* vm);

/// Writes framed exec request bytes (`<id> <len>\n<script>`) from host into the VM's kwtty exec bridge.
size_t unkernel_v8_channel_write(unkernel_v8_vm_t* vm, const uint8_t* data, size_t len);

/// Reads framed exec response bytes (`<id> <rc> <len>\n<output>`) from the VM, blocking up to timeout_ms.
/// Returns 0 on timeout, >0 for bytes read, or -1 if the VM has stopped.
int64_t unkernel_v8_channel_read(
    unkernel_v8_vm_t* vm,
    uint8_t*          buf,
    size_t            max_len,
    uint32_t          timeout_ms
);

/// Requests graceful sync + stop, joins the VM thread, and frees the handle.
void unkernel_v8_stop(unkernel_v8_vm_t* vm);

#ifdef __cplusplus
}
#endif

#endif // UNKERNEL_V8_HOST_H
