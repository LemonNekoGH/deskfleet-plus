// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Shared end-to-end verification and benchmark suite for DeskFleet Plus's unkernel v0.3.0
// runtime. Invoked from both `examples/bench_unkernel.rs` (macOS/host) and
// `UnkernelManager::call_json("runBenchmark", ...)` (physical iOS / Android devices).
use std::path::Path;

#[cfg(feature = "v8-runtime")]
use std::fs::{self, OpenOptions};
#[cfg(feature = "v8-runtime")]
use std::io::Write;
#[cfg(feature = "v8-runtime")]
use std::time::{Duration, Instant};

#[cfg(feature = "v8-runtime")]
use serde_json::{Value, json};

#[cfg(feature = "v8-runtime")]
use crate::commands::DISTRO_IMAGE_SHA256;
#[cfg(feature = "v8-runtime")]
use crate::exec_channel::ExecChannel;
#[cfg(feature = "v8-runtime")]
use crate::{HostMountConfig, SwapMode, UnkernelV8Vm, VmConfigOwned, VmHandle};

#[derive(Clone, Debug)]
pub struct BenchmarkOptions {
    pub memory_mib: u32,
    pub code_range_mib: u32,
    pub enable_trap_handler: bool,
    pub detach_jit_after_init: bool,
    pub host_platform: String,
    pub version_name: String,
    pub smp_counts: Vec<u32>,
}

impl Default for BenchmarkOptions {
    fn default() -> Self {
        Self {
            memory_mib: 512,
            code_range_mib: 192,
            enable_trap_handler: cfg!(target_os = "ios"),
            detach_jit_after_init: cfg!(target_os = "ios"),
            host_platform: std::env::consts::OS.to_string(),
            version_name: "bench".to_string(),
            smp_counts: vec![1, 2, 4],
        }
    }
}

#[cfg(not(feature = "v8-runtime"))]
pub fn run_benchmark_suite(
    _work_root: &Path,
    _kernel_wasm: &Path,
    _distro_erofs: &Path,
    _opts: &BenchmarkOptions,
    _report_path: Option<&Path>,
    _on_line: &dyn Fn(&str),
) -> Result<String, String> {
    Err("run_benchmark_suite requires the v8-runtime feature".into())
}

#[cfg(feature = "v8-runtime")]
fn boot_and_wait(
    cfg: VmConfigOwned,
    console_log: &Path,
) -> Result<(UnkernelV8Vm, ExecChannel, f64), String> {
    let t0 = Instant::now();
    let vm = UnkernelV8Vm::start(cfg, Some(console_log))?;
    let ch = ExecChannel::new();
    ch.wait_until_ready(&vm, Duration::from_secs(120), None, 0, &|_| {})?;
    let ready_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok((vm, ch, ready_ms))
}

#[cfg(feature = "v8-runtime")]
fn fetch_stats(vm: &UnkernelV8Vm) -> Value {
    let raw = vm
        .call_control("stats", r#"{"log":false}"#, Duration::from_secs(10))
        .unwrap_or_else(|e| json!({ "error": e }).to_string());
    serde_json::from_str(&raw).unwrap_or(Value::Null)
}

#[cfg(feature = "v8-runtime")]
pub fn run_benchmark_suite(
    work_root: &Path,
    kernel_wasm: &Path,
    distro_erofs: &Path,
    opts: &BenchmarkOptions,
    report_path: Option<&Path>,
    on_line: &dyn Fn(&str),
) -> Result<String, String> {
    if !kernel_wasm.is_file() || !distro_erofs.is_file() {
        return Err(format!(
            "Missing unkernel.wasm ({}) or debian.erofs ({})",
            kernel_wasm.display(),
            distro_erofs.display()
        ));
    }

    let work_dir = work_root.join("bench-run");
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).map_err(|e| format!("create bench work dir: {e}"))?;
    let shared_dir = work_dir.join("shared");
    fs::create_dir_all(&shared_dir).map_err(|e| format!("create bench shared dir: {e}"))?;
    let console_log = work_dir.join("console.log");

    if let Some(rp) = report_path {
        if let Some(parent) = rp.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(rp, "");
    }

    let mut report = String::new();
    let mut emit = |line: String| {
        report.push_str(&line);
        report.push('\n');
        if let Some(rp) = report_path
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(rp)
        {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
        on_line(&format!("{line}\n"));
    };

    let base_cfg = |name: &str, cpus: u32, swap_mode: SwapMode| -> VmConfigOwned {
        let data_disk = work_dir.join(format!("data-{name}.img"));
        VmConfigOwned {
            memory_mib: opts.memory_mib,
            code_range_mib: opts.code_range_mib,
            cpus,
            swap_mode,
            swap_size_mib: None,
            enable_trap_handler: opts.enable_trap_handler,
            detach_jit_after_init: opts.detach_jit_after_init,
            enable_network: false,
            enable_shm: true,
            kernel_wasm_path: kernel_wasm.to_string_lossy().into_owned(),
            distro_disk_path: Some(distro_erofs.to_string_lossy().into_owned()),
            distro_sha256: Some(DISTRO_IMAGE_SHA256.to_string()),
            data_disk_path: Some(data_disk.to_string_lossy().into_owned()),
            restore_snapshot_path: None,
            host_mounts: vec![HostMountConfig {
                guest_path: "/mnt/host".into(),
                host_path: shared_dir.to_string_lossy().into_owned(),
                read_only: false,
            }],
            host_platform: opts.host_platform.clone(),
            version_name: opts.version_name.clone(),
            disable_jit_tail: false,
        }
    };

    emit("============================================================".into());
    emit(format!(
        " DeskFleet Plus — unkernel v0.3.0 Real V8 Benchmark ({}, {} MiB RAM)",
        opts.host_platform, opts.memory_mib
    ));
    emit("============================================================".into());
    emit(String::new());

    // ---------------------------------------------------------------------
    // 1. Core Feature Verification & Swap Comparison (none vs zram vs zswap)
    // ---------------------------------------------------------------------
    emit(format!(
        "[1/3] Swap Comparison ({} MiB Guest RAM: none vs zram vs zswap)",
        opts.memory_mib
    ));
    let alloc_chunks = (opts.memory_mib / 8) + 6; // e.g. 560 MiB for 512 MiB RAM
    let alloc_mib = alloc_chunks * 8;
    let alloc_script = format!(
        "perl -e '\nmy @chunks;\nfor my $i (0..{}) {{\n  my $s = pack(\"C\", ($i * 37 + 1) & 0xff) x (8 * 1024 * 1024);\n  push @chunks, $s;\n}}\nprint \"ALLOC_OK \", (scalar(@chunks) * 8), \" MiB\\n\";\n'",
        alloc_chunks - 1
    );
    for (label, mode) in [
        ("none", SwapMode::None),
        ("zram", SwapMode::Zram),
        ("zswap", SwapMode::Zswap),
    ] {
        let cfg = base_cfg(label, 1, mode);
        let (vm, ch, boot_ms) = boot_and_wait(cfg, &console_log)?;
        let uname = ch.exec(&vm, "uname -r", Duration::from_secs(15))?;
        let swaps = ch.exec(&vm, "cat /proc/swaps", Duration::from_secs(15))?;
        let zswap_en = ch.exec(
            &vm,
            "cat /sys/module/zswap/parameters/enabled 2>/dev/null || echo N",
            Duration::from_secs(15),
        )?;

        let t_mem = Instant::now();
        let mem_res = ch.exec_raw(&vm, &alloc_script, Duration::from_secs(90))?;
        let mem_ms = t_mem.elapsed().as_secs_f64() * 1000.0;
        let swaps_summary = swaps.lines().skip(1).collect::<Vec<_>>().join(" | ");
        emit(format!(
            "  swap={label:<5} | boot={boot_ms:7.1} ms | kernel={} | zswap={} | swaps=[{}] | {alloc_mib}MiB_alloc: exit={} ({mem_ms:6.1} ms) {}",
            uname.trim(),
            zswap_en.trim(),
            if swaps_summary.is_empty() { "none" } else { &swaps_summary },
            mem_res.exit_code,
            mem_res.output.trim().lines().last().unwrap_or("")
        ));
        vm.stop();
    }

    // ---------------------------------------------------------------------
    // 2. High-level vsock, 9p Mounts, Host Commands, kwshm, and Snapshot/Restore
    // ---------------------------------------------------------------------
    emit(String::new());
    emit("[2/3] High-Level vsock, 9p Mount, Host Commands, kwshm & Snapshot/Restore".into());
    let snap_path = work_dir.join("vm.snap");
    let snap_cfg = base_cfg("features", 1, SwapMode::Zswap);
    let (vm, ch, cold_boot_ms) = boot_and_wait(snap_cfg.clone(), &console_log)?;

    // 2a. Host Commands (/run/kw/bin/df-host-*)
    let host_info = ch.exec(&vm, "df-host-info", Duration::from_secs(15))?;
    let t_cmd = Instant::now();
    for _ in 0..5 {
        let pong = ch.exec(&vm, "df-host-ping hello", Duration::from_secs(15))?;
        if pong.trim() != "pong hello" {
            return Err(format!("unexpected df-host-ping: {pong}"));
        }
    }
    let cmd_avg_ms = t_cmd.elapsed().as_secs_f64() * 1000.0 / 5.0;
    emit(format!("  Host Command df-host-info: {}", host_info.trim()));
    emit(format!(
        "  Host Command df-host-ping (via exec, 5x avg): {cmd_avg_ms:.1} ms"
    ));

    // 2b. High-level vsock direct TCP RPC vs shell+perl exec fork
    ch.exec(
        &vm,
        r#"nohup perl -MSocket -e '
socket(my $s, PF_INET, SOCK_STREAM, getprotobyname("tcp")) or die $!;
setsockopt($s, SOL_SOCKET, SO_REUSEADDR, 1);
bind($s, pack_sockaddr_in(18080, inet_aton("127.0.0.1"))) or die $!;
listen($s, 16) or die $!;
while (accept(my $c, $s)) {
  sysread($c, my $buf, 4096);
  syswrite($c, "OK:$buf");
  close($c);
}
' >/dev/null 2>&1 &
sleep 0.3"#,
        Duration::from_secs(20),
    )?;
    let rounds = 10;
    let t_exec_rpc = Instant::now();
    for _ in 0..rounds {
        let out = ch.exec(
            &vm,
            r#"perl -MSocket -e 'socket(my $s,PF_INET,SOCK_STREAM,getprotobyname("tcp")); connect($s,pack_sockaddr_in(18080,inet_aton("127.0.0.1"))); syswrite($s,"ping"); sysread($s,my $b,64); print "$b\n";'"#,
            Duration::from_secs(20),
        )?;
        if out.trim() != "OK:ping" {
            return Err(format!("exec RPC mismatch: {out}"));
        }
    }
    let exec_rpc_ms = t_exec_rpc.elapsed().as_secs_f64() * 1000.0 / rounds as f64;

    let t_direct_rpc = Instant::now();
    for _ in 0..rounds {
        let raw = vm.call_control(
            "guest_connect_rpc",
            r#"{"port":18080,"payload":"ping"}"#,
            Duration::from_secs(15),
        )?;
        let parsed: Value = serde_json::from_str(&raw).map_err(|e| format!("parse rpc: {e}"))?;
        if parsed["text"].as_str() != Some("OK:ping") {
            return Err(format!("direct vsock RPC mismatch: {raw}"));
        }
    }
    let direct_rpc_ms = t_direct_rpc.elapsed().as_secs_f64() * 1000.0 / rounds as f64;
    emit(format!(
        "  RPC latency ({rounds}x avg): shell+perl={exec_rpc_ms:.1} ms vs direct vsock connect={direct_rpc_ms:.2} ms ({:.1}x faster)",
        exec_rpc_ms / direct_rpc_ms.max(0.01)
    ));

    // 2c. 9p Host Mount (/mnt/host) vs base64-over-kwtty staging (1 MiB file)
    let payload_1m = vec![0x5Au8; 1024 * 1024];
    fs::write(shared_dir.join("bench-1m.bin"), &payload_1m)
        .map_err(|e| format!("write bench-1m.bin: {e}"))?;
    let t_9p_read = Instant::now();
    let sz_9p = ch.exec(&vm, "wc -c < /mnt/host/bench-1m.bin", Duration::from_secs(20))?;
    let ms_9p_read = t_9p_read.elapsed().as_secs_f64() * 1000.0;
    if sz_9p.trim() != "1048576" {
        return Err(format!("9p read size mismatch: {sz_9p}"));
    }

    let t_9p_write = Instant::now();
    ch.exec(
        &vm,
        "dd if=/dev/zero of=/mnt/host/guest-out.bin bs=65536 count=16 2>/dev/null",
        Duration::from_secs(20),
    )?;
    let ms_9p_write = t_9p_write.elapsed().as_secs_f64() * 1000.0;
    let out_len = fs::metadata(shared_dir.join("guest-out.bin"))
        .map_err(|e| format!("stat guest-out.bin: {e}"))?
        .len();
    if out_len != 1024 * 1024 {
        return Err(format!("9p write size mismatch: {out_len}"));
    }

    let b64_cmd = crate::commands::stage_guest_file_command("/tmp/staged-1m.bin", &payload_1m, 0o644);
    let t_b64 = Instant::now();
    ch.exec(&vm, &b64_cmd, Duration::from_secs(60))?;
    let ms_b64 = t_b64.elapsed().as_secs_f64() * 1000.0;
    emit(format!(
        "  1 MiB file transfer: 9p read={ms_9p_read:.1} ms, 9p write={ms_9p_write:.1} ms vs legacy base64-stage={ms_b64:.1} ms ({:.1}x faster)",
        ms_b64 / ms_9p_read.max(0.01)
    ));

    // 2d. Shared Memory (kwshm) end-to-end + throughput benchmark
    let shm_created: Value = serde_json::from_str(&vm.call_control(
        "shm_create",
        r#"{"name":"df_e2e","size":4096}"#,
        Duration::from_secs(15),
    )?)
    .map_err(|e| format!("parse shm_create: {e}"))?;
    let hid = shm_created["handleId"].as_u64().ok_or("missing handleId")?;
    vm.call_control(
        "shm_write",
        &json!({ "handleId": hid, "offset": 0, "text": "hello-from-host-kwshm" }).to_string(),
        Duration::from_secs(15),
    )?;
    let guest_shm = ch.exec(&vm, "head -c 21 /dev/shm/df_e2e", Duration::from_secs(15))?;
    if guest_shm != "hello-from-host-kwshm" {
        return Err(format!("kwshm mismatch: {guest_shm:?}"));
    }
    vm.call_control(
        "shm_close",
        &json!({ "handleId": hid }).to_string(),
        Duration::from_secs(15),
    )?;

    let shm_bench: Value = serde_json::from_str(&vm.call_control(
        "shm_bench",
        r#"{"sizeBytes":1048576,"rounds":20}"#,
        Duration::from_secs(45),
    )?)
    .map_err(|e| format!("parse shm_bench: {e}"))?;
    emit(format!(
        "  kwshm (20x 1 MiB, inPlace={}): write={} MiB/s ({} ms), zero-copy views={} MiB/s ({} ms), readSync={} MiB/s ({} ms)",
        shm_bench["inPlace"],
        shm_bench["writeMiBs"],
        shm_bench["writeMs"],
        shm_bench["readViewsMiBs"],
        shm_bench["readViewsMs"],
        shm_bench["readCopyMiBs"],
        shm_bench["readCopyMs"],
    ));

    // 2e. VM Snapshot save & restore benchmark
    ch.exec(&vm, "echo snap-survived-42 > /tmp/snap_marker", Duration::from_secs(15))?;
    let snap_meta: Value = serde_json::from_str(&vm.call_control(
        "snapshot",
        &json!({ "path": snap_path.to_string_lossy(), "stop": true, "dropCaches": true })
            .to_string(),
        Duration::from_secs(60),
    )?)
    .map_err(|e| format!("parse snapshot: {e}"))?;
    vm.stop();

    let mut restore_cfg = snap_cfg.clone();
    restore_cfg.restore_snapshot_path = Some(snap_path.to_string_lossy().into_owned());
    let (vm_restored, ch_restored, restore_ms) = boot_and_wait(restore_cfg, &console_log)?;
    let marker = ch_restored.exec(&vm_restored, "cat /tmp/snap_marker", Duration::from_secs(15))?;
    if marker.trim() != "snap-survived-42" {
        return Err(format!("snapshot marker mismatch: {marker:?}"));
    }
    let restored_stats = fetch_stats(&vm_restored);
    emit(format!(
        "  Snapshot: saved {:.1} MiB in {} ms | cold_boot={cold_boot_ms:.1} ms vs warm_restore={restore_ms:.1} ms ({:.2}x faster, restored={})",
        snap_meta["bytes"].as_f64().unwrap_or(0.0) / (1024.0 * 1024.0),
        snap_meta["elapsedMs"],
        cold_boot_ms / restore_ms.max(0.01),
        restored_stats["restored"],
    ));
    vm_restored.stop();

    // ---------------------------------------------------------------------
    // 3. Multi-Core SMP Scaling Benchmark (1 vs 2 vs 4 vCPUs + SMP snapshot)
    // ---------------------------------------------------------------------
    emit(String::new());
    emit(
        "[3/3] Multi-Core SMP Scaling (pure CPU + pipe workload + KWBLK_F_ANY_CPU disk scan + SMP snapshot)"
            .into(),
    );
    let mut cpu1_pure_ms = 0.0;
    let mut cpu1_pipe_ms = 0.0;
    for &cpus in &opts.smp_counts {
        let cfg = base_cfg(&format!("smp{cpus}"), cpus, SwapMode::Zswap);
        let (vm, ch, boot_ms) = boot_and_wait(cfg.clone(), &console_log)?;
        let nproc_cmd = format!(
            "for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do n=$(nproc); [ \"$n\" -ge {cpus} ] && break; sleep 0.1; done; nproc"
        );
        let nproc = ch.exec(&vm, &nproc_cmd, Duration::from_secs(20))?;

        let t_pure = Instant::now();
        ch.exec(
            &vm,
            r#"for i in 1 2 3 4; do
  perl -e 'my $s=1; for (1..600000) { $s = ($s * 1103515245 + 12345) & 0x7fffffff }' &
done
wait"#,
            Duration::from_secs(120),
        )?;
        let pure_ms = t_pure.elapsed().as_secs_f64() * 1000.0;
        if cpus == 1 || cpu1_pure_ms == 0.0 {
            cpu1_pure_ms = pure_ms;
        }

        let t_pipe = Instant::now();
        ch.exec(
            &vm,
            r#"for i in 1 2 3 4; do
  (dd if=/dev/zero bs=65536 count=256 2>/dev/null | gzip -c | sha256sum >/dev/null) &
done
wait"#,
            Duration::from_secs(120),
        )?;
        let pipe_ms = t_pipe.elapsed().as_secs_f64() * 1000.0;
        if cpus == 1 || cpu1_pipe_ms == 0.0 {
            cpu1_pipe_ms = pipe_ms;
        }

        let t_io = Instant::now();
        ch.exec(
            &vm,
            "find /usr/lib /usr/share -type f 2>/dev/null | head -n 400 | xargs -P 4 -n 50 cat >/dev/null 2>&1 || true",
            Duration::from_secs(90),
        )?;
        let io_ms = t_io.elapsed().as_secs_f64() * 1000.0;

        let stats = fetch_stats(&vm);
        let blk_reads = stats["block"]["reads"].as_u64().unwrap_or(0);
        let blk_direct = stats["block"]["direct"].as_u64().unwrap_or(0);
        let jit_compiled = stats["jit"]["compiled"].as_u64().unwrap_or(0);
        let jit_ms = stats["jit"]["compileMs"].as_f64().unwrap_or(0.0);
        emit(format!(
            "  cpus={cpus} (nproc={}) | boot={boot_ms:6.1} ms | 4x_pure_cpu={pure_ms:6.1} ms ({:.2}x) | 4x_pipe={pipe_ms:6.1} ms ({:.2}x) | ro_scan={io_ms:5.1} ms | blk(r={blk_reads}, direct={blk_direct}) | jit({jit_compiled}, {jit_ms:.0}ms)",
            nproc.trim(),
            cpu1_pure_ms / pure_ms.max(0.01),
            cpu1_pipe_ms / pipe_ms.max(0.01),
        ));

        if cpus == 2 {
            let smp_snap = work_dir.join("vm-smp2.snap");
            ch.exec(&vm, "echo smp-snap-ok > /tmp/smp_marker", Duration::from_secs(15))?;
            let meta: Value = serde_json::from_str(&vm.call_control(
                "snapshot",
                &json!({ "path": smp_snap.to_string_lossy(), "stop": true, "dropCaches": true })
                    .to_string(),
                Duration::from_secs(60),
            )?)
            .map_err(|e| format!("parse smp snapshot: {e}"))?;
            vm.stop();
            let mut restore_cfg = cfg.clone();
            restore_cfg.restore_snapshot_path = Some(smp_snap.to_string_lossy().into_owned());
            let (vm_r, ch_r, restore_ms) = boot_and_wait(restore_cfg, &console_log)?;
            let marker = ch_r.exec(&vm_r, "cat /tmp/smp_marker && nproc", Duration::from_secs(20))?;
            if !marker.contains("smp-snap-ok") {
                return Err(format!("SMP snapshot marker missing: {marker:?}"));
            }
            emit(format!(
                "  SMP(cpus=2) Snapshot: saved {:.1} MiB in {} ms | cold={boot_ms:.1} ms vs warm_restore={restore_ms:.1} ms ({:.2}x faster, post-restore={})",
                meta["bytes"].as_f64().unwrap_or(0.0) / (1024.0 * 1024.0),
                meta["elapsedMs"],
                boot_ms / restore_ms.max(0.01),
                marker.trim().replace('\n', "/"),
            ));
            vm_r.stop();
        } else {
            vm.stop();
        }
    }

    emit(String::new());
    emit("All end-to-end verifications and benchmarks completed successfully!".into());
    let _ = fs::remove_dir_all(&work_dir);
    Ok(report)
}
