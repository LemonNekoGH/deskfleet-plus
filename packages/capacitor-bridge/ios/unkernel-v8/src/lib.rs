// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
mod disk;
mod net;
mod v8_engine;

use std::collections::VecDeque;
use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::raw::c_char;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CHANNEL_CAP_BYTES: usize = 512 * 1024;
const VM_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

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

#[derive(Clone)]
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

struct ChannelState {
    host_to_guest: VecDeque<u8>,
    guest_to_host: VecDeque<u8>,
    closed: bool,
}

pub struct VmShared {
    running: AtomicBool,
    stop_requested: AtomicBool,
    channel_mu: Mutex<ChannelState>,
    host_read_cv: Condvar,
    vm_wake_mu: Mutex<bool>,
    vm_wake_cv: Condvar,
    console_file: Mutex<Option<File>>,
}

impl VmShared {
    fn new(console_path: Option<&str>) -> Self {
        let console_file = console_path.and_then(|p| {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
        });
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

    pub fn mark_running(&self) {
        self.running.store(true, Ordering::Release);
    }

    pub fn mark_stopped(&self) {
        self.running.store(false, Ordering::Release);
        if let Ok(mut ch) = self.channel_mu.lock() {
            ch.closed = true;
        }
        self.host_read_cv.notify_all();
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::Release);
        self.wake_vm();
    }

    pub fn is_stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }

    pub fn wake_vm(&self) {
        if let Ok(mut flag) = self.vm_wake_mu.lock() {
            *flag = true;
            self.vm_wake_cv.notify_one();
        }
    }

    pub fn wait_vm_wake(&self, timeout: Duration) {
        if let Ok(mut flag) = self.vm_wake_mu.lock() {
            if *flag {
                *flag = false;
                return;
            }
            let (mut guard, _) = self.vm_wake_cv.wait_timeout(flag, timeout).unwrap_or_else(|e| e.into_inner());
            *guard = false;
        }
    }

    pub fn write_console(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.console_file.lock() {
            if let Some(f) = guard.as_mut() {
                let _ = f.write_all(bytes);
                let _ = f.flush();
            }
        }
    }

    pub fn push_host_to_guest(&self, data: &[u8]) -> usize {
        let written = if let Ok(mut ch) = self.channel_mu.lock() {
            if ch.closed {
                return 0;
            }
            let avail = CHANNEL_CAP_BYTES.saturating_sub(ch.host_to_guest.len());
            let n = data.len().min(avail);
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

    pub fn drain_host_to_guest(&self) -> Vec<u8> {
        if let Ok(mut ch) = self.channel_mu.lock() {
            ch.host_to_guest.drain(..).collect()
        } else {
            Vec::new()
        }
    }

    pub fn push_guest_to_host(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let Ok(mut ch) = self.channel_mu.lock() {
            if !ch.closed {
                ch.guest_to_host.extend(data);
                self.host_read_cv.notify_all();
            }
        }
    }

    pub fn read_guest_to_host(&self, dst: &mut [u8], timeout_ms: u32) -> i64 {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        let Ok(mut ch) = self.channel_mu.lock() else {
            return -1;
        };
        while ch.guest_to_host.is_empty() && !ch.closed {
            let now = Instant::now();
            if now >= deadline {
                return 0;
            }
            let rem = deadline.saturating_duration_since(now);
            let (guard, _) = self.host_read_cv.wait_timeout(ch, rem).unwrap_or_else(|e| e.into_inner());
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
    thread: Option<JoinHandle<()>>,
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
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    if s.is_empty() { None } else { Some(s) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_v8_start(
    config: *const UnkernelV8Config,
    error_buf: *mut c_char,
    error_buf_len: usize,
) -> *mut UnkernelV8Vm {
    if config.is_null() {
        unsafe { set_error(error_buf, error_buf_len, "unkernel_v8 config is NULL"); }
        return std::ptr::null_mut();
    }
    let cfg_ref = unsafe { &*config };
    let Some(kernel_wasm_path) = (unsafe { opt_cstr(cfg_ref.kernel_wasm_path) }) else {
        unsafe { set_error(error_buf, error_buf_len, "kernel_wasm_path is required"); }
        return std::ptr::null_mut();
    };
    let distro_disk_path = unsafe { opt_cstr(cfg_ref.distro_disk_path) };
    let data_disk_path = unsafe { opt_cstr(cfg_ref.data_disk_path) };
    let console_log_path = unsafe { opt_cstr(cfg_ref.console_log_path) };

    let owned = VmConfigOwned {
        memory_mib: if cfg_ref.memory_mib == 0 { 512 } else { cfg_ref.memory_mib },
        code_range_mib: if cfg_ref.code_range_mib == 0 { 192 } else { cfg_ref.code_range_mib },
        enable_trap_handler: cfg_ref.enable_trap_handler,
        detach_jit_after_init: cfg_ref.detach_jit_after_init,
        enable_network: cfg_ref.enable_network,
        kernel_wasm_path,
        distro_disk_path,
        data_disk_path,
    };

    let shared = Arc::new(VmShared::new(console_log_path.as_deref()));
    let shared_for_thread = Arc::clone(&shared);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

    let builder = thread::Builder::new()
        .name("deskfleet-unkernel-v8".into())
        .stack_size(VM_THREAD_STACK_BYTES);
    let handle = match builder.spawn(move || {
        v8_engine::run_vm_thread(owned, shared_for_thread, ready_tx);
    }) {
        Ok(h) => h,
        Err(e) => {
            unsafe { set_error(error_buf, error_buf_len, &format!("failed to spawn VM thread: {e}")); }
            return std::ptr::null_mut();
        }
    };

    match ready_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(())) => Box::into_raw(Box::new(UnkernelV8Vm {
            shared,
            thread: Some(handle),
        })),
        Ok(Err(msg)) => {
            let _ = handle.join();
            unsafe { set_error(error_buf, error_buf_len, &msg); }
            std::ptr::null_mut()
        }
        Err(_) => {
            shared.request_stop();
            let _ = handle.join();
            unsafe { set_error(error_buf, error_buf_len, "timed out initializing V8 unkernel isolate"); }
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_v8_is_running(vm: *mut UnkernelV8Vm) -> bool {
    if vm.is_null() {
        return false;
    }
    unsafe { (*vm).shared.is_running() }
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
    unsafe { (*vm).shared.push_host_to_guest(slice) }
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
    unsafe { (*vm).shared.read_guest_to_host(slice, timeout_ms) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_v8_stop(vm: *mut UnkernelV8Vm) {
    if vm.is_null() {
        return;
    }
    let mut boxed = unsafe { Box::from_raw(vm) };
    boxed.shared.request_stop();
    if let Some(h) = boxed.thread.take() {
        let _ = h.join();
    }
}
