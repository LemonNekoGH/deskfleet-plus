// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
#ifndef UNKERNEL_V8_HOST_H
#define UNKERNEL_V8_HOST_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct unkernel_manager_handle unkernel_manager_handle_t;

// Host event callback: kind is "log" | "state" | "vm_stopped".
typedef void (*unkernel_event_cb_t)(
    void*          user_data,
    const char*    kind,
    const uint8_t* payload,
    size_t         len
);

// Synchronous host query callback: op is "before_vm_start" | "host_network" | "daemon_env" |
// "staged_files" | "apt_packages" | "asset_override" | "has_external_setup".
// Writes UTF-8 into out_buf (up to out_cap - 1 bytes) and returns byte count (0 = empty/none,
// < 0 = error with message in out_buf).
typedef int64_t (*unkernel_host_call_cb_t)(
    void*       user_data,
    const char* op,
    const char* arg,
    char*       out_buf,
    size_t      out_cap
);

void unkernel_string_free(char* ptr);

unkernel_manager_handle_t* unkernel_manager_create(
    const char*             config_json,
    void*                   user_data,
    unkernel_event_cb_t     on_event,
    unkernel_host_call_cb_t on_host_call,
    char*                   error_buf,
    size_t                  error_buf_len
);

char* unkernel_manager_call(
    unkernel_manager_handle_t* handle,
    const char*                method,
    const char*                params_json,
    char*                      error_buf,
    size_t                     error_buf_len
);

void unkernel_manager_destroy(unkernel_manager_handle_t* handle);

#ifdef __cplusplus
}
#endif

#endif // UNKERNEL_V8_HOST_H
