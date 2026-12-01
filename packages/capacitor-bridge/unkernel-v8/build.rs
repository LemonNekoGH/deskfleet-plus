use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=DESKFLEET_UNKERNEL_CORE_JS");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rustc-link-lib=log");
    }

    // Host unit tests and iOS Simulator builds can disable `v8-runtime` and run
    // without the generated unkernel-core.js or prebuilt librusty_v8.a.
    if env::var_os("CARGO_FEATURE_V8_RUNTIME").is_none() {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let dst = out_dir.join("unkernel-core.js");

    let candidate = env::var("DESKFLEET_UNKERNEL_CORE_JS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            // Default location staged by `scripts/build-ios-viewer.ts` or `scripts/build-android-viewer.ts`.
            let repo_root = manifest_dir.join("../../..");
            let staged = repo_root.join("target/unkernel-v8/unkernel-core.js");
            staged.exists().then_some(staged)
        });

    let src = match candidate {
        Some(path) if path.exists() => path,
        _ => {
            panic!(
                "Missing generated unkernel-core.js (MIT SDK from pithings/unkernel). \
                 Run `node scripts/build-ios-viewer.ts` or `node scripts/build-android-viewer.ts` \
                 to extract and verify it from the pinned unkernel npm tarball, or set \
                 DESKFLEET_UNKERNEL_CORE_JS to its path."
            );
        }
    };

    println!("cargo:rerun-if-changed={}", src.display());
    fs::copy(&src, &dst).unwrap_or_else(|err| {
        panic!(
            "Failed to copy {} to {}: {}",
            src.display(),
            dst.display(),
            err
        )
    });
}
