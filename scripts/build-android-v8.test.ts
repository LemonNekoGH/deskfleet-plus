import assert from "node:assert/strict"
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import test from "node:test"
import {
  ANDROID_V8_ARCHIVE_FILENAME,
  ANDROID_V8_EXTRA_GN_ARGS,
  androidV8CargoEnv,
  packageAndroidV8Archive,
  RUSTY_V8_VERSION,
} from "./build-android-v8.ts"

const repoRoot = join(import.meta.dirname, "..")

test("Android rusty_v8 GN args enable standard JIT and WebAssembly without TXM patches", () => {
  assert.equal(ANDROID_V8_ARCHIVE_FILENAME, `rusty_v8-${RUSTY_V8_VERSION}-android-arm64.tar.gz`)
  assert.match(ANDROID_V8_EXTRA_GN_ARGS, /v8_enable_lite_mode=false/)
  assert.match(ANDROID_V8_EXTRA_GN_ARGS, /v8_jitless=false/)
  assert.match(ANDROID_V8_EXTRA_GN_ARGS, /v8_enable_webassembly=true/)
  assert.match(ANDROID_V8_EXTRA_GN_ARGS, /v8_enable_temporal_support=false/)
  assert.doesNotMatch(ANDROID_V8_EXTRA_GN_ARGS, /txm|ios/i)
})

test("androidV8CargoEnv sets V8_FROM_SOURCE and wires NDK clang when present", context => {
  const root = mkdtempSync(join(tmpdir(), "deskfleet-android-v8-env-"))
  context.after(() => rmSync(root, { recursive: true, force: true }))
  const binDir = join(root, "toolchains/llvm/prebuilt/linux-x86_64/bin")
  mkdirSync(binDir, { recursive: true })
  const clang = join(binDir, "aarch64-linux-android34-clang")
  writeFileSync(clang, "#!/bin/sh\n")

  const env = androidV8CargoEnv({}, root)
  assert.equal(env.V8_FROM_SOURCE, "1")
  assert.equal(env.EXTRA_GN_ARGS, ANDROID_V8_EXTRA_GN_ARGS)
  assert.equal(env.CC_aarch64_linux_android, clang)
  assert.equal(env.CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER, clang)
})

test("packageAndroidV8Archive tars librusty_v8.a, src_binding.rs, args.gn, and writes sha256", context => {
  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-android-v8-pkg-"))
  context.after(() => rmSync(workDir, { recursive: true, force: true }))
  const libPath = join(workDir, "librusty_v8.a")
  const bindingPath = join(workDir, "src_binding.rs")
  const argsPath = join(workDir, "args.gn")
  const outDir = join(workDir, "dist")
  writeFileSync(libPath, "fake-archive")
  writeFileSync(bindingPath, "// fake binding\n")
  writeFileSync(argsPath, 'target_os="android"\n')

  const { archivePath, sha256 } = packageAndroidV8Archive({
    libraryPath: libPath,
    bindingPath,
    argsGnPath: argsPath,
    outputDir: outDir,
  })
  assert.equal(existsSync(archivePath), true)
  assert.match(sha256, /^[0-9a-f]{64}$/)
  const shaFile = readFileSync(`${archivePath}.sha256`, "utf8")
  assert.equal(shaFile, `${sha256}  ${ANDROID_V8_ARCHIVE_FILENAME}\n`)
})

test("android-v8 GitHub workflow publishes prerelease archive without marking latest", () => {
  const workflowPath = join(repoRoot, ".github/workflows/android-v8.yml")
  assert.equal(existsSync(workflowPath), true)
  const yaml = readFileSync(workflowPath, "utf8")
  assert.match(yaml, /node scripts\/build-android-v8\.ts/)
  assert.match(yaml, /android-v8-152\.2\.0/)
  assert.match(yaml, /--prerelease/)
  assert.match(yaml, /--latest=false/)
})
