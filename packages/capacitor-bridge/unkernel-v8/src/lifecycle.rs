// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Local daemon lifecycle state machine, persisted enable preference, and bounded UTF-8 log ring
// shared across Android and iOS.
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::json;

pub const MAX_LOG_BYTES: usize = 32 * 1024;
const PREF_FILENAME: &str = "local-daemon-enabled";
const BG_MODE_FILENAME: &str = "local-daemon-background-mode";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BackgroundMode {
    /// Keep daemon running in background (foreground service / audio keep-alive)
    /// and take non-stopping warm snapshots on background entry to survive OS kills.
    #[default]
    KeepOnline,
    /// Save stopping snapshot and suspend VM when entering background; restore on foreground.
    SuspendOnBackground,
}

impl BackgroundMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KeepOnline => "keep_online",
            Self::SuspendOnBackground => "suspend_on_background",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "keep_online" | "keep-online" | "online" => Some(Self::KeepOnline),
            "suspend_on_background" | "suspend-on-background" | "suspend" => {
                Some(Self::SuspendOnBackground)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonLifecycleStatus {
    Stopped,
    Starting,
    Running,
    Stopping,
    Error,
}

impl DaemonLifecycleStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecycleSnapshot {
    pub enabled: bool,
    pub status: DaemonLifecycleStatus,
    pub background_mode: BackgroundMode,
    pub error: Option<String>,
}

impl LifecycleSnapshot {
    pub fn to_json_string(&self) -> String {
        let mut map = serde_json::Map::new();
        map.insert("enabled".into(), json!(self.enabled));
        map.insert("status".into(), json!(self.status.as_str()));
        map.insert("backgroundMode".into(), json!(self.background_mode.as_str()));
        if let Some(ref err) = self.error
            && !err.is_empty()
        {
            map.insert("error".into(), json!(err));
        }
        serde_json::Value::Object(map).to_string()
    }
}

struct LifecycleInner {
    enabled_override: Option<bool>,
    background_mode: BackgroundMode,
    status: DaemonLifecycleStatus,
    error: Option<String>,
    log_buffer: String,
}

pub struct LocalDaemonLifecycle {
    pref_path: PathBuf,
    bg_mode_path: PathBuf,
    has_existing_setup: Box<dyn Fn() -> bool + Send + Sync>,
    on_changed: Box<dyn Fn(&LifecycleSnapshot) + Send + Sync>,
    inner: Mutex<LifecycleInner>,
}

impl LocalDaemonLifecycle {
    pub fn new(
        vm_dir: PathBuf,
        initial_enabled_override: Option<bool>,
        has_existing_setup: Box<dyn Fn() -> bool + Send + Sync>,
        on_changed: Box<dyn Fn(&LifecycleSnapshot) + Send + Sync>,
    ) -> Self {
        let pref_path = vm_dir.join(PREF_FILENAME);
        let bg_mode_path = vm_dir.join(BG_MODE_FILENAME);
        let persisted = read_pref_file(&pref_path).or(initial_enabled_override);
        if let (None, Some(val)) = (read_pref_file(&pref_path), initial_enabled_override) {
            write_pref_file(&pref_path, val);
        }
        let background_mode = read_bg_mode_file(&bg_mode_path).unwrap_or_default();
        Self {
            pref_path,
            bg_mode_path,
            has_existing_setup,
            on_changed,
            inner: Mutex::new(LifecycleInner {
                enabled_override: persisted,
                background_mode,
                status: DaemonLifecycleStatus::Stopped,
                error: None,
                log_buffer: String::new(),
            }),
        }
    }

    pub fn is_enabled(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.read_enabled_locked(&guard)
    }

    pub fn background_mode(&self) -> BackgroundMode {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .background_mode
    }

    pub fn set_background_mode(&self, mode: BackgroundMode) -> LifecycleSnapshot {
        write_bg_mode_file(&self.bg_mode_path, mode);
        let snap = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.background_mode = mode;
            self.snapshot_locked(&guard)
        };
        (self.on_changed)(&snap);
        snap
    }

    pub fn snapshot(&self) -> LifecycleSnapshot {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.snapshot_locked(&guard)
    }

    pub fn set_enabled(&self, enabled: bool) -> LifecycleSnapshot {
        write_pref_file(&self.pref_path, enabled);
        let snap = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.enabled_override = Some(enabled);
            self.snapshot_locked(&guard)
        };
        (self.on_changed)(&snap);
        snap
    }

    pub fn transition(
        &self,
        next_status: DaemonLifecycleStatus,
        error: Option<String>,
    ) -> LifecycleSnapshot {
        let snap = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.status = next_status;
            guard.error = error.and_then(|e| {
                let t = e.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            });
            self.snapshot_locked(&guard)
        };
        (self.on_changed)(&snap);
        snap
    }

    pub fn reset_log_buffer(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.log_buffer.clear();
    }

    pub fn append_log(&self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.log_buffer.push_str(chunk);
        if guard.log_buffer.len() > MAX_LOG_BYTES {
            let mut cut = guard.log_buffer.len() - MAX_LOG_BYTES;
            while cut < guard.log_buffer.len() && !guard.log_buffer.is_char_boundary(cut) {
                cut += 1;
            }
            guard.log_buffer.drain(..cut);
        }
    }

    pub fn recent_logs(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .log_buffer
            .clone()
    }

    fn read_enabled_locked(&self, guard: &LifecycleInner) -> bool {
        if let Some(v) = guard.enabled_override {
            return v;
        }
        (self.has_existing_setup)()
    }

    fn snapshot_locked(&self, guard: &LifecycleInner) -> LifecycleSnapshot {
        LifecycleSnapshot {
            enabled: self.read_enabled_locked(guard),
            status: guard.status,
            background_mode: guard.background_mode,
            error: guard.error.clone(),
        }
    }
}

fn read_bg_mode_file(path: &PathBuf) -> Option<BackgroundMode> {
    let raw = fs::read_to_string(path).ok()?;
    BackgroundMode::parse(&raw)
}

fn write_bg_mode_file(path: &PathBuf, mode: BackgroundMode) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, format!("{}\n", mode.as_str()));
}

fn read_pref_file(path: &PathBuf) -> Option<bool> {
    let raw = fs::read_to_string(path).ok()?;
    match raw.trim() {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

fn write_pref_file(path: &PathBuf, enabled: bool) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, if enabled { "1\n" } else { "0\n" });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex as StdMutex};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "deskfleet-lifecycle-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fresh_defaults_disabled_and_existing_setup_defaults_enabled() {
        let dir = temp_dir("fresh");
        let fresh =
            LocalDaemonLifecycle::new(dir.clone(), None, Box::new(|| false), Box::new(|_| {}));
        assert!(!fresh.is_enabled());
        assert_eq!(fresh.snapshot().status, DaemonLifecycleStatus::Stopped);

        let existing =
            LocalDaemonLifecycle::new(dir.clone(), None, Box::new(|| true), Box::new(|_| {}));
        assert!(existing.is_enabled());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn persists_preference_emits_transitions_and_caps_utf8_logs() {
        let dir = temp_dir("persist");
        let events: Arc<StdMutex<Vec<LifecycleSnapshot>>> = Arc::new(StdMutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let lc = LocalDaemonLifecycle::new(
            dir.clone(),
            None,
            Box::new(|| false),
            Box::new(move |snap| events_cb.lock().unwrap().push(snap.clone())),
        );

        lc.set_enabled(true);
        lc.transition(DaemonLifecycleStatus::Starting, None);
        lc.transition(DaemonLifecycleStatus::Error, Some("boom".into()));
        assert_eq!(events.lock().unwrap().len(), 3);
        assert_eq!(
            lc.snapshot().to_json_string(),
            r#"{"backgroundMode":"keep_online","enabled":true,"error":"boom","status":"error"}"#
        );
        lc.set_background_mode(BackgroundMode::SuspendOnBackground);
        assert_eq!(lc.background_mode(), BackgroundMode::SuspendOnBackground);

        // Reload from disk keeps enabled=true and backgroundMode=suspend_on_background.
        let reloaded =
            LocalDaemonLifecycle::new(dir.clone(), None, Box::new(|| false), Box::new(|_| {}));
        assert!(reloaded.is_enabled());
        assert_eq!(reloaded.background_mode(), BackgroundMode::SuspendOnBackground);

        // UTF-8 multi-byte ring buffer truncation must remain valid UTF-8 and <= MAX_LOG_BYTES.
        let chunk = "中文日志行-1234567890\n".repeat(3000);
        lc.append_log(&chunk);
        let logs = lc.recent_logs();
        assert!(logs.len() <= MAX_LOG_BYTES);
        assert!(logs.ends_with("中文日志行-1234567890\n"));

        let _ = fs::remove_dir_all(&dir);
    }
}
