// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Unified embedded unkernel + V8 Linux daemon manager shared by Android and iOS.
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::commands::{
    self, DAEMON_RELEASE_ASSET, DATA_DISK_FILENAME, DEFAULT_UNKERNEL_RELEASE_BASE,
    DISTRO_IMAGE_ASSET, DISTRO_IMAGE_SHA256, KERNEL_WASM_ASSET, KERNEL_WASM_SHA256,
};
use crate::downloader::{self, AssetLogger, AssetSpec};
use crate::exec_channel::{ExecChannel, ExecOutcome, file_size};
pub use crate::host_bridge::{HostHooks, HostNetworkInfo, JsonHostBridge, ManagerConfig, StagedGuestFile};
use crate::lifecycle::{BackgroundMode, DaemonLifecycleStatus, LocalDaemonLifecycle};
use crate::{HostMountConfig, SwapMode, VmBackend, VmConfigOwned, VmHandle};

const STATUS_CACHE_TTL: Duration = Duration::from_secs(3);
const SNAPSHOT_FILENAME: &str = "vm.snap";
const SHARED_DIR_NAME: &str = "shared";

struct VmSlot {
    handle: Option<Arc<dyn VmHandle>>,
    guest_network_configured: bool,
    cached_status: Option<(Instant, String)>,
}

pub struct UnkernelManager {
    config: ManagerConfig,
    hooks: Arc<dyn HostHooks>,
    backend: Arc<dyn VmBackend>,
    lifecycle: LocalDaemonLifecycle,
    lifecycle_op_lock: Mutex<()>,
    status_query_lock: Mutex<()>,
    capability_refresh_in_flight: AtomicBool,
    vm_slot: Mutex<VmSlot>,
    exec_channel: ExecChannel,
}

struct ManagerAssetLogger<'a>(&'a UnkernelManager);

impl AssetLogger for ManagerAssetLogger<'_> {
    fn step(&self, text: &str) { self.0.emit_step(text); }
    fn success(&self, text: &str) { self.0.emit_success(text); }
    fn error(&self, text: &str) { self.0.emit_error(text); }
    fn raw(&self, text: &str) { self.0.append_and_emit_log(text); }
}

impl UnkernelManager {
    pub fn new(
        config: ManagerConfig,
        hooks: Arc<dyn HostHooks>,
        backend: Arc<dyn VmBackend>,
    ) -> Arc<Self> {
        let vm_dir_check = config.vm_dir.clone();
        let hooks_for_check = Arc::clone(&hooks);
        let hooks_for_state = Arc::clone(&hooks);
        let lifecycle = LocalDaemonLifecycle::new(
            config.vm_dir.clone(),
            config.initial_enabled_override,
            Box::new(move || {
                hooks_for_check.has_external_existing_setup()
                    || vm_dir_check.join(KERNEL_WASM_ASSET).is_file()
                    || vm_dir_check.join(DISTRO_IMAGE_ASSET).is_file()
                    || vm_dir_check.join(DATA_DISK_FILENAME).is_file()
            }),
            Box::new(move |snap| hooks_for_state.on_state_changed(&snap.to_json_string())),
        );
        Arc::new(Self {
            config,
            hooks,
            backend,
            lifecycle,
            lifecycle_op_lock: Mutex::new(()),
            status_query_lock: Mutex::new(()),
            capability_refresh_in_flight: AtomicBool::new(false),
            vm_slot: Mutex::new(VmSlot {
                handle: None,
                guest_network_configured: false,
                cached_status: None,
            }),
            exec_channel: ExecChannel::new(),
        })
    }

    /// Single JSON RPC entry point shared by both iOS C FFI and Android JNI.
    pub fn call_json(self: &Arc<Self>, method: &str, params_json: &str) -> Result<String, String> {
        let params: Value = if params_json.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(params_json)
                .map_err(|e| format!("invalid params JSON for {method}: {e}"))?
        };
        let req_str = |key: &str| -> Result<&str, String> {
            params
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("missing required parameter '{key}'"))
        };

        match method {
            "isRunning" => Ok(json!({ "running": self.is_vm_running() }).to_string()),
            "isIsolateInitialized" => {
                Ok(json!({ "initialized": self.backend.is_isolate_initialized() }).to_string())
            }
            "state" => Ok(self.state_json()),
            "recentLogs" => Ok(json!({ "logs": self.recent_logs() }).to_string()),
            "autoStart" => {
                self.auto_start_if_enabled();
                Ok("{}".into())
            }
            "setEnabled" => Ok(self.set_enabled(params["enabled"].as_bool().unwrap_or(false))),
            "setBackgroundMode" => {
                let raw = req_str("mode")?;
                let mode = BackgroundMode::parse(raw)
                    .ok_or_else(|| format!("invalid background mode: {raw}"))?;
                Ok(self.set_background_mode(mode))
            }
            "onBackground" => {
                self.on_app_background_async();
                Ok(self.state_json())
            }
            "onForeground" => {
                self.on_app_foreground_async();
                Ok(self.state_json())
            }
            "onMemoryWarning" => {
                self.on_memory_warning_async();
                Ok(self.state_json())
            }
            "saveSnapshot" => {
                let stop = params["stop"].as_bool().unwrap_or(false);
                self.save_snapshot_json(stop)
            }
            "runtimeStats" => self.runtime_stats_json(params["log"].as_bool().unwrap_or(true)),
            "runBenchmark" => self.run_benchmark_json(params_json),
            "guestConnect" => self.call_vm_control("guest_connect_rpc", params_json, Duration::from_secs(30)),
            "guestFetch" => self.call_vm_control("guest_fetch", params_json, Duration::from_secs(30)),
            "shmCreate" => self.call_vm_control("shm_create", params_json, Duration::from_secs(15)),
            "shmOpen" => self.call_vm_control("shm_open", params_json, Duration::from_secs(15)),
            "shmWrite" => self.call_vm_control("shm_write", params_json, Duration::from_secs(15)),
            "shmRead" => self.call_vm_control("shm_read", params_json, Duration::from_secs(15)),
            "shmClose" => self.call_vm_control("shm_close", params_json, Duration::from_secs(15)),
            "shmBench" => self.call_vm_control("shm_bench", params_json, Duration::from_secs(60)),
            "mountHost" => self.call_vm_control("mount_host", params_json, Duration::from_secs(30)),
            "start" => Ok(self.start(params["interactive"].as_bool().unwrap_or(false))),
            "stop" => {
                self.stop();
                Ok("{}".into())
            }
            "status" => Ok(self.status_json()),
            "prepareEnrollment" => {
                self.prepare_enrollment_json(req_str("serverUrl")?, req_str("teamId")?)
            }
            "enroll" => {
                let creds = commands::credentials_json(
                    req_str("machineId")?,
                    req_str("teamId")?,
                    req_str("token")?,
                    req_str("originId")?,
                );
                self.enroll_json(req_str("serverUrl")?, &creds)
            }
            "settings" => {
                let args: Vec<String> = params
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                self.settings_json(&args)
            }
            "execGuest" => {
                let timeout = params["timeoutSecs"].as_u64().unwrap_or(30).max(1);
                let out = self.exec_guest_raw(req_str("command")?, timeout)?;
                Ok(json!({ "exitCode": out.exit_code, "output": out.output }).to_string())
            }
            "refreshCapabilities" => {
                self.refresh_capabilities_async();
                Ok("{}".into())
            }
            _ => Err(format!("unknown unkernel manager method: {method}")),
        }
    }

    // --- Logging helpers ---

    fn append_and_emit_log(&self, text: &str) {
        self.lifecycle.append_log(text);
        self.hooks.on_log(text);
    }
    fn emit_step(&self, text: &str) { self.append_and_emit_log(&format!("\x1b[1;36m==> {text}\x1b[0m\n")); }
    fn emit_info(&self, text: &str) { self.append_and_emit_log(&format!("  {text}\n")); }
    fn emit_success(&self, text: &str) { self.append_and_emit_log(&format!("\x1b[1;32m✓ {text}\x1b[0m\n")); }
    fn emit_error(&self, text: &str) { self.append_and_emit_log(&format!("\x1b[1;31m✗ {text}\x1b[0m\n")); }

    // --- Lifecycle control ---

    pub fn state_json(&self) -> String { self.lifecycle.snapshot().to_json_string() }
    pub fn recent_logs(&self) -> String { self.lifecycle.recent_logs() }

    pub fn is_vm_running(&self) -> bool {
        self.current_vm().is_some_and(|vm| vm.is_running())
    }

    pub fn auto_start_if_enabled(self: &Arc<Self>) {
        if !self.lifecycle.is_enabled() {
            return;
        }
        let me = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("deskfleet-unkernel-autostart".into())
            .spawn(move || {
                let _guard = me.lifecycle_op_lock.lock().unwrap_or_else(|e| e.into_inner());
                if me.lifecycle.is_enabled()
                    && me.lifecycle.snapshot().status == DaemonLifecycleStatus::Stopped
                {
                    let _ = me.ensure_started_locked(false);
                }
            });
    }

    pub fn set_enabled(&self, enabled: bool) -> String {
        let _guard = self.lifecycle_op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.lifecycle.set_enabled(enabled);
        if enabled {
            let _ = self.ensure_started_locked(true);
            return self.lifecycle.snapshot().to_json_string();
        }
        self.stop_locked().to_json_string()
    }

    pub fn set_background_mode(&self, mode: BackgroundMode) -> String {
        self.lifecycle.set_background_mode(mode).to_json_string()
    }

    pub fn on_app_background_async(self: &Arc<Self>) {
        if !self.is_vm_running() || !self.snapshots_enabled() {
            return;
        }
        let mode = self.lifecycle.background_mode();
        let me = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("deskfleet-unkernel-bg".into())
            .spawn(move || {
                let _guard = me.lifecycle_op_lock.lock().unwrap_or_else(|e| e.into_inner());
                if !me.is_vm_running() {
                    return;
                }
                match mode {
                    BackgroundMode::KeepOnline => {
                        me.emit_info("App entered background (keep_online): taking warm snapshot...");
                        if let Err(err) = me.save_snapshot_locked(false) {
                            me.emit_info(&format!("Warm background snapshot skipped: {err}"));
                        }
                    }
                    BackgroundMode::SuspendOnBackground => {
                        me.emit_step("App entered background (suspend_on_background): snapshotting and suspending VM...");
                        let _ = me.lifecycle.transition(DaemonLifecycleStatus::Stopping, None);
                        if let Err(err) = me.save_snapshot_locked(true) {
                            me.emit_info(&format!("Suspend snapshot failed ({err}); stopping VM cleanly."));
                        }
                        me.stop_vm();
                        let _ = me.lifecycle.transition(DaemonLifecycleStatus::Stopped, None);
                    }
                }
            });
    }

    pub fn on_app_foreground_async(self: &Arc<Self>) {
        if !self.lifecycle.is_enabled() || self.is_vm_running() {
            return;
        }
        let me = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("deskfleet-unkernel-fg".into())
            .spawn(move || {
                let _guard = me.lifecycle_op_lock.lock().unwrap_or_else(|e| e.into_inner());
                if me.lifecycle.is_enabled()
                    && !me.is_vm_running()
                    && me.lifecycle.snapshot().status == DaemonLifecycleStatus::Stopped
                {
                    let _ = me.ensure_started_locked(false);
                }
            });
    }

    pub fn on_memory_warning_async(self: &Arc<Self>) {
        if !self.is_vm_running() || !self.snapshots_enabled() {
            return;
        }
        let me = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("deskfleet-unkernel-memwarn".into())
            .spawn(move || {
                let _guard = me.lifecycle_op_lock.lock().unwrap_or_else(|e| e.into_inner());
                if !me.is_vm_running() {
                    return;
                }
                me.emit_step("OS memory pressure warning: saving snapshot and suspending VM...");
                let _ = me.lifecycle.transition(DaemonLifecycleStatus::Stopping, None);
                let _ = me.save_snapshot_locked(true);
                me.stop_vm();
                let _ = me.lifecycle.transition(DaemonLifecycleStatus::Stopped, None);
            });
    }

    pub fn save_snapshot_json(&self, stop: bool) -> Result<String, String> {
        let _guard = self.lifecycle_op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_vm_running() {
            return Err("Embedded Linux guest is not running".into());
        }
        let res = self.save_snapshot_locked(stop)?;
        if stop {
            self.stop_vm();
            let _ = self.lifecycle.transition(DaemonLifecycleStatus::Stopped, None);
        }
        Ok(res)
    }

    pub fn runtime_stats_json(&self, log: bool) -> Result<String, String> {
        let params = json!({ "log": log, "tag": "rpc" }).to_string();
        self.call_vm_control("stats", &params, Duration::from_secs(10))
    }

    pub fn run_benchmark_json(&self, params_json: &str) -> Result<String, String> {
        let _guard = self.lifecycle_op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let params: Value = serde_json::from_str(params_json).unwrap_or(Value::Null);
        let report_path = params["reportPath"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.config.vm_dir.join("benchmark-report.txt"));

        if self.is_vm_running() {
            self.stop_vm();
        }
        self.hooks.before_vm_start(true)?;

        fs::create_dir_all(&self.config.vm_dir)
            .map_err(|e| format!("create vm dir {}: {e}", self.config.vm_dir.display()))?;
        let proxy_url = self.hooks.resolve_host_network().primary_proxy_url();
        let kernel_wasm_path = self.resolve_guest_asset(
            KERNEL_WASM_ASSET,
            "ARM64 Linux kernel (unkernel.wasm)",
            KERNEL_WASM_SHA256,
            1_000_000,
            proxy_url.as_deref(),
        )?;
        let distro_disk_path = self.resolve_guest_asset(
            DISTRO_IMAGE_ASSET,
            "Debian 13 arm64 rootfs (debian.erofs)",
            DISTRO_IMAGE_SHA256,
            10_000_000,
            proxy_url.as_deref(),
        )?;

        let smp_counts: Vec<u32> = params["smpCounts"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_u64().map(|n| (n as u32).clamp(1, 8)))
                    .collect()
            })
            .filter(|v: &Vec<u32>| !v.is_empty())
            .unwrap_or_else(|| vec![1, 2, 4]);

        let opts = crate::benchmark::BenchmarkOptions {
            memory_mib: params["memoryMiB"].as_u64().map(|n| n as u32).unwrap_or(512),
            code_range_mib: commands::recommended_code_range_mib(self.config.physical_memory_bytes),
            enable_trap_handler: self.config.enable_trap_handler,
            detach_jit_after_init: self.config.detach_jit_after_init,
            host_platform: std::env::consts::OS.to_string(),
            version_name: self.config.version_name.clone(),
            smp_counts,
        };

        let report = crate::benchmark::run_benchmark_suite(
            &self.config.vm_dir,
            &kernel_wasm_path,
            &distro_disk_path,
            &opts,
            Some(&report_path),
            &|line| self.append_and_emit_log(line),
        )?;
        Ok(json!({
            "reportPath": report_path.to_string_lossy(),
            "report": report,
        })
        .to_string())
    }

    fn call_vm_control(
        &self,
        method: &str,
        params_json: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        let vm = self
            .current_vm()
            .ok_or_else(|| "Embedded Linux guest is not running".to_string())?;
        vm.call_control(method, params_json, timeout)
    }

    fn snapshots_enabled(&self) -> bool {
        self.config.enable_snapshots.unwrap_or(true)
    }

    fn snapshot_file_path(&self) -> PathBuf {
        self.config.vm_dir.join(SNAPSHOT_FILENAME)
    }

    fn save_snapshot_locked(&self, stop: bool) -> Result<String, String> {
        let vm = self
            .current_vm()
            .ok_or_else(|| "Embedded Linux guest is not running".to_string())?;
        let snap_path = self.snapshot_file_path();
        let params = json!({
            "path": snap_path.to_string_lossy(),
            "stop": stop,
            "dropCaches": stop,
        })
        .to_string();
        vm.call_control("snapshot", &params, Duration::from_secs(45))
    }

    pub fn start(&self, interactive: bool) -> String {
        let _guard = self.lifecycle_op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if interactive && !self.lifecycle.is_enabled() {
            let _ = self.lifecycle.set_enabled(true);
        }
        let _ = self.ensure_started_locked(interactive);
        self.lifecycle.snapshot().to_json_string()
    }

    pub fn stop(&self) {
        let _guard = self.lifecycle_op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.stop_locked();
    }

    fn stop_locked(&self) -> crate::lifecycle::LifecycleSnapshot {
        let _ = self.lifecycle.transition(DaemonLifecycleStatus::Stopping, None);
        self.stop_vm();
        self.lifecycle.transition(DaemonLifecycleStatus::Stopped, None)
    }

    fn ensure_started(&self, interactive: bool) -> Result<(), String> {
        let _guard = self.lifecycle_op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if interactive && !self.lifecycle.is_enabled() {
            let _ = self.lifecycle.set_enabled(true);
        }
        self.ensure_started_locked(interactive)
    }

    fn ensure_started_locked(&self, interactive: bool) -> Result<(), String> {
        if self.is_vm_running() && self.is_guest_daemon_ready() {
            let _ = self.lifecycle.transition(DaemonLifecycleStatus::Running, None);
            return Ok(());
        }
        self.lifecycle.reset_log_buffer();
        let _ = self.lifecycle.transition(DaemonLifecycleStatus::Starting, None);
        match self.ensure_running_and_provisioned(interactive) {
            Ok(()) => {
                let _ = self.lifecycle.transition(DaemonLifecycleStatus::Running, None);
                Ok(())
            }
            Err(err) => {
                let _ = self.lifecycle.transition(DaemonLifecycleStatus::Error, Some(err.clone()));
                Err(err)
            }
        }
    }

    // --- Bridge operations ---

    pub fn status_json(&self) -> String {
        if self.is_vm_running()
            && let Some(status) = self.query_daemon_status_cached(STATUS_CACHE_TTL)
        {
            return status;
        }
        json!({ "machineName": self.config.fallback_machine_name, "registrations": [] }).to_string()
    }

    fn invalidate_status_cache(&self) {
        self.vm_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cached_status = None;
    }

    fn query_daemon_status_cached(&self, ttl: Duration) -> Option<String> {
        let _query_guard = self.status_query_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !ttl.is_zero()
            && let Some((at, ref cached)) = self
                .vm_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cached_status
            && at.elapsed() < ttl
        {
            return Some(cached.clone());
        }
        let out = self
            .exec_in_guest(&commands::status_command(), Duration::from_secs(90))
            .ok()?;
        let val = commands::extract_json_object(&out).ok()?;
        val.get("registrations")?;
        let serialized = val.to_string();
        let mut slot = self.vm_slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.handle.is_some() {
            slot.cached_status = Some((Instant::now(), serialized.clone()));
        }
        Some(serialized)
    }

    pub fn prepare_enrollment_json(&self, server_url: &str, team_id: &str) -> Result<String, String> {
        self.ensure_started(true)?;
        self.emit_step(&format!("Preparing machine identity for {server_url}..."));
        let cmd = commands::prepare_enrollment_command(server_url, team_id);
        let output = self.exec_in_guest(&cmd, Duration::from_secs(120))?;
        self.invalidate_status_cache();
        self.emit_success("Machine identity prepared.");
        Ok(commands::extract_json_object(&output)?.to_string())
    }

    pub fn enroll_json(&self, server_url: &str, credentials_json: &str) -> Result<String, String> {
        self.ensure_started(true)?;
        self.emit_step("Saving machine credentials into local daemon...");
        let proxy = self.hooks.resolve_host_network().proxy_config();
        let cmd = commands::enroll_command(server_url, credentials_json);
        let output = match self.exec_in_guest(&cmd, Duration::from_secs(120)) {
            Ok(out) => out,
            Err(err) => {
                self.emit_step("Collecting guest network diagnostics...");
                if let Ok(diag) = self.exec_in_guest(
                    &commands::network_diagnostic_command(server_url, proxy.as_ref()),
                    Duration::from_secs(25),
                ) {
                    let trimmed = diag.trim_matches(['\r', '\n']);
                    if !trimmed.is_empty() {
                        self.append_and_emit_log(&format!("{trimmed}\n"));
                    }
                    if let Some(probe_err) = commands::extract_probe_error(trimmed) {
                        return Err(format!("{err} ({probe_err})"));
                    }
                }
                return Err(err);
            }
        };

        let enrolled = commands::extract_json_object(&output)?;
        self.invalidate_status_cache();
        self.emit_success("Local daemon enrolled.");
        let extra_env = self.hooks.extra_daemon_env();
        self.exec_in_guest(
            &commands::ensure_daemon_running_command(proxy.as_ref(), &extra_env),
            Duration::from_secs(20),
        )?;
        let _ = self.exec_in_guest("sync >/dev/null 2>&1 || true", Duration::from_secs(10));
        let _ = self.lifecycle.set_enabled(true);
        let _ = self.lifecycle.transition(DaemonLifecycleStatus::Running, None);
        Ok(enrolled.to_string())
    }

    pub fn settings_json(&self, args: &[String]) -> Result<String, String> {
        if !self.is_vm_running() {
            return Err("Embedded Linux daemon is not running".into());
        }
        crate::guest_settings::execute_settings_args(args, |script| {
            self.exec_in_guest(script, Duration::from_secs(15))
        })
    }

    pub fn exec_guest_raw(&self, command: &str, timeout_secs: u64) -> Result<ExecOutcome, String> {
        let vm = self.current_vm().ok_or_else(|| "Embedded Linux guest is not running".to_string())?;
        self.exec_channel.exec_raw(vm.as_ref(), command, Duration::from_secs(timeout_secs.max(1)))
    }

    pub fn refresh_capabilities_async(self: &Arc<Self>) {
        if !self.is_vm_running() {
            return;
        }
        if self
            .capability_refresh_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let me = Arc::clone(self);
        if thread::Builder::new()
            .name("deskfleet-unkernel-refresh".into())
            .spawn(move || {
                if me.is_vm_running() {
                    let _ = me.exec_in_guest(
                        &commands::refresh_capabilities_command(),
                        Duration::from_secs(15),
                    );
                }
                me.capability_refresh_in_flight
                    .store(false, Ordering::Release);
            })
            .is_err()
        {
            self.capability_refresh_in_flight
                .store(false, Ordering::Release);
        }
    }

    // --- Internal VM & guest daemon orchestration ---

    fn current_vm(&self) -> Option<Arc<dyn VmHandle>> {
        self.vm_slot.lock().unwrap_or_else(|e| e.into_inner()).handle.clone()
    }

    fn stop_vm(&self) {
        let handle = {
            let mut slot = self.vm_slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.guest_network_configured = false;
            slot.cached_status = None;
            slot.handle.take()
        };
        self.exec_channel.reset();
        if let Some(vm) = handle {
            vm.stop();
        }
        self.hooks.after_vm_stop();
    }

    fn ensure_running_and_provisioned(&self, interactive: bool) -> Result<(), String> {
        if !self.is_vm_running() {
            self.hooks.before_vm_start(interactive)?;
        }
        if let Err(err) = self.ensure_vm_booted() {
            self.hooks.after_vm_stop();
            return Err(err);
        }
        self.ensure_guest_daemon_provisioned()
    }

    fn ensure_vm_booted(&self) -> Result<(), String> {
        if let Some(vm) = self.current_vm()
            && vm.is_running()
        {
            self.exec_channel.wait_until_ready(vm.as_ref(), Duration::from_secs(60), None, 0, &|t| {
                self.hooks.on_log(t)
            })?;
            self.configure_guest_network_and_clock();
            return Ok(());
        }

        fs::create_dir_all(&self.config.vm_dir)
            .map_err(|e| format!("create vm dir {}: {e}", self.config.vm_dir.display()))?;

        let proxy_url = self.hooks.resolve_host_network().primary_proxy_url();
        let kernel_wasm_path = self.resolve_guest_asset(
            KERNEL_WASM_ASSET,
            "ARM64 Linux kernel (unkernel.wasm)",
            KERNEL_WASM_SHA256,
            1_000_000,
            proxy_url.as_deref(),
        )?;
        let distro_disk_path = self.resolve_guest_asset(
            DISTRO_IMAGE_ASSET,
            "Debian 13 arm64 rootfs (debian.erofs)",
            DISTRO_IMAGE_SHA256,
            10_000_000,
            proxy_url.as_deref(),
        )?;
        let data_disk_path = self.config.vm_dir.join(DATA_DISK_FILENAME);
        let console_log_path = self.config.vm_dir.join("console.log");
        let initial_console_offset = file_size(&console_log_path);

        self.emit_step("Booting embedded ARM64 Linux guest (unkernel + V8 JIT)...");
        let memory_mib = commands::recommended_memory_mib(self.config.physical_memory_bytes);
        let code_range_mib = commands::recommended_code_range_mib(self.config.physical_memory_bytes);
        let cpus = self
            .config
            .cpus
            .unwrap_or_else(|| commands::recommended_cpus(self.config.physical_memory_bytes))
            .clamp(1, 16);
        let swap_mode = self.config.swap_mode.unwrap_or(SwapMode::Zswap);
        let enable_shm = self.config.enable_shm.unwrap_or(true);
        let shared_dir = self.config.vm_dir.join(SHARED_DIR_NAME);
        let _ = fs::create_dir_all(&shared_dir);
        let mut host_mounts = self.config.host_mounts.clone();
        if !host_mounts.iter().any(|m| m.guest_path == "/mnt/host") {
            host_mounts.push(HostMountConfig {
                guest_path: "/mnt/host".to_string(),
                host_path: shared_dir.to_string_lossy().into_owned(),
                read_only: false,
            });
        }
        let restore_snapshot_path = self
            .snapshots_enabled()
            .then(|| self.snapshot_file_path())
            .filter(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned());
        self.emit_info(&format!(
            "Guest RAM: {memory_mib} MiB, CPUs: {cpus}, Swap: {}, SHM: {enable_shm}, V8 CodeRange: {code_range_mib} MiB",
            swap_mode.as_str()
        ));

        let vm = self
            .backend
            .start(
                VmConfigOwned {
                    memory_mib,
                    code_range_mib,
                    cpus,
                    swap_mode,
                    swap_size_mib: self.config.swap_size_mib,
                    enable_trap_handler: self.config.enable_trap_handler,
                    detach_jit_after_init: self.config.detach_jit_after_init,
                    enable_network: true,
                    enable_shm,
                    kernel_wasm_path: kernel_wasm_path.to_string_lossy().into_owned(),
                    distro_disk_path: Some(distro_disk_path.to_string_lossy().into_owned()),
                    distro_sha256: Some(DISTRO_IMAGE_SHA256.to_string()),
                    data_disk_path: Some(data_disk_path.to_string_lossy().into_owned()),
                    restore_snapshot_path,
                    host_mounts,
                    host_platform: std::env::consts::OS.to_string(),
                    version_name: self.config.version_name.clone(),
                    disable_jit_tail: false,
                },
                Some(&console_log_path),
            )
            .map_err(|err| {
                let msg = format!("Failed to start embedded Linux guest: {err}");
                self.emit_error(&msg);
                msg
            })?;

        {
            let mut slot = self.vm_slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.handle = Some(Arc::clone(&vm));
            slot.guest_network_configured = false;
            slot.cached_status = None;
        }
        self.exec_channel.reset();

        if let Err(err) = self.exec_channel.wait_until_ready(
            vm.as_ref(),
            Duration::from_secs(60),
            Some(&console_log_path),
            initial_console_offset,
            &|t| self.hooks.on_log(t),
        ) {
            self.emit_error(&err);
            return Err(err);
        }
        self.emit_success("Linux guest is ready.");
        self.configure_guest_network_and_clock();
        Ok(())
    }

    fn resolve_guest_asset(
        &self,
        filename: &str,
        display_name: &str,
        expected_sha256: &str,
        minimum_valid_bytes: u64,
        proxy_url: Option<&str>,
    ) -> Result<PathBuf, String> {
        let base_url = self
            .config
            .guest_image_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_UNKERNEL_RELEASE_BASE);
        let override_path = self.hooks.local_asset_override(filename);
        let spec = AssetSpec {
            filename: filename.into(),
            display_name: display_name.into(),
            expected_sha256: expected_sha256.into(),
            minimum_valid_bytes,
        };
        downloader::ensure_asset(
            &spec,
            &self.config.vm_dir,
            base_url,
            DEFAULT_UNKERNEL_RELEASE_BASE,
            override_path.as_deref(),
            proxy_url,
            &ManagerAssetLogger(self),
        )
    }

    fn configure_guest_network_and_clock(&self) {
        if self.vm_slot.lock().unwrap_or_else(|e| e.into_inner()).guest_network_configured {
            return;
        }
        let host_net = self.hooks.resolve_host_network();
        let proxy = host_net.proxy_config();
        self.emit_step("Configuring Linux guest network, DNS, and clock...");
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let cmd = commands::configure_guest_network_and_clock_command(unix_secs, &host_net.dns_servers);
        if let Ok(summary) = self.exec_in_guest(&cmd, Duration::from_secs(25)) {
            let clean = summary.trim();
            if !clean.is_empty() {
                self.emit_info(clean);
            }
        }
        let dns_desc = if host_net.dns_servers.is_empty() {
            "fallback 1.1.1.1, 8.8.8.8".into()
        } else {
            host_net.dns_servers.join(", ")
        };
        self.emit_info(&format!("DNS: {dns_desc}"));
        if let Some(ref p) = proxy
            && p.has_any()
        {
            let parts: Vec<String> = [
                p.http_proxy.as_deref().map(|h| format!("http={h}")),
                p.https_proxy.as_deref().map(|h| format!("https={h}")),
            ]
            .into_iter()
            .flatten()
            .collect();
            self.emit_info(&format!("Proxy: {}", parts.join(" ")));
        }
        self.vm_slot.lock().unwrap_or_else(|e| e.into_inner()).guest_network_configured = true;
    }

    fn daemon_release_urls(&self) -> (String, Option<String>) {
        if let Some(base) = self
            .config
            .daemon_release_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return (format!("{}/{DAEMON_RELEASE_ASSET}", base.trim_end_matches('/')), None);
        }
        let (primary, fallback) = commands::upstream_daemon_release_urls(&self.config.version_name);
        (primary, Some(fallback))
    }

    fn is_guest_daemon_ready(&self) -> bool {
        let Ok(probe_out) =
            self.exec_in_guest(&commands::daemon_probe_command(0), Duration::from_secs(10))
        else {
            return false;
        };
        commands::parse_daemon_probe_output(&probe_out)
            .is_some_and(|p| p.alive && p.discovery_ready)
            && self.verify_guest_daemon_status_responds()
    }

    fn verify_guest_daemon_status_responds(&self) -> bool {
        self.query_daemon_status_cached(STATUS_CACHE_TTL).is_some()
    }

    fn ensure_guest_daemon_provisioned(&self) -> Result<(), String> {
        self.emit_step("Checking /opt/deskfleet/deskfleet-daemon (linux-arm64) inside guest...");
        let (primary_url, fallback_url) = self.daemon_release_urls();
        let proxy = self.hooks.resolve_host_network().proxy_config();

        let script = commands::provision_daemon_command(
            &primary_url,
            fallback_url.as_deref(),
            &self.config.version_name,
            proxy.as_ref(),
        );
        self.exec_in_guest(&script, Duration::from_secs(240))?;

        let extra_pkgs = self.hooks.extra_apt_packages();
        if let Some(apt_cmd) = commands::ensure_apt_packages_command(&extra_pkgs, proxy.as_ref()) {
            self.emit_step(&format!("Ensuring guest packages ({})...", extra_pkgs.join(", ")));
            self.exec_in_guest(&apt_cmd, Duration::from_secs(240))?;
        }

        for file in self.hooks.staged_guest_files() {
            if !file.guest_path.is_empty() && !file.content.is_empty() {
                let cmd = commands::stage_guest_file_command(&file.guest_path, &file.content, file.mode_octal);
                self.exec_in_guest(&cmd, Duration::from_secs(30))?;
            }
        }

        if self.is_guest_daemon_ready() {
            self.emit_success("Local deskfleet-daemon is already running.");
            return Ok(());
        }

        let initial_offset = self
            .exec_in_guest(&commands::daemon_log_size_command(), Duration::from_secs(10))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);

        self.emit_step("Starting local deskfleet-daemon service...");
        let extra_env = self.hooks.extra_daemon_env();
        self.exec_in_guest(
            &commands::ensure_daemon_running_command(proxy.as_ref(), &extra_env),
            Duration::from_secs(30),
        )?;
        self.wait_for_guest_daemon_ready(initial_offset, Duration::from_secs(180))
    }

    fn wait_for_guest_daemon_ready(&self, initial_log_offset: u64, timeout: Duration) -> Result<(), String> {
        let mut log_offset = initial_log_offset;
        let start_grace = Instant::now() + Duration::from_secs(5);
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            if let Ok(probe_out) =
                self.exec_in_guest(&commands::daemon_probe_command(log_offset), Duration::from_secs(10))
                && let Some(probe) = commands::parse_daemon_probe_output(&probe_out)
            {
                if !probe.log_chunk.is_empty() {
                    self.append_and_emit_log(&probe.log_chunk);
                }
                log_offset = probe.next_offset;

                if !probe.alive && Instant::now() >= start_grace {
                    return self.fail_with_daemon_log_tail("Local deskfleet-daemon exited unexpectedly");
                }
                if probe.alive && probe.discovery_ready && self.verify_guest_daemon_status_responds() {
                    self.emit_success("Local deskfleet-daemon is ready.");
                    return Ok(());
                }
            }
            thread::sleep(Duration::from_millis(500));
        }

        self.fail_with_daemon_log_tail("Timed out waiting for local deskfleet-daemon to become ready")
    }

    fn fail_with_daemon_log_tail(&self, headline: &str) -> Result<(), String> {
        let tail = self
            .exec_in_guest(&commands::daemon_log_tail_command(40), Duration::from_secs(10))
            .unwrap_or_default();
        let trimmed = tail.trim();
        let msg = if trimmed.is_empty() {
            format!("{headline}.")
        } else {
            format!("{headline}:\n{trimmed}")
        };
        self.emit_error(&msg);
        Err(msg)
    }

    fn exec_in_guest(&self, command: &str, timeout: Duration) -> Result<String, String> {
        let vm = self.current_vm().ok_or_else(|| "Embedded Linux guest is not running".to_string())?;
        self.exec_channel.exec(vm.as_ref(), command, timeout)
    }
}

impl Drop for UnkernelManager {
    fn drop(&mut self) {
        self.stop_vm();
    }
}
