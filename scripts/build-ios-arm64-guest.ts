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

export const DEFAULT_GUEST_IMAGE_MIB = 3072
export const ARM64_KERNEL_IMAGE_MAGIC = 0x644d5241 // "ARM\x64" at offset 0x38
export const GUEST_BASE_IMAGE = "debian:trixie-slim"

export function nodeArm64DownloadUrl(nodeVersion: string = process.version): string {
  const normalized = nodeVersion.startsWith("v") ? nodeVersion : `v${nodeVersion}`
  return `https://nodejs.org/dist/${normalized}/node-${normalized}-linux-arm64.tar.xz`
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

/**
 * Builds the static Debian 13 (trixie) ARM64 OS base image (kernel, initrd, virtio drivers,
 * hvc0 exec agent, and official Node.js runtime for ACP agents). `deskfleet-daemon`
 * itself is fetched directly from upstream `yet-another-ai/deskfleet` releases at runtime.
 */
export function buildGuestRootfsDockerfile(): string {
  return [
    `FROM --platform=linux/arm64 ${GUEST_BASE_IMAGE} AS rootfs`,
    "ENV DEBIAN_FRONTEND=noninteractive",
    "RUN apt-get update \\",
    "  && apt-get install -y --no-install-recommends \\",
    "    systemd systemd-sysv dbus udev \\",
    "    linux-image-arm64 initramfs-tools kmod \\",
    "    ca-certificates curl git iproute2 openssh-client bash coreutils procps tar gzip xz-utils \\",
    "  && printf 'virtio_mmio\\nvirtio_blk\\nvirtio_net\\nvirtio_console\\n9p\\n9pnet\\n9pnet_virtio\\next4\\n' >> /etc/initramfs-tools/modules \\",
    "  && update-initramfs -u -k all \\",
    "  && ln -sf \"$(ls /boot/vmlinuz-* | sort -V | tail -n 1)\" /boot/vmlinuz \\",
    "  && ln -sf \"$(ls /boot/initrd.img-* | sort -V | tail -n 1)\" /boot/initrd.img \\",
    "  && dpkg-query -W -f='${binary:Package}\\t${Version}\\t${source:Package}\\t${source:Version}\\n' > /etc/deskfleet-packages.tsv \\",
    "  && apt-get clean \\",
    "  && rm -rf /var/lib/apt/lists/* /var/cache/apt/archives/* /usr/share/doc/* /usr/share/man/* /usr/share/info/*",
    "COPY node-runtime/ /usr/local/",
    "COPY deskfleet-exec-agent.sh /usr/local/bin/deskfleet-exec-agent.sh",
    "COPY deskfleet-exec-agent.service /etc/systemd/system/deskfleet-exec-agent.service",
    "RUN mkdir -p /opt/deskfleet /var/lib/deskfleet /root/workspace /root/.local/bin /etc/systemd/network \\",
    "  && chmod 0755 /usr/local/bin/deskfleet-exec-agent.sh /usr/local/bin/node \\",
    "  && chmod 0644 /etc/systemd/system/deskfleet-exec-agent.service \\",
    "  && ln -sf ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \\",
    "  && ln -sf ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx \\",
    "  && printf 'deskfleet-ios\\n' > /etc/hostname \\",
    "  && printf '/dev/vda / ext4 defaults,noatime 0 1\\n' > /etc/fstab \\",
    "  && printf '[Match]\\nName=en* eth*\\n\\n[Network]\\nDHCP=yes\\n' > /etc/systemd/network/20-virtio.network \\",
    "  && mkdir -p /etc/systemd/system/multi-user.target.wants /etc/systemd/system/network-online.target.wants \\",
    "  && ln -sf /dev/null /etc/systemd/system/serial-getty@hvc0.service \\",
    "  && ln -sf /etc/systemd/system/deskfleet-exec-agent.service /etc/systemd/system/multi-user.target.wants/deskfleet-exec-agent.service \\",
    "  && ln -sf /usr/lib/systemd/system/systemd-networkd.service /etc/systemd/system/multi-user.target.wants/systemd-networkd.service",
    "",
    "FROM scratch AS export",
    "COPY --from=rootfs / /",
    "",
  ].join("\n")
}

export function formatPackagesManifest(dpkgTsv: string): string {
  const header = [
    "# DeskFleet Plus iOS ARM64 Guest OS Base Image — Package Manifest",
    "#",
    "# Unofficial custom Linux VM image derived from Debian 13 (trixie) arm64 packages.",
    "# DeskFleet Plus is not affiliated with or endorsed by the Debian Project.",
    "# Debian is a registered trademark of Software in the Public Interest, Inc.",
    "#",
    "# Corresponding source code for every Debian package listed below is available at:",
    "#   - https://snapshot.debian.org/",
    "#   - https://sources.debian.org/",
    "#   - http://deb.debian.org/debian/pool/",
    "#",
    "# Columns: binary_package<TAB>binary_version<TAB>source_package<TAB>source_version",
  ].join("\n")
  const body = dpkgTsv.trim()
  return body ? `${header}\n${body}\n` : `${header}\n`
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

async function stageNodeArm64Runtime(destDir: string, nodeVersion: string = process.version): Promise<void> {
  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-arm64-node-"))
  try {
    const nodeTar = join(workDir, "node-arm64.tar.xz")
    const nodeUrl = nodeArm64DownloadUrl(nodeVersion)
    console.log(`Downloading ${nodeUrl}`)
    await downloadFile(nodeUrl, nodeTar)
    const nodeExtract = join(workDir, "node-arm64")
    mkdirSync(nodeExtract, { recursive: true })
    execFileSync("tar", ["-xJf", nodeTar, "-C", nodeExtract, "--strip-components=1"], { stdio: "inherit" })

    mkdirSync(join(destDir, "bin"), { recursive: true })
    copyFileSync(join(nodeExtract, "bin/node"), join(destDir, "bin/node"))
    chmodSync(join(destDir, "bin/node"), 0o755)

    const npmSrc = join(nodeExtract, "lib/node_modules/npm")
    if (existsSync(npmSrc)) {
      mkdirSync(join(destDir, "lib/node_modules"), { recursive: true })
      cpSync(npmSrc, join(destDir, "lib/node_modules/npm"), { recursive: true })
    }
  } finally {
    rmSync(workDir, { recursive: true, force: true })
  }
}

export async function buildArm64GuestDiskImage(options: {
  readonly outDir: string
  readonly nodeVersion?: string
  readonly imageMiB?: number
}): Promise<{
  readonly rawImagePath: string
  readonly gzImagePath: string
  readonly kernelGzPath: string
  readonly initrdPath: string
  readonly packagesPath: string
}> {
  const imageMiB = options.imageMiB ?? DEFAULT_GUEST_IMAGE_MIB
  mkdirSync(options.outDir, { recursive: true })

  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-arm64-img-"))
  try {
    const contextDir = join(workDir, "context")
    const nodeRuntimeDir = join(contextDir, "node-runtime")
    const rootfsDir = join(workDir, "rootfs")
    mkdirSync(nodeRuntimeDir, { recursive: true })
    mkdirSync(rootfsDir, { recursive: true })

    await stageNodeArm64Runtime(nodeRuntimeDir, options.nodeVersion)
    writeFileSync(join(contextDir, "deskfleet-exec-agent.sh"), buildExecAgentScript(), "utf8")
    writeFileSync(join(contextDir, "deskfleet-exec-agent.service"), buildExecAgentSystemdUnit(), "utf8")
    writeFileSync(join(contextDir, "Dockerfile"), buildGuestRootfsDockerfile(), "utf8")

    // Fast pre-flight verification of the Node.js arm64 runtime inside Debian trixie
    execFileSync(
      "docker",
      [
        "run",
        "--rm",
        "--platform",
        "linux/arm64",
        "-v",
        `${nodeRuntimeDir}:/usr/local/node-test:ro`,
        GUEST_BASE_IMAGE,
        "sh",
        "-c",
        "/usr/local/node-test/bin/node --version",
      ],
      { stdio: "inherit" },
    )

    // Build and export the complete ARM64 base rootfs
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

    const packagesPath = join(options.outDir, "PACKAGES.txt")
    const rawPackagesTsv = readFileSync(join(rootfsDir, "etc/deskfleet-packages.tsv"), "utf8")
    writeFileSync(packagesPath, formatPackagesManifest(rawPackagesTsv), "utf8")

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

    return { rawImagePath, gzImagePath, kernelGzPath, initrdPath, packagesPath }
  } finally {
    rmSync(workDir, { recursive: true, force: true })
  }
}

if (import.meta.main) {
  const repoRoot = resolve(import.meta.dirname, "..")
  const outDir = resolve(process.argv[2] || join(repoRoot, "dist/ios-guest-arm64"))

  const { rawImagePath, gzImagePath, kernelGzPath, initrdPath, packagesPath } = await buildArm64GuestDiskImage({
    outDir,
  })
  rmSync(rawImagePath, { force: true })

  const sums: string[] = []
  for (const file of [gzImagePath, kernelGzPath, initrdPath, packagesPath]) {
    const digest = await sha256File(file)
    const name = file.split(/[\\/]/).pop()!
    sums.push(`${digest}  ${name}`)
  }
  writeFileSync(join(outDir, "SHA256SUMS.txt"), sums.join("\n") + "\n", "utf8")
  console.log(`Built ARM64 guest base OS artifacts in ${outDir}:\n${sums.join("\n")}`)
}
