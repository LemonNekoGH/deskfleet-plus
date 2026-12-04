// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
//
// Crate layout:
//   manager.rs       — High-level lifecycle, provisioning, and JSON RPC entry point (start here!)
//   commands.rs      — Guest shell command builders & output parsers
//   guest_settings.rs — Direct `/root/.deskfleet/*.json` reader/writer without Bun CLI cold-start
//   downloader.rs    — Resumable SHA-256 asset downloads via Takanawa
//   exec_channel.rs  — Framed AF_VSOCK kwtty host <-> guest command transport
//   lifecycle.rs     — Persisted enabled preference, status state machine & log ring buffer
//   ffi.rs / jni_bridge.rs — Ultra-thin 3-function JSON bridges for iOS (C FFI) and Android (JNI)
//   vm/              — Low-level V8 + unkernel.wasm engine, sparse ext4 disk, host loopback net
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

pub use vm::{DefaultV8Backend, UnkernelV8Vm};

#[derive(Clone, Debug)]
pub struct VmConfigOwned {
    pub memory_mib: u32,
    pub code_range_mib: u32,
    pub enable_trap_handler: bool,
    pub detach_jit_after_init: bool,
    pub enable_network: bool,
    pub kernel_wasm_path: String,
    pub distro_disk_path: Option<String>,
    pub data_disk_path: Option<String>,
}

pub trait VmHandle: Send + Sync {
    fn is_running(&self) -> bool;
    fn channel_write(&self, data: &[u8]) -> usize;
    fn channel_read(&self, dst: &mut [u8], timeout_ms: u32) -> i64;
    fn stop(&self);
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
