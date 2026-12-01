// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
#include "UnkernelHostBridge.h"

#include <TargetConditionals.h>
#include <UnkernelV8Runtime/unkernel_v8_host.h>
#include <arpa/inet.h>
#include <netinet/in.h>
#include <resolv.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/sysctl.h>
#include <unistd.h>

// Darwin csops() status flags
#define DESKFLEET_CS_OPS_STATUS 0
#define DESKFLEET_CS_DYNAMIC_CODESIGNING 0x00000200U
#define DESKFLEET_CS_DEBUGGED 0x10000000U

extern int csops(pid_t pid, unsigned int ops, void* useraddr, size_t usersize);

static void set_error(char* buf, size_t len, const char* msg) {
    if (!buf || len == 0) {
        return;
    }
    snprintf(buf, len, "%s", msg ? msg : "unknown error");
}

bool unkernel_host_check_jit_enabled(void) {
#if TARGET_OS_SIMULATOR
    return true;
#else
    uint32_t flags = 0;
    if (csops(getpid(), DESKFLEET_CS_OPS_STATUS, &flags, sizeof(flags)) != 0) {
        return false;
    }
    return (flags & (DESKFLEET_CS_DEBUGGED | DESKFLEET_CS_DYNAMIC_CODESIGNING)) != 0;
#endif
}

bool unkernel_host_is_traced(void) {
    struct kinfo_proc info;
    size_t            info_size = sizeof(info);
    int               mib[4]    = {CTL_KERN, KERN_PROC, KERN_PROC_PID, getpid()};
    memset(&info, 0, sizeof(info));
    if (sysctl(mib, 4, &info, &info_size, NULL, 0) != 0) {
        return false;
    }
    return (info.kp_proc.p_flag & P_TRACED) != 0;
}

// ---------------------------------------------------------------------------
// unkernel-v8 VM wrapper
// ---------------------------------------------------------------------------

struct unkernel_host_vm {
    unkernel_v8_vm_t* inner;
};

unkernel_host_vm_t* unkernel_host_start(const unkernel_host_config_t* config, char* error_buf, size_t error_buf_len) {
    if (!config) {
        set_error(error_buf, error_buf_len, "unkernel-v8 config is NULL");
        return NULL;
    }
    if (!config->kernel_wasm_path || config->kernel_wasm_path[0] == '\0') {
        set_error(error_buf, error_buf_len, "unkernel.wasm path is required");
        return NULL;
    }
    if (config->enable_jit && !unkernel_host_check_jit_enabled()) {
        set_error(error_buf, error_buf_len, "JIT is not enabled for this process");
        return NULL;
    }

    uint32_t mem_mib = (uint32_t)(config->memory_bytes / (1024ULL * 1024ULL));
    if (mem_mib == 0) {
        mem_mib = 512;
    }
    uint32_t code_range_mib = (uint32_t)(config->code_range_bytes / (1024ULL * 1024ULL));
    if (code_range_mib == 0) {
        code_range_mib = 192;
    }

    unkernel_v8_config_t v8_cfg;
    memset(&v8_cfg, 0, sizeof(v8_cfg));
    v8_cfg.memory_mib            = mem_mib;
    v8_cfg.code_range_mib        = code_range_mib;
    v8_cfg.enable_trap_handler   = config->enable_trap_handler;
    v8_cfg.detach_jit_after_init = config->detach_jit_after_init;
    v8_cfg.enable_network        = config->enable_network;
    v8_cfg.kernel_wasm_path      = config->kernel_wasm_path;
    v8_cfg.distro_disk_path      = config->distro_disk_path;
    v8_cfg.data_disk_path        = config->data_disk_path;
    v8_cfg.console_log_path      = config->console_log_path;

    unkernel_v8_vm_t* inner = unkernel_v8_start(&v8_cfg, error_buf, error_buf_len);
    if (!inner) {
        return NULL;
    }

    unkernel_host_vm_t* vm = (unkernel_host_vm_t*)calloc(1, sizeof(unkernel_host_vm_t));
    if (!vm) {
        unkernel_v8_stop(inner);
        set_error(error_buf, error_buf_len, "Out of memory");
        return NULL;
    }
    vm->inner = inner;
    return vm;
}

bool unkernel_host_is_running(unkernel_host_vm_t* vm) {
    if (!vm || !vm->inner) {
        return false;
    }
    return unkernel_v8_is_running(vm->inner);
}

size_t unkernel_host_channel_write(unkernel_host_vm_t* vm, const uint8_t* data, size_t len) {
    if (!vm || !vm->inner || !data || len == 0) {
        return 0;
    }
    return unkernel_v8_channel_write(vm->inner, data, len);
}

int64_t unkernel_host_channel_read(unkernel_host_vm_t* vm, uint8_t* buf, size_t max_len, uint32_t timeout_ms) {
    if (!vm || !vm->inner || !buf || max_len == 0) {
        return -1;
    }
    return unkernel_v8_channel_read(vm->inner, buf, max_len, timeout_ms);
}

void unkernel_host_stop(unkernel_host_vm_t* vm) {
    if (!vm) {
        return;
    }
    if (vm->inner) {
        unkernel_v8_stop(vm->inner);
        vm->inner = NULL;
    }
    free(vm);
}

// ---------------------------------------------------------------------------
// iOS DNS resolver helper
// ---------------------------------------------------------------------------

size_t unkernel_host_copy_ipv4_dns_servers(char* out_buf, size_t out_buf_len) {
    if (!out_buf || out_buf_len == 0) {
        return 0;
    }
    out_buf[0] = '\0';

    struct __res_state state;
    memset(&state, 0, sizeof(state));
    if (res_ninit(&state) != 0) {
        return 0;
    }

    union res_sockaddr_union servers[10];
    memset(servers, 0, sizeof(servers));
    int count = res_getservers(&state, servers, 10);

    char   seen[10][INET_ADDRSTRLEN];
    size_t seen_count = 0;
    size_t written    = 0;

    for (int i = 0; i < count && i < 10; ++i) {
        if (servers[i].sin.sin_family != AF_INET) {
            continue;
        }
        uint32_t addr_host = ntohl(servers[i].sin.sin_addr.s_addr);
        uint8_t  first     = (uint8_t)((addr_host >> 24) & 0xFFU);
        uint8_t  second    = (uint8_t)((addr_host >> 16) & 0xFFU);
        if (first == 0 || first == 127 || (first == 169 && second == 254)) {
            continue;
        }

        char ip_str[INET_ADDRSTRLEN];
        if (!inet_ntop(AF_INET, &servers[i].sin.sin_addr, ip_str, sizeof(ip_str))) {
            continue;
        }

        bool duplicate = false;
        for (size_t j = 0; j < seen_count; ++j) {
            if (strcmp(seen[j], ip_str) == 0) {
                duplicate = true;
                break;
            }
        }
        if (duplicate || seen_count >= 10) {
            continue;
        }
        snprintf(seen[seen_count++], INET_ADDRSTRLEN, "%s", ip_str);

        size_t ip_len = strlen(ip_str);
        size_t needed = (written > 0 ? 1 : 0) + ip_len + 1;
        if (written + needed > out_buf_len) {
            break;
        }
        if (written > 0) {
            out_buf[written++] = '\n';
        }
        memcpy(out_buf + written, ip_str, ip_len);
        written += ip_len;
        out_buf[written] = '\0';
    }

    res_ndestroy(&state);
    return written;
}
