// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Resumable, multi-chunk HTTP range downloader backed by `yet-another-ai/takanawa`
// (`takanawa-core` + `takanawa-http`) with built-in `.part` resume and SHA-256 verification.
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use takanawa_core::HashConfig;
use takanawa_http::{
    DownloadConfig, DownloadEngine, DownloadHandle, DownloadPhase, RetryConfig, TimeoutConfig,
};

use crate::commands::format_byte_count;

const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const PROGRESS_BYTES_STEP: u64 = 256 * 1024;
const DOWNLOAD_PARALLELISM: usize = 4;

#[derive(Clone, Debug)]
pub struct AssetSpec {
    pub filename: String,
    pub display_name: String,
    pub expected_sha256: String,
    pub minimum_valid_bytes: u64,
}

pub trait AssetLogger: Send + Sync {
    fn step(&self, text: &str);
    fn success(&self, text: &str);
    fn error(&self, text: &str);
    fn raw(&self, text: &str);
}

pub fn parse_sha256_hex(hex: &str) -> Result<[u8; 32], String> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 {
        return Err(format!(
            "Invalid SHA-256 hex length: expected 64, got {}",
            trimmed.len()
        ));
    }
    let mut out = [0u8; 32];
    let bytes = trimmed.as_bytes();
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])
            .ok_or_else(|| format!("Invalid hex char at offset {}", i * 2))?;
        let lo = hex_nibble(bytes[i * 2 + 1])
            .ok_or_else(|| format!("Invalid hex char at offset {}", i * 2 + 1))?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn ensure_asset(
    spec: &AssetSpec,
    vm_dir: &Path,
    base_url: &str,
    default_release_base: &str,
    local_override: Option<&Path>,
    _proxy_url: Option<&str>,
    logger: &dyn AssetLogger,
) -> Result<PathBuf, String> {
    fs::create_dir_all(vm_dir).map_err(|e| format!("create vm dir {}: {e}", vm_dir.display()))?;

    let cached_path = vm_dir.join(&spec.filename);
    let stamp_path = vm_dir.join(format!("{}.sha256", spec.filename));
    let verify_sha = base_url.trim_end_matches('/') == default_release_base.trim_end_matches('/')
        && !spec.expected_sha256.is_empty();
    if let Ok(meta) = fs::metadata(&cached_path)
        && meta.len() >= spec.minimum_valid_bytes
    {
        let stamp_ok = !verify_sha
            || fs::read_to_string(&stamp_path)
                .map(|s| s.trim().eq_ignore_ascii_case(spec.expected_sha256.trim()))
                .unwrap_or(false);
        if stamp_ok {
            logger.success(&format!(
                "Using cached {} ({}).",
                spec.display_name, spec.filename
            ));
            return Ok(cached_path);
        }
        logger.step(&format!(
            "Cached {} is outdated or unverified; refreshing {}...",
            spec.display_name, spec.filename
        ));
        let _ = fs::remove_file(&cached_path);
        let _ = fs::remove_file(&stamp_path);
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

    let path = download_with_takanawa(spec, vm_dir, base_url, default_release_base, logger)?;
    if verify_sha {
        let _ = fs::write(&stamp_path, format!("{}\n", spec.expected_sha256.trim()));
    }
    Ok(path)
}

struct ProgressEmitState {
    last_bytes: u64,
    last_time: Instant,
    emitted_verifying: bool,
}

fn download_with_takanawa(
    spec: &AssetSpec,
    vm_dir: &Path,
    base_url: &str,
    default_release_base: &str,
    logger: &dyn AssetLogger,
) -> Result<PathBuf, String> {
    let base = base_url.trim_end_matches('/');
    let url = format!("{base}/{}", spec.filename);
    let target_path = vm_dir.join(&spec.filename);

    let verify_sha =
        base == default_release_base.trim_end_matches('/') && !spec.expected_sha256.is_empty();
    let hash = if verify_sha {
        HashConfig::Sha256(parse_sha256_hex(&spec.expected_sha256)?)
    } else {
        HashConfig::None
    };

    logger.step(&format!(
        "Downloading {} ({})...",
        spec.display_name, spec.filename
    ));

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("deskfleet-takanawa")
        .build()
        .map_err(|e| format!("Failed to create Takanawa runtime: {e}"))?;

    let engine = DownloadEngine::new(DOWNLOAD_PARALLELISM)
        .map_err(|e| format!("Failed to initialize Takanawa download engine: {e}"))?;

    let config = DownloadConfig {
        url: url.clone(),
        target_path: target_path.clone(),
        chunk_size: 0,
        parallelism: DOWNLOAD_PARALLELISM,
        max_parallel_chunks: DOWNLOAD_PARALLELISM,
        retry: RetryConfig::default(),
        timeout: TimeoutConfig {
            connect: Duration::from_secs(20),
            read: Duration::from_secs(60),
            total: Duration::ZERO,
        },
        bytes_per_second_limit: 0,
        hash,
    };

    let handle = DownloadHandle::new(engine, config);
    handle.start_on(&runtime).map_err(|e| {
        let msg = format!(
            "Failed to start download for {} ({url}): {e}",
            spec.filename
        );
        logger.error(&msg);
        msg
    })?;

    let saw_progress = Arc::new(AtomicBool::new(false));
    let emit_state = Mutex::new(ProgressEmitState {
        last_bytes: 0,
        last_time: Instant::now() - PROGRESS_INTERVAL,
        emitted_verifying: false,
    });

    let outcome = loop {
        let snap = handle.snapshot();
        let speed = handle.speed_snapshot();

        match snap.phase {
            DownloadPhase::Completed => break Ok(()),
            DownloadPhase::Failed => {
                let detail = snap
                    .last_error
                    .unwrap_or_else(|| "unknown download error".to_string());
                break Err(format!(
                    "Failed to download {} ({url}): {detail}",
                    spec.filename
                ));
            }
            DownloadPhase::Cancelled => {
                break Err(format!("Download cancelled for {}", spec.filename));
            }
            DownloadPhase::Verifying => {
                let mut st = emit_state.lock().unwrap_or_else(|e| e.into_inner());
                if !st.emitted_verifying {
                    st.emitted_verifying = true;
                    if saw_progress.swap(false, Ordering::AcqRel) {
                        logger.raw("\n");
                    }
                    logger.step(&format!("Verifying {} SHA-256 checksum...", spec.filename));
                }
            }
            _ => {
                let received = speed.received_bytes.max(snap.downloaded_bytes);
                let total = speed.content_len.max(snap.content_len);
                if received > 0 || total > 0 {
                    let now = Instant::now();
                    let mut st = emit_state.lock().unwrap_or_else(|e| e.into_inner());
                    let should_emit = !saw_progress.load(Ordering::Acquire)
                        || received.saturating_sub(st.last_bytes) >= PROGRESS_BYTES_STEP
                        || now.duration_since(st.last_time) >= PROGRESS_INTERVAL
                        || (total > 0 && received >= total);
                    if should_emit {
                        st.last_bytes = received;
                        st.last_time = now;
                        saw_progress.store(true, Ordering::Release);
                        let speed_suffix = if speed.bytes_per_second >= 1024.0 {
                            format!(" ({}/s)", format_byte_count(speed.bytes_per_second as u64))
                        } else {
                            String::new()
                        };
                        let line = if let Some(pct) = (received.min(total) * 100).checked_div(total)
                        {
                            let pct = pct.min(100);
                            format!(
                                "Downloaded {} / {} ({pct}%){speed_suffix}",
                                format_byte_count(received.min(total)),
                                format_byte_count(total)
                            )
                        } else {
                            format!("Downloaded {}{speed_suffix}", format_byte_count(received))
                        };
                        logger.raw(&format!("\r\x1b[2K  {line}"));
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(100));
    };

    if saw_progress.swap(false, Ordering::AcqRel) {
        logger.raw("\n");
    }

    drop(handle);
    runtime.shutdown_timeout(Duration::from_secs(2));

    match outcome {
        Ok(()) => {
            logger.success(&format!("{} ready.", spec.display_name));
            Ok(target_path)
        }
        Err(err) => {
            logger.error(&err);
            Err(err)
        }
    }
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
    fn parses_sha256_hex_and_rejects_invalid_inputs() {
        let bytes =
            parse_sha256_hex("820bc1d4e6d38f09b4e258de42278f5e02d3bb4ab694961163f8dffc9e4e9f12")
                .unwrap();
        assert_eq!(bytes[0], 0x82);
        assert_eq!(bytes[31], 0x12);
        assert!(parse_sha256_hex("short").is_err());
        assert!(parse_sha256_hex(&"z".repeat(64)).is_err());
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

        let _ = fs::remove_dir_all(&dir);
    }
}
