// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Reproducibly builds the iOS 26+ TXM dual-mapped `librusty_v8.a` and `src_binding.rs`
// archive from `denoland/rusty_v8` + `packages/capacitor-bridge/unkernel-v8/patches/v8-ios-txm-dual-map.patch`.
import { execFileSync } from "node:child_process"
import { existsSync, mkdirSync } from "node:fs"
import { join, resolve } from "node:path"
import {
  packageRustyV8Archive,
  RUSTY_V8_REPO_URL,
  RUSTY_V8_TAG,
  RUSTY_V8_VERSION,
  sha256Buffer,
  TXM_V8_ARCHIVE_FILENAME,
} from "./unkernel-v8-common.ts"

export { RUSTY_V8_REPO_URL, RUSTY_V8_TAG, RUSTY_V8_VERSION, sha256Buffer, TXM_V8_ARCHIVE_FILENAME }

export const TXM_V8_EXTRA_GN_ARGS = [
  'target_os="ios"',
  'target_environment="device"',
  'target_cpu="arm64"',
  'ios_deployment_target="16.0"',
  "ios_enable_code_signing=false",
  "treat_warnings_as_errors=false",
  "use_lld=false",
  "v8_enable_lite_mode=false",
  "v8_jitless=false",
  "v8_enable_webassembly=true",
  "v8_enable_temporal_support=false",
].join(" ")

function run(cmd: string, args: readonly string[], cwd: string, env: NodeJS.ProcessEnv = process.env): void {
  execFileSync(cmd, [...args], { cwd, env, stdio: "inherit" })
}

function ensureCleanRustyV8Checkout(workDir: string, patchPath: string): string {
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

  // Apply the iOS TXM dual-mapping patch idempotently.
  try {
    execFileSync("git", ["apply", "--reverse", "--check", patchPath], { cwd: v8Dir, stdio: "ignore" })
    console.log("TXM dual-mapping patch already applied to v8/")
  } catch {
    run("git", ["apply", "--check", patchPath], v8Dir)
    run("git", ["apply", patchPath], v8Dir)
    console.log("Applied TXM dual-mapping patch to v8/")
  }
  return repoDir
}

function iosDeviceCargoEnv(): Record<string, string> {
  const sdkRoot = execFileSync("xcrun", ["--sdk", "iphoneos", "--show-sdk-path"], { encoding: "utf8" }).trim()
  const clang = execFileSync("xcrun", ["--sdk", "iphoneos", "--find", "clang"], { encoding: "utf8" }).trim()
  return {
    SDKROOT: sdkRoot,
    IPHONEOS_DEPLOYMENT_TARGET: "16.0",
    CARGO_TARGET_AARCH64_APPLE_IOS_LINKER: clang,
    CC_aarch64_apple_ios: clang,
  }
}

export function packageTxmV8Archive(params: {
  readonly libraryPath: string
  readonly bindingPath: string
  readonly argsGnPath?: string
  readonly outputDir: string
}): { readonly archivePath: string; readonly sha256: string } {
  return packageRustyV8Archive({
    ...params,
    archiveFilename: TXM_V8_ARCHIVE_FILENAME,
  })
}

if (import.meta.main) {
  const repoRoot = resolve(import.meta.dirname, "..")
  const workDir = process.env.DESKFLEET_IOS_V8_WORK_DIR || join(repoRoot, "target/ios-v8-txm-build")
  const outputDir = process.env.DESKFLEET_IOS_V8_OUT_DIR || join(repoRoot, "target/ios-v8-txm-dist")
  const patchPath = join(repoRoot, "packages/capacitor-bridge/unkernel-v8/patches/v8-ios-txm-dual-map.patch")

  run("rustup", ["target", "add", "aarch64-apple-ios"], repoRoot)
  const rustyV8Dir = ensureCleanRustyV8Checkout(workDir, patchPath)

  run(
    "cargo",
    ["build", "--release", "--target", "aarch64-apple-ios"],
    rustyV8Dir,
    {
      ...process.env,
      ...iosDeviceCargoEnv(),
      ...(process.env.LIBCLANG_PATH ? {} : { LIBCLANG_PATH: join(rustyV8Dir, "third_party/rust-toolchain/lib") }),
      V8_FROM_SOURCE: "1",
      GN_ARGS: TXM_V8_EXTRA_GN_ARGS,
    },
  )

  const gnOutCandidates = [
    join(rustyV8Dir, "target/aarch64-apple-ios/release/build/gn_out"),
    join(rustyV8Dir, "target/aarch64-apple-ios/release/gn_out"),
  ]
  const gnOut = gnOutCandidates.find((dir) => existsSync(join(dir, "obj/librusty_v8.a"))) ?? gnOutCandidates[0]
  const { archivePath, sha256 } = packageTxmV8Archive({
    libraryPath: join(gnOut, "obj/librusty_v8.a"),
    bindingPath: join(gnOut, "src_binding.rs"),
    argsGnPath: join(gnOut, "args.gn"),
    outputDir,
  })
  console.log(`Built ${archivePath}`)
  console.log(`SHA-256: ${sha256}`)
}
