// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
#include "UnkernelHostBridge.h"

#include <TargetConditionals.h>
#include <arpa/inet.h>
#include <netinet/in.h>
#include <resolv.h>
#include <stdio.h>
#include <string.h>
#include <sys/sysctl.h>
#include <unistd.h>

// Darwin csops() status flags
#define DESKFLEET_CS_OPS_STATUS 0
#define DESKFLEET_CS_DYNAMIC_CODESIGNING 0x00000200U
#define DESKFLEET_CS_DEBUGGED 0x10000000U

extern int csops(pid_t pid, unsigned int ops, void* useraddr, size_t usersize);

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
