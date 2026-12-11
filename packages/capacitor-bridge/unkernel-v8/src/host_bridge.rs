// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Host-to-Rust configuration & callback bridge shared by iOS (C FFI) and Android (JNI).
use std::collections::HashMap;
use std::path::PathBuf;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::Deserialize;

use crate::commands::ProxyConfig;
use crate::{HostMountConfig, SwapMode};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostNetworkInfo {
    #[serde(default, alias = "dns")]
    pub dns_servers: Vec<String>,
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
}

impl HostNetworkInfo {
    pub fn proxy_config(&self) -> Option<ProxyConfig> {
        let http = self.http_proxy.clone().filter(|s| !s.trim().is_empty());
        let https = self.https_proxy.clone().filter(|s| !s.trim().is_empty()).or_else(|| http.clone());
        let cfg = ProxyConfig { http_proxy: http, https_proxy: https };
        cfg.has_any().then_some(cfg)
    }

    pub fn primary_proxy_url(&self) -> Option<String> {
        self.proxy_config().and_then(|p| p.https_proxy.or(p.http_proxy))
    }
}

#[derive(Clone, Debug)]
pub struct StagedGuestFile {
    pub guest_path: String,
    pub content: Vec<u8>,
    pub mode_octal: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagerConfig {
    pub vm_dir: PathBuf,
    #[serde(default = "default_version")]
    pub version_name: String,
    #[serde(default = "default_machine_name")]
    pub fallback_machine_name: String,
    #[serde(default)]
    pub physical_memory_bytes: u64,
    #[serde(default)]
    pub enable_trap_handler: bool,
    #[serde(default)]
    pub detach_jit_after_init: bool,
    #[serde(default)]
    pub guest_image_base_url: Option<String>,
    #[serde(default)]
    pub daemon_release_base_url: Option<String>,
    #[serde(default)]
    pub initial_enabled_override: Option<bool>,
    #[serde(default)]
    pub cpus: Option<u32>,
    #[serde(default)]
    pub swap_mode: Option<SwapMode>,
    #[serde(default)]
    pub swap_size_mib: Option<u32>,
    #[serde(default)]
    pub enable_shm: Option<bool>,
    #[serde(default)]
    pub enable_snapshots: Option<bool>,
    #[serde(default)]
    pub host_mounts: Vec<HostMountConfig>,
}

fn default_version() -> String { "0.0.0".into() }
fn default_machine_name() -> String { "Mobile".into() }

pub trait HostHooks: Send + Sync {
    fn on_log(&self, _chunk: &str) {}
    fn on_state_changed(&self, _state_json: &str) {}
    fn before_vm_start(&self, _interactive: bool) -> Result<(), String> { Ok(()) }
    fn after_vm_stop(&self) {}
    fn resolve_host_network(&self) -> HostNetworkInfo { HostNetworkInfo::default() }
    fn extra_daemon_env(&self) -> Vec<(String, String)> { Vec::new() }
    fn staged_guest_files(&self) -> Vec<StagedGuestFile> { Vec::new() }
    fn extra_apt_packages(&self) -> Vec<String> { Vec::new() }
    fn local_asset_override(&self, _filename: &str) -> Option<PathBuf> { None }
    fn has_external_existing_setup(&self) -> bool { false }
}

/// Collapses all 8 platform callbacks into 2 uniform primitives: `on_event` + `host_call`.
pub struct JsonHostBridge<E, Q> {
    on_event: E,
    host_call: Q,
}

impl<E, Q> JsonHostBridge<E, Q>
where
    E: Fn(&str, &str) + Send + Sync,
    Q: Fn(&str, &str) -> Result<Option<String>, String> + Send + Sync,
{
    pub fn new(on_event: E, host_call: Q) -> Self {
        Self { on_event, host_call }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StagedFileWire {
    guest_path: String,
    content_base64: String,
    #[serde(default = "default_file_mode")]
    mode_octal: u32,
}

fn default_file_mode() -> u32 { 0o644 }

impl<E, Q> HostHooks for JsonHostBridge<E, Q>
where
    E: Fn(&str, &str) + Send + Sync,
    Q: Fn(&str, &str) -> Result<Option<String>, String> + Send + Sync,
{
    fn on_log(&self, chunk: &str) { (self.on_event)("log", chunk); }
    fn on_state_changed(&self, state_json: &str) { (self.on_event)("state", state_json); }
    fn after_vm_stop(&self) { (self.on_event)("vm_stopped", ""); }

    fn before_vm_start(&self, interactive: bool) -> Result<(), String> {
        let arg = if interactive { "true" } else { "false" };
        match (self.host_call)("before_vm_start", arg)? {
            Some(msg) if !msg.is_empty() => Err(msg),
            _ => Ok(()),
        }
    }

    fn resolve_host_network(&self) -> HostNetworkInfo {
        (self.host_call)("host_network", "")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    fn extra_daemon_env(&self) -> Vec<(String, String)> {
        let Some(raw) = (self.host_call)("daemon_env", "").ok().flatten() else {
            return Vec::new();
        };
        let mut pairs: Vec<(String, String)> = serde_json::from_str::<HashMap<String, String>>(&raw)
            .unwrap_or_default()
            .into_iter()
            .collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
    }

    fn staged_guest_files(&self) -> Vec<StagedGuestFile> {
        let Some(raw) = (self.host_call)("staged_files", "").ok().flatten() else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<StagedFileWire>>(&raw)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|item| {
                let content = BASE64_STANDARD.decode(item.content_base64.as_bytes()).ok()?;
                Some(StagedGuestFile {
                    guest_path: item.guest_path,
                    content,
                    mode_octal: item.mode_octal,
                })
            })
            .collect()
    }

    fn extra_apt_packages(&self) -> Vec<String> {
        (self.host_call)("apt_packages", "")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    fn local_asset_override(&self, filename: &str) -> Option<PathBuf> {
        (self.host_call)("asset_override", filename)
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }

    fn has_external_existing_setup(&self) -> bool {
        (self.host_call)("has_external_setup", "")
            .ok()
            .flatten()
            .is_some_and(|s| s.trim() == "true")
    }
}
