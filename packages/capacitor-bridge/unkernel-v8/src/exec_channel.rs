// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Framed host <-> guest exec transport over unkernel's AF_VSOCK kwtty bridge.
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::VmHandle;
use crate::commands::{format_exec_request, parse_exec_response_header};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecOutcome {
    pub exit_code: i32,
    pub output: String,
}

pub struct ExecChannel {
    exec_lock: Mutex<()>,
    rx_buf: Mutex<Vec<u8>>,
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
            exec_lock: Mutex::new(()),
            rx_buf: Mutex::new(Vec::new()),
            next_request_id: AtomicU64::new(1),
            ready: AtomicBool::new(false),
        }
    }

    pub fn reset(&self) {
        self.ready.store(false, Ordering::Release);
        self.rx_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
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
        let _guard = self.exec_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !vm.is_running() {
            return Err("Embedded Linux guest is not running".to_string());
        }

        let req_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let frame = format_exec_request(req_id, command);
        let deadline = Instant::now() + timeout;
        write_all(vm, &frame, deadline)?;

        while Instant::now() < deadline {
            let line = self.read_line(vm, deadline)?;
            let Some(header) = parse_exec_response_header(&line) else {
                continue;
            };
            let payload = self.read_exact(vm, header.byte_length, deadline)?;
            if header.id != req_id {
                continue;
            }
            let text = String::from_utf8_lossy(&payload).into_owned();
            return Ok(ExecOutcome {
                exit_code: header.exit_code,
                output: text,
            });
        }

        Err("Timed out waiting for guest command response".to_string())
    }

    fn read_line(&self, vm: &dyn VmHandle, deadline: Instant) -> Result<String, String> {
        loop {
            {
                let mut buf = self.rx_buf.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8_lossy(&buf[..pos]).into_owned();
                    buf.drain(..=pos);
                    return Ok(line);
                }
            }
            self.pump_rx(vm, deadline)?;
        }
    }

    fn read_exact(
        &self,
        vm: &dyn VmHandle,
        count: usize,
        deadline: Instant,
    ) -> Result<Vec<u8>, String> {
        loop {
            {
                let mut buf = self.rx_buf.lock().unwrap_or_else(|e| e.into_inner());
                if buf.len() >= count {
                    return Ok(buf.drain(..count).collect());
                }
            }
            self.pump_rx(vm, deadline)?;
        }
    }

    fn pump_rx(&self, vm: &dyn VmHandle, deadline: Instant) -> Result<(), String> {
        let now = Instant::now();
        if now >= deadline {
            return Err("Timed out reading from kwtty exec channel".to_string());
        }
        let rem_ms = deadline.duration_since(now).as_millis() as u64;
        let wait_ms = rem_ms.clamp(10, 250) as u32;
        let mut chunk = [0u8; 4096];
        let n = vm.channel_read(&mut chunk, wait_ms);
        if n < 0 {
            return Err("kwtty exec channel closed".to_string());
        }
        if n > 0 {
            let mut buf = self.rx_buf.lock().unwrap_or_else(|e| e.into_inner());
            buf.extend_from_slice(&chunk[..n as usize]);
        }
        Ok(())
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
}
