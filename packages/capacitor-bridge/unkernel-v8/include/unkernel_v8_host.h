// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
#ifndef UNKERNEL_V8_HOST_H
#define UNKERNEL_V8_HOST_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// ---------------------------------------------------------------------------
// Shared string cleanup
// ---------------------------------------------------------------------------

void unkernel_string_free(char* ptr);

// ---------------------------------------------------------------------------
// Low-level V8 VM handle
// ---------------------------------------------------------------------------

typedef struct unkernel_v8_vm unkernel_v8_vm_t;

typedef struct {
    uint32_t    memory_mib;            // Guest RAM in MiB (e.g. 512 or 1024)
    uint32_t    code_range_mib;        // V8 TXM CodeRange size in MiB (0 = default 192)
    bool        enable_trap_handler;   // Enable V8 Wasm trap handler
    bool        detach_jit_after_init; // Detach TXM debugger via brk #0xf00d (iOS 26+ only)
    bool        enable_network;        // Enable kwnet userland TCP/UDP/DNS stack
    const char* kernel_wasm_path;      // Standalone unkernel.wasm path (required)
    const char* distro_disk_path;      // Read-only distro erofs (/dev/wda, LABEL=kwroot)
    const char* data_disk_path;        // Persistent writable ext4 (/dev/wdb, LABEL=kwdata)
    const char* console_log_path;      // Optional hvc0 console log file path
} unkernel_v8_config_t;

unkernel_v8_vm_t* unkernel_v8_start(
    const unkernel_v8_config_t* config,
    char*                       error_buf,
    size_t                      error_buf_len
);

bool unkernel_v8_is_running(unkernel_v8_vm_t* vm);

size_t unkernel_v8_channel_write(unkernel_v8_vm_t* vm, const uint8_t* data, size_t len);

int64_t unkernel_v8_channel_read(
    unkernel_v8_vm_t* vm,
    uint8_t*          buf,
    size_t            max_len,
    uint32_t          timeout_ms
);

void unkernel_v8_stop(unkernel_v8_vm_t* vm);

// ---------------------------------------------------------------------------
// High-level unified UnkernelManager (shared Android + iOS daemon orchestration)
// ---------------------------------------------------------------------------

typedef struct unkernel_manager_handle unkernel_manager_handle_t;

typedef struct {
    const char* vm_dir;
    const char* version_name;
    const char* fallback_machine_name;
    uint64_t    physical_memory_bytes;
    bool        enable_trap_handler;
    bool        detach_jit_after_init;
    const char* guest_image_base_url;    // Optional override (NULL = default pithings/unkernel release)
    const char* daemon_release_base_url; // Optional override (NULL = upstream yet-another-ai/deskfleet)
    int32_t     initial_enabled_override; // -1 = unset, 0 = false, 1 = true
} unkernel_manager_config_t;

typedef struct {
    void* user_data;
    void   (*on_log)(void* user_data, const uint8_t* utf8, size_t len);
    void   (*on_state_changed)(void* user_data, const uint8_t* json_utf8, size_t len);
    bool   (*before_vm_start)(void* user_data, bool interactive, char* error_buf, size_t error_buf_len);
    void   (*after_vm_stop)(void* user_data);
    size_t (*resolve_host_network)(void* user_data, char* out_json_buf, size_t out_json_len);
    size_t (*extra_daemon_env)(void* user_data, char* out_json_buf, size_t out_json_len);
    size_t (*local_asset_override)(void* user_data, const char* filename, char* out_path_buf, size_t out_path_len);
    bool   (*has_external_setup)(void* user_data);
} unkernel_manager_callbacks_t;

unkernel_manager_handle_t* unkernel_manager_create(
    const unkernel_manager_config_t*    config,
    const unkernel_manager_callbacks_t* callbacks,
    char*                               error_buf,
    size_t                              error_buf_len
);

void unkernel_manager_destroy(unkernel_manager_handle_t* handle);

char* unkernel_manager_state_json(unkernel_manager_handle_t* handle);
char* unkernel_manager_recent_logs(unkernel_manager_handle_t* handle);
void  unkernel_manager_auto_start_if_enabled(unkernel_manager_handle_t* handle);
char* unkernel_manager_set_enabled(unkernel_manager_handle_t* handle, bool enabled);
char* unkernel_manager_start(unkernel_manager_handle_t* handle, bool interactive);
void  unkernel_manager_stop(unkernel_manager_handle_t* handle);
char* unkernel_manager_status_json(unkernel_manager_handle_t* handle);

char* unkernel_manager_prepare_enrollment(
    unkernel_manager_handle_t* handle,
    const char*                server_url,
    const char*                team_id,
    char*                      error_buf,
    size_t                     error_buf_len
);

char* unkernel_manager_enroll(
    unkernel_manager_handle_t* handle,
    const char*                server_url,
    const char*                machine_id,
    const char*                team_id,
    const char*                token,
    const char*                origin_id,
    char*                      error_buf,
    size_t                     error_buf_len
);

char* unkernel_manager_settings(
    unkernel_manager_handle_t* handle,
    const char*                args_json,
    char*                      error_buf,
    size_t                     error_buf_len
);

void unkernel_manager_refresh_capabilities(unkernel_manager_handle_t* handle);

#ifdef __cplusplus
}
#endif

#endif // UNKERNEL_V8_HOST_H
