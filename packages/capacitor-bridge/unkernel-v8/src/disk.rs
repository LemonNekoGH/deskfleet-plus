// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use flate2::read::GzDecoder;

struct DiskEntry {
    file: File,
    size: u64,
    read_only: bool,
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

thread_local! {
    static DISKS: RefCell<DiskState> = RefCell::new(DiskState::default());
}

pub fn reset_and_close_all() {
    DISKS.with(|d| {
        let mut st = d.borrow_mut();
        for (_, entry) in st.files.drain() {
            if !entry.read_only {
                let _ = entry.file.sync_data();
            }
        }
        st.next_fd = 10;
    });
}

pub fn fn_read_file(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let path = args.get(0).to_rust_string_lossy(scope);
    match std::fs::read(&path) {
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
        let _ = std::fs::create_dir_all(parent);
    }
    let res = OpenOptions::new()
        .create(true)
        .write(true)
        .read(true)
        .truncate(true)
        .open(&path)
        .and_then(|f| f.set_len(size));
    match res {
        Ok(()) => rv.set(v8::Boolean::new(scope, true).into()),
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
            let fd = DISKS.with(|d| {
                let mut st = d.borrow_mut();
                let fd = st.next_fd;
                st.next_fd += 1;
                st.files.insert(
                    fd,
                    DiskEntry {
                        file: f,
                        size,
                        read_only,
                    },
                );
                fd
            });
            let obj = v8::Object::new(scope);
            let k_fd = v8::String::new(scope, "fd").unwrap();
            let k_sz = v8::String::new(scope, "size").unwrap();
            let v_fd = v8::Integer::new_from_unsigned(scope, fd);
            let v_sz = v8::Number::new(scope, size as f64);
            obj.set(scope, k_fd.into(), v_fd.into());
            obj.set(scope, k_sz.into(), v_sz.into());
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
    DISKS.with(|d| {
        if let Some(entry) = d.borrow_mut().files.remove(&fd) {
            if !entry.read_only {
                let _ = entry.file.sync_data();
            }
        }
    });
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
    // SAFETY: BackingStore is owned by the live ArrayBuffer and boff + len <= byte_length.
    let slice = unsafe { std::slice::from_raw_parts_mut(base.add(boff), len) };
    slice.fill(0);
    DISKS.with(|d| {
        if let Some(entry) = d.borrow().files.get(&fd) {
            if off < entry.size {
                let avail = (entry.size - off).min(len as u64) as usize;
                let mut done = 0;
                while done < avail {
                    match entry
                        .file
                        .read_at(&mut slice[done..avail], off + done as u64)
                    {
                        Ok(0) => break,
                        Ok(n) => done += n,
                        Err(_) => break,
                    }
                }
            }
        }
    });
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
    // SAFETY: BackingStore is owned by the live ArrayBuffer and boff + len <= byte_length.
    let slice = unsafe { std::slice::from_raw_parts(base.add(boff), len) };
    let err = DISKS.with(|d| -> Result<(), String> {
        let mut st = d.borrow_mut();
        let Some(entry) = st.files.get_mut(&fd) else {
            return Err(format!("disk_pwrite: unknown fd {fd}"));
        };
        if entry.read_only {
            return Err("disk_pwrite: read-only disk".into());
        }
        let mut done = 0;
        while done < slice.len() {
            match entry.file.write_at(&slice[done..], off + done as u64) {
                Ok(0) => return Err("disk_pwrite: short write".into()),
                Ok(n) => done += n,
                Err(e) => return Err(format!("disk_pwrite: {e}")),
            }
        }
        let end = off.saturating_add(slice.len() as u64);
        if end > entry.size {
            entry.size = end;
        }
        Ok(())
    });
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
    DISKS.with(|d| {
        if let Some(entry) = d.borrow().files.get(&fd) {
            if !entry.read_only {
                let _ = entry.file.sync_data();
            }
        }
    });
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
    DISKS.with(|d| {
        if let Some(entry) = d.borrow().files.get(&fd) {
            if entry.read_only {
                return;
            }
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
                    libc::fcntl(entry.file.as_raw_fd(), libc::F_PUNCHHOLE, &mut punch);
                }
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                // Best-effort ext4/f2fs hole punch to keep the sparse data disk compact.
                unsafe {
                    libc::fallocate(
                        entry.file.as_raw_fd(),
                        libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                        off as libc::off_t,
                        len as libc::off_t,
                    );
                }
            }
            #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
            {
                let _ = (off, len);
            }
        }
    });
}
