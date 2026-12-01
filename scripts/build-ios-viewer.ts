import { execFileSync } from "node:child_process"
import { createHash } from "node:crypto"
import {
  chmodSync,
  copyFileSync,
  createReadStream,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs"
import { tmpdir } from "node:os"
import { dirname, join, resolve } from "node:path"
import { Script } from "node:vm"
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
 * Pinned pithings/unkernel npm tarball from which only the MIT-licensed JS host SDK
 * (`package/dist/_chunks/core.mjs`) is extracted at build time. The GPL-2.0-only
 * `unkernel.wasm` kernel is NEVER staged into the iOS app bundle; devices download it
 * directly from pithings/unkernel releases on first setup.
 */
export const UNKERNEL_PACKAGE_SPEC: BinaryArtifactSpec = {
  name: "unkernel npm package (MIT JS SDK)",
  version: "0.2.0-261128-df6d726",
  filename: "unkernel-0.2.0-261128-df6d726.tgz",
  url: "https://registry.npmjs.org/unkernel/-/unkernel-0.2.0-261128-df6d726.tgz",
  sha256: "0ebeec77c56961336cf2714de33e24566aaf940d55ea3b19fa4b08f642c16dfd",
}

export const UNKERNEL_CORE_MJS_SHA256 = "09bb0ae3503da2f85ccd1df7ea1a29ef27552cbaf4ea5762e4fcdbfd3a8dae3a"

/**
 * Default prebuilt TXM-patched `rusty_v8 v152.2.0` archive URL produced by
 * `.github/workflows/ios-v8-txm.yml` (`scripts/build-ios-v8-txm.ts`).
 */
export const TXM_V8_ARCHIVE_FILENAME = "rusty_v8-152.2.0-ios-txm-arm64.tar.gz"
export const TXM_V8_ARCHIVE_DEFAULT_URL =
  `https://github.com/LemonNekoGH/deskfleet-plus/releases/download/ios-v8-txm-152.2.0/${TXM_V8_ARCHIVE_FILENAME}`

/**
 * Legacy GPL QEMU/iSH+, retired RVVM/arm64emu, and GPL-2.0 guest kernel binaries
 * that must never be present in staged iOS frameworks or bundled into the IPA.
 */
export const FORBIDDEN_STAGED_ARTIFACTS: readonly string[] = [
  "libqemu-aarch64-softmmu.dylib",
  "libqemu-aarch64-softmmu-tci.dylib",
  "Librvvm.xcframework",
  "Arm64emu.xcframework",
  "Guest/unkernel.wasm",
  "Guest/fw_payload.bin",
  "Guest/fw_jump.bin",
  "Guest/Image",
  "Guest/initrd.img",
  "Guest/vmlinuz",
  "Guest/initramfs",
  "Guest/modloop",
  "Guest/support.img",
  "Guest/4k",
  "Guest",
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

async function fetchWithRetry(
  url: string,
  fetcher: typeof fetch = fetch,
  maxAttempts: number = 3,
): Promise<Response> {
  let lastError: unknown
  for (let attempt = 1; attempt <= maxAttempts; attempt++) {
    try {
      const response = await fetcher(url)
      if (response.status >= 500 && attempt < maxAttempts) {
        lastError = new Error(`HTTP ${response.status} from ${url}`)
        continue
      }
      return response
    } catch (error) {
      lastError = error
      if (attempt < maxAttempts) {
        // Retry stale undici keep-alive sockets (UND_ERR_SOCKET) and transient CDN drops.
        await new Promise(resolveTimer => setTimeout(resolveTimer, attempt * 500))
      }
    }
  }
  throw lastError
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
    const response = await fetchWithRetry(spec.url, fetcher)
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
 * Purges retired emulator frameworks and GPL guest kernel artifacts so they can
 * never leak into the staged iOS Frameworks directory or IPA.
 */
export function purgeForbiddenStagedArtifacts(frameworksDir: string): void {
  mkdirSync(frameworksDir, { recursive: true })
  for (const forbidden of FORBIDDEN_STAGED_ARTIFACTS) {
    rmSync(join(frameworksDir, forbidden), { recursive: true, force: true })
  }
}

/**
 * Converts pithings/unkernel's self-contained ESM bundle (`package/dist/_chunks/core.mjs`, MIT)
 * into a classic script assigning `globalThis.UnkernelCore` without requiring an external bundler.
 */
export function wrapUnkernelCoreMjsToClassicScript(esmSource: string): string {
  if (/^\s*import\s+/m.test(esmSource)) {
    throw new Error("Expected self-contained core.mjs without top-level import statements")
  }
  const match = esmSource.match(/\nexport\s*\{([^}]+)\}\s*;?\s*$/)
  if (!match || match.index === undefined) {
    throw new Error("Expected a single trailing `export { ... };` statement in core.mjs")
  }
  const body = esmSource
    .slice(0, match.index)
    .replace(/\bimport\.meta\.url\b/g, '"file:///unkernel-core.js"')
  const fields = match[1]!
    .split(",")
    .map(item => item.trim())
    .filter(Boolean)
    .map(item => {
      const alias = item.match(/^([A-Za-z0-9_$]+)\s+as\s+([A-Za-z0-9_$]+)$/)
      return alias ? `${alias[2]}: ${alias[1]}` : item
    })
  const classic = `// Generated at build time from pithings/unkernel core.mjs (MIT License).\n(() => {\n${body}\nglobalThis.UnkernelCore = { ${fields.join(", ")} };\n})();\n`
  // Validate classic-script syntax with V8 at build time so ESM-only constructs (like import.meta)
  // can never reach the embedded iOS V8 runtime.
  new Script(classic, { filename: "unkernel-core.js" })
  return classic
}

/**
 * Extracts the MIT-licensed `package/dist/_chunks/core.mjs` SDK from the verified
 * `unkernel` npm tarball, verifies its SHA-256, and writes the classic script for
 * embedding into `deskfleet-unkernel-v8`.
 */
export function stageUnkernelCoreJs(
  unkernelTarballPath: string,
  outputPath: string,
  expectedSha256: string = UNKERNEL_CORE_MJS_SHA256,
): string {
  const extractDir = mkdtempSync(join(tmpdir(), "deskfleet-unkernel-core-"))
  try {
    execFileSync(
      "tar",
      ["-xzf", unkernelTarballPath, "-C", extractDir, "package/dist/_chunks/core.mjs"],
      { stdio: "inherit" },
    )
    const extracted = join(extractDir, "package/dist/_chunks/core.mjs")
    if (!existsSync(extracted)) {
      throw new Error(`unkernel archive ${unkernelTarballPath} did not contain package/dist/_chunks/core.mjs`)
    }
    const rawBytes = readFileSync(extracted)
    const actualSha = createHash("sha256").update(rawBytes).digest("hex")
    if (expectedSha256 && actualSha !== expectedSha256) {
      throw new Error(`SHA-256 mismatch for unkernel core.mjs: expected ${expectedSha256}, got ${actualSha}`)
    }
    const wrapped = wrapUnkernelCoreMjsToClassicScript(rawBytes.toString("utf8"))
    mkdirSync(dirname(outputPath), { recursive: true })
    writeFileSync(outputPath, wrapped, "utf8")
    return outputPath
  } finally {
    rmSync(extractDir, { recursive: true, force: true })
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

export function resolveTxmV8ArchiveEnv(
  repoRoot: string,
  env: NodeJS.ProcessEnv = process.env,
): { readonly archivePath: string; readonly bindingPath?: string } {
  const candidates = [
    env.RUSTY_V8_ARCHIVE?.trim(),
    join(repoRoot, "target/ios-unkernel-v8-cache/librusty_v8.a"),
  ].filter((p): p is string => Boolean(p))
  const archivePath = candidates.find(p => existsSync(p))
  if (!archivePath) {
    throw new Error(
      "Missing TXM-patched iOS arm64 librusty_v8.a. Set RUSTY_V8_ARCHIVE (and optionally RUSTY_V8_SRC_BINDING_PATH), " +
      "or publish rusty_v8-152.2.0-ios-txm-arm64.tar.gz via .github/workflows/ios-v8-txm.yml.",
    )
  }
  const bindingCandidates = [
    env.RUSTY_V8_SRC_BINDING_PATH?.trim(),
    join(dirname(archivePath), "src_binding.rs"),
    join(dirname(dirname(archivePath)), "src_binding.rs"),
  ].filter((p): p is string => Boolean(p))
  const bindingPath = bindingCandidates.find(p => existsSync(p))
  return bindingPath ? { archivePath, bindingPath } : { archivePath }
}

/**
 * Ensures the TXM-patched `librusty_v8.a` (and `src_binding.rs`) exists locally:
 * prefers explicit `RUSTY_V8_ARCHIVE` or an existing cache under `target/ios-unkernel-v8-cache/`,
 * and otherwise downloads `rusty_v8-152.2.0-ios-txm-arm64.tar.gz` from GitHub Releases.
 */
export async function ensureTxmV8Archive(
  repoRoot: string,
  cacheDir: string,
  env: NodeJS.ProcessEnv = process.env,
  fetcher: typeof fetch = fetch,
): Promise<{ readonly archivePath: string; readonly bindingPath?: string }> {
  try {
    return resolveTxmV8ArchiveEnv(repoRoot, env)
  } catch {
    // Fall through to remote fetch from the fork's TXM V8 release archive.
  }

  const url = env.DESKFLEET_IOS_V8_ARCHIVE_URL?.trim() || TXM_V8_ARCHIVE_DEFAULT_URL
  const expectedSha = env.DESKFLEET_IOS_V8_ARCHIVE_SHA256?.trim() || ""
  mkdirSync(cacheDir, { recursive: true })
  const tarballPath = join(cacheDir, TXM_V8_ARCHIVE_FILENAME)

  let needDownload = true
  if (existsSync(tarballPath)) {
    if (!expectedSha || (await sha256File(tarballPath)) === expectedSha) {
      needDownload = false
    } else {
      rmSync(tarballPath, { force: true })
    }
  }
  if (needDownload) {
    console.log(`Downloading prebuilt TXM-patched V8 archive from ${url}...`)
    const response = await fetchWithRetry(url, fetcher)
    if (!response.ok) {
      throw new Error(
        `Failed to download TXM V8 archive (${url}): HTTP ${response.status}. ` +
        "Build it with `node scripts/build-ios-v8-txm.ts` (or `.github/workflows/ios-v8-txm.yml`), " +
        "or set RUSTY_V8_ARCHIVE locally.",
      )
    }
    const payload = Buffer.from(await response.arrayBuffer())
    if (expectedSha) {
      const actualSha = createHash("sha256").update(payload).digest("hex")
      if (actualSha !== expectedSha) {
        throw new Error(`SHA-256 mismatch for ${TXM_V8_ARCHIVE_FILENAME}: expected ${expectedSha}, got ${actualSha}`)
      }
    }
    const partPath = `${tarballPath}.part`
    writeFileSync(partPath, payload)
    renameSync(partPath, tarballPath)
  }

  const extractDir = join(repoRoot, "target/ios-unkernel-v8-cache")
  mkdirSync(extractDir, { recursive: true })
  execFileSync("tar", ["-xzf", tarballPath, "-C", extractDir], { stdio: "inherit" })
  return resolveTxmV8ArchiveEnv(repoRoot, env)
}

export function buildUnkernelV8Xcframework(
  repoRoot: string,
  frameworksDir: string,
  targets: readonly IosViewerTarget[] = ALL_IOS_VIEWER_TARGETS,
  options: { readonly coreJsPath?: string } = {},
): string {
  const crateDir = join(repoRoot, "packages/capacitor-bridge/ios/unkernel-v8")
  const targetDir = join(repoRoot, "target/unkernel-v8")
  const xcframeworkDir = join(frameworksDir, "UnkernelV8Runtime.xcframework")
  const includeDevice = targets.includes("aarch64-apple-ios")
  const includeSim = targets.includes("aarch64-apple-ios-sim")
  mkdirSync(frameworksDir, { recursive: true })
  rmSync(xcframeworkDir, { recursive: true, force: true })

  const stagingDir = mkdtempSync(join(tmpdir(), "deskfleet-unkernel-v8-fw-"))
  try {
    const headerSrc = join(crateDir, "include/unkernel_v8_host.h")
    const frameworkArgs: string[] = []

    if (includeDevice) {
      ensureRustTargetsInstalled(repoRoot, ["aarch64-apple-ios"])
      const v8Env = resolveTxmV8ArchiveEnv(repoRoot)
      execFileSync(
        "cargo",
        [
          "build",
          "--manifest-path",
          join(crateDir, "Cargo.toml"),
          "--target",
          "aarch64-apple-ios",
          "--release",
          "--locked",
          "--target-dir",
          targetDir,
        ],
        {
          cwd: repoRoot,
          stdio: "inherit",
          env: {
            ...process.env,
            ...iosCargoTargetEnv("aarch64-apple-ios"),
            IPHONEOS_DEPLOYMENT_TARGET: "16.0",
            RUSTY_V8_ARCHIVE: v8Env.archivePath,
            ...(v8Env.bindingPath ? { RUSTY_V8_SRC_BINDING_PATH: v8Env.bindingPath } : {}),
            ...(options.coreJsPath ? { DESKFLEET_UNKERNEL_CORE_JS: options.coreJsPath } : {}),
          },
        },
      )
      const deviceLib = join(targetDir, "aarch64-apple-ios/release/libdeskfleet_unkernel_v8.a")
      const deviceFw = buildStaticFrameworkBundle({
        outputDir: join(stagingDir, "device"),
        frameworkName: "UnkernelV8Runtime",
        bundleId: "moe.remon.deskfleet.plus.UnkernelV8Runtime",
        staticLibPath: deviceLib,
        headerSourcePath: headerSrc,
        headerFileName: "unkernel_v8_host.h",
        platform: "iPhoneOS",
      })
      frameworkArgs.push("-framework", deviceFw)
    }

    if (includeSim) {
      const simObj = join(stagingDir, "simulator.o")
      const simLib = join(stagingDir, "libdeskfleet_unkernel_v8.a")
      execFileSync(
        "xcrun",
        [
          "--sdk",
          "iphonesimulator",
          "clang",
          "-c",
          "-target",
          "arm64-apple-ios16.0-simulator",
          join(crateDir, "simulator.c"),
          "-o",
          simObj,
        ],
        { cwd: repoRoot, stdio: "inherit" },
      )
      execFileSync("ar", ["rcs", simLib, simObj], { cwd: repoRoot, stdio: "inherit" })
      const simFw = buildStaticFrameworkBundle({
        outputDir: join(stagingDir, "simulator"),
        frameworkName: "UnkernelV8Runtime",
        bundleId: "moe.remon.deskfleet.plus.UnkernelV8Runtime",
        staticLibPath: simLib,
        headerSourcePath: headerSrc,
        headerFileName: "unkernel_v8_host.h",
        platform: "iPhoneSimulator",
      })
      frameworkArgs.push("-framework", simFw)
    }

    execFileSync(
      "xcodebuild",
      ["-create-xcframework", ...frameworkArgs, "-output", xcframeworkDir],
      { cwd: repoRoot, stdio: "inherit" },
    )
    return xcframeworkDir
  } finally {
    rmSync(stagingDir, { recursive: true, force: true })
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
  const cacheDir = process.env.DESKFLEET_IOS_CACHE_DIR || join(repoRoot, "target/ios-unkernel-cache")

  const targets = iosViewerTargets(process.env, process.argv.slice(2))
  purgeForbiddenStagedArtifacts(frameworksDir)

  const viewerXcframework = buildViewerXcframework(repoRoot, frameworksDir, release, targets)
  console.log(`Staged ${viewerXcframework} (${targets.join(", ")})`)

  const rppairingXcframework = buildRppairingXcframework(repoRoot, frameworksDir, targets)
  console.log(`Staged ${rppairingXcframework} (${targets.join(", ")})`)

  let coreJsPath: string | undefined
  if (targets.includes("aarch64-apple-ios")) {
    await ensureTxmV8Archive(repoRoot, cacheDir)
    const unkernelTarball = await downloadCachedArtifact(UNKERNEL_PACKAGE_SPEC, cacheDir)
    coreJsPath = stageUnkernelCoreJs(
      unkernelTarball,
      join(repoRoot, "target/unkernel-v8/unkernel-core.js"),
    )
    console.log(`Generated MIT unkernel SDK bundle at ${coreJsPath}`)
  }

  const unkernelV8Xcframework = buildUnkernelV8Xcframework(repoRoot, frameworksDir, targets, { coreJsPath })
  console.log(`Staged ${unkernelV8Xcframework} (${targets.join(", ")})`)

  const stikJitZip = await downloadCachedArtifact(STIKJIT_SPEC, cacheDir)
  const stikJitXcframework = stageStikJitFramework(stikJitZip, frameworksDir)
  console.log(`Staged ${stikJitXcframework}`)
}
