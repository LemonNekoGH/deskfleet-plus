// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Simulator stub for UnkernelV8Runtime.xcframework so iOS Simulator builds and
// macOS unit tests link without bundling the 165 MB iPhoneOS V8 TXM archive.
#include "include/unkernel_v8_host.h"

#include <stdio.h>

unkernel_v8_vm_t* unkernel_v8_start(
    const unkernel_v8_config_t* config,
    char*                       error_buf,
    size_t                      error_buf_len
) {
    (void)config;
    if (error_buf && error_buf_len > 0) {
        snprintf(error_buf, error_buf_len, "Embedded V8 unkernel runtime is only supported on physical iOS devices");
    }
    return NULL;
}

bool unkernel_v8_is_running(unkernel_v8_vm_t* vm) {
    (void)vm;
    return false;
}

size_t unkernel_v8_channel_write(unkernel_v8_vm_t* vm, const uint8_t* data, size_t len) {
    (void)vm;
    (void)data;
    (void)len;
    return 0;
}

int64_t unkernel_v8_channel_read(
    unkernel_v8_vm_t* vm,
    uint8_t*          buf,
    size_t            max_len,
    uint32_t          timeout_ms
) {
    (void)vm;
    (void)buf;
    (void)max_len;
    (void)timeout_ms;
    return -1;
}

void unkernel_v8_stop(unkernel_v8_vm_t* vm) {
    (void)vm;
}
