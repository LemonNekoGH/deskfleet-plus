// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Framed host <-> guest exec transport over unkernel's AF_VSOCK kwtty bridge.
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::VmHandle;
use crate::commands::{format_exec_request, parse_exec_response_header};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecOutcome {
    pub exit_code: i32,
    pub output: String,
}

#[derive(Default)]
struct RxDemuxState {
    generation: u64,
    rx_buf: Vec<u8>,
    pumping: bool,
    closed_err: Option<String>,
    active_waiters: HashSet<u64>,
    completed: HashMap<u64, ExecOutcome>,
}

pub struct ExecChannel {
    tx_lock: Mutex<()>,
    rx_state: Mutex<RxDemuxState>,
    rx_cv: Condvar,
    next_request_id: AtomicU64,
    ready: AtomicBool,
}

impl Default for ExecChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecChannel {
    pub fn new() -> Self {
        Self {
            tx_lock: Mutex::new(()),
            rx_state: Mutex::new(RxDemuxState::default()),
            rx_cv: Condvar::new(),
            next_request_id: AtomicU64::new(1),
            ready: AtomicBool::new(false),
        }
    }

    pub fn reset(&self) {
        self.ready.store(false, Ordering::Release);
        let mut st = self.rx_state.lock().unwrap_or_else(|e| e.into_inner());
        st.generation = st.generation.wrapping_add(1);
        st.rx_buf.clear();
        st.closed_err = None;
        st.active_waiters.clear();
        st.completed.clear();
        self.rx_cv.notify_all();
    }

    pub fn wait_until_ready(
        &self,
        vm: &dyn VmHandle,
        timeout: Duration,
        console_log_path: Option<&Path>,
        initial_console_offset: u64,
        on_log: &dyn Fn(&str),
    ) -> Result<(), String> {
        if self.ready.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut console_offset = initial_console_offset;
        let deadline = Instant::now() + timeout;
        let mut last_error: Option<String> = None;

        while Instant::now() < deadline {
            console_offset = drain_file_log(console_log_path, console_offset, false, on_log);
            match self.exec(vm, "printf 'ready\\n'\n", Duration::from_secs(3)) {
                Ok(pong) => {
                    console_offset =
                        drain_file_log(console_log_path, console_offset, false, on_log);
                    if pong.trim() == "ready" {
                        let _ = drain_file_log(console_log_path, console_offset, true, on_log);
                        self.ready.store(true, Ordering::Release);
                        return Ok(());
                    }
                }
                Err(err) => {
                    last_error = Some(err);
                    console_offset =
                        drain_file_log(console_log_path, console_offset, false, on_log);
                }
            }
            thread::sleep(Duration::from_millis(500));
        }

        let _ = drain_file_log(console_log_path, console_offset, true, on_log);
        Err(last_error
            .unwrap_or_else(|| "Timed out waiting for Linux guest kwtty exec channel".to_string()))
    }

    pub fn exec(
        &self,
        vm: &dyn VmHandle,
        command: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        let outcome = self.exec_raw(vm, command, timeout)?;
        if outcome.exit_code != 0 {
            return Err(if outcome.output.trim().is_empty() {
                format!("Guest command failed (exit {})", outcome.exit_code)
            } else {
                outcome.output
            });
        }
        Ok(outcome.output)
    }

    pub fn exec_raw(
        &self,
        vm: &dyn VmHandle,
        command: &str,
        timeout: Duration,
    ) -> Result<ExecOutcome, String> {
        if !vm.is_running() {
            return Err("Embedded Linux guest is not running".to_string());
        }

        let req_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let frame = format_exec_request(req_id, command);
        let deadline = Instant::now() + timeout;

        let expected_gen = {
            let mut st = self.rx_state.lock().unwrap_or_else(|e| e.into_inner());
            st.closed_err = None;
            st.active_waiters.insert(req_id);
            st.generation
        };

        let write_res = {
            let _tx_guard = self.tx_lock.lock().unwrap_or_else(|e| e.into_inner());
            if !vm.is_running() {
                Err("Embedded Linux guest is not running".to_string())
            } else {
                write_all(vm, &frame, deadline)
            }
        };
        if let Err(err) = write_res {
            let mut st = self.rx_state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_waiters.remove(&req_id);
            return Err(err);
        }

        loop {
            let wait_ms = {
                let mut st = self.rx_state.lock().unwrap_or_else(|e| e.into_inner());
                if st.generation != expected_gen {
                    return Err("kwtty exec channel reset".to_string());
                }
                Self::drain_complete_frames(&mut st);
                if let Some(outcome) = st.completed.remove(&req_id) {
                    st.active_waiters.remove(&req_id);
                    self.rx_cv.notify_all();
                    return Ok(outcome);
                }
                if let Some(ref err) = st.closed_err {
                    let msg = err.clone();
                    st.active_waiters.remove(&req_id);
                    return Err(msg);
                }
                if !vm.is_running() {
                    st.active_waiters.remove(&req_id);
                    return Err("Embedded Linux guest is not running".to_string());
                }
                let now = Instant::now();
                if now >= deadline {
                    st.active_waiters.remove(&req_id);
                    return Err("Timed out waiting for guest command response".to_string());
                }
                let rem = deadline.duration_since(now);
                if !st.pumping {
                    st.pumping = true;
                    Some((rem.as_millis() as u64).clamp(10, 100) as u32)
                } else {
                    let wait_slice = rem.min(Duration::from_millis(100));
                    let _ = self
                        .rx_cv
                        .wait_timeout(st, wait_slice)
                        .unwrap_or_else(|e| e.into_inner());
                    None
                }
            };

            if let Some(read_wait_ms) = wait_ms {
                let mut chunk = [0u8; 4096];
                let n = vm.channel_read(&mut chunk, read_wait_ms);
                let mut st = self.rx_state.lock().unwrap_or_else(|e| e.into_inner());
                st.pumping = false;
                if st.generation == expected_gen {
                    if n < 0 {
                        st.closed_err = Some("kwtty exec channel closed".to_string());
                    } else if n > 0 {
                        st.rx_buf.extend_from_slice(&chunk[..n as usize]);
                        Self::drain_complete_frames(&mut st);
                    }
                }
                self.rx_cv.notify_all();
            }
        }
    }

    fn drain_complete_frames(st: &mut RxDemuxState) {
        while let Some(nl_pos) = st.rx_buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&st.rx_buf[..nl_pos]).into_owned();
            let Some(header) = parse_exec_response_header(&line) else {
                st.rx_buf.drain(..=nl_pos);
                continue;
            };
            let needed = nl_pos + 1 + header.byte_length;
            if st.rx_buf.len() < needed {
                break;
            }
            let payload_start = nl_pos + 1;
            let text = String::from_utf8_lossy(&st.rx_buf[payload_start..needed]).into_owned();
            st.rx_buf.drain(..needed);
            if st.active_waiters.contains(&header.id) {
                st.completed.insert(
                    header.id,
                    ExecOutcome {
                        exit_code: header.exit_code,
                        output: text,
                    },
                );
            }
        }
    }
}

fn write_all(vm: &dyn VmHandle, data: &[u8], deadline: Instant) -> Result<(), String> {
    let mut offset = 0;
    while offset < data.len() {
        if Instant::now() >= deadline {
            return Err("Timed out writing command to kwtty exec channel".to_string());
        }
        let written = vm.channel_write(&data[offset..]);
        if written == 0 {
            thread::sleep(Duration::from_millis(10));
        } else {
            offset += written;
        }
    }
    Ok(())
}

pub fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

pub fn drain_file_log(
    path: Option<&Path>,
    offset: u64,
    flush_partial: bool,
    on_log: &dyn Fn(&str),
) -> u64 {
    let Some(path) = path else {
        return offset;
    };
    let Ok(mut file) = File::open(path) else {
        return offset;
    };
    let Ok(end) = file.seek(SeekFrom::End(0)) else {
        return offset;
    };
    if end <= offset {
        return offset;
    }
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return offset;
    }
    let to_read = (end - offset).min(64 * 1024) as usize;
    let mut buf = vec![0u8; to_read];
    let Ok(n) = file.read(&mut buf) else {
        return offset;
    };
    if n == 0 {
        return offset;
    }
    buf.truncate(n);

    let emit_len = if flush_partial {
        buf.len()
    } else if let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') {
        last_nl + 1
    } else {
        return offset;
    };

    let text = String::from_utf8_lossy(&buf[..emit_len]);
    if !text.is_empty() {
        on_log(&text);
    }
    offset + emit_len as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct FakeVm {
        running: AtomicBool,
        rx: Mutex<VecDeque<u8>>,
    }

    impl VmHandle for FakeVm {
        fn is_running(&self) -> bool {
            self.running.load(Ordering::Acquire)
        }
        fn channel_write(&self, data: &[u8]) -> usize {
            let s = String::from_utf8_lossy(data);
            if let Some(first_line) = s.lines().next() {
                let id = first_line.split_whitespace().next().unwrap_or("1");
                let body = if s.contains("fail") {
                    "err msg"
                } else {
                    "ready\n"
                };
                let rc = if s.contains("fail") { 1 } else { 0 };
                let reply = format!("\n{id} {rc} {}\n{body}", body.len());
                self.rx.lock().unwrap().extend(reply.as_bytes());
            }
            data.len()
        }
        fn channel_read(&self, dst: &mut [u8], _timeout_ms: u32) -> i64 {
            let mut q = self.rx.lock().unwrap();
            if q.is_empty() {
                return 0;
            }
            let n = dst.len().min(q.len());
            for slot in dst.iter_mut().take(n) {
                *slot = q.pop_front().unwrap();
            }
            n as i64
        }
        fn stop(&self) {
            self.running.store(false, Ordering::Release);
        }
    }

    #[test]
    fn exec_channel_round_trips_ok_and_error_frames() {
        let vm = FakeVm {
            running: AtomicBool::new(true),
            rx: Mutex::new(VecDeque::new()),
        };
        let ch = ExecChannel::new();
        ch.wait_until_ready(&vm, Duration::from_secs(2), None, 0, &|_| {})
            .unwrap();
        let err = ch.exec(&vm, "fail", Duration::from_secs(2)).unwrap_err();
        assert_eq!(err, "err msg");
    }

    #[test]
    fn fast_command_completes_without_waiting_for_in_flight_slow_command() {
        use std::sync::Arc;

        struct OutOfOrderVm {
            running: AtomicBool,
            rx: Mutex<VecDeque<u8>>,
            slow_id: Mutex<Option<String>>,
        }
        impl VmHandle for OutOfOrderVm {
            fn is_running(&self) -> bool {
                self.running.load(Ordering::Acquire)
            }
            fn channel_write(&self, data: &[u8]) -> usize {
                let s = String::from_utf8_lossy(data);
                if let Some((hdr, body)) = s.split_once('\n') {
                    let id = hdr.split_whitespace().next().unwrap_or("1").to_string();
                    if body.contains("slow_cmd") {
                        *self.slow_id.lock().unwrap() = Some(id);
                    } else if body.contains("fast_cmd") {
                        let out = "fast-ok";
                        let reply = format!("\n{id} 0 {}\n{out}", out.len());
                        self.rx.lock().unwrap().extend(reply.as_bytes());
                        if let Some(slow) = self.slow_id.lock().unwrap().take() {
                            let slow_out = "slow-ok";
                            let slow_reply = format!("\n{slow} 0 {}\n{slow_out}", slow_out.len());
                            let rx_ref = &self.rx;
                            let bytes = slow_reply.into_bytes();
                            rx_ref.lock().unwrap().extend(bytes);
                        }
                    }
                }
                data.len()
            }
            fn channel_read(&self, dst: &mut [u8], timeout_ms: u32) -> i64 {
                let mut q = self.rx.lock().unwrap();
                if q.is_empty() {
                    drop(q);
                    thread::sleep(Duration::from_millis(timeout_ms.min(15) as u64));
                    return 0;
                }
                let n = dst.len().min(q.len());
                for slot in dst.iter_mut().take(n) {
                    *slot = q.pop_front().unwrap();
                }
                n as i64
            }
            fn stop(&self) {
                self.running.store(false, Ordering::Release);
            }
        }

        let vm = Arc::new(OutOfOrderVm {
            running: AtomicBool::new(true),
            rx: Mutex::new(VecDeque::new()),
            slow_id: Mutex::new(None),
        });
        let ch = Arc::new(ExecChannel::new());

        let vm_slow = Arc::clone(&vm);
        let ch_slow = Arc::clone(&ch);
        let slow_handle = thread::spawn(move || {
            ch_slow.exec(vm_slow.as_ref(), "slow_cmd", Duration::from_secs(3))
        });

        while vm.slow_id.lock().unwrap().is_none() {
            thread::sleep(Duration::from_millis(5));
        }

        let fast_res = ch
            .exec(vm.as_ref(), "fast_cmd", Duration::from_secs(1))
            .unwrap();
        assert_eq!(fast_res, "fast-ok");
        assert_eq!(slow_handle.join().unwrap().unwrap(), "slow-ok");
    }
}
