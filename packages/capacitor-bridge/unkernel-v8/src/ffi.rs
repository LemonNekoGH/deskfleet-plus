// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Ultra-thin 3-function JSON C ABI over `UnkernelManager` (used by iOS Swift host).
#![allow(clippy::missing_safety_doc)]
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::sync::Arc;

use crate::DefaultV8Backend;
use crate::manager::{HostHooks, JsonHostBridge, ManagerConfig, UnkernelManager};

pub type UnkernelEventCb = Option<unsafe extern "C" fn(*mut c_void, *const c_char, *const u8, usize)>;
pub type UnkernelHostCallCb =
    Option<unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, *mut c_char, usize) -> i64>;

pub struct UnkernelManagerHandle {
    inner: Arc<UnkernelManager>,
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

unsafe fn read_cstr(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
}

fn into_c_string(s: String) -> *mut c_char {
    CString::new(s.replace('\0', ""))
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_string_free(ptr: *mut c_char) {
    if !ptr.is_null() {
        let _ = unsafe { CString::from_raw(ptr) };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_create(
    config_json: *const c_char,
    user_data: *mut c_void,
    on_event: UnkernelEventCb,
    on_host_call: UnkernelHostCallCb,
    error_buf: *mut c_char,
    error_buf_len: usize,
) -> *mut UnkernelManagerHandle {
    let Some(raw_cfg) = (unsafe { read_cstr(config_json) }) else {
        unsafe { set_error(error_buf, error_buf_len, "config_json is NULL") };
        return std::ptr::null_mut();
    };
    let config: ManagerConfig = match serde_json::from_str(&raw_cfg) {
        Ok(cfg) => cfg,
        Err(e) => {
            unsafe { set_error(error_buf, error_buf_len, &format!("invalid config_json: {e}")) };
            return std::ptr::null_mut();
        }
    };

    let ctx_addr = user_data as usize;
    let hooks: Arc<dyn HostHooks> = Arc::new(JsonHostBridge::new(
        move |kind, payload| {
            if let Some(f) = on_event
                && let Ok(c_kind) = CString::new(kind)
            {
                unsafe { f(ctx_addr as *mut c_void, c_kind.as_ptr(), payload.as_ptr(), payload.len()) };
            }
        },
        move |op, arg| {
            let Some(f) = on_host_call else {
                return Ok(None);
            };
            let c_op = CString::new(op).map_err(|_| "invalid op".to_string())?;
            let c_arg = CString::new(arg).map_err(|_| "invalid arg".to_string())?;
            let mut buf = vec![0u8; 8192];
            let ret = unsafe {
                f(
                    ctx_addr as *mut c_void,
                    c_op.as_ptr(),
                    c_arg.as_ptr(),
                    buf.as_mut_ptr().cast::<c_char>(),
                    buf.len(),
                )
            };
            if ret < 0 {
                let msg = unsafe { CStr::from_ptr(buf.as_ptr().cast::<c_char>()) }
                    .to_string_lossy()
                    .into_owned();
                return Err(if msg.is_empty() { format!("Host callback '{op}' failed") } else { msg });
            }
            if ret == 0 {
                return Ok(None);
            }
            let n = (ret as usize).min(buf.len());
            Ok(Some(String::from_utf8_lossy(&buf[..n]).into_owned()))
        },
    ));

    let manager = UnkernelManager::new(config, hooks, Arc::new(DefaultV8Backend));
    Box::into_raw(Box::new(UnkernelManagerHandle { inner: manager }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_call(
    handle: *mut UnkernelManagerHandle,
    method: *const c_char,
    params_json: *const c_char,
    error_buf: *mut c_char,
    error_buf_len: usize,
) -> *mut c_char {
    if handle.is_null() {
        unsafe { set_error(error_buf, error_buf_len, "manager handle is NULL") };
        return std::ptr::null_mut();
    }
    let Some(method_str) = (unsafe { read_cstr(method) }) else {
        unsafe { set_error(error_buf, error_buf_len, "method is NULL") };
        return std::ptr::null_mut();
    };
    let params = unsafe { read_cstr(params_json) }.unwrap_or_else(|| "{}".into());
    match unsafe { (*handle).inner.call_json(&method_str, &params) } {
        Ok(json) => into_c_string(json),
        Err(err) => {
            unsafe { set_error(error_buf, error_buf_len, &err) };
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unkernel_manager_destroy(handle: *mut UnkernelManagerHandle) {
    if !handle.is_null() {
        let boxed = unsafe { Box::from_raw(handle) };
        boxed.inner.stop();
    }
}
