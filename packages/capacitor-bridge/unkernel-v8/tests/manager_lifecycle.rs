// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use deskfleet_unkernel_v8::commands::{DISTRO_IMAGE_ASSET, KERNEL_WASM_ASSET};
use deskfleet_unkernel_v8::manager::{JsonHostBridge, ManagerConfig, UnkernelManager};
use deskfleet_unkernel_v8::{VmBackend, VmConfigOwned, VmHandle};

struct MockVm {
    running: AtomicBool,
    rx: Mutex<VecDeque<u8>>,
    commands: Arc<Mutex<Vec<String>>>,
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

    fn stop(&self) { self.running.store(false, Ordering::Release); }
}

struct MockBackend(Arc<Mutex<Vec<String>>>);

impl VmBackend for MockBackend {
    fn start(&self, _cfg: VmConfigOwned, _console: Option<&Path>) -> Result<Arc<dyn VmHandle>, String> {
        Ok(Arc::new(MockVm {
            running: AtomicBool::new(true),
            rx: Mutex::new(VecDeque::new()),
            commands: Arc::clone(&self.0),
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
    fs::write(dir.join(DISTRO_IMAGE_ASSET), vec![0u8; 10_000_000]).unwrap();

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

    let mgr = UnkernelManager::new(cfg, hooks, Arc::new(MockBackend(Arc::clone(&cmds))));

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

    let enrolled: serde_json::Value = serde_json::from_str(
        &mgr.call_json(
            "enroll",
            r#"{"serverUrl":"https://fleet.example","machineId":"m1","teamId":"t1","token":"secret","originId":"o1"}"#,
        ).unwrap(),
    ).unwrap();
    assert_eq!(enrolled["configured"], true);

    let settings = mgr.call_json("settings", r#"{"args":["get"]}"#).unwrap();
    assert!(settings.contains("remoteAgents"));

    let stopped: serde_json::Value = serde_json::from_str(
        &mgr.call_json("setEnabled", r#"{"enabled":false}"#).unwrap(),
    ).unwrap();
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(stopped["enabled"], false);
    assert!(events.lock().unwrap().iter().any(|(k, _)| k == "vm_stopped"));

    let _ = fs::remove_dir_all(&dir);
}
