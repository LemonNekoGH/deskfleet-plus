// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Streams guest runtime assets (`unkernel.wasm` and `debian.erofs`) from pithings/unkernel
// releases into the mobile app sandbox with SHA-256 verification (zero GPL-2.0 app bundling).
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::commands::format_byte_count;

const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const PROGRESS_BYTES_STEP: u64 = 256 * 1024;
const DOWNLOAD_BUF_SIZE: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct AssetSpec {
    pub filename: String,
    pub display_name: String,
    pub expected_sha256: String,
    pub minimum_valid_bytes: u64,
}

pub trait AssetLogger {
    fn step(&self, text: &str);
    fn success(&self, text: &str);
    fn error(&self, text: &str);
    fn raw(&self, text: &str);
}

pub fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn ensure_asset(
    spec: &AssetSpec,
    vm_dir: &Path,
    base_url: &str,
    default_release_base: &str,
    local_override: Option<&Path>,
    proxy_url: Option<&str>,
    logger: &dyn AssetLogger,
) -> Result<PathBuf, String> {
    fs::create_dir_all(vm_dir).map_err(|e| format!("create vm dir {}: {e}", vm_dir.display()))?;

    let cached_path = vm_dir.join(&spec.filename);
    if let Ok(meta) = fs::metadata(&cached_path)
        && meta.len() >= spec.minimum_valid_bytes
    {
        logger.success(&format!(
            "Using cached {} ({}).",
            spec.display_name, spec.filename
        ));
        return Ok(cached_path);
    }

    if let Some(override_path) = local_override
        && override_path.is_file()
    {
        logger.success(&format!(
            "Using local override {} ({}).",
            spec.display_name, spec.filename
        ));
        return Ok(override_path.to_path_buf());
    }

    download_and_verify(
        spec,
        vm_dir,
        base_url,
        default_release_base,
        proxy_url,
        logger,
    )
}

fn download_and_verify(
    spec: &AssetSpec,
    vm_dir: &Path,
    base_url: &str,
    default_release_base: &str,
    proxy_url: Option<&str>,
    logger: &dyn AssetLogger,
) -> Result<PathBuf, String> {
    let base = base_url.trim_end_matches('/');
    let url = format!("{base}/{}", spec.filename);
    let target_path = vm_dir.join(&spec.filename);
    let part_path = vm_dir.join(format!("{}.download", spec.filename));
    let _ = fs::remove_file(&part_path);

    logger.step(&format!(
        "Downloading {} ({})...",
        spec.display_name, spec.filename
    ));

    let mut cfg_builder = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_body(Some(Duration::from_secs(300)));
    if let Some(proxy_str) = proxy_url.filter(|s| !s.trim().is_empty())
        && let Ok(proxy) = ureq::Proxy::new(proxy_str)
    {
        cfg_builder = cfg_builder.proxy(Some(proxy));
    }
    let agent = ureq::Agent::new_with_config(cfg_builder.build());

    let mut response = agent
        .get(&url)
        .header("User-Agent", "DeskFleet-Plus")
        .call()
        .map_err(|e| {
            let msg = format!("Failed to download {} ({url}): {e}", spec.filename);
            logger.error(&msg);
            msg
        })?;

    let total_bytes: Option<u64> = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0);

    let mut reader = response.body_mut().as_reader();
    let mut out_file = File::create(&part_path).map_err(|e| {
        let msg = format!("create {}: {e}", part_path.display());
        logger.error(&msg);
        msg
    })?;

    let verify_sha =
        base == default_release_base.trim_end_matches('/') && !spec.expected_sha256.is_empty();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; DOWNLOAD_BUF_SIZE];
    let mut downloaded: u64 = 0;
    let mut last_emit_bytes: u64 = 0;
    let mut last_emit_time = Instant::now() - PROGRESS_INTERVAL;
    let mut saw_progress = false;

    let download_res: Result<(), String> = (|| {
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("Failed reading {}: {e}", spec.filename))?;
            if n == 0 {
                break;
            }
            let slice = &buf[..n];
            out_file
                .write_all(slice)
                .map_err(|e| format!("Failed writing {}: {e}", part_path.display()))?;
            if verify_sha {
                hasher.update(slice);
            }
            downloaded += n as u64;

            let now = Instant::now();
            let done = total_bytes.is_some_and(|t| downloaded >= t);
            if !saw_progress
                || downloaded.saturating_sub(last_emit_bytes) >= PROGRESS_BYTES_STEP
                || now.duration_since(last_emit_time) >= PROGRESS_INTERVAL
                || done
            {
                last_emit_bytes = downloaded;
                last_emit_time = now;
                saw_progress = true;
                let line = match total_bytes {
                    Some(total) => {
                        let pct = ((downloaded * 100) / total).min(100);
                        format!(
                            "Downloaded {} / {} ({pct}%)",
                            format_byte_count(downloaded),
                            format_byte_count(total)
                        )
                    }
                    None => format!("Downloaded {}", format_byte_count(downloaded)),
                };
                logger.raw(&format!("\r\x1b[2K  {line}"));
            }
        }
        out_file
            .flush()
            .map_err(|e| format!("flush {}: {e}", part_path.display()))?;
        Ok(())
    })();

    if saw_progress {
        logger.raw("\n");
    }
    if let Err(err) = download_res {
        let _ = fs::remove_file(&part_path);
        logger.error(&err);
        return Err(err);
    }

    if verify_sha {
        logger.step(&format!("Verifying {} SHA-256 checksum...", spec.filename));
        let actual = hex_lower(&hasher.finalize());
        if actual != spec.expected_sha256 {
            let _ = fs::remove_file(&part_path);
            let msg = format!(
                "SHA-256 mismatch for {}: expected {}, got {actual}",
                spec.filename, spec.expected_sha256
            );
            logger.error(&msg);
            return Err(msg);
        }
    }

    let _ = fs::remove_file(&target_path);
    fs::rename(&part_path, &target_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        let msg = format!(
            "rename {} -> {}: {e}",
            part_path.display(),
            target_path.display()
        );
        logger.error(&msg);
        msg
    })?;
    logger.success(&format!("{} ready.", spec.display_name));
    Ok(target_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NullLogger;
    impl AssetLogger for NullLogger {
        fn step(&self, _: &str) {}
        fn success(&self, _: &str) {}
        fn error(&self, _: &str) {}
        fn raw(&self, _: &str) {}
    }

    #[test]
    fn uses_cached_file_when_above_minimum_size() {
        let dir =
            std::env::temp_dir().join(format!("deskfleet-downloader-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("unkernel.wasm");
        fs::write(&file, vec![0x42u8; 2048]).unwrap();

        let spec = AssetSpec {
            filename: "unkernel.wasm".into(),
            display_name: "kernel".into(),
            expected_sha256: String::new(),
            minimum_valid_bytes: 1024,
        };
        let resolved = ensure_asset(
            &spec,
            &dir,
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            None,
            None,
            &NullLogger,
        )
        .unwrap();
        assert_eq!(resolved, file);

        let digest = sha256_file_hex(&file).unwrap();
        assert_eq!(digest.len(), 64);
        let _ = fs::remove_dir_all(&dir);
    }
}
