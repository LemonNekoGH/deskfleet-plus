// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Shared build-time helpers for the unified Android + iOS `unkernel-v8` Rust runtime:
// pinned MIT unkernel JS SDK extraction, retry-enabled downloads, and prebuilt rusty_v8 archives.
import { execFileSync } from "node:child_process"
import { createHash } from "node:crypto"
import {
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
import { dirname, join } from "node:path"
import { Script } from "node:vm"

export const RUSTY_V8_TAG = "v152.2.0"
export const RUSTY_V8_VERSION = "152.2.0"
export const RUSTY_V8_REPO_URL = "https://github.com/denoland/rusty_v8.git"

export interface BinaryArtifactSpec {
  readonly name: string
  readonly version: string
  readonly filename: string
  readonly url: string
  readonly sha256: string
}

/**
 * Pinned pithings/unkernel npm tarball from which only the MIT-licensed JS host SDK
 * (`package/dist/_chunks/core.mjs`) is extracted at build time. The GPL-2.0-only
 * `unkernel.wasm` kernel is NEVER staged into the Android APK or iOS IPA; devices
 * download it directly from pithings/unkernel releases on first setup.
 */
export const UNKERNEL_PACKAGE_SPEC: BinaryArtifactSpec = {
  name: "unkernel npm package (MIT JS SDK)",
  version: "0.3.0-261208-e33fa0c",
  filename: "unkernel-0.3.0-261208-e33fa0c.tgz",
  url: "https://registry.npmjs.org/unkernel/-/unkernel-0.3.0-261208-e33fa0c.tgz",
  sha256: "0b150f2c66cba963174b7a90ff82a08b4a1e536b022313e19a893f5f78a24926",
}

export const UNKERNEL_CORE_MJS_SHA256 =
  "0bc429d2c4170ed77f3eacac3e0dd378ad47b23b6ab28973e69426e4a079ef75"

export const ANDROID_V8_ARCHIVE_FILENAME = `rusty_v8-${RUSTY_V8_VERSION}-android-arm64.tar.gz`
export const ANDROID_V8_RELEASE_TAG = `android-v8-${RUSTY_V8_VERSION}`
export const ANDROID_V8_ARCHIVE_DEFAULT_URL =
  `https://github.com/LemonNekoGH/deskfleet-plus/releases/download/${ANDROID_V8_RELEASE_TAG}/${ANDROID_V8_ARCHIVE_FILENAME}`

export const TXM_V8_ARCHIVE_FILENAME = `rusty_v8-${RUSTY_V8_VERSION}-ios-txm-arm64.tar.gz`
export const TXM_V8_RELEASE_TAG = `ios-v8-txm-${RUSTY_V8_VERSION}`
export const TXM_V8_ARCHIVE_DEFAULT_URL =
  `https://github.com/LemonNekoGH/deskfleet-plus/releases/download/${TXM_V8_RELEASE_TAG}/${TXM_V8_ARCHIVE_FILENAME}`

export function sha256Buffer(data: Buffer): string {
  return createHash("sha256").update(data).digest("hex")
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

export async function fetchWithRetry(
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
    const digest = sha256Buffer(payload)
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
    const actualSha = sha256Buffer(rawBytes)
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

export function packageRustyV8Archive(params: {
  readonly libraryPath: string
  readonly bindingPath: string
  readonly argsGnPath?: string
  readonly outputDir: string
  readonly archiveFilename: string
}): { readonly archivePath: string; readonly sha256: string } {
  const { libraryPath, bindingPath, argsGnPath, outputDir, archiveFilename } = params
  if (!existsSync(libraryPath)) {
    throw new Error(`Missing built librusty_v8.a at ${libraryPath}`)
  }
  if (!existsSync(bindingPath)) {
    throw new Error(`Missing generated src_binding.rs at ${bindingPath}`)
  }

  mkdirSync(outputDir, { recursive: true })
  const stageDir = join(outputDir, "stage")
  rmSync(stageDir, { recursive: true, force: true })
  mkdirSync(stageDir, { recursive: true })

  try {
    copyFileSync(libraryPath, join(stageDir, "librusty_v8.a"))
    copyFileSync(bindingPath, join(stageDir, "src_binding.rs"))
    const files = ["librusty_v8.a", "src_binding.rs"]
    if (argsGnPath && existsSync(argsGnPath)) {
      copyFileSync(argsGnPath, join(stageDir, "args.gn"))
      files.push("args.gn")
    }

    const archivePath = join(outputDir, archiveFilename)
    rmSync(archivePath, { force: true })
    execFileSync("tar", ["-czf", archivePath, "-C", stageDir, ...files], {
      cwd: outputDir,
      stdio: "inherit",
    })

    const sha256 = sha256Buffer(readFileSync(archivePath))
    writeFileSync(`${archivePath}.sha256`, `${sha256}  ${archiveFilename}\n`, "utf8")
    return { archivePath, sha256 }
  } finally {
    rmSync(stageDir, { recursive: true, force: true })
  }
}

export function resolveRustyV8ArchiveEnv(options: {
  readonly cacheArchivePath: string
  readonly missingMessage: string
  readonly env?: NodeJS.ProcessEnv
}): { readonly archivePath: string; readonly bindingPath?: string } {
  const env = options.env ?? process.env
  const candidates = [env.RUSTY_V8_ARCHIVE?.trim(), options.cacheArchivePath].filter(
    (p): p is string => Boolean(p),
  )
  const archivePath = candidates.find(p => existsSync(p))
  if (!archivePath) {
    throw new Error(options.missingMessage)
  }
  const bindingCandidates = [
    env.RUSTY_V8_SRC_BINDING_PATH?.trim(),
    join(dirname(archivePath), "src_binding.rs"),
    join(dirname(dirname(archivePath)), "src_binding.rs"),
  ].filter((p): p is string => Boolean(p))
  const bindingPath = bindingCandidates.find(p => existsSync(p))
  return bindingPath ? { archivePath, bindingPath } : { archivePath }
}

export async function ensurePrebuiltRustyV8Archive(options: {
  readonly extractDir: string
  readonly cacheDir: string
  readonly archiveFilename: string
  readonly defaultUrl: string
  readonly urlEnvKey: string
  readonly sha256EnvKey: string
  readonly label: string
  readonly missingMessage: string
  readonly buildHint: string
  readonly env?: NodeJS.ProcessEnv
  readonly fetcher?: typeof fetch
}): Promise<{ readonly archivePath: string; readonly bindingPath?: string }> {
  const env = options.env ?? process.env
  const fetcher = options.fetcher ?? fetch
  const cacheArchivePath = join(options.extractDir, "librusty_v8.a")

  try {
    return resolveRustyV8ArchiveEnv({
      cacheArchivePath,
      missingMessage: options.missingMessage,
      env,
    })
  } catch {
    // Fall through to remote download from GitHub Releases.
  }

  const url = env[options.urlEnvKey]?.trim() || options.defaultUrl
  const expectedSha = env[options.sha256EnvKey]?.trim() || ""
  mkdirSync(options.cacheDir, { recursive: true })
  const tarballPath = join(options.cacheDir, options.archiveFilename)

  let needDownload = true
  if (existsSync(tarballPath)) {
    if (!expectedSha || (await sha256File(tarballPath)) === expectedSha) {
      needDownload = false
    } else {
      rmSync(tarballPath, { force: true })
    }
  }

  if (needDownload) {
    console.log(`Downloading prebuilt ${options.label} archive from ${url}...`)
    const response = await fetchWithRetry(url, fetcher)
    if (!response.ok) {
      throw new Error(
        `Failed to download ${options.label} archive (${url}): HTTP ${response.status}. ${options.buildHint}`,
      )
    }
    const payload = Buffer.from(await response.arrayBuffer())
    if (expectedSha) {
      const actualSha = sha256Buffer(payload)
      if (actualSha !== expectedSha) {
        throw new Error(
          `SHA-256 mismatch for ${options.archiveFilename}: expected ${expectedSha}, got ${actualSha}`,
        )
      }
    }
    const partPath = `${tarballPath}.part`
    writeFileSync(partPath, payload)
    renameSync(partPath, tarballPath)
  }

  mkdirSync(options.extractDir, { recursive: true })
  execFileSync("tar", ["-xzf", tarballPath, "-C", options.extractDir], { stdio: "inherit" })
  return resolveRustyV8ArchiveEnv({
    cacheArchivePath,
    missingMessage: options.missingMessage,
    env,
  })
}
