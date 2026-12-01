// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Reproducibly builds the standard (unpatched, JIT-enabled) `librusty_v8.a` and `src_binding.rs`
// archive for `aarch64-linux-android` from upstream `denoland/rusty_v8`.
import { execFileSync } from "node:child_process"
import { existsSync, mkdirSync, readdirSync } from "node:fs"
import { join, resolve } from "node:path"
import { findNdkRoot, MIN_ANDROID_API } from "./build-android-viewer.ts"
import {
  ANDROID_V8_ARCHIVE_FILENAME,
  packageRustyV8Archive,
  RUSTY_V8_REPO_URL,
  RUSTY_V8_TAG,
  RUSTY_V8_VERSION,
} from "./unkernel-v8-common.ts"

export { ANDROID_V8_ARCHIVE_FILENAME, RUSTY_V8_TAG, RUSTY_V8_VERSION }

export const ANDROID_V8_EXTRA_GN_ARGS = [
  "treat_warnings_as_errors=false",
  "v8_enable_lite_mode=false",
  "v8_jitless=false",
  "v8_enable_webassembly=true",
  "v8_enable_temporal_support=false",
].join(" ")

function run(cmd: string, args: readonly string[], cwd: string, env: NodeJS.ProcessEnv = process.env): void {
  execFileSync(cmd, [...args], { cwd, env, stdio: "inherit" })
}

export function ensureRustyV8Checkout(workDir: string): string {
  const repoDir = join(workDir, "rusty_v8")
  if (!existsSync(join(repoDir, ".git"))) {
    mkdirSync(workDir, { recursive: true })
    run(
      "git",
      ["clone", "--depth", "1", "--branch", RUSTY_V8_TAG, "--recursive", "--shallow-submodules", RUSTY_V8_REPO_URL, repoDir],
      workDir,
    )
  }
  const v8Dir = join(repoDir, "v8")
  if (!existsSync(join(v8Dir, "BUILD.gn"))) {
    run("git", ["submodule", "update", "--init", "--recursive", "--depth", "1"], repoDir)
  }
  return repoDir
}

export function androidV8CargoEnv(
  baseEnv: NodeJS.ProcessEnv,
  ndkRoot?: string,
): NodeJS.ProcessEnv {
  const extra: Record<string, string> = {
    V8_FROM_SOURCE: "1",
    EXTRA_GN_ARGS: ANDROID_V8_EXTRA_GN_ARGS,
  }
  if (ndkRoot) {
    const prebuiltDir = join(ndkRoot, "toolchains/llvm/prebuilt")
    const host = existsSync(prebuiltDir)
      ? readdirSync(prebuiltDir).find(n => !n.startsWith("."))
      : undefined
    if (host) {
      const binDir = join(prebuiltDir, host, "bin")
      const clang = join(binDir, `aarch64-linux-android${MIN_ANDROID_API}-clang`)
      if (existsSync(clang)) {
        extra.ANDROID_NDK_HOME = ndkRoot
        extra.ANDROID_NDK_ROOT = ndkRoot
        extra.CC_aarch64_linux_android = clang
        extra.CXX_aarch64_linux_android = `${clang}++`
        extra.AR_aarch64_linux_android = join(binDir, "llvm-ar")
        extra.CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = clang
      }
    }
  }
  return { ...baseEnv, ...extra }
}

export function packageAndroidV8Archive(params: {
  readonly libraryPath: string
  readonly bindingPath: string
  readonly argsGnPath?: string
  readonly outputDir: string
}): { readonly archivePath: string; readonly sha256: string } {
  return packageRustyV8Archive({
    ...params,
    archiveFilename: ANDROID_V8_ARCHIVE_FILENAME,
  })
}

if (import.meta.main) {
  if (process.platform !== "linux" || process.arch !== "x64") {
    throw new Error(
      `scripts/build-android-v8.ts requires an x86_64 Linux host (got ${process.platform}/${process.arch}) because rusty_v8's Android GN build downloads linux-x86_64 NDK & Clang toolchains.`,
    )
  }

  const repoRoot = resolve(import.meta.dirname, "..")
  const workDir = process.env.DESKFLEET_ANDROID_V8_WORK_DIR || join(repoRoot, "target/android-v8-build")
  const outputDir = process.env.DESKFLEET_ANDROID_V8_OUT_DIR || join(repoRoot, "target/android-v8-dist")

  run("rustup", ["target", "add", "aarch64-linux-android"], repoRoot)
  const rustyV8Dir = ensureRustyV8Checkout(workDir)

  // rusty_v8/build.rs sets `use_sysroot=true` for Android cross-compilation but only auto-installs
  // the host amd64 sysroot when target_arch == x86_64. Install it eagerly for host snapshot tools.
  const amd64Sysroot = join(rustyV8Dir, "build/linux/debian_sid_amd64-sysroot")
  if (!existsSync(amd64Sysroot)) {
    run("python3", ["./build/linux/sysroot_scripts/install-sysroot.py", "--arch=amd64"], rustyV8Dir)
  }

  let ndkRoot: string | undefined
  try {
    ndkRoot = findNdkRoot()
  } catch {
    // Optional for cargo rlib builds; rusty_v8/build.rs downloads its own pinned Android NDK r26c.
  }

  run(
    "cargo",
    ["build", "--release", "--target", "aarch64-linux-android"],
    rustyV8Dir,
    androidV8CargoEnv(process.env, ndkRoot),
  )

  const gnOut = join(rustyV8Dir, "target/aarch64-linux-android/release/gn_out")
  const { archivePath, sha256 } = packageAndroidV8Archive({
    libraryPath: join(gnOut, "obj/librusty_v8.a"),
    bindingPath: join(gnOut, "src_binding.rs"),
    argsGnPath: join(gnOut, "args.gn"),
    outputDir,
  })
  console.log(`Built ${archivePath}`)
  console.log(`SHA-256: ${sha256}`)
}
