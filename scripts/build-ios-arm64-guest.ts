import { execFileSync } from "node:child_process"
import { createHash } from "node:crypto"
import {
  chmodSync,
  copyFileSync,
  cpSync,
  createReadStream,
  createWriteStream,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { pipeline } from "node:stream/promises"
import { createGzip, gunzipSync } from "node:zlib"

export const ARM64_RUST_TARGET = "aarch64-unknown-linux-gnu"
export const DEFAULT_GUEST_IMAGE_MIB = 3072
export const ARM64_KERNEL_IMAGE_MAGIC = 0x644d5241 // "ARM\x64" at offset 0x38

export function nodeArm64DownloadUrl(nodeVersion: string = process.version): string {
  const normalized = nodeVersion.startsWith("v") ? nodeVersion : `v${nodeVersion}`
  return `https://nodejs.org/dist/${normalized}/node-${normalized}-linux-arm64.tar.xz`
}

export function buildDaemonWrapperScript(): string {
  return [
    "#!/bin/sh",
    'DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"',
    'exec "$DIR/node" "$DIR/daemon.cjs" "$@"',
    "",
  ].join("\n")
}

export function buildNodeWrapperScript(): string {
  return [
    "#!/bin/sh",
    'exec /opt/deskfleet/node "$@"',
    "",
  ].join("\n")
}

export function buildNpmWrapperScript(): string {
  return [
    "#!/bin/sh",
    'exec /usr/local/bin/node /opt/deskfleet/lib/node_modules/npm/bin/npm-cli.js "$@"',
    "",
  ].join("\n")
}

export function buildNpxWrapperScript(): string {
  return [
    "#!/bin/sh",
    'exec /usr/local/bin/node /opt/deskfleet/lib/node_modules/npm/bin/npx-cli.js "$@"',
    "",
  ].join("\n")
}

export function buildExecAgentScript(): string {
  return [
    "#!/bin/sh",
    "set -u",
    'DEV="/dev/hvc0"',
    "while true; do",
    '  if exec 3<>"$DEV"; then',
    "    stty raw -echo -icrnl -onlcr clocal -hupcl <&3 2>/dev/null || true",
    "    printf '\\n' >&3 2>/dev/null || true",
    "    while IFS=' ' read -r req_id req_len <&3; do",
    '      [ -z "$req_id" ] && continue',
    '      case "$req_len" in',
    "        ''|*[!0-9]*) continue ;;",
    "      esac",
    '      cmd_file="/tmp/df-cmd-${req_id}.sh"',
    '      out_file="/tmp/df-out-${req_id}.txt"',
    '      if [ "$req_len" -gt 0 ]; then',
    '        dd bs="$req_len" count=1 iflag=fullblock of="$cmd_file" <&3 2>/dev/null || true',
    "      else",
    '        : >"$cmd_file"',
    "      fi",
    '      sh "$cmd_file" >"$out_file" 2>&1',
    "      rc=$?",
    '      out_len=$(wc -c <"$out_file" | tr -d \' \')',
    '      printf \'\\n%s %s %s\\n\' "$req_id" "$rc" "$out_len" >&3 2>/dev/null || break',
    '      cat "$out_file" >&3 2>/dev/null || break',
    '      rm -f "$cmd_file" "$out_file"',
    "    done",
    "    exec 3>&- 2>/dev/null || true",
    "  fi",
    "  sleep 0.2",
    "done",
    "",
  ].join("\n")
}

export function buildExecAgentSystemdUnit(): string {
  return [
    "[Unit]",
    "Description=DeskFleet Virtio-Console Framed Exec Agent",
    "After=local-fs.target network-online.target",
    "",
    "[Service]",
    "ExecStart=/usr/local/bin/deskfleet-exec-agent.sh",
    "KillMode=process",
    "Restart=always",
    "RestartSec=1",
    "",
    "[Install]",
    "WantedBy=multi-user.target",
    "",
  ].join("\n")
}

export function buildGuestRootfsDockerfile(version: string): string {
  return [
    "FROM --platform=linux/arm64 ubuntu:24.04 AS rootfs",
    "ENV DEBIAN_FRONTEND=noninteractive",
    "RUN apt-get update \\",
    "  && apt-get install -y --no-install-recommends \\",
    "    systemd systemd-sysv dbus udev \\",
    "    linux-image-virtual initramfs-tools \\",
    "    ca-certificates curl git iproute2 openssh-client bash coreutils \\",
    "  && printf 'virtio_mmio\\nvirtio_blk\\nvirtio_net\\nvirtio_console\\n9p\\n9pnet\\n9pnet_virtio\\next4\\n' >> /etc/initramfs-tools/modules \\",
    "  && update-initramfs -u -k all \\",
    "  && ln -sf \"$(ls /boot/vmlinuz-* | sort -V | tail -n 1)\" /boot/vmlinuz \\",
    "  && ln -sf \"$(ls /boot/initrd.img-* | sort -V | tail -n 1)\" /boot/initrd.img \\",
    "  && apt-get clean \\",
    "  && rm -rf /var/lib/apt/lists/* /var/cache/apt/archives/* /usr/share/doc/* /usr/share/man/* /usr/share/info/*",
    "COPY daemon/ /opt/deskfleet/",
    "COPY usr-local-node /usr/local/bin/node",
    "COPY usr-local-npm /usr/local/bin/npm",
    "COPY usr-local-npx /usr/local/bin/npx",
    "COPY deskfleet-exec-agent.sh /usr/local/bin/deskfleet-exec-agent.sh",
    "COPY deskfleet-exec-agent.service /etc/systemd/system/deskfleet-exec-agent.service",
    "RUN mkdir -p /opt/deskfleet /var/lib/deskfleet /root/workspace /root/.local/bin /etc/systemd/network \\",
    "  && chmod 0755 /opt/deskfleet/deskfleet-daemon /opt/deskfleet/node /usr/local/bin/deskfleet-exec-agent.sh /usr/local/bin/node /usr/local/bin/npm /usr/local/bin/npx \\",
    "  && chmod 0644 /opt/deskfleet/daemon.cjs /opt/deskfleet/deskfleet.node /etc/systemd/system/deskfleet-exec-agent.service \\",
    `  && printf '%s' '${version.replace(/'/g, "'\\''")}' > /opt/deskfleet/.version \\`,
    "  && printf 'deskfleet-ios\\n' > /etc/hostname \\",
    "  && printf '/dev/vda / ext4 defaults,noatime 0 1\\n' > /etc/fstab \\",
    "  && printf '[Match]\\nName=en* eth*\\n\\n[Network]\\nDHCP=yes\\n' > /etc/systemd/network/20-virtio.network \\",
    "  && mkdir -p /etc/systemd/system/multi-user.target.wants /etc/systemd/system/network-online.target.wants \\",
    "  && ln -sf /dev/null /etc/systemd/system/serial-getty@hvc0.service \\",
    "  && ln -sf /etc/systemd/system/deskfleet-exec-agent.service /etc/systemd/system/multi-user.target.wants/deskfleet-exec-agent.service \\",
    "  && ln -sf /usr/lib/systemd/system/systemd-networkd.service /etc/systemd/system/multi-user.target.wants/systemd-networkd.service \\",
    "  && ln -sf /usr/lib/systemd/system/systemd-resolved.service /etc/systemd/system/multi-user.target.wants/systemd-resolved.service",
    "",
    "FROM scratch AS export",
    "COPY --from=rootfs / /",
    "",
  ].join("\n")
}

export function findVersionedBootFile(bootDir: string, prefix: string): string {
  const candidates = readdirSync(bootDir)
    .filter(name => name.startsWith(`${prefix}-`))
    .filter(name => {
      const stats = lstatSync(join(bootDir, name))
      return stats.isFile()
    })
    .sort((a, b) => a.localeCompare(b, undefined, { numeric: true }))
  const latest = candidates.at(-1)
  if (!latest) {
    throw new Error(`No ${prefix}-* kernel artifact found in ${bootDir}`)
  }
  return join(bootDir, latest)
}

export function isGzipBuffer(buf: Buffer): boolean {
  return buf.length >= 2 && buf[0] === 0x1f && buf[1] === 0x8b
}

export function assertArm64KernelImage(rawImage: Buffer, sourceLabel: string): void {
  if (rawImage.length < 0x40 || rawImage.readUInt32LE(0x38) !== ARM64_KERNEL_IMAGE_MAGIC) {
    throw new Error(`Expected uncompressed ARM64 Linux kernel Image (magic ARM\\x64) in ${sourceLabel}`)
  }
}

/**
 * Extracts the ARM64 kernel and initrd from an exported rootfs directory for arm64emu direct boot.
 * Ubuntu ARM64 ships gzip-compressed `vmlinuz-*` files; this ensures `deskfleet-arm64-kernel.img.gz`
 * always decompresses to a valid raw ARM64 Linux `Image`.
 */
export async function extractKernelAndInitrd(
  rootfsDir: string,
  outDir: string,
): Promise<{ readonly kernelGzPath: string; readonly initrdPath: string }> {
  const bootDir = join(rootfsDir, "boot")
  const kernelSrc = findVersionedBootFile(bootDir, "vmlinuz")
  const initrdSrc = findVersionedBootFile(bootDir, "initrd.img")

  const kernelGzPath = join(outDir, "deskfleet-arm64-kernel.img.gz")
  const initrdPath = join(outDir, "deskfleet-arm64-initrd.img")
  rmSync(kernelGzPath, { force: true })
  rmSync(initrdPath, { force: true })

  const kernelPayload = readFileSync(kernelSrc)
  if (isGzipBuffer(kernelPayload)) {
    const rawImage = gunzipSync(kernelPayload)
    assertArm64KernelImage(rawImage, kernelSrc)
    copyFileSync(kernelSrc, kernelGzPath)
  } else {
    assertArm64KernelImage(kernelPayload, kernelSrc)
    await pipeline(createReadStream(kernelSrc), createGzip({ level: 6 }), createWriteStream(kernelGzPath))
  }

  copyFileSync(initrdSrc, initrdPath)
  return { kernelGzPath, initrdPath }
}

async function sha256File(filePath: string): Promise<string> {
  return new Promise((resolveHash, rejectHash) => {
    const hash = createHash("sha256")
    const stream = createReadStream(filePath)
    stream.on("data", chunk => hash.update(chunk))
    stream.on("error", rejectHash)
    stream.on("end", () => resolveHash(hash.digest("hex")))
  })
}

async function downloadFile(url: string, destPath: string): Promise<void> {
  const response = await fetch(url)
  if (!response.ok) {
    throw new Error(`Failed to download ${url}: HTTP ${response.status}`)
  }
  const payload = Buffer.from(await response.arrayBuffer())
  writeFileSync(destPath, payload)
}

/**
 * Stages a self-contained arm64 daemon directory containing the official Node.js arm64
 * runtime, esbuild daemon bundle, fork-compiled deskfleet.node addon (with iOS screen capture),
 * and launcher script.
 */
export async function buildArm64DaemonBundle(
  repoRoot: string,
  bundleDir: string,
  nodeVersion: string = process.version,
): Promise<string> {
  rmSync(bundleDir, { recursive: true, force: true })
  mkdirSync(bundleDir, { recursive: true })

  // 1. Ensure Rust aarch64-unknown-linux-gnu target is installed
  const installed = execFileSync("rustup", ["target", "list", "--installed"], {
    cwd: repoRoot,
    encoding: "utf8",
  })
    .split(/\r?\n/)
    .map(line => line.trim())
    .filter(Boolean)
  if (!installed.includes(ARM64_RUST_TARGET)) {
    execFileSync("rustup", ["target", "add", ARM64_RUST_TARGET], {
      cwd: repoRoot,
      stdio: "inherit",
    })
  }

  // 2. Cross-compile crates/node (deskfleet.node) for aarch64-unknown-linux-gnu
  const isNativeArm64Linux = process.platform === "linux" && process.arch === "arm64"
  const crossEnv: NodeJS.ProcessEnv = isNativeArm64Linux
    ? { ...process.env }
    : {
        ...process.env,
        CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER: "aarch64-linux-gnu-gcc",
        CC_aarch64_unknown_linux_gnu: "aarch64-linux-gnu-gcc",
        CXX_aarch64_unknown_linux_gnu: "aarch64-linux-gnu-g++",
        AR_aarch64_unknown_linux_gnu: "aarch64-linux-gnu-ar",
      }
  execFileSync(
    "cargo",
    ["build", "-p", "deskfleet-node", "--release", "--target", ARM64_RUST_TARGET, "--locked"],
    {
      cwd: repoRoot,
      stdio: "inherit",
      env: crossEnv,
    },
  )

  const nativeSo = join(repoRoot, "target", ARM64_RUST_TARGET, "release/libdeskfleet_node.so")
  if (!existsSync(nativeSo)) {
    throw new Error(`Expected compiled native addon at ${nativeSo}`)
  }
  copyFileSync(nativeSo, join(bundleDir, "deskfleet.node"))

  // 3. Bundle apps/daemon/src/main.ts into a single CJS script
  const { build: esbuild } = await import("esbuild")
  await esbuild({
    absWorkingDir: repoRoot,
    entryPoints: ["apps/daemon/src/main.ts"],
    outfile: join(bundleDir, "daemon.cjs"),
    bundle: true,
    platform: "node",
    format: "cjs",
    target: "node24",
    define: {
      "import.meta.dirname": "__dirname",
      "import.meta.url": "__deskfleet_module_url",
    },
    banner: { js: "const __deskfleet_module_url = require('node:url').pathToFileURL(__filename).href;" },
  })

  // 4. Fetch official Node.js linux-arm64 runtime matching the locked Node version
  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-arm64-node-"))
  try {
    const nodeTar = join(workDir, "node-arm64.tar.xz")
    const nodeUrl = nodeArm64DownloadUrl(nodeVersion)
    console.log(`Downloading ${nodeUrl}`)
    await downloadFile(nodeUrl, nodeTar)
    const nodeExtract = join(workDir, "node-arm64")
    mkdirSync(nodeExtract, { recursive: true })
    execFileSync("tar", ["-xJf", nodeTar, "-C", nodeExtract, "--strip-components=1"], { stdio: "inherit" })

    const nodeBin = join(bundleDir, "node")
    copyFileSync(join(nodeExtract, "bin/node"), nodeBin)
    chmodSync(nodeBin, 0o755)

    const npmSrc = join(nodeExtract, "lib/node_modules/npm")
    if (existsSync(npmSrc)) {
      const npmDest = join(bundleDir, "lib/node_modules/npm")
      mkdirSync(join(bundleDir, "lib/node_modules"), { recursive: true })
      cpSync(npmSrc, npmDest, { recursive: true })
    }
  } finally {
    rmSync(workDir, { recursive: true, force: true })
  }

  const wrapperPath = join(bundleDir, "deskfleet-daemon")
  writeFileSync(wrapperPath, buildDaemonWrapperScript(), "utf8")
  chmodSync(wrapperPath, 0o755)
  return bundleDir
}

export async function buildArm64GuestDiskImage(options: {
  readonly daemonBundleDir: string
  readonly outDir: string
  readonly version: string
  readonly imageMiB?: number
}): Promise<{
  readonly rawImagePath: string
  readonly gzImagePath: string
  readonly kernelGzPath: string
  readonly initrdPath: string
}> {
  const imageMiB = options.imageMiB ?? DEFAULT_GUEST_IMAGE_MIB
  mkdirSync(options.outDir, { recursive: true })

  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-arm64-img-"))
  try {
    const contextDir = join(workDir, "context")
    const contextDaemonDir = join(contextDir, "daemon")
    const rootfsDir = join(workDir, "rootfs")
    mkdirSync(contextDaemonDir, { recursive: true })
    mkdirSync(rootfsDir, { recursive: true })

    for (const file of ["deskfleet-daemon", "node", "daemon.cjs", "deskfleet.node"]) {
      copyFileSync(join(options.daemonBundleDir, file), join(contextDaemonDir, file))
    }
    const libSrc = join(options.daemonBundleDir, "lib")
    if (existsSync(libSrc)) {
      cpSync(libSrc, join(contextDaemonDir, "lib"), { recursive: true })
    }
    chmodSync(join(contextDaemonDir, "deskfleet-daemon"), 0o755)
    chmodSync(join(contextDaemonDir, "node"), 0o755)
    writeFileSync(join(contextDir, "usr-local-node"), buildNodeWrapperScript(), "utf8")
    writeFileSync(join(contextDir, "usr-local-npm"), buildNpmWrapperScript(), "utf8")
    writeFileSync(join(contextDir, "usr-local-npx"), buildNpxWrapperScript(), "utf8")
    writeFileSync(join(contextDir, "deskfleet-exec-agent.sh"), buildExecAgentScript(), "utf8")
    writeFileSync(join(contextDir, "deskfleet-exec-agent.service"), buildExecAgentSystemdUnit(), "utf8")
    writeFileSync(join(contextDir, "Dockerfile"), buildGuestRootfsDockerfile(options.version), "utf8")

    // Fast pre-flight verification of the arm64 daemon bundle inside ubuntu:24.04 before
    // building the full kernel + initramfs rootfs image.
    const smokeScript = [
      "set -eu",
      "echo '--- node --version ---'",
      "/opt/deskfleet/node --version",
      "echo '--- ldd deskfleet.node ---'",
      "ldd /opt/deskfleet/deskfleet.node",
      "echo '--- smoke test deskfleet-daemon --info ---'",
      "info_json=$(HOME=/tmp XDG_CONFIG_HOME=/tmp XDG_DATA_HOME=/tmp /opt/deskfleet/deskfleet-daemon --info)",
      'echo "ARM64 daemon OK: $info_json"',
      'echo "$info_json" | grep -q \'"native"\'',
    ].join("\n")
    execFileSync(
      "docker",
      [
        "run",
        "--rm",
        "--platform",
        "linux/arm64",
        "-v",
        `${contextDaemonDir}:/opt/deskfleet:ro`,
        "ubuntu:24.04",
        "sh",
        "-c",
        smokeScript,
      ],
      { stdio: "inherit" },
    )

    // Build and export the complete ARM64 rootfs
    const buildxArgs = [
      "buildx",
      "build",
      "--platform",
      "linux/arm64",
      "--target",
      "export",
      "--progress=plain",
    ]
    if (process.env.GITHUB_ACTIONS === "true") {
      buildxArgs.push(
        "--cache-from",
        "type=gha,scope=ios-guest-arm64",
        "--cache-to",
        "type=gha,mode=max,scope=ios-guest-arm64",
      )
    }
    buildxArgs.push("--output", `type=local,dest=${rootfsDir}`, contextDir)
    execFileSync("docker", buildxArgs, { stdio: "inherit" })

    // Populate /etc/hosts and /etc/resolv.conf outside Docker (Docker mounts /etc/hosts read-only during RUN)
    rmSync(join(rootfsDir, ".dockerenv"), { force: true })
    rmSync(join(rootfsDir, "etc/hosts"), { force: true })
    writeFileSync(join(rootfsDir, "etc/hosts"), "127.0.0.1 localhost deskfleet-ios\n::1 localhost\n", "utf8")
    rmSync(join(rootfsDir, "etc/resolv.conf"), { force: true })
    writeFileSync(
      join(rootfsDir, "etc/resolv.conf"),
      "nameserver 10.0.2.3\nnameserver 1.1.1.1\nnameserver 8.8.8.8\n",
      "utf8",
    )
    for (const dir of ["dev", "proc", "sys", "tmp", "run"]) {
      mkdirSync(join(rootfsDir, dir), { recursive: true })
    }
    chmodSync(join(rootfsDir, "tmp"), 0o1777)

    const { kernelGzPath, initrdPath } = await extractKernelAndInitrd(rootfsDir, options.outDir)

    // Build raw ext4 rootfs image in userspace (direct boot via /dev/vda, no MBR needed)
    const rawImagePath = join(options.outDir, "deskfleet-arm64.img")
    rmSync(rawImagePath, { force: true })
    execFileSync("truncate", ["-s", `${imageMiB}M`, rawImagePath], { stdio: "inherit" })
    execFileSync("mke2fs", ["-t", "ext4", "-d", rootfsDir, "-L", "deskfleet-root", "-F", rawImagePath], {
      stdio: "inherit",
    })

    // Compress disk image to deskfleet-arm64.img.gz
    const gzImagePath = join(options.outDir, "deskfleet-arm64.img.gz")
    rmSync(gzImagePath, { force: true })
    await pipeline(createReadStream(rawImagePath), createGzip({ level: 6 }), createWriteStream(gzImagePath))

    return { rawImagePath, gzImagePath, kernelGzPath, initrdPath }
  } finally {
    rmSync(workDir, { recursive: true, force: true })
  }
}

if (import.meta.main) {
  const repoRoot = resolve(import.meta.dirname, "..")
  const outDir = resolve(process.argv[2] || join(repoRoot, "dist/ios-guest-arm64"))
  const pkg = JSON.parse(readFileSync(join(repoRoot, "package.json"), "utf8")) as { version?: string }
  const version = process.env.DESKFLEET_GUEST_VERSION || pkg.version || "0.0.0"

  const daemonBundleDir = join(outDir, "daemon-bundle")
  await buildArm64DaemonBundle(repoRoot, daemonBundleDir)
  const daemonTar = join(outDir, "deskfleet-linux-arm64.tar.gz")
  execFileSync("tar", ["-czf", daemonTar, "-C", daemonBundleDir, "."], { stdio: "inherit" })

  const { rawImagePath, gzImagePath, kernelGzPath, initrdPath } = await buildArm64GuestDiskImage({
    daemonBundleDir,
    outDir,
    version,
  })
  rmSync(rawImagePath, { force: true })
  rmSync(daemonBundleDir, { recursive: true, force: true })

  const sums: string[] = []
  for (const file of [gzImagePath, kernelGzPath, initrdPath, daemonTar]) {
    const digest = await sha256File(file)
    const name = file.split(/[\\/]/).pop()!
    sums.push(`${digest}  ${name}`)
  }
  writeFileSync(join(outDir, "SHA256SUMS.txt"), sums.join("\n") + "\n", "utf8")
  console.log(`Built ARM64 guest artifacts in ${outDir}:\n${sums.join("\n")}`)
}
