// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Sandboxed host filesystem bindings for unkernel's 9p-over-vsock MountTable.
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

struct MountRoot {
    root: PathBuf,
    read_only: bool,
}

struct OpenHostFile {
    file: File,
    read_only: bool,
}

#[derive(Default)]
struct HostFsState {
    next_mount_id: u32,
    next_fd: u32,
    mounts: HashMap<u32, MountRoot>,
    files: HashMap<u32, OpenHostFile>,
}

impl HostFsState {
    fn new() -> Self {
        Self {
            next_mount_id: 1,
            next_fd: 100,
            mounts: HashMap::new(),
            files: HashMap::new(),
        }
    }
}

thread_local! {
    static HOST_FS: RefCell<HostFsState> = RefCell::new(HostFsState::new());
}

pub fn reset_all() {
    HOST_FS.with(|s| {
        *s.borrow_mut() = HostFsState::new();
    });
}

/// Resolves a normalized guest path (`/foo/bar`) strictly inside `root`, preventing `..` escapes.
pub fn resolve_confined_path(root: &Path, guest_path: &str) -> Result<PathBuf, &'static str> {
    let trimmed = guest_path.trim_start_matches('/');
    let mut out = root.to_path_buf();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("EACCES");
            }
        }
    }
    Ok(out)
}

fn io_err_to_code(err: &io::Error) -> &'static str {
    if let Some(raw) = err.raw_os_error() {
        return match raw {
            libc::ENOENT => "ENOENT",
            libc::EEXIST => "EEXIST",
            libc::EACCES => "EACCES",
            libc::EPERM => "EPERM",
            libc::EISDIR => "EISDIR",
            libc::ENOTDIR => "ENOTDIR",
            libc::ENOTEMPTY => "ENOTEMPTY",
            libc::EROFS => "EROFS",
            libc::EINVAL => "EINVAL",
            libc::ENOSPC => "ENOSPC",
            libc::EXDEV => "EXDEV",
            libc::EBADF => "EBADF",
            libc::ELOOP => "ELOOP",
            libc::ENAMETOOLONG => "ENAMETOOLONG",
            _ => "EIO",
        };
    }
    match err.kind() {
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::AlreadyExists => "EEXIST",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::InvalidInput => "EINVAL",
        _ => "EIO",
    }
}

fn throw_fs_err(scope: &mut v8::PinScope, code: &str, detail: &str) {
    let msg = v8::String::new(scope, &format!("FS_ERR:{code}:{detail}")).unwrap();
    scope.throw_exception(msg.into());
}

fn system_time_ms(t: io::Result<std::time::SystemTime>) -> f64 {
    t.ok()
        .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn metadata_to_v8<'s>(scope: &mut v8::PinScope<'s, '_>, meta: &Metadata) -> v8::Local<'s, v8::Object> {
    let obj = v8::Object::new(scope);
    let ft = meta.file_type();
    let kind = if ft.is_dir() {
        "dir"
    } else if ft.is_symlink() {
        "symlink"
    } else {
        "file"
    };
    let set_str = |scope: &mut v8::PinScope, k: &str, v: &str| {
        let kk = v8::String::new(scope, k).unwrap();
        let vv = v8::String::new(scope, v).unwrap();
        obj.set(scope, kk.into(), vv.into());
    };
    let set_num = |scope: &mut v8::PinScope, k: &str, v: f64| {
        let kk = v8::String::new(scope, k).unwrap();
        let vv = v8::Number::new(scope, v);
        obj.set(scope, kk.into(), vv.into());
    };
    set_str(scope, "type", kind);
    set_num(scope, "mode", (meta.mode() & 0o7777) as f64);
    set_num(scope, "size", meta.len() as f64);
    set_num(scope, "nlink", meta.nlink() as f64);
    set_num(scope, "ino", meta.ino() as f64);
    set_num(scope, "dev", meta.dev() as f64);
    set_num(scope, "atimeMs", system_time_ms(meta.accessed()));
    set_num(scope, "mtimeMs", system_time_ms(meta.modified()));
    set_num(scope, "ctimeMs", (meta.ctime() as f64) * 1000.0);
    obj
}

fn lookup_mount(mount_id: u32) -> Result<(PathBuf, bool), &'static str> {
    HOST_FS.with(|s| {
        s.borrow()
            .mounts
            .get(&mount_id)
            .map(|m| (m.root.clone(), m.read_only))
            .ok_or("ENOENT")
    })
}

pub fn fn_fs_register(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let root_str = args.get(0).to_rust_string_lossy(scope);
    let read_only = args.get(1).boolean_value(scope);
    let root = PathBuf::from(&root_str);
    if !read_only {
        let _ = fs::create_dir_all(&root);
    }
    let canonical = fs::canonicalize(&root).unwrap_or(root);
    let id = HOST_FS.with(|s| {
        let mut st = s.borrow_mut();
        let id = st.next_mount_id;
        st.next_mount_id += 1;
        st.mounts.insert(
            id,
            MountRoot {
                root: canonical,
                read_only,
            },
        );
        id
    });
    rv.set(v8::Integer::new_from_unsigned(scope, id).into());
}

pub fn fn_fs_getattr(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let mount_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let rel = args.get(1).to_rust_string_lossy(scope);
    let Ok((root, _)) = lookup_mount(mount_id) else {
        throw_fs_err(scope, "ENOENT", "unknown mount");
        return;
    };
    let path = match resolve_confined_path(&root, &rel) {
        Ok(p) => p,
        Err(code) => {
            throw_fs_err(scope, code, "invalid path");
            return;
        }
    };
    match fs::symlink_metadata(&path) {
        Ok(meta) => rv.set(metadata_to_v8(scope, &meta).into()),
        Err(e) => throw_fs_err(scope, io_err_to_code(&e), &e.to_string()),
    }
}

pub fn fn_fs_readdir(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let mount_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let rel = args.get(1).to_rust_string_lossy(scope);
    let Ok((root, _)) = lookup_mount(mount_id) else {
        throw_fs_err(scope, "ENOENT", "unknown mount");
        return;
    };
    let path = match resolve_confined_path(&root, &rel) {
        Ok(p) => p,
        Err(code) => {
            throw_fs_err(scope, code, "invalid path");
            return;
        }
    };
    let rd = match fs::read_dir(&path) {
        Ok(r) => r,
        Err(e) => {
            throw_fs_err(scope, io_err_to_code(&e), &e.to_string());
            return;
        }
    };
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if let Ok(meta) = item.metadata() {
            let ft = meta.file_type();
            let kind = if ft.is_dir() {
                "dir"
            } else if ft.is_symlink() {
                "symlink"
            } else {
                "file"
            };
            entries.push((name, kind, meta.ino(), meta.dev()));
        }
    }
    let arr = v8::Array::new(scope, entries.len() as i32);
    let k_name = v8::String::new(scope, "name").unwrap();
    let k_type = v8::String::new(scope, "type").unwrap();
    let k_ino = v8::String::new(scope, "ino").unwrap();
    let k_dev = v8::String::new(scope, "dev").unwrap();
    for (i, (name, kind, ino, dev)) in entries.into_iter().enumerate() {
        let obj = v8::Object::new(scope);
        let vn = v8::String::new(scope, &name).unwrap();
        let vt = v8::String::new(scope, kind).unwrap();
        let vi = v8::Number::new(scope, ino as f64);
        let vd = v8::Number::new(scope, dev as f64);
        obj.set(scope, k_name.into(), vn.into());
        obj.set(scope, k_type.into(), vt.into());
        obj.set(scope, k_ino.into(), vi.into());
        obj.set(scope, k_dev.into(), vd.into());
        arr.set_index(scope, i as u32, obj.into());
    }
    rv.set(arr.into());
}

pub fn fn_fs_open(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let mount_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let rel = args.get(1).to_rust_string_lossy(scope);
    let read = args.get(2).boolean_value(scope);
    let write = args.get(3).boolean_value(scope);
    let truncate = args.get(4).boolean_value(scope);
    let append = args.get(5).boolean_value(scope);

    let Ok((root, ro)) = lookup_mount(mount_id) else {
        throw_fs_err(scope, "ENOENT", "unknown mount");
        return;
    };
    if ro && (write || truncate || append) {
        throw_fs_err(scope, "EROFS", "read-only mount");
        return;
    }
    let path = match resolve_confined_path(&root, &rel) {
        Ok(p) => p,
        Err(code) => {
            throw_fs_err(scope, code, "invalid path");
            return;
        }
    };
    let mut opts = OpenOptions::new();
    opts.read(read || !write).write(write).truncate(truncate).append(append);
    match opts.open(&path) {
        Ok(file) => {
            let fd = HOST_FS.with(|s| {
                let mut st = s.borrow_mut();
                let fd = st.next_fd;
                st.next_fd += 1;
                st.files.insert(fd, OpenHostFile { file, read_only: ro || !write });
                fd
            });
            rv.set(v8::Integer::new_from_unsigned(scope, fd).into());
        }
        Err(e) => throw_fs_err(scope, io_err_to_code(&e), &e.to_string()),
    }
}

pub fn fn_fs_create(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let mount_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let rel = args.get(1).to_rust_string_lossy(scope);
    let mode = args.get(2).uint32_value(scope).unwrap_or(0o644);
    let Ok((root, ro)) = lookup_mount(mount_id) else {
        throw_fs_err(scope, "ENOENT", "unknown mount");
        return;
    };
    if ro {
        throw_fs_err(scope, "EROFS", "read-only mount");
        return;
    }
    let path = match resolve_confined_path(&root, &rel) {
        Ok(p) => p,
        Err(code) => {
            throw_fs_err(scope, code, "invalid path");
            return;
        }
    };
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(mode & 0o777)
        .open(&path)
    {
        Ok(file) => {
            let fd = HOST_FS.with(|s| {
                let mut st = s.borrow_mut();
                let fd = st.next_fd;
                st.next_fd += 1;
                st.files.insert(fd, OpenHostFile { file, read_only: false });
                fd
            });
            rv.set(v8::Integer::new_from_unsigned(scope, fd).into());
        }
        Err(e) => throw_fs_err(scope, io_err_to_code(&e), &e.to_string()),
    }
}

pub fn fn_fs_read(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let off = args.get(1).number_value(scope).unwrap_or(0.0).max(0.0) as u64;
    let len = (args.get(2).uint32_value(scope).unwrap_or(0) as usize).min(4 * 1024 * 1024);
    let res = HOST_FS.with(|s| {
        let st = s.borrow();
        let entry = st.files.get(&fd).ok_or_else(|| io::Error::from_raw_os_error(libc::EBADF))?;
        let mut buf = vec![0u8; len];
        let n = entry.file.read_at(&mut buf, off)?;
        buf.truncate(n);
        Ok::<Vec<u8>, io::Error>(buf)
    });
    match res {
        Ok(buf) => {
            let n = buf.len();
            let store = v8::ArrayBuffer::new_backing_store_from_vec(buf).make_shared();
            let ab = v8::ArrayBuffer::with_backing_store(scope, &store);
            if let Some(u8a) = v8::Uint8Array::new(scope, ab, 0, n) {
                rv.set(u8a.into());
            }
        }
        Err(e) => throw_fs_err(scope, io_err_to_code(&e), &e.to_string()),
    }
}

pub fn fn_fs_write(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let off = args.get(1).number_value(scope).unwrap_or(0.0).max(0.0) as u64;
    let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(2)) else {
        throw_fs_err(scope, "EINVAL", "expected ArrayBufferView");
        return;
    };
    let mut data = vec![0u8; view.byte_length()];
    view.copy_contents(&mut data);
    let res = HOST_FS.with(|s| {
        let st = s.borrow();
        let entry = st.files.get(&fd).ok_or_else(|| io::Error::from_raw_os_error(libc::EBADF))?;
        if entry.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        entry.file.write_at(&data, off)
    });
    match res {
        Ok(n) => rv.set(v8::Integer::new_from_unsigned(scope, n as u32).into()),
        Err(e) => throw_fs_err(scope, io_err_to_code(&e), &e.to_string()),
    }
}

pub fn fn_fs_fgetattr(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let res = HOST_FS.with(|s| {
        let st = s.borrow();
        let entry = st.files.get(&fd).ok_or_else(|| io::Error::from_raw_os_error(libc::EBADF))?;
        entry.file.metadata()
    });
    match res {
        Ok(meta) => rv.set(metadata_to_v8(scope, &meta).into()),
        Err(e) => throw_fs_err(scope, io_err_to_code(&e), &e.to_string()),
    }
}

pub fn fn_fs_fsetattr(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let size_opt = args.get(1).number_value(scope).filter(|v| v.is_finite() && *v >= 0.0).map(|v| v as u64);
    let mode_opt = args.get(2).int32_value(scope).filter(|v| *v >= 0).map(|v| v as u32);
    let res = HOST_FS.with(|s| {
        let st = s.borrow();
        let entry = st.files.get(&fd).ok_or_else(|| io::Error::from_raw_os_error(libc::EBADF))?;
        if entry.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        if let Some(sz) = size_opt {
            entry.file.set_len(sz)?;
        }
        if let Some(m) = mode_opt {
            entry.file.set_permissions(fs::Permissions::from_mode(m & 0o7777))?;
        }
        Ok::<(), io::Error>(())
    });
    if let Err(e) = res {
        throw_fs_err(scope, io_err_to_code(&e), &e.to_string());
    }
}

pub fn fn_fs_fsync(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    let res = HOST_FS.with(|s| {
        let st = s.borrow();
        let entry = st.files.get(&fd).ok_or_else(|| io::Error::from_raw_os_error(libc::EBADF))?;
        if !entry.read_only {
            entry.file.sync_data()?;
        }
        Ok::<(), io::Error>(())
    });
    if let Err(e) = res {
        throw_fs_err(scope, io_err_to_code(&e), &e.to_string());
    }
}

pub fn fn_fs_close(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let fd = args.get(0).uint32_value(scope).unwrap_or(0);
    HOST_FS.with(|s| {
        s.borrow_mut().files.remove(&fd);
    });
}

pub fn fn_fs_mkdir(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let mount_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let rel = args.get(1).to_rust_string_lossy(scope);
    let mode = args.get(2).uint32_value(scope).unwrap_or(0o755);
    let Ok((root, ro)) = lookup_mount(mount_id) else {
        throw_fs_err(scope, "ENOENT", "unknown mount");
        return;
    };
    if ro {
        throw_fs_err(scope, "EROFS", "read-only mount");
        return;
    }
    let path = match resolve_confined_path(&root, &rel) {
        Ok(p) => p,
        Err(code) => {
            throw_fs_err(scope, code, "invalid path");
            return;
        }
    };
    if let Err(e) = fs::create_dir(&path) {
        throw_fs_err(scope, io_err_to_code(&e), &e.to_string());
        return;
    }
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode & 0o777));
}

pub fn fn_fs_remove(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let mount_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let rel = args.get(1).to_rust_string_lossy(scope);
    let is_dir = args.get(2).boolean_value(scope);
    let Ok((root, ro)) = lookup_mount(mount_id) else {
        throw_fs_err(scope, "ENOENT", "unknown mount");
        return;
    };
    if ro {
        throw_fs_err(scope, "EROFS", "read-only mount");
        return;
    }
    let path = match resolve_confined_path(&root, &rel) {
        Ok(p) => p,
        Err(code) => {
            throw_fs_err(scope, code, "invalid path");
            return;
        }
    };
    if path == root {
        throw_fs_err(scope, "EBUSY", "cannot remove mount root");
        return;
    }
    let res = if is_dir {
        fs::remove_dir(&path)
    } else {
        fs::remove_file(&path)
    };
    if let Err(e) = res {
        throw_fs_err(scope, io_err_to_code(&e), &e.to_string());
    }
}

pub fn fn_fs_rename(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let mount_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let from_rel = args.get(1).to_rust_string_lossy(scope);
    let to_rel = args.get(2).to_rust_string_lossy(scope);
    let Ok((root, ro)) = lookup_mount(mount_id) else {
        throw_fs_err(scope, "ENOENT", "unknown mount");
        return;
    };
    if ro {
        throw_fs_err(scope, "EROFS", "read-only mount");
        return;
    }
    let (Ok(from), Ok(to)) = (
        resolve_confined_path(&root, &from_rel),
        resolve_confined_path(&root, &to_rel),
    ) else {
        throw_fs_err(scope, "EACCES", "invalid path");
        return;
    };
    if let Err(e) = fs::rename(&from, &to) {
        throw_fs_err(scope, io_err_to_code(&e), &e.to_string());
    }
}

pub fn fn_fs_setattr(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let mount_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let rel = args.get(1).to_rust_string_lossy(scope);
    let size_opt = args.get(2).number_value(scope).filter(|v| v.is_finite() && *v >= 0.0).map(|v| v as u64);
    let mode_opt = args.get(3).int32_value(scope).filter(|v| *v >= 0).map(|v| v as u32);
    let Ok((root, ro)) = lookup_mount(mount_id) else {
        throw_fs_err(scope, "ENOENT", "unknown mount");
        return;
    };
    if ro {
        throw_fs_err(scope, "EROFS", "read-only mount");
        return;
    }
    let path = match resolve_confined_path(&root, &rel) {
        Ok(p) => p,
        Err(code) => {
            throw_fs_err(scope, code, "invalid path");
            return;
        }
    };
    if let Some(sz) = size_opt {
        let res = OpenOptions::new().write(true).open(&path).and_then(|f| f.set_len(sz));
        if let Err(e) = res {
            throw_fs_err(scope, io_err_to_code(&e), &e.to_string());
            return;
        }
    }
    if let Some(m) = mode_opt
        && let Err(e) = fs::set_permissions(&path, fs::Permissions::from_mode(m & 0o7777))
    {
        throw_fs_err(scope, io_err_to_code(&e), &e.to_string());
    }
}

pub fn fn_fs_statfs(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let mount_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let Ok((root, _)) = lookup_mount(mount_id) else {
        throw_fs_err(scope, "ENOENT", "unknown mount");
        return;
    };
    let obj = v8::Object::new(scope);
    let mut bsize = 4096.0;
    let mut blocks = 1024.0 * 1024.0;
    let mut bfree = 512.0 * 1024.0;
    let mut bavail = 512.0 * 1024.0;
    if let Ok(c_path) = std::ffi::CString::new(root.to_string_lossy().as_bytes()) {
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } == 0 {
            bsize = (st.f_frsize.max(st.f_bsize).max(4096)) as f64;
            blocks = st.f_blocks as f64;
            bfree = st.f_bfree as f64;
            bavail = st.f_bavail as f64;
        }
    }
    let set_num = |scope: &mut v8::PinScope, k: &str, v: f64| {
        let kk = v8::String::new(scope, k).unwrap();
        let vv = v8::Number::new(scope, v);
        obj.set(scope, kk.into(), vv.into());
    };
    set_num(scope, "bsize", bsize);
    set_num(scope, "blocks", blocks);
    set_num(scope, "bfree", bfree);
    set_num(scope, "bavail", bavail);
    let _ = Duration::from_secs(0);
    rv.set(obj.into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confines_paths_and_rejects_parent_traversal() {
        let root = Path::new("/tmp/host-root");
        assert_eq!(
            resolve_confined_path(root, "/").unwrap(),
            PathBuf::from("/tmp/host-root")
        );
        assert_eq!(
            resolve_confined_path(root, "/a/b.txt").unwrap(),
            PathBuf::from("/tmp/host-root/a/b.txt")
        );
        assert_eq!(resolve_confined_path(root, "/../etc/passwd"), Err("EACCES"));
        assert_eq!(resolve_confined_path(root, "/a/../../etc"), Err("EACCES"));
    }
}
