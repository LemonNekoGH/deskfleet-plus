// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::disk;
use super::net::{NetCommand, NetEvent, NetRuntime};
use super::VmShared;
use crate::VmConfigOwned;

#[cfg(target_vendor = "apple")]
unsafe extern "C" {
    fn v8_txm_jit_detach();
    fn arc4random_buf(buf: *mut libc::c_void, nbytes: libc::size_t);
}

#[cfg(target_os = "android")]
unsafe extern "C" {
    fn __android_log_write(
        prio: libc::c_int,
        tag: *const libc::c_char,
        text: *const libc::c_char,
    ) -> libc::c_int;
}

fn host_stderr_log(msg: &str) {
    #[cfg(target_os = "android")]
    {
        if let Ok(c_msg) = std::ffi::CString::new(msg.replace('\0', " ")) {
            const ANDROID_LOG_INFO: libc::c_int = 4;
            unsafe {
                __android_log_write(
                    ANDROID_LOG_INFO,
                    c"DeskFleetUnkernel".as_ptr(),
                    c_msg.as_ptr(),
                );
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        eprintln!("{msg}");
    }
}

static V8_PLATFORM: OnceLock<v8::SharedRef<v8::Platform>> = OnceLock::new();
static ISOLATE_INITIALIZED: AtomicBool = AtomicBool::new(false);
static VM_WORKER_TX: OnceLock<Mutex<SyncSender<VmSessionRequest>>> = OnceLock::new();

pub struct VmSessionRequest {
    pub cfg: VmConfigOwned,
    pub shared: Arc<VmShared>,
    pub ready_tx: SyncSender<Result<(), String>>,
    pub done_tx: SyncSender<()>,
}

pub fn is_isolate_initialized() -> bool {
    ISOLATE_INITIALIZED.load(Ordering::Acquire)
}

#[cfg(target_os = "ios")]
fn is_ios_process_traced() -> bool {
    const KINFO_PROC_SIZE: usize = 648;
    const KP_PROC_FLAG_OFFSET: usize = 32;
    const P_TRACED_FLAG: i32 = 0x0000_0800;
    let mut info = [0u8; KINFO_PROC_SIZE];
    let mut size: libc::size_t = KINFO_PROC_SIZE;
    // SAFETY: `mib` and `info` match 64-bit Darwin `KERN_PROC_PID` (`struct kinfo_proc`) ABI.
    let rc = unsafe {
        let mut mib: [libc::c_int; 4] = [1, 14, 1, libc::getpid()];
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            info.as_mut_ptr().cast::<libc::c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < KP_PROC_FLAG_OFFSET + 4 {
        return false;
    }
    let flags = i32::from_ne_bytes([
        info[KP_PROC_FLAG_OFFSET],
        info[KP_PROC_FLAG_OFFSET + 1],
        info[KP_PROC_FLAG_OFFSET + 2],
        info[KP_PROC_FLAG_OFFSET + 3],
    ]);
    (flags & P_TRACED_FLAG) != 0
}

const POLYFILL_JS: &str = include_str!("../../assets/polyfill.js");
const UNKERNEL_CORE_JS: &str = include_str!(concat!(env!("OUT_DIR"), "/unkernel-core.js"));
const GUEST_BOOT_JS: &str = include_str!("../../assets/guest-boot.js");

struct EngineCtx {
    start: Instant,
    cfg: VmConfigOwned,
    shared: Arc<VmShared>,
    net: Option<NetRuntime>,
    timers: BTreeMap<(Instant, u64), u64>,
    timer_when: HashMap<u64, Instant>,
    done: bool,
    exit_code: i32,
}

thread_local! {
    static CTX: RefCell<Option<EngineCtx>> = const { RefCell::new(None) };
}

fn fn_now_ms(
    scope: &mut v8::PinScope,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let ms = CTX.with(|c| {
        c.borrow()
            .as_ref()
            .map(|e| e.start.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0)
    });
    rv.set(v8::Number::new(scope, ms).into());
}

fn fn_log(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, _rv: v8::ReturnValue) {
    let msg = args.get(0).to_rust_string_lossy(scope);
    host_stderr_log(&msg);
    CTX.with(|c| {
        if let Some(env) = c.borrow().as_ref() {
            let mut line = msg.into_bytes();
            if !line.ends_with(b"\n") {
                line.push(b'\n');
            }
            env.shared.write_console(&line);
        }
    });
}

fn fn_console_write(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let bytes = if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(0)) {
        let mut buf = vec![0u8; view.byte_length()];
        view.copy_contents(&mut buf);
        buf
    } else {
        args.get(0).to_rust_string_lossy(scope).into_bytes()
    };
    CTX.with(|c| {
        if let Some(env) = c.borrow().as_ref() {
            env.shared.write_console(&bytes);
        }
    });
}

fn fn_random_fill(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(0)) else {
        return;
    };
    let len = view.byte_length();
    let boff = view.byte_offset();
    let Some(ab) = view.buffer(scope) else { return };
    let store = ab.get_backing_store();
    let Some(base) = store.data().map(|p| p.as_ptr() as *mut u8) else {
        return;
    };
    // SAFETY: BackingStore is live and boff + len <= byte_length.
    let slice = unsafe { std::slice::from_raw_parts_mut(base.add(boff), len) };
    #[cfg(target_vendor = "apple")]
    unsafe {
        arc4random_buf(slice.as_mut_ptr().cast(), slice.len());
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut offset = 0;
        while offset < slice.len() {
            let n = unsafe {
                libc::getrandom(slice[offset..].as_mut_ptr().cast(), slice.len() - offset, 0)
            };
            if n > 0 {
                offset += n as usize;
            } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            } else {
                break;
            }
        }
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
    {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15
            ^ CTX.with(|c| {
                c.borrow()
                    .as_ref()
                    .map(|e| e.start.elapsed().as_nanos() as u64)
                    .unwrap_or(1)
            });
        for b in slice.iter_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *b = state as u8;
        }
    }
}

fn fn_set_timer(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let delay_ms = args.get(1).number_value(scope).unwrap_or(0.0).max(0.0);
    let when = Instant::now() + Duration::from_secs_f64(delay_ms / 1000.0);
    CTX.with(|c| {
        if let Some(env) = c.borrow_mut().as_mut() {
            if let Some(old) = env.timer_when.insert(id, when) {
                env.timers.remove(&(old, id));
            }
            env.timers.insert((when, id), id);
        }
    });
}

fn fn_clear_timer(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    CTX.with(|c| {
        if let Some(env) = c.borrow_mut().as_mut() {
            if let Some(old) = env.timer_when.remove(&id) {
                env.timers.remove(&(old, id));
            }
        }
    });
}

fn fn_exit(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, _rv: v8::ReturnValue) {
    let code = args.get(0).int32_value(scope).unwrap_or(0);
    CTX.with(|c| {
        if let Some(env) = c.borrow_mut().as_mut() {
            env.done = true;
            env.exit_code = code;
        }
    });
}

fn fn_get_config(
    scope: &mut v8::PinScope,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let cfg = CTX.with(|c| c.borrow().as_ref().unwrap().cfg.clone());
    let obj = v8::Object::new(scope);
    let set_str = |scope: &mut v8::PinScope, k: &str, v: &str| {
        let kk = v8::String::new(scope, k).unwrap();
        let vv = v8::String::new(scope, v).unwrap();
        obj.set(scope, kk.into(), vv.into());
    };
    set_str(scope, "kernelWasmPath", &cfg.kernel_wasm_path);
    if let Some(ref p) = cfg.distro_disk_path {
        set_str(scope, "distroDiskPath", p);
    }
    if let Some(ref p) = cfg.data_disk_path {
        set_str(scope, "dataDiskPath", p);
    }
    let k_mem = v8::String::new(scope, "memoryMiB").unwrap();
    let v_mem = v8::Integer::new_from_unsigned(scope, cfg.memory_mib);
    obj.set(scope, k_mem.into(), v_mem.into());
    let k_net = v8::String::new(scope, "enableNetwork").unwrap();
    let v_net = v8::Boolean::new(scope, cfg.enable_network);
    obj.set(scope, k_net.into(), v_net.into());
    rv.set(obj.into());
}

fn fn_channel_reply(
    _scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(0)) else {
        return;
    };
    let mut buf = vec![0u8; view.byte_length()];
    view.copy_contents(&mut buf);
    CTX.with(|c| {
        if let Some(env) = c.borrow().as_ref() {
            env.shared.push_guest_to_host(&buf);
        }
    });
}

// --- Network command bindings ---

fn send_net_cmd(cmd: NetCommand) {
    CTX.with(|c| {
        if let Some(env) = c.borrow().as_ref() {
            if let Some(net) = env.net.as_ref() {
                net.send(cmd);
            }
        }
    });
}

fn view_to_vec(val: v8::Local<v8::Value>) -> Vec<u8> {
    if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(val) {
        let mut buf = vec![0u8; view.byte_length()];
        view.copy_contents(&mut buf);
        buf
    } else {
        Vec::new()
    }
}

fn fn_net_tcp_connect(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let host = args.get(1).to_rust_string_lossy(scope);
    let port = args.get(2).uint32_value(scope).unwrap_or(0) as u16;
    send_net_cmd(NetCommand::TcpConnect { id, host, port });
}

fn fn_net_tcp_write(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let data = view_to_vec(args.get(1));
    send_net_cmd(NetCommand::TcpWrite { id, data });
}

fn fn_net_tcp_end(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    send_net_cmd(NetCommand::TcpEnd { id });
}

fn fn_net_tcp_destroy(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    send_net_cmd(NetCommand::TcpDestroy { id });
}

fn fn_net_tcp_pause(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let paused = args.get(1).boolean_value(scope);
    send_net_cmd(NetCommand::TcpPause { id, paused });
}

fn fn_net_udp_open(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let host = args.get(1).to_rust_string_lossy(scope);
    let port = args.get(2).uint32_value(scope).unwrap_or(0) as u16;
    send_net_cmd(NetCommand::UdpOpen { id, host, port });
}

fn fn_net_udp_send(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let data = view_to_vec(args.get(1));
    send_net_cmd(NetCommand::UdpSend { id, data });
}

fn fn_net_udp_close(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    send_net_cmd(NetCommand::UdpClose { id });
}

fn fn_net_dns_lookup(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let name = args.get(1).to_rust_string_lossy(scope);
    send_net_cmd(NetCommand::DnsLookup { id, name });
}

fn run_script(scope: &mut v8::PinScope, name: &str, code: &str) -> Result<(), String> {
    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let tc = tc.init();
    let src = v8::String::new(&tc, code).ok_or_else(|| format!("{name}: string alloc failed"))?;
    let res_name = v8::String::new(&tc, name).unwrap();
    let origin = v8::ScriptOrigin::new(
        &tc,
        res_name.into(),
        0,
        0,
        false,
        0,
        None,
        false,
        false,
        false,
        None,
    );
    let Some(script) = v8::Script::compile(&tc, src, Some(&origin)) else {
        let ex = tc
            .exception()
            .map(|e| e.to_rust_string_lossy(&tc))
            .unwrap_or_else(|| "compile failed".into());
        return Err(format!("{name} compile error: {ex}"));
    };
    if script.run(&tc).is_none() {
        let ex = tc
            .exception()
            .map(|e| e.to_rust_string_lossy(&tc))
            .unwrap_or_else(|| "runtime error".into());
        return Err(format!("{name} runtime error: {ex}"));
    }
    Ok(())
}

fn bytes_to_u8array<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    data: Vec<u8>,
) -> v8::Local<'s, v8::Uint8Array> {
    let len = data.len();
    let store = v8::ArrayBuffer::new_backing_store_from_vec(data).make_shared();
    let ab = v8::ArrayBuffer::with_backing_store(scope, &store);
    v8::Uint8Array::new(scope, ab, 0, len).unwrap()
}

fn dispatch_net_event(
    scope: &mut v8::PinScope,
    cb: v8::Local<v8::Function>,
    undef: v8::Local<v8::Value>,
    ev: NetEvent,
) {
    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    match ev {
        NetEvent::TcpConnect(id) => {
            let k = v8::String::new(&tc, "tcp_connect").unwrap();
            let v_id = v8::Integer::new_from_unsigned(&tc, id);
            let _ = cb.call(&mut tc, undef, &[k.into(), v_id.into()]);
        }
        NetEvent::TcpData(id, data) => {
            let k = v8::String::new(&tc, "tcp_data").unwrap();
            let v_id = v8::Integer::new_from_unsigned(&tc, id);
            let u8a = bytes_to_u8array(&mut tc, data);
            let _ = cb.call(&mut tc, undef, &[k.into(), v_id.into(), u8a.into()]);
        }
        NetEvent::TcpEnd(id) => {
            let k = v8::String::new(&tc, "tcp_end").unwrap();
            let v_id = v8::Integer::new_from_unsigned(&tc, id);
            let _ = cb.call(&mut tc, undef, &[k.into(), v_id.into()]);
        }
        NetEvent::TcpDrain(id, buffered) => {
            let k = v8::String::new(&tc, "tcp_drain").unwrap();
            let v_id = v8::Integer::new_from_unsigned(&tc, id);
            let v_buf = v8::Number::new(&tc, buffered as f64);
            let _ = cb.call(&mut tc, undef, &[k.into(), v_id.into(), v_buf.into()]);
        }
        NetEvent::TcpClose(id, err) => {
            let k = v8::String::new(&tc, "tcp_close").unwrap();
            let v_id = v8::Integer::new_from_unsigned(&tc, id);
            let v_err: v8::Local<v8::Value> = match err {
                Some(s) => v8::String::new(&tc, &s).unwrap().into(),
                None => v8::null(&tc).into(),
            };
            let _ = cb.call(&mut tc, undef, &[k.into(), v_id.into(), v_err]);
        }
        NetEvent::UdpMessage(id, data) => {
            let k = v8::String::new(&tc, "udp_message").unwrap();
            let v_id = v8::Integer::new_from_unsigned(&tc, id);
            let u8a = bytes_to_u8array(&mut tc, data);
            let _ = cb.call(&mut tc, undef, &[k.into(), v_id.into(), u8a.into()]);
        }
        NetEvent::UdpClose(id, err) => {
            let k = v8::String::new(&tc, "udp_close").unwrap();
            let v_id = v8::Integer::new_from_unsigned(&tc, id);
            let (v_code, v_msg): (v8::Local<v8::Value>, v8::Local<v8::Value>) = match err {
                Some((code, msg)) => (
                    v8::String::new(&tc, &code).unwrap().into(),
                    v8::String::new(&tc, &msg).unwrap().into(),
                ),
                None => (v8::null(&tc).into(), v8::null(&tc).into()),
            };
            let _ = cb.call(&mut tc, undef, &[k.into(), v_id.into(), v_code, v_msg]);
        }
        NetEvent::DnsOk(id, ips) => {
            let k = v8::String::new(&tc, "dns_ok").unwrap();
            let v_id = v8::Integer::new_from_unsigned(&tc, id);
            let arr = v8::Array::new(&tc, ips.len() as i32);
            for (i, ip) in ips.iter().enumerate() {
                let s = v8::String::new(&tc, ip).unwrap();
                arr.set_index(&tc, i as u32, s.into());
            }
            let _ = cb.call(&mut tc, undef, &[k.into(), v_id.into(), arr.into()]);
        }
        NetEvent::DnsErr(id, code, msg) => {
            let k = v8::String::new(&tc, "dns_err").unwrap();
            let v_id = v8::Integer::new_from_unsigned(&tc, id);
            let v_code = v8::String::new(&tc, &code).unwrap();
            let v_msg = v8::String::new(&tc, &msg).unwrap();
            let _ = cb.call(
                &mut tc,
                undef,
                &[k.into(), v_id.into(), v_code.into(), v_msg.into()],
            );
        }
    }
    tc.perform_microtask_checkpoint();
}

pub fn submit_vm_session(req: VmSessionRequest, stack_bytes: usize) -> Result<(), String> {
    let tx_lock = VM_WORKER_TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<VmSessionRequest>(1);
        std::thread::Builder::new()
            .name("deskfleet-unkernel-v8".into())
            .stack_size(stack_bytes)
            .spawn(move || vm_worker_loop(rx))
            .expect("failed to spawn persistent V8 worker thread");
        Mutex::new(tx)
    });
    tx_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .send(req)
        .map_err(|_| "persistent V8 worker thread stopped unexpectedly".to_string())
}

fn vm_worker_loop(rx: mpsc::Receiver<VmSessionRequest>) {
    let mut state: Option<(v8::SharedRef<v8::Platform>, v8::OwnedIsolate)> = None;
    for req in rx {
        if state.is_none() {
            #[cfg(target_os = "ios")]
            if req.cfg.detach_jit_after_init && !is_ios_process_traced() {
                req.shared.mark_stopped();
                let _ = req.ready_tx.send(Err(
                    "Pure JIT debugger is not attached; please activate Pure JIT and retry".into(),
                ));
                let _ = req.done_tx.send(());
                continue;
            }
            let enable_trap = req.cfg.enable_trap_handler;
            let platform = V8_PLATFORM
                .get_or_init(|| {
                    v8::V8::set_flags_from_string("--wasm-max-code-space-size-mb=8 --expose-gc");
                    let p = v8::new_default_platform(0, false).make_shared();
                    v8::V8::initialize_platform(p.clone());
                    if enable_trap {
                        let ok = v8::V8::enable_web_assembly_trap_handler(true);
                        eprintln!("[unkernel-v8] Wasm trap handler enabled={ok}");
                    }
                    v8::V8::initialize();
                    p
                })
                .clone();
            let isolate = v8::Isolate::new(v8::CreateParams::default());
            ISOLATE_INITIALIZED.store(true, Ordering::Release);
            #[cfg(target_vendor = "apple")]
            if req.cfg.detach_jit_after_init {
                unsafe {
                    v8_txm_jit_detach();
                }
            }
            #[cfg(not(target_vendor = "apple"))]
            let _ = req.cfg.detach_jit_after_init;
            state = Some((platform, isolate));
        }
        if let Some((ref platform, ref mut isolate)) = state {
            run_vm_session(isolate, platform, req.cfg, req.shared, req.ready_tx);
        }
        let _ = req.done_tx.send(());
    }
}

fn run_vm_session(
    isolate: &mut v8::OwnedIsolate,
    platform: &v8::SharedRef<v8::Platform>,
    cfg: VmConfigOwned,
    shared: Arc<VmShared>,
    ready_tx: SyncSender<Result<(), String>>,
) {
    let wake_shared = Arc::clone(&shared);
    let net = if cfg.enable_network {
        Some(NetRuntime::start(Arc::new(move || wake_shared.wake_vm())))
    } else {
        None
    };

    disk::reset_and_close_all();
    CTX.with(|c| {
        *c.borrow_mut() = Some(EngineCtx {
            start: Instant::now(),
            cfg: cfg.clone(),
            shared: Arc::clone(&shared),
            net,
            timers: BTreeMap::new(),
            timer_when: HashMap::new(),
            done: false,
            exit_code: 0,
        });
    });

    let init_and_loop = (|| -> Result<(), String> {
        let scope = std::pin::pin!(v8::HandleScope::new(isolate));
        let mut scope = scope.init();
        let context = v8::Context::new(&mut scope, Default::default());
        let scope = &mut v8::ContextScope::new(&mut scope, context);
        let global = context.global(scope);

        macro_rules! bind {
            ($name:expr, $f:expr) => {{
                let k = v8::String::new(scope, $name).unwrap();
                let v = v8::Function::new(scope, $f).unwrap();
                global.set(scope, k.into(), v.into());
            }};
        }
        bind!("__host_now_ms", fn_now_ms);
        bind!("__host_log", fn_log);
        bind!("__host_console_write", fn_console_write);
        bind!("__host_random_fill", fn_random_fill);
        bind!("__host_set_timer", fn_set_timer);
        bind!("__host_clear_timer", fn_clear_timer);
        bind!("__host_exit", fn_exit);
        bind!("__host_get_config", fn_get_config);
        bind!("__host_channel_reply", fn_channel_reply);

        bind!("__host_get_or_compile_kernel_wasm", disk::fn_get_or_compile_kernel_wasm);
        bind!("__host_read_file", disk::fn_read_file);
        bind!("__host_file_exists", disk::fn_file_exists);
        bind!("__host_gunzip", disk::fn_gunzip);
        bind!("__host_disk_create_sparse", disk::fn_disk_create_sparse);
        bind!("__host_disk_open", disk::fn_disk_open);
        bind!("__host_disk_close", disk::fn_disk_close);
        bind!("__host_disk_pread_into", disk::fn_disk_pread_into);
        bind!("__host_disk_pwrite", disk::fn_disk_pwrite);
        bind!("__host_disk_flush", disk::fn_disk_flush);
        bind!("__host_disk_discard", disk::fn_disk_discard);

        bind!("__host_net_tcp_connect", fn_net_tcp_connect);
        bind!("__host_net_tcp_write", fn_net_tcp_write);
        bind!("__host_net_tcp_end", fn_net_tcp_end);
        bind!("__host_net_tcp_destroy", fn_net_tcp_destroy);
        bind!("__host_net_tcp_pause", fn_net_tcp_pause);
        bind!("__host_net_udp_open", fn_net_udp_open);
        bind!("__host_net_udp_send", fn_net_udp_send);
        bind!("__host_net_udp_close", fn_net_udp_close);
        bind!("__host_net_dns_lookup", fn_net_dns_lookup);

        run_script(scope, "polyfill.js", POLYFILL_JS)?;
        run_script(scope, "unkernel-core.js", UNKERNEL_CORE_JS)?;
        run_script(scope, "guest-boot.js", GUEST_BOOT_JS)?;

        fn get_global_fn<'s>(
            scope: &mut v8::PinScope<'s, '_>,
            global: v8::Local<'s, v8::Object>,
            name: &str,
        ) -> Result<v8::Local<'s, v8::Function>, String> {
            let k = v8::String::new(scope, name).unwrap();
            let v = global
                .get(scope, k.into())
                .ok_or_else(|| format!("missing global {name}"))?;
            v.try_into()
                .map_err(|_| format!("global {name} is not a function"))
        }
        let fire_timer_fn = get_global_fn(scope, global, "__fire_timer")?;
        let on_channel_fn = get_global_fn(scope, global, "__on_channel_data")?;
        let on_net_fn = get_global_fn(scope, global, "__on_net_event")?;
        let on_stop_fn = get_global_fn(scope, global, "__on_host_stop")?;
        let undef: v8::Local<v8::Value> = v8::undefined(scope).into();

        // Notify unkernel_v8_start() that V8 TXM CodeRange + detach + boot script succeeded.
        shared.mark_running();
        let _ = ready_tx.send(Ok(()));

        let mut stop_sent_at: Option<Instant> = None;

        loop {
            while v8::Platform::pump_message_loop(platform, scope, false) {}
            scope.perform_microtask_checkpoint();

            if CTX.with(|c| c.borrow().as_ref().map(|e| e.done).unwrap_or(true)) {
                break;
            }

            // 1. Check stop signal.
            if shared.is_stop_requested() {
                match stop_sent_at {
                    None => {
                        stop_sent_at = Some(Instant::now());
                        let tc = std::pin::pin!(v8::TryCatch::new(scope));
                        let mut tc = tc.init();
                        let _ = on_stop_fn.call(&mut tc, undef, &[]);
                        tc.perform_microtask_checkpoint();
                    }
                    Some(t) if t.elapsed() >= Duration::from_secs(3) => {
                        break;
                    }
                    _ => {}
                }
            }

            // 2. Deliver host -> guest exec channel bytes.
            let mut did_work = false;
            let host_bytes = shared.drain_host_to_guest();
            if !host_bytes.is_empty() {
                did_work = true;
                let u8a = bytes_to_u8array(scope, host_bytes);
                let tc = std::pin::pin!(v8::TryCatch::new(scope));
                let mut tc = tc.init();
                let _ = on_channel_fn.call(&mut tc, undef, &[u8a.into()]);
                tc.perform_microtask_checkpoint();
            }

            // 3. Deliver pending TCP/UDP/DNS events.
            let net_events = CTX.with(|c| {
                c.borrow()
                    .as_ref()
                    .and_then(|e| e.net.as_ref())
                    .map(|n| n.drain_events())
                    .unwrap_or_default()
            });
            if !net_events.is_empty() {
                did_work = true;
                for ev in net_events {
                    dispatch_net_event(scope, on_net_fn, undef, ev);
                    if CTX.with(|c| c.borrow().as_ref().map(|e| e.done).unwrap_or(true)) {
                        break;
                    }
                }
            }

            // 4. Fire due timers.
            let now = Instant::now();
            let due: Vec<u64> = CTX.with(|c| {
                let mut guard = c.borrow_mut();
                let env = guard.as_mut().unwrap();
                let mut ready = Vec::new();
                while let Some((&(when, id), _)) = env.timers.first_key_value() {
                    if when <= now {
                        env.timers.remove(&(when, id));
                        env.timer_when.remove(&id);
                        ready.push(id);
                    } else {
                        break;
                    }
                }
                ready
            });
            if !due.is_empty() {
                did_work = true;
                for id in due {
                    let arg = v8::Number::new(scope, id as f64);
                    let tc = std::pin::pin!(v8::TryCatch::new(scope));
                    let mut tc = tc.init();
                    if fire_timer_fn.call(&mut tc, undef, &[arg.into()]).is_none() {
                        if let Some(ex) = tc.exception() {
                            eprintln!(
                                "[unkernel-v8] timer exception: {}",
                                ex.to_rust_string_lossy(&mut tc)
                            );
                        }
                    }
                    tc.perform_microtask_checkpoint();
                    if CTX.with(|c| c.borrow().as_ref().map(|e| e.done).unwrap_or(true)) {
                        break;
                    }
                }
            }

            if CTX.with(|c| c.borrow().as_ref().map(|e| e.done).unwrap_or(true)) {
                break;
            }
            if did_work {
                continue;
            }

            // 5. Sleep until next timer or immediate wakeup from net/channel/stop.
            let next_wait = CTX.with(|c| {
                c.borrow()
                    .as_ref()
                    .and_then(|e| e.timers.first_key_value())
                    .map(|(&(when, _), _)| when.saturating_duration_since(Instant::now()))
            });
            let sleep_for = match next_wait {
                Some(d) => d.min(Duration::from_millis(20)),
                None => Duration::from_millis(20),
            };
            shared.wait_vm_wake(sleep_for);
        }

        scope.perform_microtask_checkpoint();
        Ok(())
    })();

    if let Err(err) = init_and_loop {
        eprintln!("[unkernel-v8] error: {err}");
        let _ = ready_tx.send(Err(err));
    }

    // Tear down net runtime, close disks, and reclaim this session's Wasm memory & JIT code.
    let net_to_stop = CTX.with(|c| c.borrow_mut().take().and_then(|e| e.net));
    if let Some(net_rt) = net_to_stop {
        net_rt.shutdown();
    }
    disk::reset_and_close_all();
    // WasmEngine frees dead NativeModules asynchronously: LowMemoryNotification marks
    // WasmModuleObjects dead and posts ReportLiveCodeTask onto the foreground queue, so
    // pump_message_loop MUST run AFTER low_memory_notification across multiple rounds to
    // return all 256 KiB kwemu JIT pages back to the 192 MiB TXM CodeRange before restart.
    for _ in 0..5 {
        isolate.low_memory_notification();
        while v8::Platform::pump_message_loop(platform, isolate, false) {}
    }
    shared.mark_stopped();
}
