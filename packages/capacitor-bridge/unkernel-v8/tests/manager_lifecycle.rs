// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use deskfleet_unkernel_v8::commands::{
    DISTRO_IMAGE_ASSET, DISTRO_IMAGE_SHA256, KERNEL_WASM_ASSET, KERNEL_WASM_SHA256,
};
use deskfleet_unkernel_v8::manager::{JsonHostBridge, ManagerConfig, UnkernelManager};
use deskfleet_unkernel_v8::{VmBackend, VmConfigOwned, VmHandle};

struct MockVm {
    running: AtomicBool,
    rx: Mutex<VecDeque<u8>>,
    commands: Arc<Mutex<Vec<String>>>,
    controls: Arc<Mutex<Vec<(String, String)>>>,
    daemon_started: AtomicBool,
}

impl VmHandle for MockVm {
    fn is_running(&self) -> bool { self.running.load(Ordering::Acquire) }

    fn channel_write(&self, data: &[u8]) -> usize {
        let s = String::from_utf8_lossy(data);
        if let Some((hdr, script)) = s.split_once('\n') {
            let id = hdr.split_whitespace().next().unwrap_or("1");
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
                (0, r#"{"machineName":"TestPhone","registrations":[]}"#.to_string())
            } else if script.contains("prepare-enrollment") {
                (0, r#"{"configured":false,"identity":{"originId":"o1","machineId":"1"},"identityToken":"id-tok","machineName":"TestPhone"}"#.to_string())
            } else if script.contains("enroll --server-url") {
                (0, r#"{"configured":true,"connected":true,"machineId":"m1","teamId":"t1"}"#.to_string())
            } else if script.contains("# DESKFLEET_SETTINGS_OP=read") {
                (
                    0,
                    "FILE remoteAgents MISSING\nFILE worktreePreferences MISSING\nFILE worktreeSettings MISSING\n"
                        .to_string(),
                )
            } else if script.contains("# DESKFLEET_SETTINGS_OP=write") {
                (0, String::new())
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
        let n = dst.len().min(q.len());
        for slot in dst.iter_mut().take(n) {
            *slot = q.pop_front().unwrap();
        }
        n as i64
    }

    fn call_control(&self, op: &str, arg_json: &str, _timeout: std::time::Duration) -> Result<String, String> {
        self.controls.lock().unwrap().push((op.to_string(), arg_json.to_string()));
        match op {
            "snapshot" => {
                let parsed: serde_json::Value = serde_json::from_str(arg_json).unwrap_or_default();
                if let Some(p) = parsed["path"].as_str() {
                    let _ = fs::write(p, b"MOCK_SNAPSHOT");
                }
                let stop = parsed["stop"].as_bool().unwrap_or(false);
                if stop {
                    self.running.store(false, Ordering::Release);
                }
                Ok(serde_json::json!({ "ok": true, "bytes": 13, "elapsedMs": 12.5, "stop": stop }).to_string())
            }
            "stats" => Ok(serde_json::json!({ "cpus": 2, "memoryMiB": 512, "swapMode": "zswap", "restored": false }).to_string()),
            "guest_connect_rpc" => Ok(serde_json::json!({ "text": "pong" }).to_string()),
            "shm_create" => Ok(serde_json::json!({ "handleId": 1, "name": "test" }).to_string()),
            "shm_write" | "shm_close" => Ok(serde_json::json!({ "ok": true }).to_string()),
            "shm_read" => Ok(serde_json::json!({ "text": "hello" }).to_string()),
            "mount_host" => Ok(serde_json::json!({ "mounted": true }).to_string()),
            _ => Ok(r#"{"ok":true}"#.to_string()),
        }
    }

    fn stop(&self) { self.running.store(false, Ordering::Release); }
}

struct MockBackend {
    commands: Arc<Mutex<Vec<String>>>,
    controls: Arc<Mutex<Vec<(String, String)>>>,
    started_configs: Arc<Mutex<Vec<VmConfigOwned>>>,
}

impl MockBackend {
    fn new(commands: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            commands,
            controls: Arc::new(Mutex::new(Vec::new())),
            started_configs: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl VmBackend for MockBackend {
    fn start(&self, cfg: VmConfigOwned, _console: Option<&Path>) -> Result<Arc<dyn VmHandle>, String> {
        self.started_configs.lock().unwrap().push(cfg);
        Ok(Arc::new(MockVm {
            running: AtomicBool::new(true),
            rx: Mutex::new(VecDeque::new()),
            commands: Arc::clone(&self.commands),
            controls: Arc::clone(&self.controls),
            daemon_started: AtomicBool::new(false),
        }))
    }
}

#[test]
fn full_lifecycle_via_json_rpc_and_host_bridge() {
    let dir = std::env::temp_dir().join(format!("deskfleet-manager-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(KERNEL_WASM_ASSET), vec![0u8; 1_000_000]).unwrap();
    fs::write(dir.join(format!("{KERNEL_WASM_ASSET}.sha256")), KERNEL_WASM_SHA256).unwrap();
    fs::write(dir.join(DISTRO_IMAGE_ASSET), vec![0u8; 10_000_000]).unwrap();
    fs::write(dir.join(format!("{DISTRO_IMAGE_ASSET}.sha256")), DISTRO_IMAGE_SHA256).unwrap();

    let cmds = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let before_starts = Arc::new(Mutex::new(0usize));

    let ev_clone = Arc::clone(&events);
    let bs_clone = Arc::clone(&before_starts);
    let hooks = Arc::new(JsonHostBridge::new(
        move |kind, payload| {
            ev_clone.lock().unwrap().push((kind.into(), payload.into()));
        },
        move |op, _arg| match op {
            "before_vm_start" => {
                *bs_clone.lock().unwrap() += 1;
                Ok(None)
            }
            "daemon_env" => Ok(Some(r#"{"DESKFLEET_ANDROID_SCRCPY_SERVER":"/opt/deskfleet/scrcpy-server.jar"}"#.into())),
            "apt_packages" => Ok(Some(r#"["adb"]"#.into())),
            "staged_files" => Ok(Some(r#"[{"guestPath":"/opt/deskfleet/scrcpy-server.jar","contentBase64":"bW9jay1qYXI=","modeOctal":420}]"#.into())),
            _ => Ok(None),
        },
    ));

    let cfg: ManagerConfig = serde_json::from_value(serde_json::json!({
        "vmDir": dir,
        "versionName": "0.25.0",
        "fallbackMachineName": "Pixel",
        "physicalMemoryBytes": 8u64 * (1 << 30),
    }))
    .unwrap();

    let backend = Arc::new(MockBackend::new(Arc::clone(&cmds)));
    let mgr = UnkernelManager::new(cfg, hooks, Arc::clone(&backend) as Arc<dyn VmBackend>);

    let idle: serde_json::Value = serde_json::from_str(&mgr.call_json("status", "{}").unwrap()).unwrap();
    assert_eq!(idle["machineName"], "Pixel");
    let iso_init: serde_json::Value =
        serde_json::from_str(&mgr.call_json("isIsolateInitialized", "{}").unwrap()).unwrap();
    assert_eq!(iso_init["initialized"], false);

    let prepared: serde_json::Value = serde_json::from_str(
        &mgr.call_json("prepareEnrollment", r#"{"serverUrl":"https://fleet.example","teamId":"team-1"}"#).unwrap(),
    ).unwrap();
    assert_eq!(prepared["identityToken"], "id-tok");
    assert_eq!(*before_starts.lock().unwrap(), 1);

    let recorded = cmds.lock().unwrap().join("\n---\n");
    assert!(recorded.contains("DESKFLEET_ANDROID_SCRCPY_SERVER"));
    assert!(recorded.contains("install -y --no-install-recommends 'adb'"));
    assert!(recorded.contains("/opt/deskfleet/scrcpy-server.jar"));

    // Verify default VM config enables zswap, kwshm, SMP, and auto-mounted /mnt/host.
    {
        let configs = backend.started_configs.lock().unwrap();
        let first_cfg = configs.first().unwrap();
        assert_eq!(first_cfg.swap_mode, deskfleet_unkernel_v8::SwapMode::Zswap);
        assert!(first_cfg.enable_shm);
        assert!(first_cfg.host_mounts.iter().any(|m| m.guest_path == "/mnt/host"));
    }

    let enrolled: serde_json::Value = serde_json::from_str(
        &mgr.call_json(
            "enroll",
            r#"{"serverUrl":"https://fleet.example","machineId":"m1","teamId":"t1","token":"secret","originId":"o1"}"#,
        ).unwrap(),
    ).unwrap();
    assert_eq!(enrolled["configured"], true);

    // Runtime stats, vsock connect, kwshm, and 9p host mount RPCs.
    let stats: serde_json::Value =
        serde_json::from_str(&mgr.call_json("runtimeStats", "{}").unwrap()).unwrap();
    assert_eq!(stats["swapMode"], "zswap");

    let rpc: serde_json::Value = serde_json::from_str(
        &mgr.call_json("guestConnect", r#"{"port":18080,"payload":"ping"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(rpc["text"], "pong");

    let shm_created: serde_json::Value = serde_json::from_str(
        &mgr.call_json("shmCreate", r#"{"name":"test","size":4096}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(shm_created["handleId"], 1);
    let shm_read: serde_json::Value = serde_json::from_str(
        &mgr.call_json("shmRead", r#"{"handleId":1,"offset":0,"length":5}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(shm_read["text"], "hello");

    let mounted: serde_json::Value = serde_json::from_str(
        &mgr.call_json("mountHost", r#"{"guestPath":"/mnt/extra","hostPath":"/tmp"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(mounted["mounted"], true);

    // Default background mode is keep_online: onBackground takes a warm non-stopping snapshot and keeps VM running.
    let state_before_bg: serde_json::Value =
        serde_json::from_str(&mgr.call_json("state", "{}").unwrap()).unwrap();
    assert_eq!(state_before_bg["backgroundMode"], "keep_online");
    let bg_keep: serde_json::Value =
        serde_json::from_str(&mgr.call_json("onBackground", "{}").unwrap()).unwrap();
    assert_eq!(bg_keep["backgroundMode"], "keep_online");
    // Wait for async warm snapshot thread to complete.
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !dir.join("vm.snap").exists() && std::time::Instant::now() < wait_deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(dir.join("vm.snap").exists(), "keep_online onBackground should create warm vm.snap");
    let state_after_keep: serde_json::Value =
        serde_json::from_str(&mgr.call_json("state", "{}").unwrap()).unwrap();
    assert_eq!(state_after_keep["status"], "running");

    // Switching to suspend_on_background persists the mode; onBackground stops VM and saves snapshot;
    // onForeground restores VM with restore_snapshot_path set.
    let updated_mode: serde_json::Value = serde_json::from_str(
        &mgr.call_json("setBackgroundMode", r#"{"mode":"suspend_on_background"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(updated_mode["backgroundMode"], "suspend_on_background");

    let bg_suspend: serde_json::Value =
        serde_json::from_str(&mgr.call_json("onBackground", "{}").unwrap()).unwrap();
    assert_eq!(bg_suspend["backgroundMode"], "suspend_on_background");
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < wait_deadline {
        let s: serde_json::Value = serde_json::from_str(&mgr.call_json("state", "{}").unwrap()).unwrap();
        if s["status"] == "stopped" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let suspended_state: serde_json::Value =
        serde_json::from_str(&mgr.call_json("state", "{}").unwrap()).unwrap();
    assert_eq!(suspended_state["status"], "stopped");
    assert!(dir.join("vm.snap").exists());

    let fg_resumed: serde_json::Value =
        serde_json::from_str(&mgr.call_json("onForeground", "{}").unwrap()).unwrap();
    assert!(fg_resumed["status"].is_string());
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < wait_deadline {
        let s: serde_json::Value = serde_json::from_str(&mgr.call_json("state", "{}").unwrap()).unwrap();
        if s["status"] == "running" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let resumed_state: serde_json::Value =
        serde_json::from_str(&mgr.call_json("state", "{}").unwrap()).unwrap();
    assert_eq!(resumed_state["status"], "running");
    {
        let configs = backend.started_configs.lock().unwrap();
        assert!(configs.len() >= 2);
        assert!(configs.last().unwrap().restore_snapshot_path.is_some());
    }

    // Settings read while VM is running (restored from snapshot).
    let settings = mgr.call_json("settings", r#"{"args":["get"]}"#).unwrap();
    assert!(settings.contains("remoteAgents"));

    // Memory warning always takes a stopping snapshot even in keep_online mode.
    mgr.call_json("setBackgroundMode", r#"{"mode":"keep_online"}"#).unwrap();
    let mem_warn: serde_json::Value =
        serde_json::from_str(&mgr.call_json("onMemoryWarning", "{}").unwrap()).unwrap();
    assert!(mem_warn["status"].is_string());
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < wait_deadline {
        let s: serde_json::Value = serde_json::from_str(&mgr.call_json("state", "{}").unwrap()).unwrap();
        if s["status"] == "stopped" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let after_mem_warn: serde_json::Value =
        serde_json::from_str(&mgr.call_json("state", "{}").unwrap()).unwrap();
    assert_eq!(after_mem_warn["status"], "stopped");

    let stopped: serde_json::Value = serde_json::from_str(
        &mgr.call_json("setEnabled", r#"{"enabled":false}"#).unwrap(),
    ).unwrap();
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(stopped["enabled"], false);
    assert!(events.lock().unwrap().iter().any(|(k, _)| k == "vm_stopped"));

    let _ = fs::remove_dir_all(&dir);
}
