// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Multi-Isolate SMP worker runtime for unkernel secondary CPUs.
// Uses V8 ValueSerializer / ValueDeserializer to transfer SharedArrayBuffers, WebAssembly.Memory,
// and precompiled CompiledWasmModule zero-copy across OS worker threads.
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use v8::{ValueDeserializerHelper, ValueSerializerHelper};

use super::disk;

const CPU_WORKER_JS: &str = include_str!("../../assets/cpu-worker.js");
const POLYFILL_JS: &str = include_str!("../../assets/polyfill.js");
const UNKERNEL_CORE_JS: &str = include_str!(concat!(env!("OUT_DIR"), "/unkernel-core.js"));
const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;
/// Compact CodeRange for secondary SMP V8 Isolates on iOS TXM (V8 enforces a 64 MiB minimum on
/// arm64; all Wasm code across every CPU shares CPU 0's 192 MiB global TXM CodeRange allocator).
#[cfg(target_os = "ios")]
const SECONDARY_CODE_RANGE_BYTES: usize = 64 * 1024 * 1024;

#[cfg(target_os = "ios")]
unsafe extern "C" {
    fn pthread_set_qos_class_self_np(
        qos_class: libc::c_uint,
        relative_priority: libc::c_int,
    ) -> libc::c_int;
}

pub struct CpuMessageEvent {
    pub worker_id: u32,
    pub json: String,
    pub bytes: Option<Vec<u8>>,
}

/// Cross-Isolate structured clone payload carrying zero-copy SharedArrayBuffers & CompiledWasmModules.
pub struct SerializedTransfer {
    data: Vec<u8>,
    shared_buffers: Vec<v8::SharedRef<v8::BackingStore>>,
    wasm_modules: Vec<v8::CompiledWasmModule>,
}

// SAFETY: `v8::SharedRef<v8::BackingStore>` and `v8::CompiledWasmModule` are designed by V8/rusty_v8
// specifically for cross-Isolate thread transfer (equivalent to postMessage in Web Workers).
unsafe impl Send for SerializedTransfer {}

struct SerializeDelegate {
    shared_buffers: RefCell<Vec<v8::SharedRef<v8::BackingStore>>>,
    wasm_modules: RefCell<Vec<v8::CompiledWasmModule>>,
}

impl v8::ValueSerializerImpl for SerializeDelegate {
    fn throw_data_clone_error<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        message: v8::Local<'s, v8::String>,
    ) {
        let err = v8::Exception::error(scope, message);
        scope.throw_exception(err);
    }

    fn get_shared_array_buffer_id<'s>(
        &self,
        _scope: &mut v8::PinScope<'s, '_>,
        shared_array_buffer: v8::Local<'s, v8::SharedArrayBuffer>,
    ) -> Option<u32> {
        let store = shared_array_buffer.get_backing_store();
        let mut list = self.shared_buffers.borrow_mut();
        let id = list.len() as u32;
        list.push(store);
        Some(id)
    }

    fn get_wasm_module_transfer_id(
        &self,
        _scope: &mut v8::PinScope<'_, '_>,
        module: v8::Local<v8::WasmModuleObject>,
    ) -> Option<u32> {
        let compiled = module.get_compiled_module();
        let mut list = self.wasm_modules.borrow_mut();
        let id = list.len() as u32;
        list.push(compiled);
        Some(id)
    }
}

struct DeserializeDelegate {
    shared_buffers: Vec<v8::SharedRef<v8::BackingStore>>,
    wasm_modules: Vec<v8::CompiledWasmModule>,
}

impl v8::ValueDeserializerImpl for DeserializeDelegate {
    fn get_shared_array_buffer_from_id<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        transfer_id: u32,
    ) -> Option<v8::Local<'s, v8::SharedArrayBuffer>> {
        let store = self.shared_buffers.get(transfer_id as usize)?;
        Some(v8::SharedArrayBuffer::with_backing_store(scope, store))
    }

    fn get_wasm_module_from_id<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        clone_id: u32,
    ) -> Option<v8::Local<'s, v8::WasmModuleObject>> {
        let compiled = self.wasm_modules.get(clone_id as usize)?;
        v8::WasmModuleObject::from_compiled_module(scope, compiled)
    }
}

pub fn serialize_for_worker(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Result<SerializedTransfer, String> {
    let delegate = Box::new(SerializeDelegate {
        shared_buffers: RefCell::new(Vec::new()),
        wasm_modules: RefCell::new(Vec::new()),
    });
    let delegate_ptr: *const SerializeDelegate = &*delegate;
    let serializer = v8::ValueSerializer::new(scope, delegate);
    serializer.write_header();
    let context = scope.get_current_context();
    let ok = serializer
        .write_value(context, value)
        .unwrap_or(false);
    if !ok {
        return Err("ValueSerializer::write_value failed for CpuInit".into());
    }
    let data = serializer.release();
    // SAFETY: `serializer` owns `delegate` and is still alive until end of function;
    // no V8 callbacks run after `release()`.
    let (shared_buffers, wasm_modules) = unsafe {
        (
            (*delegate_ptr).shared_buffers.take(),
            (*delegate_ptr).wasm_modules.take(),
        )
    };
    drop(serializer);
    Ok(SerializedTransfer {
        data,
        shared_buffers,
        wasm_modules,
    })
}

pub fn deserialize_in_worker<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    transfer: SerializedTransfer,
) -> Result<v8::Local<'s, v8::Value>, String> {
    let delegate = Box::new(DeserializeDelegate {
        shared_buffers: transfer.shared_buffers,
        wasm_modules: transfer.wasm_modules,
    });
    let deserializer = v8::ValueDeserializer::new(scope, delegate, &transfer.data);
    let context = scope.get_current_context();
    if !deserializer.read_header(context).unwrap_or(false) {
        return Err("ValueDeserializer::read_header failed for CpuInit".into());
    }
    deserializer
        .read_value(context)
        .ok_or_else(|| "ValueDeserializer::read_value failed for CpuInit".to_string())
}

struct CpuSessionJob {
    worker_id: u32,
    transfer: SerializedTransfer,
    disable_jit_tail: bool,
    events: Arc<Mutex<VecDeque<CpuMessageEvent>>>,
    vm_wake: Arc<dyn Fn() + Send + Sync>,
    stop_flag: Arc<AtomicBool>,
    wake_mu: Arc<Mutex<bool>>,
    wake_cv: Arc<Condvar>,
    done_tx: SyncSender<()>,
}

struct PersistentSlot {
    tx: SyncSender<CpuSessionJob>,
    isolate_handle: v8::IsolateHandle,
    busy: bool,
}

static PERSISTENT_POOL: OnceLock<Mutex<Vec<PersistentSlot>>> = OnceLock::new();
static POOL_FROZEN: AtomicBool = AtomicBool::new(false);

fn persistent_pool() -> &'static Mutex<Vec<PersistentSlot>> {
    PERSISTENT_POOL.get_or_init(|| Mutex::new(Vec::new()))
}

fn spawn_persistent_slot(
    slot_idx: usize,
    platform: v8::SharedRef<v8::Platform>,
) -> Result<PersistentSlot, String> {
    let (job_tx, job_rx) = mpsc::sync_channel::<CpuSessionJob>(1);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<v8::IsolateHandle>(1);
    thread::Builder::new()
        .name(format!("deskfleet-cpu-{}", slot_idx + 1))
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || {
            #[cfg(target_os = "ios")]
            unsafe {
                // Run secondary guest CPUs at QOS_CLASS_UTILITY so they prefer efficiency cores
                // and never starve the UI thread or primary CPU 0.
                const QOS_CLASS_UTILITY: libc::c_uint = 0x11;
                let _ = pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
            }
            #[cfg(target_os = "ios")]
            let params = v8::CreateParams::default()
                .set_code_range_size_in_bytes(SECONDARY_CODE_RANGE_BYTES);
            #[cfg(not(target_os = "ios"))]
            let params = v8::CreateParams::default();

            let mut isolate = v8::Isolate::new(params);
            let _ = ready_tx.send(isolate.thread_safe_handle());
            for job in job_rx {
                let done_tx = job.done_tx.clone();
                run_cpu_session(&mut isolate, &platform, job);
                isolate.cancel_terminate_execution();
                let _ = done_tx.send(());
            }
        })
        .map_err(|e| format!("spawn persistent secondary CPU thread failed: {e}"))?;

    let isolate_handle = ready_rx
        .recv()
        .map_err(|_| "persistent secondary CPU worker failed during isolate init".to_string())?;
    Ok(PersistentSlot {
        tx: job_tx,
        isolate_handle,
        busy: false,
    })
}

/// Pre-initializes `count` persistent secondary CPU V8 Isolates synchronously.
/// Must be called on iOS 26+ TXM BEFORE `v8_txm_jit_detach()` and BEFORE CPU 0's main Isolate
/// (so CPU 0's 192 MiB CodeRange becomes `g_txm_code_range_allocator`, while every secondary
/// Isolate has its own TXM-blessed 32 MiB CodeRange).
#[allow(dead_code)]
pub fn prewarm_workers(count: usize, platform: v8::SharedRef<v8::Platform>, freeze_after: bool) {
    let mut pool = persistent_pool().lock().unwrap_or_else(|e| e.into_inner());
    while pool.len() < count {
        let idx = pool.len();
        match spawn_persistent_slot(idx, platform.clone()) {
            Ok(slot) => pool.push(slot),
            Err(e) => {
                eprintln!("[unkernel-v8] prewarm secondary CPU #{idx} failed: {e}");
                break;
            }
        }
    }
    if freeze_after {
        POOL_FROZEN.store(true, Ordering::Release);
    }
}

struct ActiveWorker {
    pool_idx: usize,
    stop_flag: Arc<AtomicBool>,
    terminated: AtomicBool,
    isolate_handle: v8::IsolateHandle,
    wake_mu: Arc<Mutex<bool>>,
    wake_cv: Arc<Condvar>,
    done_rx: Option<Receiver<()>>,
}

pub struct SmpRuntime {
    platform: v8::SharedRef<v8::Platform>,
    vm_wake: Arc<dyn Fn() + Send + Sync>,
    events: Arc<Mutex<VecDeque<CpuMessageEvent>>>,
    next_id: u32,
    workers: HashMap<u32, ActiveWorker>,
}

struct WorkerCtx {
    worker_id: u32,
    start: Instant,
    timers: BTreeMap<(Instant, u64), u64>,
    timer_when: HashMap<u64, Instant>,
    events: Arc<Mutex<VecDeque<CpuMessageEvent>>>,
    vm_wake: Arc<dyn Fn() + Send + Sync>,
}

thread_local! {
    static WORKER_CTX: RefCell<Option<WorkerCtx>> = const { RefCell::new(None) };
}

impl SmpRuntime {
    pub fn new(
        platform: v8::SharedRef<v8::Platform>,
        vm_wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            platform,
            vm_wake,
            events: Arc::new(Mutex::new(VecDeque::new())),
            next_id: 1,
            workers: HashMap::new(),
        }
    }

    pub fn spawn_cpu(&mut self, transfer: SerializedTransfer, disable_jit_tail: bool) -> Result<u32, String> {
        let worker_id = self.next_id;
        self.next_id += 1;

        let (pool_idx, tx, isolate_handle) = {
            let mut pool = persistent_pool().lock().unwrap_or_else(|e| e.into_inner());
            if let Some((idx, slot)) = pool.iter_mut().enumerate().find(|(_, s)| !s.busy) {
                slot.busy = true;
                (idx, slot.tx.clone(), slot.isolate_handle.clone())
            } else if POOL_FROZEN.load(Ordering::Acquire) {
                return Err(format!(
                    "all {} pre-blessed iOS TXM SMP worker isolates are busy",
                    pool.len()
                ));
            } else {
                let idx = pool.len();
                let mut slot = spawn_persistent_slot(idx, self.platform.clone())?;
                slot.busy = true;
                let tx = slot.tx.clone();
                let ih = slot.isolate_handle.clone();
                pool.push(slot);
                (idx, tx, ih)
            }
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let wake_mu = Arc::new(Mutex::new(false));
        let wake_cv = Arc::new(Condvar::new());
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);

        let job = CpuSessionJob {
            worker_id,
            transfer,
            disable_jit_tail,
            events: Arc::clone(&self.events),
            vm_wake: Arc::clone(&self.vm_wake),
            stop_flag: Arc::clone(&stop_flag),
            wake_mu: Arc::clone(&wake_mu),
            wake_cv: Arc::clone(&wake_cv),
            done_tx,
        };
        if tx.send(job).is_err() {
            if let Ok(mut pool) = persistent_pool().lock()
                && let Some(slot) = pool.get_mut(pool_idx)
            {
                slot.busy = false;
            }
            return Err("persistent secondary CPU worker channel closed".into());
        }

        self.workers.insert(
            worker_id,
            ActiveWorker {
                pool_idx,
                stop_flag,
                terminated: AtomicBool::new(false),
                isolate_handle,
                wake_mu,
                wake_cv,
                done_rx: Some(done_rx),
            },
        );
        Ok(worker_id)
    }

    pub fn terminate_cpu(&mut self, worker_id: u32) {
        if let Some(slot) = self.workers.get(&worker_id) {
            slot.stop_flag.store(true, Ordering::Release);
            if !slot.terminated.swap(true, Ordering::AcqRel) {
                slot.isolate_handle.terminate_execution();
            }
            if let Ok(mut f) = slot.wake_mu.lock() {
                *f = true;
                slot.wake_cv.notify_all();
            }
        }
    }

    pub fn drain_events(&self) -> Vec<CpuMessageEvent> {
        let mut out = Vec::new();
        if let Ok(mut q) = self.events.lock() {
            while let Some(ev) = q.pop_front() {
                out.push(ev);
            }
        }
        out
    }

    pub fn shutdown_all(&mut self) {
        let ids: Vec<u32> = self.workers.keys().copied().collect();
        for id in ids {
            self.terminate_cpu(id);
        }
        for (_, mut slot) in self.workers.drain() {
            if let Some(rx) = slot.done_rx.take() {
                let _ = rx.recv();
            }
            if let Ok(mut pool) = persistent_pool().lock()
                && let Some(p) = pool.get_mut(slot.pool_idx)
            {
                p.busy = false;
            }
        }
    }
}

impl Drop for SmpRuntime {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn run_cpu_session(
    isolate: &mut v8::OwnedIsolate,
    platform: &v8::SharedRef<v8::Platform>,
    job: CpuSessionJob,
) {
    let CpuSessionJob {
        worker_id,
        transfer,
        disable_jit_tail,
        events,
        vm_wake,
        stop_flag,
        wake_mu,
        wake_cv,
        done_tx: _,
    } = job;
    if stop_flag.load(Ordering::Acquire) {
        return;
    }
    // Always clear any stale termination flag from a previous VM session before entering JS.
    isolate.cancel_terminate_execution();
    WORKER_CTX.with(|c| {
        *c.borrow_mut() = Some(WorkerCtx {
            worker_id,
            start: Instant::now(),
            timers: BTreeMap::new(),
            timer_when: HashMap::new(),
            events: Arc::clone(&events),
            vm_wake: Arc::clone(&vm_wake),
        });
    });

    let res = (|| -> Result<(), String> {
        let scope = std::pin::pin!(v8::HandleScope::new(isolate));
        let mut scope = scope.init();
        let context = v8::Context::new(&scope, Default::default());
        let scope = &mut v8::ContextScope::new(&mut scope, context);
        let global = context.global(scope);

        macro_rules! bind {
            ($name:expr, $f:expr) => {{
                let k = v8::String::new(scope, $name).unwrap();
                let v = v8::Function::new(scope, $f).unwrap();
                global.set(scope, k.into(), v.into());
            }};
        }
        bind!("__host_now_ms", w_now_ms);
        bind!("__host_log", w_log);
        bind!("__host_random_fill", super::engine::fn_random_fill_shared);
        bind!("__host_sha256", disk::fn_sha256);
        bind!("__host_set_timer", w_set_timer);
        bind!("__host_clear_timer", w_clear_timer);
        bind!("__host_disk_pread_into", disk::fn_disk_pread_into);
        bind!("__host_cpu_post", w_cpu_post);

        if disable_jit_tail {
            let k = v8::String::new(scope, "KW_JIT_TAIL").unwrap();
            let v = v8::String::new(scope, "0").unwrap();
            global.set(scope, k.into(), v.into());
        }

        super::engine::run_script_pub(scope, "polyfill.js", POLYFILL_JS)?;
        super::engine::run_script_pub(scope, "unkernel-core.js", UNKERNEL_CORE_JS)?;
        super::engine::run_script_pub(scope, "cpu-worker.js", CPU_WORKER_JS)?;

        let init_val = deserialize_in_worker(scope, transfer)?;
        let k_run = v8::String::new(scope, "__run_secondary_cpu").unwrap();
        let run_fn: v8::Local<v8::Function> = global
            .get(scope, k_run.into())
            .ok_or("missing __run_secondary_cpu")?
            .try_into()
            .map_err(|_| "__run_secondary_cpu not a function")?;

        let k_fire = v8::String::new(scope, "__fire_timer").unwrap();
        let fire_timer_fn: v8::Local<v8::Function> = global
            .get(scope, k_fire.into())
            .ok_or("missing __fire_timer")?
            .try_into()
            .map_err(|_| "__fire_timer not a function")?;

        let undef: v8::Local<v8::Value> = v8::undefined(scope).into();
        {
            let tc = std::pin::pin!(v8::TryCatch::new(scope));
            let mut tc = tc.init();
            let _ = run_fn.call(&tc, undef, &[init_val]);
            tc.perform_microtask_checkpoint();
        }

        loop {
            while v8::Platform::pump_message_loop(platform, scope, false) {}
            scope.perform_microtask_checkpoint();

            if stop_flag.load(Ordering::Acquire) {
                let k_stop = v8::String::new(scope, "__stop_secondary_cpu").unwrap();
                if let Some(v) = global.get(scope, k_stop.into())
                    && let Ok(f) = v8::Local::<v8::Function>::try_from(v)
                {
                    let tc = std::pin::pin!(v8::TryCatch::new(scope));
                    let mut tc = tc.init();
                    let _ = f.call(&tc, undef, &[]);
                    tc.perform_microtask_checkpoint();
                }
                break;
            }

            let now = Instant::now();
            let due: Vec<u64> = WORKER_CTX.with(|c| {
                let mut g = c.borrow_mut();
                let ctx = g.as_mut().unwrap();
                let mut ready = Vec::new();
                while let Some((&(when, id), _)) = ctx.timers.first_key_value() {
                    if when <= now {
                        ctx.timers.remove(&(when, id));
                        ctx.timer_when.remove(&id);
                        ready.push(id);
                    } else {
                        break;
                    }
                }
                ready
            });
            if !due.is_empty() {
                for id in due {
                    let arg = v8::Number::new(scope, id as f64);
                    let tc = std::pin::pin!(v8::TryCatch::new(scope));
                    let mut tc = tc.init();
                    let _ = fire_timer_fn.call(&tc, undef, &[arg.into()]);
                    tc.perform_microtask_checkpoint();
                }
                continue;
            }

            let next_wait = WORKER_CTX.with(|c| {
                c.borrow()
                    .as_ref()
                    .and_then(|e| e.timers.first_key_value())
                    .map(|(&(when, _), _)| when.saturating_duration_since(Instant::now()))
            });
            let sleep_for = next_wait
                .map(|d| d.min(Duration::from_millis(50)))
                .unwrap_or(Duration::from_millis(50));
            if let Ok(mut flag) = wake_mu.lock() {
                if *flag {
                    *flag = false;
                } else {
                    let (mut guard, _) = wake_cv
                        .wait_timeout(flag, sleep_for)
                        .unwrap_or_else(|e| e.into_inner());
                    *guard = false;
                }
            }
        }
        Ok(())
    })();

    if let Err(err) = res {
        let json = serde_json::json!({ "t": "fatal", "msg": format!("CPU worker {worker_id}: {err}") }).to_string();
        if let Ok(mut q) = events.lock() {
            q.push_back(CpuMessageEvent { worker_id, json, bytes: None });
        }
        vm_wake();
    }

    WORKER_CTX.with(|c| {
        *c.borrow_mut() = None;
    });
    isolate.cancel_terminate_execution();
    for _ in 0..3 {
        isolate.low_memory_notification();
        while v8::Platform::pump_message_loop(platform, isolate, false) {}
    }
}

fn w_now_ms(
    scope: &mut v8::PinScope,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let ms = WORKER_CTX.with(|c| {
        c.borrow()
            .as_ref()
            .map(|e| e.start.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0)
    });
    rv.set(v8::Number::new(scope, ms).into());
}

fn w_log(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, _rv: v8::ReturnValue) {
    let msg = args.get(0).to_rust_string_lossy(scope);
    WORKER_CTX.with(|c| {
        if let Some(ctx) = c.borrow().as_ref() {
            let json = serde_json::json!({ "t": "log", "msg": msg }).to_string();
            if let Ok(mut q) = ctx.events.lock() {
                q.push_back(CpuMessageEvent {
                    worker_id: ctx.worker_id,
                    json,
                    bytes: None,
                });
            }
            (ctx.vm_wake)();
        }
    });
}

fn w_set_timer(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let delay_ms = args.get(1).number_value(scope).unwrap_or(0.0).max(0.0);
    let when = Instant::now() + Duration::from_secs_f64(delay_ms / 1000.0);
    WORKER_CTX.with(|c| {
        if let Some(ctx) = c.borrow_mut().as_mut() {
            if let Some(old) = ctx.timer_when.insert(id, when) {
                ctx.timers.remove(&(old, id));
            }
            ctx.timers.insert((when, id), id);
        }
    });
}

fn w_clear_timer(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    WORKER_CTX.with(|c| {
        if let Some(ctx) = c.borrow_mut().as_mut()
            && let Some(old) = ctx.timer_when.remove(&id)
        {
            ctx.timers.remove(&(old, id));
        }
    });
}

fn w_cpu_post(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let json = args.get(0).to_rust_string_lossy(scope);
    let bytes = if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(1)) {
        let mut buf = vec![0u8; view.byte_length()];
        view.copy_contents(&mut buf);
        Some(buf)
    } else {
        None
    };
    WORKER_CTX.with(|c| {
        if let Some(ctx) = c.borrow().as_ref() {
            if let Ok(mut q) = ctx.events.lock() {
                q.push_back(CpuMessageEvent {
                    worker_id: ctx.worker_id,
                    json,
                    bytes,
                });
            }
            (ctx.vm_wake)();
        }
    });
}
