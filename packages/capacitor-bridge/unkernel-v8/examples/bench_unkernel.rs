// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Host CLI entrypoint for the shared `deskfleet_unkernel_v8::benchmark` suite.
use std::path::PathBuf;

use deskfleet_unkernel_v8::benchmark::{BenchmarkOptions, run_benchmark_suite};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let asset_dir = std::env::var("UNKERNEL_BENCH_ASSETS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp/unkernel-v03-verify"));
    let kernel_wasm = asset_dir.join("unkernel.wasm");
    let distro_erofs = asset_dir.join("debian.erofs");
    let work_root = std::env::temp_dir().join(format!("deskfleet-unkernel-bench-{}", std::process::id()));
    let opts = BenchmarkOptions {
        enable_trap_handler: false,
        detach_jit_after_init: false,
        ..BenchmarkOptions::default()
    };
    run_benchmark_suite(&work_root, &kernel_wasm, &distro_erofs, &opts, None, &|line| {
        print!("{line}");
    })?;
    let _ = std::fs::remove_dir_all(&work_root);
    Ok(())
}
