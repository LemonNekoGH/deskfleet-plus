// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
//
// Crate layout:
//   manager.rs       — High-level lifecycle, provisioning, snapshots, and JSON RPC entry point
//   commands.rs      — Guest shell command builders & output parsers
//   guest_settings.rs — Direct `/root/.deskfleet/*.json` reader/writer without Bun CLI cold-start
//   downloader.rs    — Resumable SHA-256 asset downloads via Takanawa
//   exec_channel.rs  — Framed AF_VSOCK kwtty host <-> guest command transport
//   lifecycle.rs     — Persisted enabled/background preferences, status state machine & log ring
//   ffi.rs / jni_bridge.rs — Ultra-thin 3-function JSON bridges for iOS (C FFI) and Android (JNI)
//   vm/              — Embedded V8 + unkernel.wasm engine, sparse ext4 disk, 9p host FS,
//                      host-loopback net, and multi-Isolate SMP worker runtime
pub mod benchmark;
pub mod commands;
pub mod downloader;
pub mod exec_channel;
pub mod ffi;
pub mod guest_settings;
pub mod host_bridge;
pub mod lifecycle;
pub mod manager;
pub mod vm;

#[cfg(target_os = "android")]
mod jni_bridge;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use vm::{DefaultV8Backend, UnkernelV8Vm};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapMode {
    #[default]
    Zswap,
    Zram,
    None,
}

impl SwapMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Zswap => "zswap",
            Self::Zram => "zram",
            Self::None => "none",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "zswap" => Some(Self::Zswap),
            "zram" => Some(Self::Zram),
            "none" | "off" | "disabled" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostMountConfig {
    pub guest_path: String,
    pub host_path: String,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Clone, Debug)]
pub struct VmConfigOwned {
    pub memory_mib: u32,
    pub code_range_mib: u32,
    pub cpus: u32,
    pub swap_mode: SwapMode,
    pub swap_size_mib: Option<u32>,
    pub enable_trap_handler: bool,
    pub detach_jit_after_init: bool,
    pub enable_network: bool,
    pub enable_shm: bool,
    pub kernel_wasm_path: String,
    pub distro_disk_path: Option<String>,
    pub distro_sha256: Option<String>,
    pub data_disk_path: Option<String>,
    pub restore_snapshot_path: Option<String>,
    pub host_mounts: Vec<HostMountConfig>,
    pub host_platform: String,
    pub version_name: String,
    pub disable_jit_tail: bool,
}

impl Default for VmConfigOwned {
    fn default() -> Self {
        Self {
            memory_mib: 512,
            code_range_mib: 192,
            cpus: 1,
            swap_mode: SwapMode::Zswap,
            swap_size_mib: None,
            enable_trap_handler: false,
            detach_jit_after_init: false,
            enable_network: true,
            enable_shm: true,
            kernel_wasm_path: String::new(),
            distro_disk_path: None,
            distro_sha256: None,
            data_disk_path: None,
            restore_snapshot_path: None,
            host_mounts: Vec::new(),
            host_platform: std::env::consts::OS.to_string(),
            version_name: "0.0.0".to_string(),
            disable_jit_tail: false,
        }
    }
}

pub trait VmHandle: Send + Sync {
    fn is_running(&self) -> bool;
    fn channel_write(&self, data: &[u8]) -> usize;
    fn channel_read(&self, dst: &mut [u8], timeout_ms: u32) -> i64;
    fn stop(&self);

    /// Invokes a structured host <-> guest-boot.js control RPC (stats, snapshot, shm, connect, etc.).
    fn call_control(
        &self,
        _method: &str,
        _params_json: &str,
        _timeout: Duration,
    ) -> Result<String, String> {
        Err("VM control channel is not supported by this backend".to_string())
    }
}

pub trait VmBackend: Send + Sync {
    fn is_isolate_initialized(&self) -> bool {
        false
    }

    fn start(
        &self,
        cfg: VmConfigOwned,
        console_log_path: Option<&Path>,
    ) -> Result<Arc<dyn VmHandle>, String>;
}
