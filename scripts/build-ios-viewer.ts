import { execFileSync } from "node:child_process"
import { createHash } from "node:crypto"
import {
  chmodSync,
  copyFileSync,
  createReadStream,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs"
import { tmpdir } from "node:os"
import { dirname, join, resolve } from "node:path"
import { inflateRawSync } from "node:zlib"

export const ALL_IOS_VIEWER_TARGETS = ["aarch64-apple-ios", "aarch64-apple-ios-sim"] as const
export type IosViewerTarget = (typeof ALL_IOS_VIEWER_TARGETS)[number]

/** Resolve the iOS Rust targets to build; defaults to both device and simulator slices. */
export function iosViewerTargets(
  env: NodeJS.ProcessEnv = process.env,
  argv: readonly string[] = process.argv.slice(2),
): readonly IosViewerTarget[] {
  const cliTargets: string[] = []
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (arg === "--target") {
      const value = argv[++i]
      if (!value) throw new Error("--target requires an iOS Rust target triple")
      cliTargets.push(...value.split(","))
    } else if (arg?.startsWith("--target=")) {
      cliTargets.push(...arg.slice("--target=".length).split(","))
    }
  }
  const raw = cliTargets.length > 0
    ? cliTargets
    : env.DESKFLEET_IOS_TARGETS?.trim()
      ? env.DESKFLEET_IOS_TARGETS.split(",")
      : [...ALL_IOS_VIEWER_TARGETS]
  const selected: IosViewerTarget[] = []
  for (const item of raw) {
    const trimmed = item.trim()
    if (!trimmed) continue
    if (!(ALL_IOS_VIEWER_TARGETS as readonly string[]).includes(trimmed)) {
      throw new Error(`Unsupported iOS viewer target "${trimmed}"; expected one of: ${ALL_IOS_VIEWER_TARGETS.join(", ")}`)
    }
    const target = trimmed as IosViewerTarget
    if (!selected.includes(target)) selected.push(target)
  }
  if (selected.length === 0) {
    throw new Error(`Select at least one iOS viewer target (${ALL_IOS_VIEWER_TARGETS.join(", ")})`)
  }
  return selected
}

export interface BinaryArtifactSpec {
  readonly name: string
  readonly version: string
  readonly filename: string
  readonly url: string
  readonly sha256: string
}

/**
 * StikJIT v1.9.0 (MPL-2.0) used by DeskFleetJITHelper.appex for on-device Pure JIT.
 */
export const STIKJIT_SPEC: BinaryArtifactSpec = {
  name: "StikJIT",
  version: "1.9.0",
  filename: "StikJIT-1.9.0.xcframework.zip",
  url: "https://github.com/StikDebug/StikJIT/releases/download/1.9.0/StikJIT.xcframework.zip",
  sha256: "806664393770c68e75f2b6429955bfdd88cfaad09fec2ba70f8ed615ff90c060",
}

/**
 * sylirre/arm64emu-system pinned source archive (Apache-2.0, pure C11 AArch64 full-system
 * emulator with AArch64 host JIT, virtio-blk/net/9p/console, and usernet NAT).
 */
export const ARM64EMU_SOURCE_SPEC: BinaryArtifactSpec = {
  name: "arm64emu-system source",
  version: "55c8128c",
  filename: "arm64emu-system-55c8128cb02d8ba3809f6579f7c6d316537e0546.tar.gz",
  url: "https://github.com/sylirre/arm64emu-system/archive/55c8128cb02d8ba3809f6579f7c6d316537e0546.tar.gz",
  sha256: "0215526ea53302474091d99bc65ef51a596964b79e0ff2af9606d481209a6b88",
}

/**
 * CLI-only source excluded when building the embeddable libarm64emu static library.
 */
export const ARM64EMU_EXCLUDED_SOURCES: readonly string[] = [
  "src/main.c",
]

/**
 * Legacy GPL QEMU/iSH+ and retired RISC-V artifacts that must never be present in staged iOS frameworks.
 */
export const FORBIDDEN_STAGED_ARTIFACTS: readonly string[] = [
  "libqemu-aarch64-softmmu.dylib",
  "libqemu-aarch64-softmmu-tci.dylib",
  "Guest/vmlinuz",
  "Guest/initramfs",
  "Guest/modloop",
  "Guest/support.img",
  "Guest/4k",
  "Guest/fw_payload.bin",
  "Guest/fw_jump.bin",
  "Librvvm.xcframework",
  "MoltenVK.framework",
]

interface ZipCentralEntry {
  readonly name: string
  readonly compressionMethod: number
  readonly compressedSize: number
  readonly uncompressedSize: number
  readonly localHeaderOffset: number
  readonly unixMode: number
}

function parseZipCentralDirectory(zipBuffer: Buffer): ZipCentralEntry[] {
  const eocdSignature = 0x06054b50
  const maxSearch = Math.min(zipBuffer.length, 65_557)
  let eocdOffset = -1
  for (let offset = zipBuffer.length - 22; offset >= zipBuffer.length - maxSearch; offset--) {
    if (zipBuffer.readUInt32LE(offset) === eocdSignature) {
      eocdOffset = offset
      break
    }
  }
  if (eocdOffset < 0) {
    throw new Error("Invalid zip archive: missing End of Central Directory record")
  }
  const entryCount = zipBuffer.readUInt16LE(eocdOffset + 10)
  const centralDirOffset = zipBuffer.readUInt32LE(eocdOffset + 16)
  const entries: ZipCentralEntry[] = []
  let offset = centralDirOffset
  for (let i = 0; i < entryCount; i++) {
    if (offset + 46 > zipBuffer.length || zipBuffer.readUInt32LE(offset) !== 0x02014b50) {
      throw new Error(`Invalid zip central directory entry at offset ${offset}`)
    }
    const compressionMethod = zipBuffer.readUInt16LE(offset + 10)
    const compressedSize = zipBuffer.readUInt32LE(offset + 20)
    const uncompressedSize = zipBuffer.readUInt32LE(offset + 24)
    const nameLen = zipBuffer.readUInt16LE(offset + 28)
    const extraLen = zipBuffer.readUInt16LE(offset + 30)
    const commentLen = zipBuffer.readUInt16LE(offset + 32)
    const externalAttributes = zipBuffer.readUInt32LE(offset + 38)
    const localHeaderOffset = zipBuffer.readUInt32LE(offset + 42)
    const name = zipBuffer.subarray(offset + 46, offset + 46 + nameLen).toString("utf8")
    entries.push({
      name,
      compressionMethod,
      compressedSize,
      uncompressedSize,
      localHeaderOffset,
      unixMode: (externalAttributes >>> 16) & 0o777,
    })
    offset += 46 + nameLen + extraLen + commentLen
  }
  return entries
}

function readZipEntryData(zipBuffer: Buffer, entry: ZipCentralEntry): Buffer {
  const lh = entry.localHeaderOffset
  if (lh + 30 > zipBuffer.length || zipBuffer.readUInt32LE(lh) !== 0x04034b50) {
    throw new Error(`Invalid zip local file header for ${entry.name}`)
  }
  const nameLen = zipBuffer.readUInt16LE(lh + 26)
  const extraLen = zipBuffer.readUInt16LE(lh + 28)
  const dataStart = lh + 30 + nameLen + extraLen
  const compressed = zipBuffer.subarray(dataStart, dataStart + entry.compressedSize)
  if (entry.compressionMethod === 0) {
    return Buffer.from(compressed)
  }
  if (entry.compressionMethod === 8) {
    return inflateRawSync(compressed)
  }
  throw new Error(`Unsupported zip compression method ${entry.compressionMethod} for ${entry.name}`)
}

export async function sha256File(filePath: string): Promise<string> {
  return new Promise((resolveHash, rejectHash) => {
    const hash = createHash("sha256")
    const stream = createReadStream(filePath)
    stream.on("data", chunk => hash.update(chunk))
    stream.on("error", rejectHash)
    stream.on("end", () => resolveHash(hash.digest("hex")))
  })
}

function iosCargoTargetEnv(target: string): Record<string, string> {
  const sdk = target.endsWith("-sim") ? "iphonesimulator" : "iphoneos"
  const sdkRoot = execFileSync("xcrun", ["--sdk", sdk, "--show-sdk-path"], { encoding: "utf8" }).trim()
  const clang = execFileSync("xcrun", ["--sdk", sdk, "--find", "clang"], { encoding: "utf8" }).trim()
  const targetEnv = target.replaceAll("-", "_")
  return {
    SDKROOT: sdkRoot,
    [`CARGO_TARGET_${targetEnv.toUpperCase()}_LINKER`]: clang,
    [`CC_${targetEnv}`]: clang,
  }
}

export async function downloadCachedArtifact(
  spec: BinaryArtifactSpec,
  cacheDir: string,
  fetcher: typeof fetch = fetch,
): Promise<string> {
  mkdirSync(cacheDir, { recursive: true })
  const cachedPath = join(cacheDir, spec.filename)
  if (existsSync(cachedPath)) {
    const digest = await sha256File(cachedPath)
    if (digest === spec.sha256) {
      return cachedPath
    }
    rmSync(cachedPath, { force: true })
  }

  const partPath = `${cachedPath}.part`
  rmSync(partPath, { force: true })
  try {
    const response = await fetcher(spec.url)
    if (!response.ok) {
      throw new Error(`Failed to download ${spec.name} (${spec.url}): HTTP ${response.status}`)
    }
    const payload = Buffer.from(await response.arrayBuffer())
    const digest = createHash("sha256").update(payload).digest("hex")
    if (digest !== spec.sha256) {
      throw new Error(`SHA-256 mismatch for ${spec.name}: expected ${spec.sha256}, got ${digest}`)
    }
    writeFileSync(partPath, payload)
    renameSync(partPath, cachedPath)
    return cachedPath
  } catch (error) {
    rmSync(partPath, { force: true })
    throw error
  }
}

export function buildStikJitInfoPlist(
  version: string = STIKJIT_SPEC.version,
  platform: "iPhoneOS" | "iPhoneSimulator" = "iPhoneOS",
): string {
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
\t<key>CFBundleExecutable</key>
\t<string>StikJIT</string>
\t<key>CFBundleIdentifier</key>
\t<string>com.stikdebug.StikJIT</string>
\t<key>CFBundleInfoDictionaryVersion</key>
\t<string>6.0</string>
\t<key>CFBundleName</key>
\t<string>StikJIT</string>
\t<key>CFBundlePackageType</key>
\t<string>FMWK</string>
\t<key>CFBundleShortVersionString</key>
\t<string>${version}</string>
\t<key>CFBundleVersion</key>
\t<string>${version}</string>
\t<key>CFBundleSupportedPlatforms</key>
\t<array><string>${platform}</string></array>
\t<key>MinimumOSVersion</key>
\t<string>17.4</string>
</dict>
</plist>
`
}

export function buildStikJitXcframeworkPlist(includeSimulator: boolean): string {
  const simSlice = includeSimulator
    ? `\t\t<dict>
\t\t\t<key>BinaryPath</key>
\t\t\t<string>StikJIT.framework/StikJIT</string>
\t\t\t<key>LibraryIdentifier</key>
\t\t\t<string>ios-arm64-simulator</string>
\t\t\t<key>LibraryPath</key>
\t\t\t<string>StikJIT.framework</string>
\t\t\t<key>SupportedArchitectures</key>
\t\t\t<array>
\t\t\t\t<string>arm64</string>
\t\t\t</array>
\t\t\t<key>SupportedPlatform</key>
\t\t\t<string>ios</string>
\t\t\t<key>SupportedPlatformVariant</key>
\t\t\t<string>simulator</string>
\t\t</dict>
`
    : ""
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
\t<key>AvailableLibraries</key>
\t<array>
\t\t<dict>
\t\t\t<key>BinaryPath</key>
\t\t\t<string>StikJIT.framework/StikJIT</string>
\t\t\t<key>LibraryIdentifier</key>
\t\t\t<string>ios-arm64</string>
\t\t\t<key>LibraryPath</key>
\t\t\t<string>StikJIT.framework</string>
\t\t\t<key>SupportedArchitectures</key>
\t\t\t<array>
\t\t\t\t<string>arm64</string>
\t\t\t</array>
\t\t\t<key>SupportedPlatform</key>
\t\t\t<string>ios</string>
\t\t</dict>
${simSlice}\t</array>
\t<key>CFBundlePackageType</key>
\t<string>XFWK</string>
\t<key>XCFrameworkFormatVersion</key>
\t<string>1.0</string>
</dict>
</plist>
`
}

export function buildStaticFrameworkInfoPlist(
  frameworkName: string,
  bundleId: string,
  platform: "iPhoneOS" | "iPhoneSimulator",
  minimumOSVersion: string = "16.0",
): string {
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
\t<key>CFBundleExecutable</key>
\t<string>${frameworkName}</string>
\t<key>CFBundleIdentifier</key>
\t<string>${bundleId}</string>
\t<key>CFBundleInfoDictionaryVersion</key>
\t<string>6.0</string>
\t<key>CFBundleName</key>
\t<string>${frameworkName}</string>
\t<key>CFBundlePackageType</key>
\t<string>FMWK</string>
\t<key>CFBundleShortVersionString</key>
\t<string>1.0</string>
\t<key>CFBundleVersion</key>
\t<string>1</string>
\t<key>CFBundleSupportedPlatforms</key>
\t<array><string>${platform}</string></array>
\t<key>MinimumOSVersion</key>
\t<string>${minimumOSVersion}</string>
</dict>
</plist>
`
}

/**
 * Wraps a static archive (.a) and public header into a .framework bundle so multiple
 * binaryTargets do not collide on Build/Products/.../include/module.modulemap.
 */
export function buildStaticFrameworkBundle(options: {
  readonly outputDir: string
  readonly frameworkName: string
  readonly bundleId: string
  readonly staticLibPath: string
  readonly headerSourcePath: string
  readonly headerFileName: string
  readonly platform: "iPhoneOS" | "iPhoneSimulator"
}): string {
  const fwDir = join(options.outputDir, `${options.frameworkName}.framework`)
  rmSync(fwDir, { recursive: true, force: true })
  const headersDir = join(fwDir, "Headers")
  const modulesDir = join(fwDir, "Modules")
  mkdirSync(headersDir, { recursive: true })
  mkdirSync(modulesDir, { recursive: true })

  copyFileSync(options.staticLibPath, join(fwDir, options.frameworkName))
  copyFileSync(options.headerSourcePath, join(headersDir, options.headerFileName))
  writeFileSync(
    join(modulesDir, "module.modulemap"),
    `framework module ${options.frameworkName} {
    header "${options.headerFileName}"
    export *
}
`,
    "utf8",
  )
  writeFileSync(
    join(fwDir, "Info.plist"),
    buildStaticFrameworkInfoPlist(options.frameworkName, options.bundleId, options.platform),
    "utf8",
  )
  return fwDir
}

function addStikJitSimulatorStubSlice(xcframeworkDir: string, version: string): void {
  const simFwDir = join(xcframeworkDir, "ios-arm64-simulator/StikJIT.framework")
  mkdirSync(simFwDir, { recursive: true })
  const stubDir = mkdtempSync(join(tmpdir(), "deskfleet-stikjit-sim-"))
  try {
    const stubC = join(stubDir, "stub.c")
    writeFileSync(stubC, "void deskfleet_stikjit_simulator_stub(void) {}\n", "utf8")
    execFileSync(
      "xcrun",
      [
        "--sdk",
        "iphonesimulator",
        "clang",
        "-dynamiclib",
        "-target",
        "arm64-apple-ios17.4-simulator",
        "-install_name",
        "@rpath/StikJIT.framework/StikJIT",
        stubC,
        "-o",
        join(simFwDir, "StikJIT"),
      ],
      { stdio: "inherit" },
    )
    writeFileSync(join(simFwDir, "Info.plist"), buildStikJitInfoPlist(version, "iPhoneSimulator"), "utf8")
    writeFileSync(join(xcframeworkDir, "Info.plist"), buildStikJitXcframeworkPlist(true), "utf8")
  } finally {
    rmSync(stubDir, { recursive: true, force: true })
  }
}

export function stageStikJitFramework(
  zipPath: string,
  frameworksDir: string,
  version: string = STIKJIT_SPEC.version,
  includeSimulatorStub: boolean = process.platform === "darwin",
): string {
  mkdirSync(frameworksDir, { recursive: true })
  const destDir = join(frameworksDir, "StikJIT.xcframework")
  rmSync(destDir, { recursive: true, force: true })

  const zipBuffer = readFileSync(zipPath)
  const entries = parseZipCentralDirectory(zipBuffer)
  let extractedCount = 0
  for (const entry of entries) {
    if (!entry.name.startsWith("StikJIT.xcframework/")) continue
    if (entry.name.includes("..")) {
      throw new Error(`Unsafe zip entry path: ${entry.name}`)
    }
    const targetPath = join(frameworksDir, entry.name)
    if (entry.name.endsWith("/")) {
      mkdirSync(targetPath, { recursive: true })
      continue
    }
    mkdirSync(dirname(targetPath), { recursive: true })
    writeFileSync(targetPath, readZipEntryData(zipBuffer, entry))
    if (entry.unixMode) {
      chmodSync(targetPath, entry.unixMode)
    }
    extractedCount += 1
  }
  if (extractedCount === 0) {
    throw new Error(`StikJIT archive ${zipPath} did not contain StikJIT.xcframework/`)
  }

  const infoPlist = join(destDir, "ios-arm64/StikJIT.framework/Info.plist")
  if (!existsSync(infoPlist)) {
    mkdirSync(dirname(infoPlist), { recursive: true })
    writeFileSync(infoPlist, buildStikJitInfoPlist(version, "iPhoneOS"), "utf8")
  }
  if (includeSimulatorStub) {
    addStikJitSimulatorStubSlice(destDir, version)
  }
  return destDir
}

/**
 * Collects all C11 library sources from a patched arm64emu-system tree,
 * excluding CLI entry points (src/main.c).
 */
export function collectArm64EmuSources(srcRoot: string): string[] {
  const dirs = ["src", "src/devices", "src/fdt", "src/net", "src/jit"]
  const excluded = new Set(ARM64EMU_EXCLUDED_SOURCES)
  const sources: string[] = []
  for (const relDir of dirs) {
    const absDir = join(srcRoot, relDir)
    if (!existsSync(absDir)) continue
    for (const file of readdirSync(absDir).sort()) {
      if (!file.endsWith(".c")) continue
      const rel = `${relDir}/${file}`
      if (excluded.has(rel)) continue
      sources.push(join(srcRoot, rel))
    }
  }
  return sources
}

/**
 * Removes legacy GPL QEMU/iSH+ and retired librvvm/OpenSBI artifacts from Frameworks/.
 */
export function purgeForbiddenStagedArtifacts(frameworksDir: string): string[] {
  mkdirSync(frameworksDir, { recursive: true })
  const removed: string[] = []
  for (const forbidden of FORBIDDEN_STAGED_ARTIFACTS) {
    const target = join(frameworksDir, forbidden)
    if (existsSync(target)) {
      rmSync(target, { recursive: true, force: true })
      removed.push(forbidden)
    }
  }
  return removed
}

export function buildArm64EmuXcframework(
  repoRoot: string,
  arm64EmuTarballPath: string,
  frameworksDir: string,
  targets: readonly IosViewerTarget[] = ALL_IOS_VIEWER_TARGETS,
): string {
  const patchPath = join(repoRoot, "packages/capacitor-bridge/ios/arm64emu/ios-embed.patch")
  if (!existsSync(patchPath)) {
    throw new Error(`Missing arm64emu iOS embed patch: ${patchPath}`)
  }

  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-arm64emu-"))
  try {
    const srcRoot = join(workDir, "src")
    mkdirSync(srcRoot, { recursive: true })
    execFileSync("tar", ["-xzf", arm64EmuTarballPath, "-C", srcRoot, "--strip-components=1"], {
      cwd: repoRoot,
      stdio: "inherit",
    })

    execFileSync("patch", ["-p1", "-i", patchPath], {
      cwd: srcRoot,
      stdio: "inherit",
    })

    const sources = collectArm64EmuSources(srcRoot)
    if (sources.length === 0) {
      throw new Error(`No C sources found in extracted arm64emu-system tree at ${srcRoot}`)
    }
    const headerSrc = join(srcRoot, "include/arm64emu_embed.h")
    if (!existsSync(headerSrc)) {
      throw new Error(`Missing patched public header ${headerSrc}`)
    }

    const sliceConfigs = [
      {
        target: "aarch64-apple-ios" as const,
        name: "iphoneos",
        sdk: "iphoneos",
        clangTarget: "arm64-apple-ios16.0",
        platform: "iPhoneOS" as const,
      },
      {
        target: "aarch64-apple-ios-sim" as const,
        name: "iphonesimulator",
        sdk: "iphonesimulator",
        clangTarget: "arm64-apple-ios16.0-simulator",
        platform: "iPhoneSimulator" as const,
      },
    ].filter(slice => targets.includes(slice.target))

    const frameworkArgs: string[] = []
    for (const slice of sliceConfigs) {
      const sdkRoot = execFileSync("xcrun", ["--sdk", slice.sdk, "--show-sdk-path"], {
        encoding: "utf8",
      }).trim()
      const clang = execFileSync("xcrun", ["--sdk", slice.sdk, "--find", "clang"], {
        encoding: "utf8",
      }).trim()
      const objDir = join(workDir, `obj-${slice.name}`)
      mkdirSync(objDir, { recursive: true })

      const objs: string[] = []
      for (const src of sources) {
        const base = src.split(/[\\/]/).pop()!
        const opt = base === "predecode.c" ? "-O2" : "-O3"
        const obj = join(objDir, `${base.slice(0, -2)}.o`)
        execFileSync(
          clang,
          [
            "-std=c11",
            opt,
            "-Wall",
            "-Wextra",
            "-Wno-unused-parameter",
            "-D_DARWIN_C_SOURCE",
            `-I${join(srcRoot, "src")}`,
            `-I${join(srcRoot, "include")}`,
            "-fno-math-errno",
            "-isysroot",
            sdkRoot,
            "-target",
            slice.clangTarget,
            "-c",
            src,
            "-o",
            obj,
          ],
          { cwd: repoRoot, stdio: "inherit" },
        )
        objs.push(obj)
      }

      const staticLib = join(objDir, "libarm64emu.a")
      execFileSync("ar", ["rcs", staticLib, ...objs], { cwd: repoRoot, stdio: "inherit" })

      const fwDir = buildStaticFrameworkBundle({
        outputDir: join(workDir, `fw-${slice.name}`),
        frameworkName: "Arm64Emu",
        bundleId: "moe.remon.deskfleet.plus.Arm64Emu",
        staticLibPath: staticLib,
        headerSourcePath: headerSrc,
        headerFileName: "arm64emu_embed.h",
        platform: slice.platform,
      })
      frameworkArgs.push("-framework", fwDir)
    }

    const xcframeworkDir = join(frameworksDir, "Arm64Emu.xcframework")
    mkdirSync(frameworksDir, { recursive: true })
    rmSync(xcframeworkDir, { recursive: true, force: true })
    execFileSync("xcodebuild", ["-create-xcframework", ...frameworkArgs, "-output", xcframeworkDir], {
      cwd: repoRoot,
      stdio: "inherit",
    })
    return xcframeworkDir
  } finally {
    rmSync(workDir, { recursive: true, force: true })
  }
}

function ensureRustTargetsInstalled(repoRoot: string, targets: readonly IosViewerTarget[]): void {
  const installed = execFileSync("rustup", ["target", "list", "--installed"], {
    cwd: repoRoot,
    encoding: "utf8",
  })
    .split(/\r?\n/)
    .map(line => line.trim())
    .filter(Boolean)

  const missing = targets.filter(target => !installed.includes(target))
  if (missing.length > 0) {
    execFileSync("rustup", ["target", "add", ...missing], {
      cwd: repoRoot,
      stdio: "inherit",
    })
  }
}

export function buildRppairingXcframework(
  repoRoot: string,
  frameworksDir: string,
  targets: readonly IosViewerTarget[] = ALL_IOS_VIEWER_TARGETS,
): string {
  const rppairingDir = join(repoRoot, "packages/capacitor-bridge/ios/rppairing")
  const rppairingTargetDir = join(repoRoot, "target/rppairing")
  const xcframeworkDir = join(frameworksDir, "IshPlusRPPairing.xcframework")
  const includeDevice = targets.includes("aarch64-apple-ios")
  const includeSim = targets.includes("aarch64-apple-ios-sim")
  mkdirSync(frameworksDir, { recursive: true })
  rmSync(xcframeworkDir, { recursive: true, force: true })

  const simTemp = mkdtempSync(join(tmpdir(), "deskfleet-rppairing-sim-"))
  try {
    const headerSrc = join(rppairingDir, "include/ishplus_rppairing.h")
    const frameworkArgs: string[] = []

    if (includeDevice) {
      ensureRustTargetsInstalled(repoRoot, ["aarch64-apple-ios"])
      execFileSync(
        "cargo",
        [
          "build",
          "--manifest-path",
          join(rppairingDir, "Cargo.toml"),
          "--target",
          "aarch64-apple-ios",
          "--release",
          "--locked",
          "--target-dir",
          rppairingTargetDir,
        ],
        {
          cwd: repoRoot,
          stdio: "inherit",
          env: {
            ...process.env,
            ...iosCargoTargetEnv("aarch64-apple-ios"),
            IPHONEOS_DEPLOYMENT_TARGET: "16.0",
          },
        },
      )
      const deviceLib = join(rppairingTargetDir, "aarch64-apple-ios/release/libishplus_rppairing.a")
      const deviceFw = buildStaticFrameworkBundle({
        outputDir: join(simTemp, "device"),
        frameworkName: "IshPlusRPPairing",
        bundleId: "moe.remon.deskfleet.plus.IshPlusRPPairing",
        staticLibPath: deviceLib,
        headerSourcePath: headerSrc,
        headerFileName: "ishplus_rppairing.h",
        platform: "iPhoneOS",
      })
      frameworkArgs.push("-framework", deviceFw)
    }

    if (includeSim) {
      const simObj = join(simTemp, "simulator.o")
      const simLib = join(simTemp, "libishplus_rppairing.a")

      execFileSync(
        "xcrun",
        [
          "--sdk",
          "iphonesimulator",
          "clang",
          "-c",
          "-target",
          "arm64-apple-ios16.0-simulator",
          join(rppairingDir, "simulator.c"),
          "-o",
          simObj,
        ],
        { cwd: repoRoot, stdio: "inherit" },
      )
      execFileSync("ar", ["rcs", simLib, simObj], { cwd: repoRoot, stdio: "inherit" })

      const simFw = buildStaticFrameworkBundle({
        outputDir: join(simTemp, "simulator"),
        frameworkName: "IshPlusRPPairing",
        bundleId: "moe.remon.deskfleet.plus.IshPlusRPPairing",
        staticLibPath: simLib,
        headerSourcePath: headerSrc,
        headerFileName: "ishplus_rppairing.h",
        platform: "iPhoneSimulator",
      })
      frameworkArgs.push("-framework", simFw)
    }

    execFileSync(
      "xcodebuild",
      [
        "-create-xcframework",
        ...frameworkArgs,
        "-output",
        xcframeworkDir,
      ],
      { cwd: repoRoot, stdio: "inherit" },
    )
    return xcframeworkDir
  } finally {
    rmSync(simTemp, { recursive: true, force: true })
  }
}

export function buildViewerXcframework(
  repoRoot: string,
  frameworksDir: string,
  release: boolean,
  targets: readonly IosViewerTarget[] = ALL_IOS_VIEWER_TARGETS,
): string {
  const profile = release ? "release" : "debug"
  ensureRustTargetsInstalled(repoRoot, targets)

  for (const target of targets) {
    execFileSync(
      "cargo",
      [
        "build",
        "-p",
        "deskfleet-desktop-viewer",
        "--lib",
        "--target",
        target,
        "--locked",
        ...(release ? ["--release"] : []),
      ],
      {
        cwd: repoRoot,
        stdio: "inherit",
        env: {
          ...process.env,
          ...iosCargoTargetEnv(target),
          IPHONEOS_DEPLOYMENT_TARGET: "16.0",
          ...(release
            ? {
                CARGO_PROFILE_RELEASE_DEBUG: "line-tables-only",
                CARGO_PROFILE_RELEASE_STRIP: "none",
              }
            : {}),
        },
      },
    )
  }

  const xcframeworkDir = join(frameworksDir, "DeskfleetDesktopViewerFFI.xcframework")
  mkdirSync(frameworksDir, { recursive: true })
  rmSync(xcframeworkDir, { recursive: true, force: true })

  const libraries = targets.flatMap(target => [
    "-library",
    join(repoRoot, "target", target, profile, "libdeskfleet_desktop_viewer.a"),
  ])

  execFileSync("xcodebuild", ["-create-xcframework", ...libraries, "-output", xcframeworkDir], {
    cwd: repoRoot,
    stdio: "inherit",
  })

  return xcframeworkDir
}

if (import.meta.main) {
  if (process.env.CAPACITOR_PLATFORM_NAME && process.env.CAPACITOR_PLATFORM_NAME !== "ios") {
    process.exit(0)
  }

  const repoRoot = resolve(import.meta.dirname, "..")
  const release = process.argv.includes("--release") || process.env.DESKFLEET_IOS_RELEASE === "1"
  const frameworksDir = join(repoRoot, "packages/capacitor-bridge/ios/Frameworks")
  const cacheDir = process.env.DESKFLEET_IOS_CACHE_DIR || join(repoRoot, "target/ios-arm64emu-cache")

  purgeForbiddenStagedArtifacts(frameworksDir)

  const targets = iosViewerTargets(process.env, process.argv.slice(2))
  const viewerXcframework = buildViewerXcframework(repoRoot, frameworksDir, release, targets)
  console.log(`Staged ${viewerXcframework} (${targets.join(", ")})`)

  const rppairingXcframework = buildRppairingXcframework(repoRoot, frameworksDir, targets)
  console.log(`Staged ${rppairingXcframework} (${targets.join(", ")})`)

  const arm64EmuTarball = await downloadCachedArtifact(ARM64EMU_SOURCE_SPEC, cacheDir)
  const arm64EmuXcframework = buildArm64EmuXcframework(repoRoot, arm64EmuTarball, frameworksDir, targets)
  console.log(`Staged ${arm64EmuXcframework} (${targets.join(", ")})`)

  const stikJitZip = await downloadCachedArtifact(STIKJIT_SPEC, cacheDir)
  const stikJitXcframework = stageStikJitFramework(stikJitZip, frameworksDir)
  console.log(`Staged ${stikJitXcframework}`)
}
