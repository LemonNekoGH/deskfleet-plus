// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
#ifndef DESKFLEET_UNKERNEL_HOST_BRIDGE_H
#define DESKFLEET_UNKERNEL_HOST_BRIDGE_H

#include <stdbool.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

/// Returns true if the current process is allowed to map and execute JIT code
/// (CS_DEBUGGED or dynamic-codesigning on device, or always true on simulator).
bool unkernel_host_check_jit_enabled(void);

/// Returns true if a debugger is currently attached (P_TRACED, e.g. iOS 26+ StikJIT).
bool unkernel_host_is_traced(void);

/// Writes newline-separated unique non-loopback IPv4 DNS server strings from the iOS
/// system resolver into out_buf and returns the byte count written.
size_t unkernel_host_copy_ipv4_dns_servers(char* out_buf, size_t out_buf_len);

#ifdef __cplusplus
}
#endif

#endif
