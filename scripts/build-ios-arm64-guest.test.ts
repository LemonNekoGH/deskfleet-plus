import assert from "node:assert/strict"
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import test from "node:test"
import { gunzipSync, gzipSync } from "node:zlib"
import {
  ARM64_KERNEL_IMAGE_MAGIC,
  buildExecAgentScript,
  buildExecAgentSystemdUnit,
  buildGuestRootfsDockerfile,
  DEFAULT_GUEST_IMAGE_MIB,
  extractKernelAndInitrd,
  formatPackagesManifest,
  GUEST_BASE_IMAGE,
  nodeArm64DownloadUrl,
} from "./build-ios-arm64-guest.ts"

test("nodeArm64DownloadUrl targets official nodejs.org linux-arm64 archive", () => {
  assert.equal(GUEST_BASE_IMAGE, "debian:trixie-slim")
  assert.equal(DEFAULT_GUEST_IMAGE_MIB, 3072)
  assert.equal(
    nodeArm64DownloadUrl("24.22.1"),
    "https://nodejs.org/dist/v24.22.1/node-v24.22.1-linux-arm64.tar.xz",
  )
  assert.equal(
    nodeArm64DownloadUrl("v24.22.1"),
    "https://nodejs.org/dist/v24.22.1/node-v24.22.1-linux-arm64.tar.xz",
  )
})

test("guest rootfs Dockerfile bakes static Debian 13 trixie arm64 base OS, Node.js, package manifest, and hvc0 exec agent", () => {
  const dockerfile = buildGuestRootfsDockerfile()
  assert.match(dockerfile, /FROM --platform=linux\/arm64 debian:trixie-slim AS rootfs/)
  assert.doesNotMatch(dockerfile, /ubuntu/i)
  assert.doesNotMatch(dockerfile, /box64/i)
  assert.doesNotMatch(dockerfile, /extlinux/i)
  assert.doesNotMatch(dockerfile, /COPY daemon\//)
  assert.doesNotMatch(dockerfile, /deskfleet\.node/)
  assert.match(dockerfile, /linux-image-arm64 initramfs-tools kmod/)
  assert.match(dockerfile, /dpkg-query -W .* > \/etc\/deskfleet-packages\.tsv/)
  assert.match(dockerfile, /virtio_mmio\\nvirtio_blk\\nvirtio_net\\nvirtio_console\\n9p\\n9pnet\\n9pnet_virtio\\next4/)
  assert.match(dockerfile, /COPY node-runtime\/ \/usr\/local\//)
  assert.match(dockerfile, /\/usr\/local\/bin\/node/)
  assert.match(dockerfile, /\/usr\/local\/bin\/npm/)
  assert.match(dockerfile, /\/usr\/local\/bin\/npx/)
  assert.match(dockerfile, /\/dev\/vda \/ ext4 defaults,noatime 0 1/)
  assert.match(dockerfile, /20-virtio\.network/)
  assert.match(dockerfile, /serial-getty@hvc0\.service/)
  assert.match(dockerfile, /deskfleet-exec-agent\.service/)

  const manifest = formatPackagesManifest("bash\t5.2.37-2\tbash\t5.2.37-2\n")
  assert.match(manifest, /derived from Debian 13 \(trixie\) arm64 packages/)
  assert.match(manifest, /Software in the Public Interest, Inc\./)
  assert.match(manifest, /https:\/\/snapshot\.debian\.org\//)
  assert.match(manifest, /bash\t5\.2\.37-2\tbash\t5\.2\.37-2\n$/)

  const execScript = buildExecAgentScript()
  assert.match(execScript, /DEV="\/dev\/hvc0"/)
  assert.match(execScript, /iflag=fullblock/)
  assert.match(execScript, /stty raw -echo -icrnl -onlcr clocal -hupcl <&3/)
  assert.match(execScript, /while true; do/)
  assert.doesNotMatch(execScript, /set -e/)
  assert.match(execScript, /printf '\\n%s %s %s\\n'/)

  const execUnit = buildExecAgentSystemdUnit()
  assert.match(execUnit, /Virtio-Console/)
  assert.match(execUnit, /ExecStart=\/usr\/local\/bin\/deskfleet-exec-agent\.sh/)
  assert.match(execUnit, /KillMode=process/)
})

test("extractKernelAndInitrd outputs gzipped raw ARM64 Image and initrd for both compressed and raw vmlinuz", async () => {
  const workDir = mkdtempSync(join(tmpdir(), "deskfleet-arm64-boot-test-"))
  try {
    const rawKernel = Buffer.alloc(128, 0)
    rawKernel.writeUInt32LE(ARM64_KERNEL_IMAGE_MAGIC, 0x38)

    // Case 1: Ubuntu-style gzip-compressed vmlinuz
    const rootfsGz = join(workDir, "rootfs-gz")
    const outGz = join(workDir, "out-gz")
    mkdirSync(join(rootfsGz, "boot"), { recursive: true })
    mkdirSync(outGz, { recursive: true })
    writeFileSync(join(rootfsGz, "boot/vmlinuz-6.8.0-10-generic"), gzipSync(rawKernel))
    writeFileSync(join(rootfsGz, "boot/initrd.img-6.8.0-10-generic"), Buffer.from("INITRD-DATA"))

    const resGz = await extractKernelAndInitrd(rootfsGz, outGz)
    assert.deepEqual(gunzipSync(readFileSync(resGz.kernelGzPath)), rawKernel)
    assert.equal(readFileSync(resGz.initrdPath, "utf8"), "INITRD-DATA")

    // Case 2: Uncompressed ARM64 Image
    const rootfsRaw = join(workDir, "rootfs-raw")
    const outRaw = join(workDir, "out-raw")
    mkdirSync(join(rootfsRaw, "boot"), { recursive: true })
    mkdirSync(outRaw, { recursive: true })
    writeFileSync(join(rootfsRaw, "boot/vmlinuz-6.8.0-11-generic"), rawKernel)
    writeFileSync(join(rootfsRaw, "boot/initrd.img-6.8.0-11-generic"), Buffer.from("INITRD-RAW"))

    const resRaw = await extractKernelAndInitrd(rootfsRaw, outRaw)
    assert.deepEqual(gunzipSync(readFileSync(resRaw.kernelGzPath)), rawKernel)
    assert.equal(readFileSync(resRaw.initrdPath, "utf8"), "INITRD-RAW")
  } finally {
    rmSync(workDir, { recursive: true, force: true })
  }
})
