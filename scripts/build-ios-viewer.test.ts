import assert from "node:assert/strict"
import { execFileSync } from "node:child_process"
import { createHash } from "node:crypto"
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import test from "node:test"
import {
  ALL_IOS_VIEWER_TARGETS,
  buildStaticFrameworkBundle,
  buildStikJitInfoPlist,
  buildStikJitXcframeworkPlist,
  downloadCachedArtifact,
  FORBIDDEN_STAGED_ARTIFACTS,
  iosViewerTargets,
  purgeForbiddenStagedArtifacts,
  resolveTxmV8ArchiveEnv,
  stageStikJitFramework,
  stageUnkernelCoreJs,
  STIKJIT_SPEC,
  UNKERNEL_CORE_MJS_SHA256,
  UNKERNEL_PACKAGE_SPEC,
  wrapUnkernelCoreMjsToClassicScript,
  type BinaryArtifactSpec,
} from "./build-ios-viewer.ts"

const repoRoot = resolve(import.meta.dirname, "..")

function createStoredZip(files: { name: string; content: Buffer; mode?: number }[]): Buffer {
  const localChunks: Buffer[] = []
  const centralChunks: Buffer[] = []
  let offset = 0

  for (const file of files) {
    const nameBuf = Buffer.from(file.name, "utf8")
    const data = file.content
    const local = Buffer.alloc(30 + nameBuf.length)
    local.writeUInt32LE(0x04034b50, 0)
    local.writeUInt16LE(20, 4)
    local.writeUInt16LE(0, 6)
    local.writeUInt16LE(0, 8)
    local.writeUInt32LE(0, 14)
    local.writeUInt32LE(data.length, 18)
    local.writeUInt32LE(data.length, 22)
    local.writeUInt16LE(nameBuf.length, 26)
    local.writeUInt16LE(0, 28)
    nameBuf.copy(local, 30)

    localChunks.push(local, data)

    const central = Buffer.alloc(46 + nameBuf.length)
    central.writeUInt32LE(0x02014b50, 0)
    central.writeUInt16LE(0x0314, 4)
    central.writeUInt16LE(20, 6)
    central.writeUInt16LE(0, 8)
    central.writeUInt16LE(0, 10)
    central.writeUInt32LE(0, 16)
    central.writeUInt32LE(data.length, 20)
    central.writeUInt32LE(data.length, 24)
    central.writeUInt16LE(nameBuf.length, 28)
    central.writeUInt16LE(0, 30)
    central.writeUInt16LE(0, 32)
    central.writeUInt32LE(((file.mode ?? 0o644) & 0o777) << 16, 38)
    central.writeUInt32LE(offset, 42)
    nameBuf.copy(central, 46)
    centralChunks.push(central)

    offset += local.length + data.length
  }

  const centralDir = Buffer.concat(centralChunks)
  const eocd = Buffer.alloc(22)
  eocd.writeUInt32LE(0x06054b50, 0)
  eocd.writeUInt16LE(files.length, 8)
  eocd.writeUInt16LE(files.length, 10)
  eocd.writeUInt32LE(centralDir.length, 12)
  eocd.writeUInt32LE(offset, 16)

  return Buffer.concat([...localChunks, centralDir, eocd])
}

test("downloadCachedArtifact verifies SHA-256, reuses valid cache, and rejects mismatches", async () => {
  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-unkernel-cache-test-"))
  try {
    const payload = Buffer.from("verified-unkernel-artifact")
    const digest = createHash("sha256").update(payload).digest("hex")
    const spec: BinaryArtifactSpec = {
      name: "test-artifact",
      version: "1.0.0",
      filename: "artifact.bin",
      url: "https://example.invalid/artifact.bin",
      sha256: digest,
    }

    let fetchCount = 0
    const fetcher = (async () => {
      fetchCount += 1
      return new Response(payload, { status: 200 })
    }) as typeof fetch

    const first = await downloadCachedArtifact(spec, workDir, fetcher)
    assert.equal(fetchCount, 1)
    assert.deepEqual(readFileSync(first), payload)

    const second = await downloadCachedArtifact(spec, workDir, fetcher)
    assert.equal(second, first)
    assert.equal(fetchCount, 1)

    writeFileSync(first, Buffer.from("corrupted"))
    await downloadCachedArtifact(spec, workDir, fetcher)
    assert.equal(fetchCount, 2)

    const badSpec: BinaryArtifactSpec = { ...spec, filename: "bad.bin", sha256: "0".repeat(64) }
    await assert.rejects(() => downloadCachedArtifact(badSpec, workDir, fetcher), /SHA-256 mismatch/)
    assert.equal(existsSync(join(workDir, "bad.bin")), false)

    let flakyAttempts = 0
    const flakyFetcher = (async () => {
      flakyAttempts += 1
      if (flakyAttempts === 1) {
        throw new TypeError("fetch failed")
      }
      return new Response(payload, { status: 200 })
    }) as typeof fetch
    const recovered = await downloadCachedArtifact({ ...spec, filename: "flaky.bin" }, workDir, flakyFetcher)
    assert.equal(flakyAttempts, 2)
    assert.deepEqual(readFileSync(recovered), payload)
  } finally {
    rmSync(workDir, { recursive: true, force: true })
  }
})

test("stageStikJitFramework extracts StikJIT.xcframework and synthesizes Info.plist", () => {
  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-stikjit-test-"))
  try {
    const zipPath = join(workDir, "StikJIT.xcframework.zip")
    const zipBytes = createStoredZip([
      { name: "StikJIT.xcframework/Info.plist", content: Buffer.from("<plist/>") },
      { name: "StikJIT.xcframework/ios-arm64/StikJIT.framework/StikJIT", content: Buffer.from("bin"), mode: 0o755 },
      { name: "StikJIT.xcframework/ios-arm64/StikJIT.framework/universal.js", content: Buffer.from("// js") },
    ])
    writeFileSync(zipPath, zipBytes)

    const frameworksDir = join(workDir, "Frameworks")
    const staged = stageStikJitFramework(zipPath, frameworksDir, STIKJIT_SPEC.version, false)
    const synthesizedPlist = join(staged, "ios-arm64/StikJIT.framework/Info.plist")
    assert.equal(existsSync(synthesizedPlist), true)
    assert.equal(readFileSync(synthesizedPlist, "utf8"), buildStikJitInfoPlist(STIKJIT_SPEC.version))
    assert.match(readFileSync(synthesizedPlist, "utf8"), /<string>17\.4<\/string>/)

    const dualPlist = buildStikJitXcframeworkPlist(true)
    assert.match(dualPlist, /ios-arm64-simulator/)
    assert.match(dualPlist, /<key>SupportedPlatformVariant<\/key>\s*<string>simulator<\/string>/)
  } finally {
    rmSync(workDir, { recursive: true, force: true })
  }
})

test("buildStaticFrameworkBundle produces a framework module that avoids include/module.modulemap collisions", () => {
  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-static-fw-test-"))
  try {
    const libPath = join(workDir, "libdemo.a")
    const hdrPath = join(workDir, "demo.h")
    writeFileSync(libPath, "archive-bytes")
    writeFileSync(hdrPath, "void demo(void);\n")

    const fw = buildStaticFrameworkBundle({
      outputDir: join(workDir, "out"),
      frameworkName: "UnkernelV8Runtime",
      bundleId: "moe.remon.deskfleet.plus.UnkernelV8Runtime",
      staticLibPath: libPath,
      headerSourcePath: hdrPath,
      headerFileName: "unkernel_v8_host.h",
      platform: "iPhoneOS",
    })
    assert.equal(existsSync(join(fw, "UnkernelV8Runtime")), true)
    assert.equal(existsSync(join(fw, "Headers/unkernel_v8_host.h")), true)
    assert.equal(existsSync(join(fw, "Info.plist")), true)
    assert.match(readFileSync(join(fw, "Modules/module.modulemap"), "utf8"), /framework module UnkernelV8Runtime/)
  } finally {
    rmSync(workDir, { recursive: true, force: true })
  }
})

test("wrapUnkernelCoreMjsToClassicScript converts core.mjs exports and import.meta.url into valid classic script", () => {
  const classic = wrapUnkernelCoreMjsToClassicScript(
    `const base = import.meta.url;\nconst Kernel = class {};\nconst ip4$1 = { parse() { return base; } };\nexport { Kernel, ip4$1 as ip4 };\n`,
  )
  assert.match(classic, /globalThis\.UnkernelCore = \{ Kernel, ip4: ip4\$1 \};/)
  assert.doesNotMatch(classic, /^export\s*\{/m)
  assert.doesNotMatch(classic, /import\.meta/)

  assert.throws(
    () => wrapUnkernelCoreMjsToClassicScript(`import foo from "bar";\nexport { foo };\n`),
    /without top-level import statements/,
  )
})

test("stageUnkernelCoreJs extracts MIT core.mjs, verifies SHA-256, and purgeForbiddenStagedArtifacts removes GPL/legacy artifacts", () => {
  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-unkernel-core-test-"))
  try {
    const pkgChunks = join(workDir, "pkg/package/dist/_chunks")
    mkdirSync(pkgChunks, { recursive: true })
    const coreMjs = Buffer.from(`const Kernel = class {};\nexport { Kernel };\n`, "utf8")
    writeFileSync(join(pkgChunks, "core.mjs"), coreMjs)
    const expectedSha = createHash("sha256").update(coreMjs).digest("hex")
    const tgzPath = join(workDir, "unkernel.tgz")
    execFileSync("tar", ["-czf", tgzPath, "-C", join(workDir, "pkg"), "package/dist/_chunks/core.mjs"])

    const outJs = join(workDir, "out/unkernel-core.js")
    const staged = stageUnkernelCoreJs(tgzPath, outJs, expectedSha)
    assert.equal(staged, outJs)
    assert.match(readFileSync(staged, "utf8"), /globalThis\.UnkernelCore = \{ Kernel \};/)
    assert.throws(() => stageUnkernelCoreJs(tgzPath, outJs, "0".repeat(64)), /SHA-256 mismatch/)

    const frameworksDir = join(workDir, "Frameworks")
    mkdirSync(join(frameworksDir, "Guest"), { recursive: true })
    writeFileSync(join(frameworksDir, "libqemu-aarch64-softmmu.dylib"), "stale-gpl")
    writeFileSync(join(frameworksDir, "Guest/unkernel.wasm"), "forbidden-gpl-in-ipa")
    writeFileSync(join(frameworksDir, "Guest/fw_payload.bin"), "stale-rvvm")
    mkdirSync(join(frameworksDir, "Arm64emu.xcframework"), { recursive: true })
    mkdirSync(join(frameworksDir, "Librvvm.xcframework"), { recursive: true })

    purgeForbiddenStagedArtifacts(frameworksDir)
    for (const forbidden of FORBIDDEN_STAGED_ARTIFACTS) {
      assert.equal(existsSync(join(frameworksDir, forbidden)), false, `Expected ${forbidden} to be purged`)
    }
  } finally {
    rmSync(workDir, { recursive: true, force: true })
  }
})

test("resolveTxmV8ArchiveEnv finds prebuilt librusty_v8.a and sibling src_binding.rs", () => {
  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-v8-env-test-"))
  try {
    const objDir = join(workDir, "gn_out/obj")
    mkdirSync(objDir, { recursive: true })
    const archivePath = join(objDir, "librusty_v8.a")
    const bindingPath = join(workDir, "gn_out/src_binding.rs")
    writeFileSync(archivePath, "archive")
    writeFileSync(bindingPath, "// binding")

    const resolved = resolveTxmV8ArchiveEnv(workDir, { RUSTY_V8_ARCHIVE: archivePath })
    assert.equal(resolved.archivePath, archivePath)
    assert.equal(resolved.bindingPath, bindingPath)

    assert.throws(() => resolveTxmV8ArchiveEnv(workDir, {}), /Missing TXM-patched iOS arm64 librusty_v8\.a/)
  } finally {
    rmSync(workDir, { recursive: true, force: true })
  }
})

test("pinned iOS unkernel + V8 TXM artifacts, build.rs, CI workflow, Xcode wiring, and zero-GPL IPA notices", () => {
  assert.match(UNKERNEL_PACKAGE_SPEC.sha256, /^[0-9a-f]{64}$/)
  assert.match(UNKERNEL_CORE_MJS_SHA256, /^[0-9a-f]{64}$/)
  assert.match(STIKJIT_SPEC.sha256, /^[0-9a-f]{64}$/)

  const patchPath = join(repoRoot, "packages/capacitor-bridge/ios/unkernel-v8/patches/v8-ios-txm-dual-map.patch")
  assert.equal(existsSync(patchPath), true)
  const patchText = readFileSync(patchPath, "utf8")
  assert.match(patchText, /v8_txm_jit_detach/)
  assert.match(patchText, /TxmAllocateDualMapped/)
  assert.match(patchText, /TxmToWritableAddress/)

  // unkernel-core.js must be generated at build time via build.rs, not vendored in git.
  assert.equal(
    existsSync(join(repoRoot, "packages/capacitor-bridge/ios/unkernel-v8/build.rs")),
    true,
  )
  assert.equal(
    existsSync(join(repoRoot, "packages/capacitor-bridge/ios/unkernel-v8/assets/unkernel-core.js")),
    false,
  )

  // Reproducible TXM V8 archive builder & CI workflow.
  assert.equal(existsSync(join(repoRoot, "scripts/build-ios-v8-txm.ts")), true)
  assert.equal(existsSync(join(repoRoot, ".github/workflows/ios-v8-txm.yml")), true)

  const packageSwift = readFileSync(join(repoRoot, "packages/capacitor-bridge/Package.swift"), "utf8")
  assert.match(packageSwift, /UnkernelV8Runtime\.xcframework/)
  assert.match(packageSwift, /name: "UnkernelRuntime"/)
  assert.doesNotMatch(packageSwift, /RvvmRuntime|Librvvm|Arm64emu|IshPlusRuntime|libqemu/i)

  const pbxproj = readFileSync(join(repoRoot, "apps/web/ios/App/App.xcodeproj/project.pbxproj"), "utf8")
  assert.match(pbxproj, /DeskFleetJITHelper/)
  assert.match(pbxproj, /moe\.remon\.deskfleet\.plus\.jit-helper/)
  assert.match(pbxproj, /StikJIT\.xcframework.*platformFilter = ios;/)
  assert.doesNotMatch(pbxproj, /unkernel\.wasm|libqemu|iSHJITHelper|fw_payload\.bin|arm64emu/i)
  const provMatches = pbxproj.match(/PROVISIONING_PROFILE_SPECIFIER/g) ?? []
  assert.equal(provMatches.length, 2)

  const notices = readFileSync(join(repoRoot, "THIRD_PARTY_NOTICES.md"), "utf8")
  assert.match(notices, /V8/i)
  assert.match(notices, /BSD-3-Clause/)
  assert.match(notices, /unkernel/i)
  assert.match(notices, /Pooya Parsa/)
  assert.match(notices, /StikJIT/)
  assert.match(notices, /GPL-2\.0/)
  assert.doesNotMatch(notices, /RvvmRamDonor/)
})

test("iosViewerTargets defaults to both device and simulator slices", () => {
  assert.deepEqual(iosViewerTargets({}, []), ALL_IOS_VIEWER_TARGETS)
  assert.deepEqual(iosViewerTargets({ DESKFLEET_IOS_TARGETS: "   " }, []), ALL_IOS_VIEWER_TARGETS)
})

test("iosViewerTargets selects single slices from env or CLI flags and deduplicates", () => {
  assert.deepEqual(
    iosViewerTargets({ DESKFLEET_IOS_TARGETS: "aarch64-apple-ios" }, []),
    ["aarch64-apple-ios"],
  )
  assert.deepEqual(
    iosViewerTargets({ DESKFLEET_IOS_TARGETS: "aarch64-apple-ios-sim, aarch64-apple-ios-sim" }, []),
    ["aarch64-apple-ios-sim"],
  )
  assert.deepEqual(
    iosViewerTargets({ DESKFLEET_IOS_TARGETS: "aarch64-apple-ios" }, ["--target", "aarch64-apple-ios-sim"]),
    ["aarch64-apple-ios-sim"],
  )
  assert.deepEqual(
    iosViewerTargets({}, ["--target=aarch64-apple-ios,aarch64-apple-ios-sim"]),
    ALL_IOS_VIEWER_TARGETS,
  )
})

test("iosViewerTargets rejects unsupported or empty targets", () => {
  assert.throws(() => iosViewerTargets({ DESKFLEET_IOS_TARGETS: "x86_64-apple-ios" }, []), /Unsupported iOS viewer target/)
  assert.throws(() => iosViewerTargets({ DESKFLEET_IOS_TARGETS: "," }, []), /Select at least one/)
  assert.throws(() => iosViewerTargets({}, ["--target"]), /requires an iOS Rust target triple/)
})
