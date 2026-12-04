// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Low-level embedded V8 + unkernel VM runtime (engine, block disk, loopback net, console/exec queues).
#[cfg(feature = "v8-runtime")]
mod disk;
#[cfg(feature = "v8-runtime")]
mod engine;
#[cfg(feature = "v8-runtime")]
mod net;

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::{VmBackend, VmConfigOwned, VmHandle};

const CHANNEL_CAP_BYTES: usize = 512 * 1024;
#[cfg(feature = "v8-runtime")]
const VM_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

struct ChannelState {
    host_to_guest: VecDeque<u8>,
    guest_to_host: VecDeque<u8>,
    closed: bool,
}

#[cfg_attr(not(feature = "v8-runtime"), allow(dead_code))]
pub(crate) struct VmShared {
    running: AtomicBool,
    stop_requested: AtomicBool,
    channel_mu: Mutex<ChannelState>,
    host_read_cv: Condvar,
    vm_wake_mu: Mutex<bool>,
    vm_wake_cv: Condvar,
    console_file: Mutex<Option<File>>,
}

#[cfg_attr(not(feature = "v8-runtime"), allow(dead_code))]
impl VmShared {
    fn new(console_path: Option<&Path>) -> Self {
        let console_file =
            console_path.and_then(|p| OpenOptions::new().create(true).append(true).open(p).ok());
        Self {
            running: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            channel_mu: Mutex::new(ChannelState {
                host_to_guest: VecDeque::new(),
                guest_to_host: VecDeque::new(),
                closed: false,
            }),
            host_read_cv: Condvar::new(),
            vm_wake_mu: Mutex::new(false),
            vm_wake_cv: Condvar::new(),
            console_file: Mutex::new(console_file),
        }
    }

    pub(crate) fn mark_running(&self) {
        self.running.store(true, Ordering::Release);
    }

    pub(crate) fn mark_stopped(&self) {
        self.running.store(false, Ordering::Release);
        if let Ok(mut ch) = self.channel_mu.lock() {
            ch.closed = true;
        }
        self.host_read_cv.notify_all();
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub(crate) fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::Release);
        self.wake_vm();
    }

    pub(crate) fn is_stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }

    pub(crate) fn wake_vm(&self) {
        if let Ok(mut flag) = self.vm_wake_mu.lock() {
            *flag = true;
            self.vm_wake_cv.notify_one();
        }
    }

    pub(crate) fn wait_vm_wake(&self, timeout: Duration) {
        if let Ok(mut flag) = self.vm_wake_mu.lock() {
            if *flag {
                *flag = false;
                return;
            }
            let (mut guard, _) = self
                .vm_wake_cv
                .wait_timeout(flag, timeout)
                .unwrap_or_else(|e| e.into_inner());
            *guard = false;
        }
    }

    pub(crate) fn write_console(&self, bytes: &[u8]) {
        if !bytes.is_empty()
            && let Ok(mut guard) = self.console_file.lock()
            && let Some(f) = guard.as_mut()
        {
            let _ = f.write_all(bytes);
            let _ = f.flush();
        }
    }

    pub(crate) fn push_host_to_guest(&self, data: &[u8]) -> usize {
        let written = if let Ok(mut ch) = self.channel_mu.lock() {
            if ch.closed {
                return 0;
            }
            let n = data.len().min(CHANNEL_CAP_BYTES.saturating_sub(ch.host_to_guest.len()));
            ch.host_to_guest.extend(&data[..n]);
            n
        } else {
            0
        };
        if written > 0 {
            self.wake_vm();
        }
        written
    }

    pub(crate) fn drain_host_to_guest(&self) -> Vec<u8> {
        self.channel_mu
            .lock()
            .map(|mut ch| ch.host_to_guest.drain(..).collect())
            .unwrap_or_default()
    }

    pub(crate) fn push_guest_to_host(&self, data: &[u8]) {
        if !data.is_empty()
            && let Ok(mut ch) = self.channel_mu.lock()
            && !ch.closed
        {
            ch.guest_to_host.extend(data);
            self.host_read_cv.notify_all();
        }
    }

    pub(crate) fn read_guest_to_host(&self, dst: &mut [u8], timeout_ms: u32) -> i64 {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        let Ok(mut ch) = self.channel_mu.lock() else {
            return -1;
        };
        while ch.guest_to_host.is_empty() && !ch.closed {
            let now = Instant::now();
            if now >= deadline {
                return 0;
            }
            let (guard, _) = self
                .host_read_cv
                .wait_timeout(ch, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            ch = guard;
        }
        if !ch.guest_to_host.is_empty() {
            let n = dst.len().min(ch.guest_to_host.len());
            for slot in dst.iter_mut().take(n) {
                *slot = ch.guest_to_host.pop_front().unwrap();
            }
            return n as i64;
        }
        if ch.closed { -1 } else { 0 }
    }
}

pub struct UnkernelV8Vm {
    shared: Arc<VmShared>,
    done_rx: Mutex<Option<mpsc::Receiver<()>>>,
}

impl UnkernelV8Vm {
    pub fn start(mut owned: VmConfigOwned, console_log_path: Option<&Path>) -> Result<Self, String> {
        if owned.memory_mib == 0 {
            owned.memory_mib = 512;
        }
        if owned.code_range_mib == 0 {
            owned.code_range_mib = 192;
        }

        #[cfg(not(feature = "v8-runtime"))]
        {
            let _ = (owned, console_log_path);
            Err("Embedded V8 unkernel runtime is disabled in this build (simulator/test stub)".into())
        }

        #[cfg(feature = "v8-runtime")]
        {
            let shared = Arc::new(VmShared::new(console_log_path));
            let shared_for_worker = Arc::clone(&shared);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
            let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);

            engine::submit_vm_session(
                engine::VmSessionRequest {
                    cfg: owned,
                    shared: shared_for_worker,
                    ready_tx,
                    done_tx,
                },
                VM_THREAD_STACK_BYTES,
            )?;

            match ready_rx.recv_timeout(Duration::from_secs(30)) {
                Ok(Ok(())) => Ok(Self {
                    shared,
                    done_rx: Mutex::new(Some(done_rx)),
                }),
                Ok(Err(msg)) => {
                    let _ = done_rx.recv();
                    Err(msg)
                }
                Err(_) => {
                    shared.request_stop();
                    let _ = done_rx.recv();
                    Err("timed out initializing V8 unkernel isolate".to_string())
                }
            }
        }
    }

    pub fn stop(&self) {
        self.shared.request_stop();
        if let Some(rx) = self.done_rx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = rx.recv();
        }
    }
}

impl Drop for UnkernelV8Vm {
    fn drop(&mut self) {
        self.stop();
    }
}

impl VmHandle for UnkernelV8Vm {
    fn is_running(&self) -> bool {
        self.shared.is_running()
    }
    fn channel_write(&self, data: &[u8]) -> usize {
        self.shared.push_host_to_guest(data)
    }
    fn channel_read(&self, dst: &mut [u8], timeout_ms: u32) -> i64 {
        self.shared.read_guest_to_host(dst, timeout_ms)
    }
    fn stop(&self) {
        UnkernelV8Vm::stop(self)
    }
}

pub struct DefaultV8Backend;

impl VmBackend for DefaultV8Backend {
    fn is_isolate_initialized(&self) -> bool {
        #[cfg(feature = "v8-runtime")]
        {
            engine::is_isolate_initialized()
        }
        #[cfg(not(feature = "v8-runtime"))]
        {
            false
        }
    }

    fn start(
        &self,
        cfg: VmConfigOwned,
        console_log_path: Option<&Path>,
    ) -> Result<Arc<dyn VmHandle>, String> {
        Ok(Arc::new(UnkernelV8Vm::start(cfg, console_log_path)?))
    }
}
