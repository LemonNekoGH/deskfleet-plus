// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Unified embedded unkernel + V8 Linux daemon manager shared by Android and iOS.
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::commands::{
    self, DAEMON_RELEASE_ASSET, DATA_DISK_FILENAME, DEFAULT_UNKERNEL_RELEASE_BASE,
    DISTRO_IMAGE_ASSET, DISTRO_IMAGE_SHA256, KERNEL_WASM_ASSET, KERNEL_WASM_SHA256, ProxyConfig,
};
use crate::downloader::{self, AssetLogger, AssetSpec};
use crate::exec_channel::{ExecChannel, ExecOutcome, file_size};
use crate::lifecycle::{DaemonLifecycleStatus, LocalDaemonLifecycle};
use crate::{VmBackend, VmConfigOwned, VmHandle};

#[derive(Clone, Debug, Default)]
pub struct HostNetworkInfo {
    pub dns_servers: Vec<String>,
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
}

impl HostNetworkInfo {
    pub fn proxy_config(&self) -> Option<ProxyConfig> {
        let cfg = ProxyConfig {
            http_proxy: self.http_proxy.clone().filter(|s| !s.trim().is_empty()),
            https_proxy: self
                .https_proxy
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| self.http_proxy.clone().filter(|s| !s.trim().is_empty())),
        };
        cfg.has_any().then_some(cfg)
    }

    pub fn primary_proxy_url(&self) -> Option<String> {
        self.https_proxy
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.http_proxy.clone().filter(|s| !s.trim().is_empty()))
    }
}

#[derive(Clone, Debug)]
pub struct StagedGuestFile {
    pub guest_path: String,
    pub content: Vec<u8>,
    pub mode_octal: u32,
}

pub trait HostHooks: Send + Sync {
    fn on_log(&self, _chunk: &str) {}
    fn on_state_changed(&self, _state_json: &str) {}
    fn before_vm_start(&self, _interactive: bool) -> Result<(), String> {
        Ok(())
    }
    fn after_vm_stop(&self) {}
    fn resolve_host_network(&self) -> HostNetworkInfo {
        HostNetworkInfo::default()
    }
    fn extra_daemon_env(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    fn staged_guest_files(&self) -> Vec<StagedGuestFile> {
        Vec::new()
    }
    fn extra_apt_packages(&self) -> Vec<String> {
        Vec::new()
    }
    fn local_asset_override(&self, _filename: &str) -> Option<PathBuf> {
        None
    }
    fn has_external_existing_setup(&self) -> bool {
        false
    }
}

#[derive(Clone, Debug)]
pub struct ManagerConfig {
    pub vm_dir: PathBuf,
    pub version_name: String,
    pub fallback_machine_name: String,
    pub physical_memory_bytes: u64,
    pub enable_trap_handler: bool,
    pub detach_jit_after_init: bool,
    pub guest_image_base_url: Option<String>,
    pub daemon_release_base_url: Option<String>,
    pub initial_enabled_override: Option<bool>,
}

struct VmSlot {
    handle: Option<Arc<dyn VmHandle>>,
    guest_network_configured: bool,
}

pub struct UnkernelManager {
    config: ManagerConfig,
    hooks: Arc<dyn HostHooks>,
    backend: Arc<dyn VmBackend>,
    lifecycle: LocalDaemonLifecycle,
    lifecycle_op_lock: Mutex<()>,
    vm_slot: Mutex<VmSlot>,
    exec_channel: ExecChannel,
}

struct ManagerAssetLogger<'a> {
    manager: &'a UnkernelManager,
}

impl AssetLogger for ManagerAssetLogger<'_> {
    fn step(&self, text: &str) {
        self.manager.emit_step(text);
    }
    fn success(&self, text: &str) {
        self.manager.emit_success(text);
    }
    fn error(&self, text: &str) {
        self.manager.emit_error(text);
    }
    fn raw(&self, text: &str) {
        self.manager.append_and_emit_log(text);
    }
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
            Box::new(move |snap| {
                hooks_for_state.on_state_changed(&snap.to_json_string());
            }),
        );

        Arc::new(Self {
            config,
            hooks,
            backend,
            lifecycle,
            lifecycle_op_lock: Mutex::new(()),
            vm_slot: Mutex::new(VmSlot {
                handle: None,
                guest_network_configured: false,
            }),
            exec_channel: ExecChannel::new(),
        })
    }

    // --- Logging helpers ---

    fn append_and_emit_log(&self, text: &str) {
        self.lifecycle.append_log(text);
        self.hooks.on_log(text);
    }

    fn emit_step(&self, text: &str) {
        self.append_and_emit_log(&format!("\x1b[1;36m==> {text}\x1b[0m\n"));
    }

    fn emit_info(&self, text: &str) {
        self.append_and_emit_log(&format!("  {text}\n"));
    }

    fn emit_success(&self, text: &str) {
        self.append_and_emit_log(&format!("\x1b[1;32m✓ {text}\x1b[0m\n"));
    }

    fn emit_error(&self, text: &str) {
        self.append_and_emit_log(&format!("\x1b[1;31m✗ {text}\x1b[0m\n"));
    }

    // --- Lifecycle control (Electron LocalAgentController parity) ---

    pub fn state_json(&self) -> String {
        self.lifecycle.snapshot().to_json_string()
    }

    pub fn recent_logs(&self) -> String {
        self.lifecycle.recent_logs()
    }

    pub fn is_vm_running(&self) -> bool {
        let handle = self
            .vm_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handle
            .clone();
        handle.is_some_and(|vm| vm.is_running())
    }

    pub fn auto_start_if_enabled(self: &Arc<Self>) {
        if !self.lifecycle.is_enabled() {
            return;
        }
        let me = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("deskfleet-unkernel-autostart".into())
            .spawn(move || {
                let _guard = me
                    .lifecycle_op_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !me.lifecycle.is_enabled() {
                    return;
                }
                if me.lifecycle.snapshot().status != DaemonLifecycleStatus::Stopped {
                    return;
                }
                let _ = me.start_locked(false);
            });
    }

    pub fn set_enabled(&self, enabled: bool) -> String {
        let _guard = self
            .lifecycle_op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ = self.lifecycle.set_enabled(enabled);
        if enabled {
            return self.start_locked(true);
        }
        let _ = self
            .lifecycle
            .transition(DaemonLifecycleStatus::Stopping, None);
        self.stop_vm();
        self.lifecycle
            .transition(DaemonLifecycleStatus::Stopped, None)
            .to_json_string()
    }

    pub fn start(&self, interactive: bool) -> String {
        let _guard = self
            .lifecycle_op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if interactive && !self.lifecycle.is_enabled() {
            let _ = self.lifecycle.set_enabled(true);
        }
        self.start_locked(interactive)
    }

    pub fn stop(&self) {
        let _guard = self
            .lifecycle_op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ = self
            .lifecycle
            .transition(DaemonLifecycleStatus::Stopping, None);
        self.stop_vm();
        let _ = self
            .lifecycle
            .transition(DaemonLifecycleStatus::Stopped, None);
    }

    fn start_locked(&self, interactive: bool) -> String {
        if self.is_vm_running() && self.is_guest_daemon_ready() {
            return self
                .lifecycle
                .transition(DaemonLifecycleStatus::Running, None)
                .to_json_string();
        }
        self.lifecycle.reset_log_buffer();
        let _ = self
            .lifecycle
            .transition(DaemonLifecycleStatus::Starting, None);
        match self.ensure_running_and_provisioned(interactive) {
            Ok(()) => self
                .lifecycle
                .transition(DaemonLifecycleStatus::Running, None)
                .to_json_string(),
            Err(err) => self
                .lifecycle
                .transition(DaemonLifecycleStatus::Error, Some(err))
                .to_json_string(),
        }
    }

    fn ensure_started(&self, interactive: bool) -> Result<(), String> {
        let _guard = self
            .lifecycle_op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if interactive && !self.lifecycle.is_enabled() {
            let _ = self.lifecycle.set_enabled(true);
        }
        if self.is_vm_running() && self.is_guest_daemon_ready() {
            let _ = self
                .lifecycle
                .transition(DaemonLifecycleStatus::Running, None);
            return Ok(());
        }
        self.lifecycle.reset_log_buffer();
        let _ = self
            .lifecycle
            .transition(DaemonLifecycleStatus::Starting, None);
        match self.ensure_running_and_provisioned(interactive) {
            Ok(()) => {
                let _ = self
                    .lifecycle
                    .transition(DaemonLifecycleStatus::Running, None);
                Ok(())
            }
            Err(err) => {
                let _ = self
                    .lifecycle
                    .transition(DaemonLifecycleStatus::Error, Some(err.clone()));
                Err(err)
            }
        }
    }

    // --- Bridge operations ---

    pub fn status_json(&self) -> String {
        if self.is_vm_running()
            && let Ok(out) =
                self.exec_in_guest(&commands::status_command(), Duration::from_secs(90))
            && let Ok(val) = commands::extract_json_object(&out)
            && val.get("registrations").is_some()
        {
            return val.to_string();
        }
        json!({
            "machineName": self.config.fallback_machine_name,
            "registrations": []
        })
        .to_string()
    }

    pub fn prepare_enrollment_json(
        &self,
        server_url: &str,
        team_id: &str,
    ) -> Result<String, String> {
        self.ensure_started(true)?;
        self.emit_step(&format!("Preparing machine identity for {server_url}..."));
        let cmd = commands::prepare_enrollment_command(server_url, team_id);
        let output = self.exec_in_guest(&cmd, Duration::from_secs(120))?;
        self.emit_success("Machine identity prepared.");
        Ok(commands::extract_json_object(&output)?.to_string())
    }

    pub fn enroll_json(&self, server_url: &str, credentials_json: &str) -> Result<String, String> {
        self.ensure_started(true)?;
        self.emit_step("Saving machine credentials into local daemon...");
        let host_net = self.hooks.resolve_host_network();
        let proxy = host_net.proxy_config();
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
        self.emit_success("Local daemon enrolled.");
        let extra_env = self.hooks.extra_daemon_env();
        let _ = self.exec_in_guest(
            &commands::ensure_daemon_running_command(proxy.as_ref(), &extra_env),
            Duration::from_secs(20),
        )?;
        let _ = self.exec_in_guest("sync >/dev/null 2>&1 || true", Duration::from_secs(10));
        let _ = self.lifecycle.set_enabled(true);
        let _ = self
            .lifecycle
            .transition(DaemonLifecycleStatus::Running, None);
        Ok(enrolled.to_string())
    }

    pub fn settings_json(&self, args: &[String]) -> Result<String, String> {
        if !self.is_vm_running() {
            return Err("Embedded Linux daemon is not running".to_string());
        }
        let cmd = commands::settings_command(args);
        let output = self.exec_in_guest(&cmd, Duration::from_secs(90))?;
        let parsed = commands::extract_json_object(&output)?;
        if matches!(args.first().map(String::as_str), Some("set" | "reset")) {
            let _ = self.exec_in_guest("sync >/dev/null 2>&1 || true", Duration::from_secs(10));
        }
        Ok(parsed.to_string())
    }

    pub fn exec_guest_raw(&self, command: &str, timeout_secs: u64) -> Result<ExecOutcome, String> {
        let vm = self
            .current_vm()
            .ok_or_else(|| "Embedded Linux guest is not running".to_string())?;
        self.exec_channel.exec_raw(
            vm.as_ref(),
            command,
            Duration::from_secs(timeout_secs.max(1)),
        )
    }

    pub fn refresh_capabilities_async(self: &Arc<Self>) {
        if !self.is_vm_running() {
            return;
        }
        let me = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("deskfleet-unkernel-refresh".into())
            .spawn(move || {
                if me.is_vm_running() {
                    let _ = me.exec_in_guest(&commands::status_command(), Duration::from_secs(90));
                }
            });
    }

    // --- Internal VM orchestration ---

    fn current_vm(&self) -> Option<Arc<dyn VmHandle>> {
        self.vm_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handle
            .clone()
    }

    fn stop_vm(&self) {
        let handle = {
            let mut slot = self.vm_slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.guest_network_configured = false;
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
            self.exec_channel.wait_until_ready(
                vm.as_ref(),
                Duration::from_secs(60),
                None,
                0,
                &|text| self.hooks.on_log(text),
            )?;
            self.configure_guest_network_and_clock();
            return Ok(());
        }

        fs::create_dir_all(&self.config.vm_dir)
            .map_err(|e| format!("create vm dir {}: {e}", self.config.vm_dir.display()))?;

        let host_net = self.hooks.resolve_host_network();
        let proxy_url = host_net.primary_proxy_url();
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
        let code_range_mib =
            commands::recommended_code_range_mib(self.config.physical_memory_bytes);
        self.emit_info(&format!(
            "Guest RAM: {memory_mib} MiB, V8 CodeRange: {code_range_mib} MiB"
        ));

        let vm_cfg = VmConfigOwned {
            memory_mib,
            code_range_mib,
            enable_trap_handler: self.config.enable_trap_handler,
            detach_jit_after_init: self.config.detach_jit_after_init,
            enable_network: true,
            kernel_wasm_path: kernel_wasm_path.to_string_lossy().into_owned(),
            distro_disk_path: Some(distro_disk_path.to_string_lossy().into_owned()),
            data_disk_path: Some(data_disk_path.to_string_lossy().into_owned()),
        };

        let vm = self
            .backend
            .start(vm_cfg, Some(&console_log_path))
            .map_err(|err| {
                let msg = format!("Failed to start embedded Linux guest: {err}");
                self.emit_error(&msg);
                msg
            })?;

        {
            let mut slot = self.vm_slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.handle = Some(Arc::clone(&vm));
            slot.guest_network_configured = false;
        }
        self.exec_channel.reset();

        if let Err(err) = self.exec_channel.wait_until_ready(
            vm.as_ref(),
            Duration::from_secs(60),
            Some(&console_log_path),
            initial_console_offset,
            &|text| self.hooks.on_log(text),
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
            filename: filename.to_string(),
            display_name: display_name.to_string(),
            expected_sha256: expected_sha256.to_string(),
            minimum_valid_bytes,
        };
        let logger = ManagerAssetLogger { manager: self };
        downloader::ensure_asset(
            &spec,
            &self.config.vm_dir,
            base_url,
            DEFAULT_UNKERNEL_RELEASE_BASE,
            override_path.as_deref(),
            proxy_url,
            &logger,
        )
    }

    fn configure_guest_network_and_clock(&self) {
        {
            let slot = self.vm_slot.lock().unwrap_or_else(|e| e.into_inner());
            if slot.guest_network_configured {
                return;
            }
        }
        let host_net = self.hooks.resolve_host_network();
        let proxy = host_net.proxy_config();
        self.emit_step("Configuring Linux guest network, DNS, and clock...");
        let unix_seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let cmd = commands::configure_guest_network_and_clock_command(
            unix_seconds,
            &host_net.dns_servers,
        );
        if let Ok(summary) = self.exec_in_guest(&cmd, Duration::from_secs(25)) {
            let clean = summary.trim();
            if !clean.is_empty() {
                self.emit_info(clean);
            }
        }
        let dns_desc = if host_net.dns_servers.is_empty() {
            "fallback 1.1.1.1, 8.8.8.8".to_string()
        } else {
            host_net.dns_servers.join(", ")
        };
        self.emit_info(&format!("DNS: {dns_desc}"));
        if let Some(ref p) = proxy
            && p.has_any()
        {
            let mut parts = Vec::new();
            if let Some(ref h) = p.http_proxy {
                parts.push(format!("http={h}"));
            }
            if let Some(ref h) = p.https_proxy {
                parts.push(format!("https={h}"));
            }
            self.emit_info(&format!("Proxy: {}", parts.join(" ")));
        }

        let mut slot = self.vm_slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.guest_network_configured = true;
    }

    fn daemon_release_urls(&self) -> (String, Option<String>) {
        if let Some(base) = self
            .config
            .daemon_release_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let clean = base.trim_end_matches('/');
            return (format!("{clean}/{DAEMON_RELEASE_ASSET}"), None);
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
        let Some(probe) = commands::parse_daemon_probe_output(&probe_out) else {
            return false;
        };
        if !probe.alive || !probe.discovery_ready {
            return false;
        }
        self.verify_guest_daemon_status_responds()
    }

    fn verify_guest_daemon_status_responds(&self) -> bool {
        self.exec_in_guest(&commands::status_command(), Duration::from_secs(90))
            .ok()
            .and_then(|out| commands::extract_json_object(&out).ok())
            .is_some_and(|v| v.get("registrations").is_some())
    }

    fn ensure_guest_daemon_provisioned(&self) -> Result<(), String> {
        self.emit_step("Checking /opt/deskfleet/deskfleet-daemon (linux-arm64) inside guest...");
        let (primary_url, fallback_url) = self.daemon_release_urls();
        let host_net = self.hooks.resolve_host_network();
        let proxy = host_net.proxy_config();

        let script = commands::provision_daemon_command(
            &primary_url,
            fallback_url.as_deref(),
            &self.config.version_name,
            proxy.as_ref(),
        );
        self.exec_in_guest(&script, Duration::from_secs(240))?;

        let extra_pkgs = self.hooks.extra_apt_packages();
        if let Some(apt_cmd) = commands::ensure_apt_packages_command(&extra_pkgs, proxy.as_ref()) {
            self.emit_step(&format!(
                "Ensuring guest packages ({})...",
                extra_pkgs.join(", ")
            ));
            self.exec_in_guest(&apt_cmd, Duration::from_secs(240))?;
        }

        for file in self.hooks.staged_guest_files() {
            if !file.guest_path.is_empty() && !file.content.is_empty() {
                let stage_cmd = commands::stage_guest_file_command(
                    &file.guest_path,
                    &file.content,
                    file.mode_octal,
                );
                self.exec_in_guest(&stage_cmd, Duration::from_secs(30))?;
            }
        }

        if self.is_guest_daemon_ready() {
            self.emit_success("Local deskfleet-daemon is already running.");
            return Ok(());
        }

        let initial_offset = self
            .exec_in_guest(
                &commands::daemon_log_size_command(),
                Duration::from_secs(10),
            )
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

    fn wait_for_guest_daemon_ready(
        &self,
        initial_log_offset: u64,
        timeout: Duration,
    ) -> Result<(), String> {
        let mut log_offset = initial_log_offset;
        let start_grace = Instant::now() + Duration::from_secs(5);
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            if let Ok(probe_out) = self.exec_in_guest(
                &commands::daemon_probe_command(log_offset),
                Duration::from_secs(10),
            ) && let Some(probe) = commands::parse_daemon_probe_output(&probe_out)
            {
                if !probe.log_chunk.is_empty() {
                    self.append_and_emit_log(&probe.log_chunk);
                }
                log_offset = probe.next_offset;

                if !probe.alive && Instant::now() >= start_grace {
                    let tail = self
                        .exec_in_guest(
                            &commands::daemon_log_tail_command(40),
                            Duration::from_secs(10),
                        )
                        .unwrap_or_default();
                    let trimmed = tail.trim();
                    let msg = if trimmed.is_empty() {
                        "Local deskfleet-daemon exited before becoming ready.".to_string()
                    } else {
                        format!("Local deskfleet-daemon exited unexpectedly:\n{trimmed}")
                    };
                    self.emit_error(&msg);
                    return Err(msg);
                }

                if probe.alive
                    && probe.discovery_ready
                    && self.verify_guest_daemon_status_responds()
                {
                    self.emit_success("Local deskfleet-daemon is ready.");
                    return Ok(());
                }
            }
            thread::sleep(Duration::from_millis(500));
        }

        let tail = self
            .exec_in_guest(
                &commands::daemon_log_tail_command(40),
                Duration::from_secs(10),
            )
            .unwrap_or_default();
        let trimmed = tail.trim();
        let msg = if trimmed.is_empty() {
            "Timed out waiting for local deskfleet-daemon to become ready.".to_string()
        } else {
            format!("Timed out waiting for local deskfleet-daemon to become ready:\n{trimmed}")
        };
        self.emit_error(&msg);
        Err(msg)
    }

    fn exec_in_guest(&self, command: &str, timeout: Duration) -> Result<String, String> {
        let vm = self
            .current_vm()
            .ok_or_else(|| "Embedded Linux guest is not running".to_string())?;
        self.exec_channel.exec(vm.as_ref(), command, timeout)
    }
}

impl Drop for UnkernelManager {
    fn drop(&mut self) {
        self.stop_vm();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MockVm {
        running: AtomicBool,
        rx: Mutex<VecDeque<u8>>,
        commands: Arc<Mutex<Vec<String>>>,
        daemon_started: AtomicBool,
    }

    impl VmHandle for MockVm {
        fn is_running(&self) -> bool {
            self.running.load(Ordering::Acquire)
        }

        fn channel_write(&self, data: &[u8]) -> usize {
            let s = String::from_utf8_lossy(data);
            if let Some(nl) = s.find('\n') {
                let id = s[..nl].split_whitespace().next().unwrap_or("1");
                let script = &s[nl + 1..];
                self.commands.lock().unwrap().push(script.to_string());
                let (rc, body) = if script.contains("printf 'ready\\n'") {
                    (0, "ready\n".to_string())
                } else if script.contains("nohup '/opt/deskfleet/deskfleet-daemon'") {
                    self.daemon_started.store(true, Ordering::Release);
                    (0, String::new())
                } else if script.contains("printf 'STATE %s %s %s\\n'") {
                    if self.daemon_started.load(Ordering::Acquire) {
                        (0, "STATE alive ready 12\nDaemon ready\n".to_string())
                    } else {
                        (0, "STATE dead waiting 0\n".to_string())
                    }
                } else if script.contains("status;") {
                    (
                        0,
                        r#"{"machineName":"TestPhone","registrations":[]}"#.to_string(),
                    )
                } else if script.contains("prepare-enrollment") {
                    (
                        0,
                        r#"{"configured":false,"identity":{"originId":"o1","machineId":"1"},"identityToken":"id-tok","machineName":"TestPhone"}"#.to_string(),
                    )
                } else if script.contains("enroll --server-url") {
                    (
                        0,
                        r#"{"configured":true,"connected":true,"machineId":"m1","teamId":"t1"}"#
                            .to_string(),
                    )
                } else if script.contains("settings 'get'") {
                    (0, r#"{"remoteAgents":{},"worktrees":{}}"#.to_string())
                } else {
                    (0, "IP=10.0.2.15/24 GW=10.0.2.2\n".to_string())
                };
                let reply = format!("\n{id} {rc} {}\n{body}", body.len());
                self.rx.lock().unwrap().extend(reply.as_bytes());
            }
            data.len()
        }

        fn channel_read(&self, dst: &mut [u8], _timeout_ms: u32) -> i64 {
            let mut q = self.rx.lock().unwrap();
            if q.is_empty() {
                return 0;
            }
            let n = dst.len().min(q.len());
            for slot in dst.iter_mut().take(n) {
                *slot = q.pop_front().unwrap();
            }
            n as i64
        }

        fn stop(&self) {
            self.running.store(false, Ordering::Release);
        }
    }

    struct MockBackend {
        commands: Arc<Mutex<Vec<String>>>,
    }

    impl VmBackend for MockBackend {
        fn start(
            &self,
            _cfg: VmConfigOwned,
            _console_log_path: Option<&Path>,
        ) -> Result<Arc<dyn VmHandle>, String> {
            Ok(Arc::new(MockVm {
                running: AtomicBool::new(true),
                rx: Mutex::new(VecDeque::new()),
                commands: Arc::clone(&self.commands),
                daemon_started: AtomicBool::new(false),
            }))
        }
    }

    struct MockHooks {
        logs: Mutex<String>,
        states: Mutex<Vec<String>>,
        before_starts: Mutex<usize>,
        after_stops: Mutex<usize>,
    }

    impl HostHooks for MockHooks {
        fn on_log(&self, chunk: &str) {
            self.logs.lock().unwrap().push_str(chunk);
        }
        fn on_state_changed(&self, state_json: &str) {
            self.states.lock().unwrap().push(state_json.to_string());
        }
        fn before_vm_start(&self, _interactive: bool) -> Result<(), String> {
            *self.before_starts.lock().unwrap() += 1;
            Ok(())
        }
        fn after_vm_stop(&self) {
            *self.after_stops.lock().unwrap() += 1;
        }
        fn extra_daemon_env(&self) -> Vec<(String, String)> {
            vec![(
                "DESKFLEET_ANDROID_SCRCPY_SERVER".into(),
                "/opt/deskfleet/scrcpy-server.jar".into(),
            )]
        }
        fn extra_apt_packages(&self) -> Vec<String> {
            vec!["adb".into()]
        }
        fn staged_guest_files(&self) -> Vec<StagedGuestFile> {
            vec![StagedGuestFile {
                guest_path: "/opt/deskfleet/scrcpy-server.jar".into(),
                content: b"mock-jar".to_vec(),
                mode_octal: 0o644,
            }]
        }
    }

    #[test]
    fn full_lifecycle_provision_enroll_settings_and_stop() {
        let dir =
            std::env::temp_dir().join(format!("deskfleet-manager-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Pre-populate dummy cached assets above minimum size.
        fs::write(dir.join(KERNEL_WASM_ASSET), vec![0u8; 1_000_000]).unwrap();
        fs::write(dir.join(DISTRO_IMAGE_ASSET), vec![0u8; 10_000_000]).unwrap();

        let cmds = Arc::new(Mutex::new(Vec::new()));
        let hooks = Arc::new(MockHooks {
            logs: Mutex::new(String::new()),
            states: Mutex::new(Vec::new()),
            before_starts: Mutex::new(0),
            after_stops: Mutex::new(0),
        });
        let mgr = UnkernelManager::new(
            ManagerConfig {
                vm_dir: dir.clone(),
                version_name: "0.25.0".into(),
                fallback_machine_name: "Pixel".into(),
                physical_memory_bytes: 8 * 1024 * 1024 * 1024,
                enable_trap_handler: false,
                detach_jit_after_init: false,
                guest_image_base_url: None,
                daemon_release_base_url: None,
                initial_enabled_override: None,
            },
            hooks.clone(),
            Arc::new(MockBackend {
                commands: Arc::clone(&cmds),
            }),
        );

        // Idle status falls back to fallback_machine_name.
        let idle: serde_json::Value = serde_json::from_str(&mgr.status_json()).unwrap();
        assert_eq!(idle["machineName"], "Pixel");

        // Prepare enrollment boots VM, provisions daemon, apt packages, staged scrcpy jar.
        let prepared: serde_json::Value = serde_json::from_str(
            &mgr.prepare_enrollment_json("https://fleet.example", "team-1")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(prepared["identityToken"], "id-tok");
        assert_eq!(*hooks.before_starts.lock().unwrap(), 1);

        let recorded = cmds.lock().unwrap().join("\n---\n");
        assert!(recorded.contains("DESKFLEET_ANDROID_SCRCPY_SERVER"));
        assert!(recorded.contains("install -y --no-install-recommends 'adb'"));
        assert!(recorded.contains("/opt/deskfleet/scrcpy-server.jar"));

        // Enroll and query settings.
        let enrolled: serde_json::Value = serde_json::from_str(
            &mgr.enroll_json(
                "https://fleet.example",
                r#"{"machineId":"m1","teamId":"t1","token":"secret","originId":"o1"}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(enrolled["configured"], true);

        let settings = mgr.settings_json(&["get".into()]).unwrap();
        assert!(settings.contains("remoteAgents"));

        // Disable stops VM cleanly.
        let stopped: serde_json::Value = serde_json::from_str(&mgr.set_enabled(false)).unwrap();
        assert_eq!(stopped["status"], "stopped");
        assert_eq!(stopped["enabled"], false);
        assert!(*hooks.after_stops.lock().unwrap() >= 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
