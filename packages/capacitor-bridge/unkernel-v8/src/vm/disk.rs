// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Thread-safe POSIX block disk I/O (supporting KWBLK_F_ANY_CPU direct reads on secondary SMP CPUs),
// snapshot generation sidecar (.kwsnap), atomic file persistence, SHA-256, and Wasm module caching.
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

struct DiskEntry {
    file: Arc<File>,
    size: u64,
    read_only: bool,
    gen_sidecar: Option<PathBuf>,
    generation: u64,
    dirty_since_seal: bool,
}

struct DiskState {
    next_fd: u32,
    files: HashMap<u32, DiskEntry>,
}

impl Default for DiskState {
    fn default() -> Self {
        Self {
            next_fd: 10,
            files: HashMap::new(),
        }
    }
}

static DISKS: OnceLock<Mutex<DiskState>> = OnceLock::new();

fn disks_lock() -> &'static Mutex<DiskState> {
    DISKS.get_or_init(|| Mutex::new(DiskState::default()))
}

thread_local! {
    static KERNEL_WASM_CACHE: RefCell<HashMap<(String, bool), v8::CompiledWasmModule>> =
        RefCell::new(HashMap::new());
}

pub fn reset_and_close_all() {
    let mut st = disks_lock().lock().unwrap_or_else(|e| e.into_inner());
    for (_, entry) in st.files.drain() {
        if !entry.read_only {
            let _ = entry.file.sync_data();
        }
    }
    st.next_fd = 10;
}

fn sidecar_path_for(disk_path: &Path) -> PathBuf {
    let mut os = disk_path.as_os_str().to_os_string();
    os.push(".kwsnap");
    PathBuf::from(os)
}

fn read_generation_sidecar(path: &Path) -> u64 {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn persist_generation_sidecar(path: &Path, generation: u64) -> std::io::Result<()> {
    let tmp = path.with_extension("kwsnap.tmp");
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)?;
    f.write_all(format!("{generation}\n").as_bytes())?;
    f.sync_data()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Thread-safe read-only pread helper shared by CPU 0 and secondary SMP CPU Isolates.
pub fn pread_fd_into_slice(fd: u32, off: u64, dst: &mut [u8]) {
    dst.fill(0);
    let info = {
        let st = disks_lock().lock().unwrap_or_else(|e| e.into_inner());
        st.files
            .get(&fd)
            .map(|e| (Arc::clone(&e.file), e.size))
    };
    let Some((file, size)) = info else { return };
    if off >= size {
        return;
    }
    let avail = (size - off).min(dst.len() as u64) as usize;
    let mut done = 0;
    while done < avail {
        match file.read_at(&mut dst[done..avail], off + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(_) => break,
        }
    }
}

pub fn fn_sha256(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(0)) else {
        let msg = v8::String::new(scope, "sha256: expected ArrayBufferView").unwrap();
        scope.throw_exception(msg.into());
        return;
    };
    let mut buf = vec![0u8; view.byte_length()];
    view.copy_contents(&mut buf);
    let digest = Sha256::digest(&buf);
    let vec = digest.to_vec();
    let len = vec.len();
    let store = v8::ArrayBuffer::new_backing_store_from_vec(vec).make_shared();
    let ab = v8::ArrayBuffer::with_backing_store(scope, &store);
    if let Some(u8a) = v8::Uint8Array::new(scope, ab, 0, len) {
        rv.set(u8a.into());
    }
}

pub fn fn_get_or_compile_kernel_wasm(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let path = args.get(0).to_rust_string_lossy(scope);
    let want_smp = args.get(1).boolean_value(scope);
    let cache_key = (path.clone(), want_smp);
    let local_cached = KERNEL_WASM_CACHE.with(|c| {
        c.borrow()
            .get(&cache_key)
            .and_then(|compiled| v8::WasmModuleObject::from_compiled_module(scope, compiled))
    });
    if let Some(local_mod) = local_cached {
        rv.set(local_mod.into());
        return;
    }

    // Optional pre-patched bytes passed as args[2] (for SMP bundle patching).
    let bytes = if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(2)) {
        let mut buf = vec![0u8; view.byte_length()];
        view.copy_contents(&mut buf);
        buf
    } else {
        match fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                let msg = v8::String::new(scope, &format!("read_file({path}): {e}")).unwrap();
                scope.throw_exception(msg.into());
                return;
            }
        }
    };

    let Some(mod_obj) = v8::WasmModuleObject::compile(scope, &bytes) else {
        return;
    };
    let compiled = mod_obj.get_compiled_module();
    KERNEL_WASM_CACHE.with(|c| {
        c.borrow_mut().insert(cache_key, compiled);
    });
    rv.set(mod_obj.into());
}

pub fn fn_read_file(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let path = args.get(0).to_rust_string_lossy(scope);
    match fs::read(&path) {
        Ok(bytes) => {
            let len = bytes.len();
            let store = v8::ArrayBuffer::new_backing_store_from_vec(bytes).make_shared();
            let ab = v8::ArrayBuffer::with_backing_store(scope, &store);
            if let Some(u8a) = v8::Uint8Array::new(scope, ab, 0, len) {
                rv.set(u8a.into());
            }
        }
        Err(e) => {
            let msg = v8::String::new(scope, &format!("read_file({path}): {e}")).unwrap();
            scope.throw_exception(msg.into());
        }
    }
}

pub fn fn_write_file_atomic(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let path = args.get(0).to_rust_string_lossy(scope);
    let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(1)) else {
        let msg = v8::String::new(scope, "write_file_atomic: expected ArrayBufferView").unwrap();
        scope.throw_exception(msg.into());
        return;
    };
    let mut data = vec![0u8; view.byte_length()];
    view.copy_contents(&mut data);

    let dst = Path::new(&path);
    if let Some(parent) = dst.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = PathBuf::from(format!("{path}.tmp"));
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(&data)?;
        f.sync_data()?;
        fs::rename(&tmp, dst)?;
        Ok(())
    })();
    match res {
        Ok(()) => rv.set(v8::Boolean::new(scope, true).into()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            let msg = v8::String::new(scope, &format!("write_file_atomic({path}): {e}")).unwrap();
            scope.throw_exception(msg.into());
        }
    }
}

pub fn fn_delete_file(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let path = args.get(0).to_rust_string_lossy(scope);
    let ok = fs::remove_file(&path).is_ok();
    rv.set(v8::Boolean::new(scope, ok).into());
}

pub fn fn_file_exists(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let path = args.get(0).to_rust_string_lossy(scope);
    rv.set(v8::Boolean::new(scope, Path::new(&path).exists()).into());
}

pub fn fn_gunzip(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(0)) else {
        let msg = v8::String::new(scope, "gunzip: expected ArrayBufferView").unwrap();
        scope.throw_exception(msg.into());
        return;
    };
    let mut compressed = vec![0u8; view.byte_length()];
    view.copy_contents(&mut compressed);
    let mut decoder = GzDecoder::new(&compressed[..]);
    let mut out = Vec::new();
    match decoder.read_to_end(&mut out) {
        Ok(_) => {
            let len = out.len();
            let store = v8::ArrayBuffer::new_backing_store_from_vec(out).make_shared();
            let ab = v8::ArrayBuffer::with_backing_store(scope, &store);
            if let Some(u8a) = v8::Uint8Array::new(scope, ab, 0, len) {
                rv.set(u8a.into());
            }
        }
        Err(e) => {
            let msg = v8::String::new(scope, &format!("gunzip failed: {e}")).unwrap();
            scope.throw_exception(msg.into());
        }
    }
}

pub fn fn_disk_create_sparse(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let path = args.get(0).to_rust_string_lossy(scope);
    let size = args.get(1).number_value(scope).unwrap_or(0.0) as u64;
    if let Some(parent) = Path::new(&path).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let res = OpenOptions::new()
        .create(true)
        .write(true)
        .read(true)
        .truncate(true)
        .open(&path)
        .and_then(|f| f.set_len(size));
    match res {
        Ok(()) => {
            let sidecar = sidecar_path_for(Path::new(&path));
            let _ = persist_generation_sidecar(&sidecar, 1);
            rv.set(v8::Boolean::new(scope, true).into());
        }
        Err(e) => {
            let msg = v8::String::new(scope, &format!("disk_create_sparse({path}): {e}")).unwrap();
            scope.throw_exception(msg.into());
        }
    }
}

pub fn fn_disk_open(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let path = args.get(0).to_rust_string_lossy(scope);
    let read_only = args.get(1).boolean_value(scope);
    let opened = if read_only {
        File::open(&path)
    } else {
        OpenOptions::new().read(true).write(true).open(&path)
    };
    match opened {
        Ok(f) => {
            let size = f.metadata().map(|m| m.len()).unwrap_or(0);
            let (gen_sidecar, generation) = if read_only {
                (None, 0)
            } else {
                let sc = sidecar_path_for(Path::new(&path));
                let g = read_generation_sidecar(&sc);
                (Some(sc), g)
            };
            let fd = {
                let mut st = disks_lock().lock().unwrap_or_else(|e| e.into_inner());
                let fd = st.next_fd;
                st.next_fd += 1;
                st.files.insert(
                    fd,
                    DiskEntry {
                        file: Arc::new(f),
                        size,
                        read_only,
                        gen_sidecar,
                        generation,
                        dirty_since_seal: false,
                    },
                );
                fd
            };
            let obj = v8::Object::new(scope);
            let k_fd = v8::String::new(scope, "fd").unwrap();
            let k_sz = v8::String::new(scope, "size").unwrap();
            let k_gen = v8::String::new(scope, "gen").unwrap();
            let v_fd = v8::Integer::new_from_unsigned(scope, fd);
            let v_sz = v8::Number::new(scope, size as f64);
            let v_gen = v8::Number::new(scope, generation as f64);
            obj.set(scope, k_fd.into(), v_fd.into());
            obj.set(scope, k_sz.into(), v_sz.into());
            obj.set(scope, k_gen.into(), v_gen.into());
            rv.set(obj.into());
        }
        Err(e) => {
            let msg = v8::String::new(scope, &format!("disk_open({path}): {e}")).unwrap();
            scope.throw_exception(msg.into());
        }
    }
}

pub fn fn_disk_close(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let removed = disks_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .files
        .remove(&fd);
    if let Some(entry) = removed
        && !entry.read_only
    {
        let _ = entry.file.sync_data();
    }
}

pub fn fn_disk_get_gen(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let gen_val = disks_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .files
        .get(&fd)
        .map(|e| e.generation)
        .unwrap_or(0);
    rv.set(v8::Number::new(scope, gen_val as f64).into());
}

pub fn fn_disk_seal(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let sealed = {
        let mut st = disks_lock().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = st.files.get_mut(&fd) {
            if entry.read_only {
                Ok((None, 0u64))
            } else {
                entry.dirty_since_seal = false;
                Ok((Some(Arc::clone(&entry.file)), entry.generation))
            }
        } else {
            Err(format!("disk_seal: unknown fd {fd}"))
        }
    };
    match sealed {
        Ok((file, g)) => {
            if let Some(f) = file {
                let _ = f.sync_data();
            }
            rv.set(v8::Number::new(scope, g as f64).into());
        }
        Err(e) => {
            let msg = v8::String::new(scope, &e).unwrap();
            scope.throw_exception(msg.into());
        }
    }
}

pub fn fn_disk_pread_into(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let off = args.get(1).number_value(scope).unwrap_or(0.0) as u64;
    let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(2)) else {
        return;
    };
    let len = view.byte_length();
    let boff = view.byte_offset();
    let Some(ab) = view.buffer(scope) else { return };
    let store = ab.get_backing_store();
    let Some(base) = store.data().map(|p| p.as_ptr() as *mut u8) else {
        return;
    };
    // SAFETY: BackingStore is owned by the live ArrayBuffer/SharedArrayBuffer and boff + len <= byte_length.
    let slice = unsafe { std::slice::from_raw_parts_mut(base.add(boff), len) };
    pread_fd_into_slice(fd, off, slice);
}

pub fn fn_disk_pwrite(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let off = args.get(1).number_value(scope).unwrap_or(0.0) as u64;
    let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(2)) else {
        return;
    };
    let len = view.byte_length();
    let boff = view.byte_offset();
    let Some(ab) = view.buffer(scope) else { return };
    let store = ab.get_backing_store();
    let Some(base) = store.data().map(|p| p.as_ptr() as *const u8) else {
        return;
    };
    // SAFETY: BackingStore is owned by the live ArrayBuffer/SharedArrayBuffer and boff + len <= byte_length.
    let slice = unsafe { std::slice::from_raw_parts(base.add(boff), len) };

    let entry_info = {
        let mut st = disks_lock().lock().unwrap_or_else(|e| e.into_inner());
        match st.files.get_mut(&fd) {
            None => Err(format!("disk_pwrite: unknown fd {fd}")),
            Some(entry) if entry.read_only => Err("disk_pwrite: read-only disk".into()),
            Some(entry) => {
                // Persist snapshot generation bump once per dirty epoch (before the first write
                // after open or snapshotSeal) so any prior snapshot is safely invalidated even
                // if the process crashes mid-write, with zero per-block fsync overhead.
                if !entry.dirty_since_seal {
                    entry.generation = entry.generation.saturating_add(1);
                    entry.dirty_since_seal = true;
                    if let Some(ref sc) = entry.gen_sidecar {
                        let _ = persist_generation_sidecar(sc, entry.generation);
                    }
                }
                let end = off.saturating_add(slice.len() as u64);
                if end > entry.size {
                    entry.size = end;
                }
                Ok(Arc::clone(&entry.file))
            }
        }
    };

    let err = match entry_info {
        Err(e) => Err(e),
        Ok(file) => {
            let mut done = 0;
            let mut res = Ok(());
            while done < slice.len() {
                match file.write_at(&slice[done..], off + done as u64) {
                    Ok(0) => {
                        res = Err("disk_pwrite: short write".into());
                        break;
                    }
                    Ok(n) => done += n,
                    Err(e) => {
                        res = Err(format!("disk_pwrite: {e}"));
                        break;
                    }
                }
            }
            res
        }
    };
    if let Err(e) = err {
        let msg = v8::String::new(scope, &e).unwrap();
        scope.throw_exception(msg.into());
    }
}

pub fn fn_disk_flush(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let file = {
        let st = disks_lock().lock().unwrap_or_else(|e| e.into_inner());
        st.files
            .get(&fd)
            .filter(|e| !e.read_only)
            .map(|e| Arc::clone(&e.file))
    };
    if let Some(f) = file {
        let _ = f.sync_data();
    }
}

pub fn fn_disk_discard(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let off = args.get(1).number_value(scope).unwrap_or(0.0) as u64;
    let len = args.get(2).number_value(scope).unwrap_or(0.0) as u64;
    if len == 0 {
        return;
    }
    let file = {
        let mut st = disks_lock().lock().unwrap_or_else(|e| e.into_inner());
        st.files.get_mut(&fd).and_then(|entry| {
            if entry.read_only {
                return None;
            }
            if !entry.dirty_since_seal {
                entry.generation = entry.generation.saturating_add(1);
                entry.dirty_since_seal = true;
                if let Some(ref sc) = entry.gen_sidecar {
                    let _ = persist_generation_sidecar(sc, entry.generation);
                }
            }
            Some(Arc::clone(&entry.file))
        })
    };
    let Some(file) = file else { return };
    #[cfg(target_vendor = "apple")]
    {
        let mut punch = libc::fpunchhole_t {
            fp_flags: 0,
            reserved: 0,
            fp_offset: off as libc::off_t,
            fp_length: len as libc::off_t,
        };
        // Best-effort APFS hole punch; ignore alignment errors silently.
        unsafe {
            libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &mut punch);
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // Best-effort ext4/f2fs hole punch to keep the sparse data disk compact.
        unsafe {
            libc::fallocate(
                file.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                off as libc::off_t,
                len as libc::off_t,
            );
        }
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
    {
        let _ = (file, off, len);
    }
}
