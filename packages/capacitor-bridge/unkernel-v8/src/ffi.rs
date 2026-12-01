// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// C ABI exports for both the low-level V8 VM handle and the high-level unified UnkernelManager.
// Safety contract: all raw pointers passed from C/Swift must be either NULL or valid for the
// duration of the call, and handles must come from the matching `*_start`/`*_create` function.
#![allow(clippy::missing_safety_doc)]
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;

use crate::commands;
use crate::manager::{HostHooks, HostNetworkInfo, ManagerConfig, UnkernelManager};
use crate::{DefaultV8Backend, UnkernelV8Vm, VmConfigOwned};

#[repr(C)]
pub struct UnkernelV8Config {
    pub memory_mib: u32,
    pub code_range_mib: u32,
    pub enable_trap_handler: bool,
    pub detach_jit_after_init: bool,
    pub enable_network: bool,
    pub kernel_wasm_path: *const c_char,
    pub distro_disk_path: *const c_char,
    pub data_disk_path: *const c_char,
    pub console_log_path: *const c_char,
}

#[repr(C)]
pub struct UnkernelManagerConfigC {
    pub vm_dir: *const c_char,
    pub version_name: *const c_char,
    pub fallback_machine_name: *const c_char,
    pub physical_memory_bytes: u64,
    pub enable_trap_handler: bool,
    pub detach_jit_after_init: bool,
    pub guest_image_base_url: *const c_char,
    pub daemon_release_base_url: *const c_char,
    /// -1 = unset, 0 = false, 1 = true
    pub initial_enabled_override: i32,
}

#[repr(C)]
pub struct UnkernelManagerCallbacksC {
    pub user_data: *mut c_void,
    pub on_log: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize)>,
    pub on_state_changed: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize)>,
    pub before_vm_start:
        Option<unsafe extern "C" fn(*mut c_void, bool, *mut c_char, usize) -> bool>,
    pub after_vm_stop: Option<unsafe extern "C" fn(*mut c_void)>,
    pub resolve_host_network:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> usize>,
    pub extra_daemon_env: Option<unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> usize>,
    pub local_asset_override:
        Option<unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_char, usize) -> usize>,
    pub has_external_setup: Option<unsafe extern "C" fn(*mut c_void) -> bool>,
}

pub struct UnkernelManagerHandle {
    inner: Arc<UnkernelManager>,
}

struct CHooks {
    user_data: usize,
    on_log: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize)>,
    on_state_changed: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize)>,
    before_vm_start: Option<unsafe extern "C" fn(*mut c_void, bool, *mut c_char, usize) -> bool>,
    after_vm_stop: Option<unsafe extern "C" fn(*mut c_void)>,
    resolve_host_network: Option<unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> usize>,
    extra_daemon_env: Option<unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> usize>,
    local_asset_override:
        Option<unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_char, usize) -> usize>,
    has_external_setup: Option<unsafe extern "C" fn(*mut c_void) -> bool>,
}

#[derive(Deserialize)]
struct HostNetworkWire {
    #[serde(default)]
    dns: Vec<String>,
    #[serde(rename = "httpProxy")]
    http_proxy: Option<String>,
    #[serde(rename = "httpsProxy")]
    https_proxy: Option<String>,
}

impl CHooks {
    fn from_c(cb: &UnkernelManagerCallbacksC) -> Self {
        Self {
            user_data: cb.user_data as usize,
            on_log: cb.on_log,
            on_state_changed: cb.on_state_changed,
            before_vm_start: cb.before_vm_start,
            after_vm_stop: cb.after_vm_stop,
            resolve_host_network: cb.resolve_host_network,
            extra_daemon_env: cb.extra_daemon_env,
            local_asset_override: cb.local_asset_override,
            has_external_setup: cb.has_external_setup,
        }
    }

    fn ptr(&self) -> *mut c_void {
        self.user_data as *mut c_void
    }
}

impl HostHooks for CHooks {
    fn on_log(&self, chunk: &str) {
        if let Some(f) = self.on_log {
            unsafe { f(self.ptr(), chunk.as_ptr(), chunk.len()) };
        }
    }

    fn on_state_changed(&self, state_json: &str) {
        if let Some(f) = self.on_state_changed {
            unsafe { f(self.ptr(), state_json.as_ptr(), state_json.len()) };
        }
    }

    fn before_vm_start(&self, interactive: bool) -> Result<(), String> {
        let Some(f) = self.before_vm_start else {
            return Ok(());
        };
        let mut err_buf = vec![0u8; 1024];
        let ok = unsafe {
            f(
                self.ptr(),
                interactive,
                err_buf.as_mut_ptr().cast::<c_char>(),
                err_buf.len(),
            )
        };
        if ok {
            Ok(())
        } else {
            let msg = unsafe { CStr::from_ptr(err_buf.as_ptr().cast::<c_char>()) }
                .to_string_lossy()
                .into_owned();
            Err(if msg.is_empty() {
                "Host pre-start check failed".to_string()
            } else {
                msg
            })
        }
    }

    fn after_vm_stop(&self) {
        if let Some(f) = self.after_vm_stop {
            unsafe { f(self.ptr()) };
        }
    }

    fn resolve_host_network(&self) -> HostNetworkInfo {
        let Some(f) = self.resolve_host_network else {
            return HostNetworkInfo::default();
        };
        let mut buf = vec![0u8; 4096];
        let written = unsafe { f(self.ptr(), buf.as_mut_ptr().cast::<c_char>(), buf.len()) };
        if written == 0 {
            return HostNetworkInfo::default();
        }
        let slice = &buf[..written.min(buf.len())];
        let Ok(wire) = serde_json::from_slice::<HostNetworkWire>(slice) else {
            return HostNetworkInfo::default();
        };
        HostNetworkInfo {
            dns_servers: wire.dns,
            http_proxy: wire.http_proxy,
            https_proxy: wire.https_proxy,
        }
    }

    fn extra_daemon_env(&self) -> Vec<(String, String)> {
        let Some(f) = self.extra_daemon_env else {
            return Vec::new();
        };
        let mut buf = vec![0u8; 4096];
        let written = unsafe { f(self.ptr(), buf.as_mut_ptr().cast::<c_char>(), buf.len()) };
        if written == 0 {
            return Vec::new();
        }
        let slice = &buf[..written.min(buf.len())];
        let Ok(map) = serde_json::from_slice::<HashMap<String, String>>(slice) else {
            return Vec::new();
        };
        let mut pairs: Vec<(String, String)> = map.into_iter().collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
    }

    fn local_asset_override(&self, filename: &str) -> Option<PathBuf> {
        let f = self.local_asset_override?;
        let c_name = CString::new(filename).ok()?;
        let mut buf = vec![0u8; 2048];
        let written = unsafe {
            f(
                self.ptr(),
                c_name.as_ptr(),
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len(),
            )
        };
        if written == 0 {
            return None;
        }
        let s = String::from_utf8_lossy(&buf[..written.min(buf.len())])
            .trim()
            .to_string();
        if s.is_empty() {
            None
        } else {
            Some(PathBuf::from(s))
        }
    }

    fn has_external_existing_setup(&self) -> bool {
        self.has_external_setup
            .is_some_and(|f| unsafe { f(self.ptr()) })
    }
}

unsafe fn set_error(buf: *mut c_char, buf_len: usize, msg: &str) {
    if buf.is_null() || buf_len == 0 {
        return;
    }
    let bytes = msg.as_bytes();
    let n = bytes.len().min(buf_len - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cast::<u8>(), n);
        *buf.add(n) = 0;
    }
}

unsafe fn opt_cstr(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    if s.is_empty() { None } else { Some(s) }
}

fn into_c_string(s: String) -> *mut c_char {
    let clean = s.replace('\0', "");
    CString::new(clean)
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_string_free(ptr: *mut c_char) {
    if !ptr.is_null() {
        let _ = unsafe { CString::from_raw(ptr) };
    }
}

// --- Low-level VM C FFI ---

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_v8_start(
    config: *const UnkernelV8Config,
    error_buf: *mut c_char,
    error_buf_len: usize,
) -> *mut UnkernelV8Vm {
    if config.is_null() {
        unsafe { set_error(error_buf, error_buf_len, "unkernel_v8 config is NULL") };
        return std::ptr::null_mut();
    }
    let cfg_ref = unsafe { &*config };
    let Some(kernel_wasm_path) = (unsafe { opt_cstr(cfg_ref.kernel_wasm_path) }) else {
        unsafe { set_error(error_buf, error_buf_len, "kernel_wasm_path is required") };
        return std::ptr::null_mut();
    };
    let distro_disk_path = unsafe { opt_cstr(cfg_ref.distro_disk_path) };
    let data_disk_path = unsafe { opt_cstr(cfg_ref.data_disk_path) };
    let console_log_path = unsafe { opt_cstr(cfg_ref.console_log_path) };

    let owned = VmConfigOwned {
        memory_mib: cfg_ref.memory_mib,
        code_range_mib: cfg_ref.code_range_mib,
        enable_trap_handler: cfg_ref.enable_trap_handler,
        detach_jit_after_init: cfg_ref.detach_jit_after_init,
        enable_network: cfg_ref.enable_network,
        kernel_wasm_path,
        distro_disk_path,
        data_disk_path,
    };

    match UnkernelV8Vm::start(owned, console_log_path.as_deref().map(std::path::Path::new)) {
        Ok(vm) => Box::into_raw(Box::new(vm)),
        Err(msg) => {
            unsafe { set_error(error_buf, error_buf_len, &msg) };
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_v8_is_running(vm: *mut UnkernelV8Vm) -> bool {
    if vm.is_null() {
        return false;
    }
    unsafe { (*vm).is_running() }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_v8_channel_write(
    vm: *mut UnkernelV8Vm,
    data: *const u8,
    len: usize,
) -> usize {
    if vm.is_null() || data.is_null() || len == 0 {
        return 0;
    }
    let slice = unsafe { std::slice::from_raw_parts(data, len) };
    unsafe { (*vm).channel_write(slice) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_v8_channel_read(
    vm: *mut UnkernelV8Vm,
    buf: *mut u8,
    max_len: usize,
    timeout_ms: u32,
) -> i64 {
    if vm.is_null() || buf.is_null() || max_len == 0 {
        return -1;
    }
    let slice = unsafe { std::slice::from_raw_parts_mut(buf, max_len) };
    unsafe { (*vm).channel_read(slice, timeout_ms) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_v8_stop(vm: *mut UnkernelV8Vm) {
    if vm.is_null() {
        return;
    }
    let boxed = unsafe { Box::from_raw(vm) };
    boxed.stop();
}

// --- High-level unified UnkernelManager C FFI ---

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_create(
    config: *const UnkernelManagerConfigC,
    callbacks: *const UnkernelManagerCallbacksC,
    error_buf: *mut c_char,
    error_buf_len: usize,
) -> *mut UnkernelManagerHandle {
    if config.is_null() {
        unsafe { set_error(error_buf, error_buf_len, "manager config is NULL") };
        return std::ptr::null_mut();
    }
    let cfg = unsafe { &*config };
    let Some(vm_dir) = (unsafe { opt_cstr(cfg.vm_dir) }) else {
        unsafe { set_error(error_buf, error_buf_len, "vm_dir is required") };
        return std::ptr::null_mut();
    };
    let version_name = unsafe { opt_cstr(cfg.version_name) }.unwrap_or_else(|| "0.0.0".into());
    let fallback_machine_name =
        unsafe { opt_cstr(cfg.fallback_machine_name) }.unwrap_or_else(|| "Mobile".into());
    let guest_image_base_url = unsafe { opt_cstr(cfg.guest_image_base_url) };
    let daemon_release_base_url = unsafe { opt_cstr(cfg.daemon_release_base_url) };
    let initial_enabled_override = match cfg.initial_enabled_override {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };

    let hooks: Arc<dyn HostHooks> = if callbacks.is_null() {
        struct NoopHooks;
        impl HostHooks for NoopHooks {}
        Arc::new(NoopHooks)
    } else {
        Arc::new(CHooks::from_c(unsafe { &*callbacks }))
    };

    let manager = UnkernelManager::new(
        ManagerConfig {
            vm_dir: PathBuf::from(vm_dir),
            version_name,
            fallback_machine_name,
            physical_memory_bytes: cfg.physical_memory_bytes,
            enable_trap_handler: cfg.enable_trap_handler,
            detach_jit_after_init: cfg.detach_jit_after_init,
            guest_image_base_url,
            daemon_release_base_url,
            initial_enabled_override,
        },
        hooks,
        Arc::new(DefaultV8Backend),
    );
    Box::into_raw(Box::new(UnkernelManagerHandle { inner: manager }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_destroy(handle: *mut UnkernelManagerHandle) {
    if !handle.is_null() {
        let boxed = unsafe { Box::from_raw(handle) };
        boxed.inner.stop();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_state_json(
    handle: *mut UnkernelManagerHandle,
) -> *mut c_char {
    if handle.is_null() {
        return std::ptr::null_mut();
    }
    into_c_string(unsafe { (*handle).inner.state_json() })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_recent_logs(
    handle: *mut UnkernelManagerHandle,
) -> *mut c_char {
    if handle.is_null() {
        return std::ptr::null_mut();
    }
    into_c_string(unsafe { (*handle).inner.recent_logs() })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_auto_start_if_enabled(
    handle: *mut UnkernelManagerHandle,
) {
    if !handle.is_null() {
        unsafe { (*handle).inner.auto_start_if_enabled() };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_set_enabled(
    handle: *mut UnkernelManagerHandle,
    enabled: bool,
) -> *mut c_char {
    if handle.is_null() {
        return std::ptr::null_mut();
    }
    into_c_string(unsafe { (*handle).inner.set_enabled(enabled) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_start(
    handle: *mut UnkernelManagerHandle,
    interactive: bool,
) -> *mut c_char {
    if handle.is_null() {
        return std::ptr::null_mut();
    }
    into_c_string(unsafe { (*handle).inner.start(interactive) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_stop(handle: *mut UnkernelManagerHandle) {
    if !handle.is_null() {
        unsafe { (*handle).inner.stop() };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_status_json(
    handle: *mut UnkernelManagerHandle,
) -> *mut c_char {
    if handle.is_null() {
        return std::ptr::null_mut();
    }
    into_c_string(unsafe { (*handle).inner.status_json() })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_prepare_enrollment(
    handle: *mut UnkernelManagerHandle,
    server_url: *const c_char,
    team_id: *const c_char,
    error_buf: *mut c_char,
    error_buf_len: usize,
) -> *mut c_char {
    if handle.is_null() {
        unsafe { set_error(error_buf, error_buf_len, "manager handle is NULL") };
        return std::ptr::null_mut();
    }
    let Some(server) = (unsafe { opt_cstr(server_url) }) else {
        unsafe { set_error(error_buf, error_buf_len, "server_url is required") };
        return std::ptr::null_mut();
    };
    let Some(team) = (unsafe { opt_cstr(team_id) }) else {
        unsafe { set_error(error_buf, error_buf_len, "team_id is required") };
        return std::ptr::null_mut();
    };
    match unsafe { (*handle).inner.prepare_enrollment_json(&server, &team) } {
        Ok(json) => into_c_string(json),
        Err(err) => {
            unsafe { set_error(error_buf, error_buf_len, &err) };
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_enroll(
    handle: *mut UnkernelManagerHandle,
    server_url: *const c_char,
    machine_id: *const c_char,
    team_id: *const c_char,
    token: *const c_char,
    origin_id: *const c_char,
    error_buf: *mut c_char,
    error_buf_len: usize,
) -> *mut c_char {
    if handle.is_null() {
        unsafe { set_error(error_buf, error_buf_len, "manager handle is NULL") };
        return std::ptr::null_mut();
    }
    let Some(server) = (unsafe { opt_cstr(server_url) }) else {
        unsafe { set_error(error_buf, error_buf_len, "server_url is required") };
        return std::ptr::null_mut();
    };
    let Some(mid) = (unsafe { opt_cstr(machine_id) }) else {
        unsafe { set_error(error_buf, error_buf_len, "machine_id is required") };
        return std::ptr::null_mut();
    };
    let Some(tid) = (unsafe { opt_cstr(team_id) }) else {
        unsafe { set_error(error_buf, error_buf_len, "team_id is required") };
        return std::ptr::null_mut();
    };
    let Some(tok) = (unsafe { opt_cstr(token) }) else {
        unsafe { set_error(error_buf, error_buf_len, "token is required") };
        return std::ptr::null_mut();
    };
    let Some(oid) = (unsafe { opt_cstr(origin_id) }) else {
        unsafe { set_error(error_buf, error_buf_len, "origin_id is required") };
        return std::ptr::null_mut();
    };
    let creds = commands::credentials_json(&mid, &tid, &tok, &oid);
    match unsafe { (*handle).inner.enroll_json(&server, &creds) } {
        Ok(json) => into_c_string(json),
        Err(err) => {
            unsafe { set_error(error_buf, error_buf_len, &err) };
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_settings(
    handle: *mut UnkernelManagerHandle,
    args_json: *const c_char,
    error_buf: *mut c_char,
    error_buf_len: usize,
) -> *mut c_char {
    if handle.is_null() {
        unsafe { set_error(error_buf, error_buf_len, "manager handle is NULL") };
        return std::ptr::null_mut();
    }
    let raw = unsafe { opt_cstr(args_json) }.unwrap_or_else(|| "[]".into());
    let args: Vec<String> = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            unsafe { set_error(error_buf, error_buf_len, &format!("invalid args json: {e}")) };
            return std::ptr::null_mut();
        }
    };
    match unsafe { (*handle).inner.settings_json(&args) } {
        Ok(json) => into_c_string(json),
        Err(err) => {
            unsafe { set_error(error_buf, error_buf_len, &err) };
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_refresh_capabilities(handle: *mut UnkernelManagerHandle) {
    if !handle.is_null() {
        unsafe { (*handle).inner.refresh_capabilities_async() };
    }
}
