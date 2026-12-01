// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
#ifndef DESKFLEET_UNKERNEL_HOST_BRIDGE_H
#define DESKFLEET_UNKERNEL_HOST_BRIDGE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct unkernel_host_vm unkernel_host_vm_t;

typedef struct {
    size_t      memory_bytes;          // Guest RAM in bytes (e.g. 512 MiB or 1024 MiB)
    size_t      code_range_bytes;      // V8 TXM CodeRange in bytes (0 = default 192 MiB)
    bool        enable_jit;            // Require JIT enabled before starting
    bool        enable_trap_handler;   // Enable V8 Wasm trap handler (extended-virtual-addressing)
    bool        detach_jit_after_init; // Detach TXM debugger after CodeRange allocation (iOS 26+)
    bool        enable_network;        // Enable kwnet userland TCP/UDP/DNS stack
    const char* kernel_wasm_path;      // Standalone runtime-loaded unkernel.wasm path (required)
    const char* distro_disk_path;      // Read-only distro erofs (/dev/wda, LABEL=kwroot)
    const char* data_disk_path;        // Persistent writable ext4 (/dev/wdb, LABEL=kwdata)
    const char* console_log_path;      // Optional log path for hvc0 console output
} unkernel_host_config_t;

/// Returns true if the current process is allowed to map and execute JIT code
/// (CS_DEBUGGED or dynamic-codesigning on device, or always true on simulator).
bool unkernel_host_check_jit_enabled(void);

/// Returns true if a debugger is currently attached (P_TRACED, e.g. iOS 26+ StikJIT).
bool unkernel_host_is_traced(void);

/// Starts an embedded unkernel (Linux aarch64 over WebAssembly on V8 TXM JIT) guest with
/// hvc0 console logging, AF_VSOCK kwtty host<->guest exec bridge, kwnet userland NAT, and kwblk storage.
unkernel_host_vm_t* unkernel_host_start(const unkernel_host_config_t* config, char* error_buf, size_t error_buf_len);

/// Returns true while the VM is running.
bool unkernel_host_is_running(unkernel_host_vm_t* vm);

/// Writes framed exec request bytes (host -> guest kwtty exec bridge).
size_t unkernel_host_channel_write(unkernel_host_vm_t* vm, const uint8_t* data, size_t len);

/// Reads framed exec response bytes (guest kwtty exec bridge -> host), blocking up to timeout_ms.
/// Returns 0 on timeout, >0 for bytes read, or -1 if the VM has stopped.
int64_t unkernel_host_channel_read(unkernel_host_vm_t* vm, uint8_t* buf, size_t max_len, uint32_t timeout_ms);

/// Stops and frees the virtual machine and flushes persistent disks.
void unkernel_host_stop(unkernel_host_vm_t* vm);

/// Writes newline-separated unique non-loopback IPv4 DNS server strings from the iOS
/// system resolver into out_buf and returns the byte count written.
size_t unkernel_host_copy_ipv4_dns_servers(char* out_buf, size_t out_buf_len);

#ifdef __cplusplus
}
#endif

#endif
