// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
#include "RvvmHostBridge.h"
#include "RvvmRamDonor.h"

#include <Arm64Emu/arm64emu_embed.h>
#include <TargetConditionals.h>
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <resolv.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/sysctl.h>
#include <unistd.h>
#include <zlib.h>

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

bool rvvm_host_check_jit_enabled(void) {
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

bool rvvm_host_is_traced(void) {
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
// Embedded arm64emu-system VM wrapper
// ---------------------------------------------------------------------------

struct rvvm_host_vm {
    arm64emu_vm_t* emu;
    int            host_fd; // Host end of AF_UNIX socketpair connected to guest /dev/hvc0
};

static void* arm64emu_donor_alloc_hook(size_t size) {
    return rvvm_ram_donor_alloc(size);
}

static bool arm64emu_donor_free_hook(void* ptr, size_t size) {
    return rvvm_ram_donor_free(ptr, size);
}

static void configure_socket_flags(int fd) {
    int fl = fcntl(fd, F_GETFL, 0);
    if (fl >= 0) {
        fcntl(fd, F_SETFL, fl | O_NONBLOCK);
    }
    fcntl(fd, F_SETFD, FD_CLOEXEC);
#ifdef SO_NOSIGPIPE
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
#endif
}

rvvm_host_vm_t* rvvm_host_start(const rvvm_host_config_t* config, char* error_buf, size_t error_buf_len) {
    if (!config) {
        set_error(error_buf, error_buf_len, "VM config is NULL");
        return NULL;
    }
    if (!config->kernel_path || config->kernel_path[0] == '\0') {
        set_error(error_buf, error_buf_len, "ARM64 Linux kernel Image path is required");
        return NULL;
    }
    if (config->enable_jit && !rvvm_host_check_jit_enabled()) {
        set_error(error_buf, error_buf_len, "JIT is not enabled for this process");
        return NULL;
    }

    int sv[2] = {-1, -1};
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) {
        set_error(error_buf, error_buf_len, "Failed to create virtio-console exec socketpair");
        return NULL;
    }
    configure_socket_flags(sv[0]);
    configure_socket_flags(sv[1]);

    arm64emu_set_ram_allocator(arm64emu_donor_alloc_hook, arm64emu_donor_free_hook);

    arm64emu_vm_config_t emu_cfg;
    memset(&emu_cfg, 0, sizeof(emu_cfg));
    emu_cfg.memory_bytes     = config->memory_bytes ? config->memory_bytes : (512ULL << 20);
    emu_cfg.jit_cache_bytes  = config->jit_cache_bytes ? config->jit_cache_bytes : (32ULL << 20);
    emu_cfg.enable_jit       = config->enable_jit;
    emu_cfg.enable_network   = config->enable_network;
    emu_cfg.kernel_path      = config->kernel_path;
    emu_cfg.initrd_path      = config->initrd_path;
    emu_cfg.cmdline          = config->cmdline;
    emu_cfg.root_disk_path   = config->root_disk_path;
    emu_cfg.seed_disk_path   = config->seed_disk_path;
    emu_cfg.console_log_path = config->console_log_path;
    emu_cfg.exec_channel_fd  = sv[1];

    arm64emu_vm_t* emu = arm64emu_vm_start(&emu_cfg, error_buf, error_buf_len);
    if (!emu) {
        // arm64emu_vm_start closes exec_channel_fd on failure; close host end here.
        close(sv[0]);
        return NULL;
    }

    rvvm_host_vm_t* vm = (rvvm_host_vm_t*)calloc(1, sizeof(*vm));
    if (!vm) {
        arm64emu_vm_stop(emu);
        close(sv[0]);
        set_error(error_buf, error_buf_len, "Out of memory");
        return NULL;
    }
    vm->emu     = emu;
    vm->host_fd = sv[0];
    return vm;
}

bool rvvm_host_is_running(rvvm_host_vm_t* vm) {
    if (!vm || !vm->emu) {
        return false;
    }
    return arm64emu_vm_is_running(vm->emu);
}

size_t rvvm_host_channel_write(rvvm_host_vm_t* vm, const uint8_t* data, size_t len) {
    if (!vm || vm->host_fd < 0 || !data || len == 0) {
        return 0;
    }
    ssize_t n;
    do {
        n = write(vm->host_fd, data, len);
    } while (n < 0 && errno == EINTR);
    if (n <= 0) {
        return 0;
    }
    return (size_t)n;
}

int64_t rvvm_host_channel_read(rvvm_host_vm_t* vm, uint8_t* buf, size_t max_len, uint32_t timeout_ms) {
    if (!vm || vm->host_fd < 0 || !buf || max_len == 0) {
        return -1;
    }
    struct pollfd pfd;
    pfd.fd      = vm->host_fd;
    pfd.events  = POLLIN;
    pfd.revents = 0;

    int rc;
    do {
        rc = poll(&pfd, 1, (int)timeout_ms);
    } while (rc < 0 && errno == EINTR);

    if (rc < 0) {
        return -1;
    }
    if (rc == 0) {
        return arm64emu_vm_is_running(vm->emu) ? 0 : -1;
    }

    ssize_t n;
    do {
        n = read(vm->host_fd, buf, max_len);
    } while (n < 0 && errno == EINTR);

    if (n > 0) {
        return (int64_t)n;
    }
    if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
        return arm64emu_vm_is_running(vm->emu) ? 0 : -1;
    }
    return -1;
}

void rvvm_host_stop(rvvm_host_vm_t* vm) {
    if (!vm) {
        return;
    }
    if (vm->emu) {
        arm64emu_vm_stop(vm->emu);
        vm->emu = NULL;
    }
    if (vm->host_fd >= 0) {
        close(vm->host_fd);
        vm->host_fd = -1;
    }
    free(vm);
}

// ---------------------------------------------------------------------------
// Sparse gzip decompression + host DNS helpers
// ---------------------------------------------------------------------------

static bool buffer_is_all_zero(const uint8_t* buf, size_t len) {
    for (size_t i = 0; i < len; ++i) {
        if (buf[i] != 0) {
            return false;
        }
    }
    return true;
}

bool rvvm_host_gunzip_file_with_progress(
    const char*             src_gz_path,
    const char*             dst_raw_path,
    rvvm_host_progress_cb_t progress_cb,
    void*                   progress_ctx,
    char*                   error_buf,
    size_t                  error_buf_len
) {
    if (!src_gz_path || !dst_raw_path) {
        set_error(error_buf, error_buf_len, "Invalid gunzip file paths");
        return false;
    }

    struct stat src_stat;
    uint64_t    compressed_total = 0;
    if (stat(src_gz_path, &src_stat) == 0 && src_stat.st_size > 0) {
        compressed_total = (uint64_t)src_stat.st_size;
    }

    gzFile gz = gzopen(src_gz_path, "rb");
    if (!gz) {
        set_error(error_buf, error_buf_len, "Failed to open gzip guest image");
        return false;
    }
    gzbuffer(gz, 256 * 1024);

    int out_fd = open(dst_raw_path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (out_fd < 0) {
        gzclose(gz);
        set_error(error_buf, error_buf_len, "Failed to create destination guest disk image");
        return false;
    }

    const size_t chunk_size = 256 * 1024;
    uint8_t*     buf        = (uint8_t*)malloc(chunk_size);
    if (!buf) {
        close(out_fd);
        gzclose(gz);
        set_error(error_buf, error_buf_len, "Out of memory allocating gunzip buffer");
        return false;
    }

    off_t    total_written = 0;
    uint64_t last_reported = 0;
    uint64_t final_done    = 0;
    bool     ok            = true;
    while (true) {
        int n = gzread(gz, buf, (unsigned int)chunk_size);
        if (n < 0) {
            int         zerr = 0;
            const char* zmsg = gzerror(gz, &zerr);
            set_error(error_buf, error_buf_len, zmsg ? zmsg : "zlib read error");
            ok = false;
            break;
        }
        if (n == 0) {
            break;
        }
        // Preserve APFS sparse holes for all-zero blocks to keep guest image footprint small.
        if (buffer_is_all_zero(buf, (size_t)n)) {
            if (lseek(out_fd, (off_t)n, SEEK_CUR) < 0) {
                set_error(error_buf, error_buf_len, "Failed to seek sparse hole in guest disk image");
                ok = false;
                break;
            }
        } else {
            size_t offset = 0;
            while (offset < (size_t)n) {
                ssize_t w = write(out_fd, buf + offset, (size_t)n - offset);
                if (w <= 0) {
                    set_error(error_buf, error_buf_len, "Failed writing guest disk image");
                    ok = false;
                    break;
                }
                offset += (size_t)w;
            }
            if (!ok) {
                break;
            }
        }
        total_written += (off_t)n;
        if (progress_cb) {
            z_off_t  gz_pos = gzoffset(gz);
            uint64_t done   = gz_pos > 0 ? (uint64_t)gz_pos : 0;
            if (done > final_done) {
                final_done = done;
            }
            if (done - last_reported >= (2ULL << 20)) {
                last_reported = done;
                progress_cb(done, compressed_total, progress_ctx);
            }
        }
    }

    if (ok && progress_cb) {
        z_off_t gz_pos = gzoffset(gz);
        if (gz_pos > 0 && (uint64_t)gz_pos > final_done) {
            final_done = (uint64_t)gz_pos;
        }
        if (compressed_total > 0) {
            final_done = compressed_total;
        }
    }

    if (ok && ftruncate(out_fd, total_written) != 0) {
        set_error(error_buf, error_buf_len, "Failed finalizing guest disk image size");
        ok = false;
    }

    free(buf);
    close(out_fd);
    int close_rc = gzclose(gz);
    if (ok && close_rc != Z_OK) {
        set_error(error_buf, error_buf_len, "gzip stream integrity check failed");
        ok = false;
    }
    if (ok && progress_cb) {
        progress_cb(final_done, compressed_total, progress_ctx);
    }
    return ok;
}

bool rvvm_host_gunzip_file(const char* src_gz_path, const char* dst_raw_path, char* error_buf, size_t error_buf_len) {
    return rvvm_host_gunzip_file_with_progress(src_gz_path, dst_raw_path, NULL, NULL, error_buf, error_buf_len);
}

size_t rvvm_host_copy_ipv4_dns_servers(char* out_buf, size_t out_buf_len) {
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
