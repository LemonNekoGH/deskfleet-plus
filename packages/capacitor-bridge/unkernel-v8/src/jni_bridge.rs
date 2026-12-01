// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Android JNI bindings exposing the shared UnkernelManager to Kotlin (`UnkernelV8Native`).
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use jni::JNIEnv;
use jni::JavaVM;
use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jint, jlong, jstring};
use serde::Deserialize;

use crate::DefaultV8Backend;
use crate::commands;
use crate::manager::{HostHooks, HostNetworkInfo, ManagerConfig, StagedGuestFile, UnkernelManager};

struct JniHooks {
    jvm: JavaVM,
    callback: GlobalRef,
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

#[derive(Deserialize)]
struct StagedFileWire {
    #[serde(rename = "guestPath")]
    guest_path: String,
    #[serde(rename = "contentBase64")]
    content_base64: String,
    #[serde(rename = "modeOctal", default = "default_mode")]
    mode_octal: u32,
}

fn default_mode() -> u32 {
    0o644
}

impl JniHooks {
    fn call_void_str(&self, method: &str, arg: &str) {
        let Ok(mut env) = self.jvm.attach_current_thread() else {
            return;
        };
        let Ok(jstr) = env.new_string(arg) else {
            return;
        };
        let _ = env.call_method(
            self.callback.as_obj(),
            method,
            "(Ljava/lang/String;)V",
            &[JValue::Object(&jstr)],
        );
        let _ = env.exception_clear();
    }

    fn call_string_noarg(&self, method: &str) -> Option<String> {
        let mut env = self.jvm.attach_current_thread().ok()?;
        let res = env
            .call_method(self.callback.as_obj(), method, "()Ljava/lang/String;", &[])
            .ok()?;
        let obj = res.l().ok()?;
        if obj.is_null() {
            return None;
        }
        let jstr = JString::from(obj);
        let out = env.get_string(&jstr).ok().map(String::from);
        let _ = env.exception_clear();
        out
    }
}

impl HostHooks for JniHooks {
    fn on_log(&self, chunk: &str) {
        self.call_void_str("onLog", chunk);
    }

    fn on_state_changed(&self, state_json: &str) {
        self.call_void_str("onStateChanged", state_json);
    }

    fn before_vm_start(&self, interactive: bool) -> Result<(), String> {
        let mut env = self
            .jvm
            .attach_current_thread()
            .map_err(|e| format!("JNI attach failed: {e}"))?;
        let res = env
            .call_method(
                self.callback.as_obj(),
                "beforeVmStart",
                "(Z)Ljava/lang/String;",
                &[JValue::Bool(if interactive { 1 } else { 0 })],
            )
            .map_err(|e| format!("beforeVmStart call failed: {e}"))?;
        let obj = res.l().map_err(|e| format!("beforeVmStart return: {e}"))?;
        if obj.is_null() {
            Ok(())
        } else {
            let jstr = JString::from(obj);
            let msg = env
                .get_string(&jstr)
                .map(String::from)
                .unwrap_or_else(|_| "beforeVmStart failed".into());
            let _ = env.exception_clear();
            if msg.is_empty() { Ok(()) } else { Err(msg) }
        }
    }

    fn after_vm_stop(&self) {
        if let Ok(mut env) = self.jvm.attach_current_thread() {
            let _ = env.call_method(self.callback.as_obj(), "afterVmStop", "()V", &[]);
            let _ = env.exception_clear();
        }
    }

    fn resolve_host_network(&self) -> HostNetworkInfo {
        let Some(raw) = self.call_string_noarg("resolveHostNetworkJson") else {
            return HostNetworkInfo::default();
        };
        let Ok(wire) = serde_json::from_str::<HostNetworkWire>(&raw) else {
            return HostNetworkInfo::default();
        };
        HostNetworkInfo {
            dns_servers: wire.dns,
            http_proxy: wire.http_proxy,
            https_proxy: wire.https_proxy,
        }
    }

    fn extra_daemon_env(&self) -> Vec<(String, String)> {
        let Some(raw) = self.call_string_noarg("extraDaemonEnvJson") else {
            return Vec::new();
        };
        let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&raw) else {
            return Vec::new();
        };
        let mut pairs: Vec<(String, String)> = map.into_iter().collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
    }

    fn staged_guest_files(&self) -> Vec<StagedGuestFile> {
        let Some(raw) = self.call_string_noarg("stagedGuestFilesJson") else {
            return Vec::new();
        };
        let Ok(items) = serde_json::from_str::<Vec<StagedFileWire>>(&raw) else {
            return Vec::new();
        };
        items
            .into_iter()
            .filter_map(|item| {
                let bytes = BASE64_STANDARD
                    .decode(item.content_base64.as_bytes())
                    .ok()?;
                Some(StagedGuestFile {
                    guest_path: item.guest_path,
                    content: bytes,
                    mode_octal: item.mode_octal,
                })
            })
            .collect()
    }

    fn extra_apt_packages(&self) -> Vec<String> {
        let Some(raw) = self.call_string_noarg("extraAptPackagesJson") else {
            return Vec::new();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }
}

fn read_jstring(env: &mut JNIEnv, s: JString) -> Option<String> {
    if s.is_null() {
        return None;
    }
    env.get_string(&s).ok().map(String::from)
}

fn throw_illegal_state(env: &mut JNIEnv, msg: &str) {
    let _ = env.throw_new("java/lang/IllegalStateException", msg);
}

fn new_jstring_or_null(env: &mut JNIEnv, s: &str) -> jstring {
    env.new_string(s)
        .map(|js| js.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn handle_ref<'a>(handle: jlong) -> Option<&'a Arc<UnkernelManager>> {
    if handle == 0 {
        None
    } else {
        Some(unsafe { &*(handle as *const Arc<UnkernelManager>) })
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeCreate(
    mut env: JNIEnv,
    _class: JClass,
    vm_dir: JString,
    version_name: JString,
    fallback_machine_name: JString,
    physical_memory_bytes: jlong,
    enable_trap_handler: jboolean,
    guest_image_base_url: JString,
    daemon_release_base_url: JString,
    callbacks: JObject,
) -> jlong {
    let res = std::panic::catch_unwind(AssertUnwindSafe(|| -> Result<jlong, String> {
        let vm_dir_str =
            read_jstring(&mut env, vm_dir).ok_or_else(|| "vmDir is required".to_string())?;
        let version = read_jstring(&mut env, version_name).unwrap_or_else(|| "0.0.0".into());
        let fallback =
            read_jstring(&mut env, fallback_machine_name).unwrap_or_else(|| "Android".into());
        let guest_base = read_jstring(&mut env, guest_image_base_url).filter(|s| !s.is_empty());
        let daemon_base = read_jstring(&mut env, daemon_release_base_url).filter(|s| !s.is_empty());

        let hooks: Arc<dyn HostHooks> = if callbacks.is_null() {
            struct NoopHooks;
            impl HostHooks for NoopHooks {}
            Arc::new(NoopHooks)
        } else {
            let jvm = env
                .get_java_vm()
                .map_err(|e| format!("get_java_vm failed: {e}"))?;
            let global = env
                .new_global_ref(callbacks)
                .map_err(|e| format!("new_global_ref failed: {e}"))?;
            Arc::new(JniHooks {
                jvm,
                callback: global,
            })
        };

        let mgr = UnkernelManager::new(
            ManagerConfig {
                vm_dir: PathBuf::from(vm_dir_str),
                version_name: version,
                fallback_machine_name: fallback,
                physical_memory_bytes: physical_memory_bytes.max(0) as u64,
                enable_trap_handler: enable_trap_handler != 0,
                detach_jit_after_init: false,
                guest_image_base_url: guest_base,
                daemon_release_base_url: daemon_base,
                initial_enabled_override: None,
            },
            hooks,
            Arc::new(DefaultV8Backend),
        );
        Ok(Box::into_raw(Box::new(mgr)) as jlong)
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(msg)) => {
            throw_illegal_state(&mut env, &msg);
            0
        }
        Err(_) => {
            throw_illegal_state(&mut env, "Rust panic in nativeCreate");
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeDestroy(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if handle != 0 {
        let _ = std::panic::catch_unwind(|| {
            let boxed = unsafe { Box::from_raw(handle as *mut Arc<UnkernelManager>) };
            boxed.stop();
        });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeIsRunning(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jboolean {
    let running = handle_ref(handle).is_some_and(|m| m.is_vm_running());
    if running { 1 } else { 0 }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeStateJson(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let Some(mgr) = handle_ref(handle) else {
        return new_jstring_or_null(&mut env, r#"{"enabled":false,"status":"stopped"}"#);
    };
    new_jstring_or_null(&mut env, &mgr.state_json())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeRecentLogs(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let Some(mgr) = handle_ref(handle) else {
        return new_jstring_or_null(&mut env, "");
    };
    new_jstring_or_null(&mut env, &mgr.recent_logs())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeAutoStartIfEnabled(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if let Some(mgr) = handle_ref(handle) {
        mgr.auto_start_if_enabled();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeSetEnabled(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    enabled: jboolean,
) -> jstring {
    let Some(mgr) = handle_ref(handle) else {
        return new_jstring_or_null(&mut env, r#"{"enabled":false,"status":"stopped"}"#);
    };
    new_jstring_or_null(&mut env, &mgr.set_enabled(enabled != 0))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeStart(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    interactive: jboolean,
) -> jstring {
    let Some(mgr) = handle_ref(handle) else {
        return new_jstring_or_null(&mut env, r#"{"enabled":false,"status":"stopped"}"#);
    };
    new_jstring_or_null(&mut env, &mgr.start(interactive != 0))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeStop(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if let Some(mgr) = handle_ref(handle) {
        mgr.stop();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeStatusJson(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let Some(mgr) = handle_ref(handle) else {
        return new_jstring_or_null(&mut env, r#"{"machineName":"Android","registrations":[]}"#);
    };
    new_jstring_or_null(&mut env, &mgr.status_json())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativePrepareEnrollment(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    server_url: JString,
    team_id: JString,
) -> jstring {
    let Some(mgr) = handle_ref(handle) else {
        throw_illegal_state(&mut env, "Unkernel manager not initialized");
        return std::ptr::null_mut();
    };
    let Some(server) = read_jstring(&mut env, server_url) else {
        throw_illegal_state(&mut env, "Missing serverUrl");
        return std::ptr::null_mut();
    };
    let Some(team) = read_jstring(&mut env, team_id) else {
        throw_illegal_state(&mut env, "Missing teamId");
        return std::ptr::null_mut();
    };
    match mgr.prepare_enrollment_json(&server, &team) {
        Ok(json) => new_jstring_or_null(&mut env, &json),
        Err(err) => {
            throw_illegal_state(&mut env, &err);
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeEnroll(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    server_url: JString,
    machine_id: JString,
    team_id: JString,
    token: JString,
    origin_id: JString,
) -> jstring {
    let Some(mgr) = handle_ref(handle) else {
        throw_illegal_state(&mut env, "Unkernel manager not initialized");
        return std::ptr::null_mut();
    };
    let (Some(server), Some(mid), Some(tid), Some(tok), Some(oid)) = (
        read_jstring(&mut env, server_url),
        read_jstring(&mut env, machine_id),
        read_jstring(&mut env, team_id),
        read_jstring(&mut env, token),
        read_jstring(&mut env, origin_id),
    ) else {
        throw_illegal_state(&mut env, "Missing enrollment parameters");
        return std::ptr::null_mut();
    };
    let creds = commands::credentials_json(&mid, &tid, &tok, &oid);
    match mgr.enroll_json(&server, &creds) {
        Ok(json) => new_jstring_or_null(&mut env, &json),
        Err(err) => {
            throw_illegal_state(&mut env, &err);
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeSettings(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    args_json: JString,
) -> jstring {
    let Some(mgr) = handle_ref(handle) else {
        throw_illegal_state(&mut env, "Unkernel manager not initialized");
        return std::ptr::null_mut();
    };
    let raw = read_jstring(&mut env, args_json).unwrap_or_else(|| "[]".into());
    let args: Vec<String> = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            throw_illegal_state(&mut env, &format!("Invalid settings args: {e}"));
            return std::ptr::null_mut();
        }
    };
    match mgr.settings_json(&args) {
        Ok(json) => new_jstring_or_null(&mut env, &json),
        Err(err) => {
            throw_illegal_state(&mut env, &err);
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeExecGuestJson(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    command: JString,
    timeout_secs: jint,
) -> jstring {
    let Some(mgr) = handle_ref(handle) else {
        throw_illegal_state(&mut env, "Unkernel manager not initialized");
        return std::ptr::null_mut();
    };
    let Some(cmd) = read_jstring(&mut env, command) else {
        throw_illegal_state(&mut env, "Missing command");
        return std::ptr::null_mut();
    };
    match mgr.exec_guest_raw(&cmd, timeout_secs.max(1) as u64) {
        Ok(outcome) => {
            let payload = serde_json::json!({
                "exitCode": outcome.exit_code,
                "output": outcome.output,
            })
            .to_string();
            new_jstring_or_null(&mut env, &payload)
        }
        Err(err) => {
            throw_illegal_state(&mut env, &err);
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeRefreshCapabilities(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if let Some(mgr) = handle_ref(handle) {
        mgr.refresh_capabilities_async();
    }
}
