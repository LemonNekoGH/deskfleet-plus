# Third-Party Notices (DeskFleet Plus)

`DeskFleet Plus` is licensed under the Apache License, Version 2.0 (see [`LICENSE`](LICENSE)).

Neither the distributed Android APK/AAB nor the distributed iOS IPA bundles any GPL-2.0 or LGPL-3.0 binaries (no `proot`, `libtalloc`, `libandroid-shmem`, Linux kernel, or Debian root filesystem). On first setup, both mobile apps download the pinned guest kernel (`unkernel.wasm`) and read-only Debian 13 `aarch64` userland (`debian.erofs`) directly from upstream `pithings/unkernel` GitHub Releases into the app sandbox with SHA-256 verification, and fetch upstream's standalone `deskfleet-linux-arm64.tar.gz` daemon archive inside the guest.

---

## Shared Mobile Runtime (Android & iOS)

The shared Rust crate (`packages/capacitor-bridge/unkernel-v8/`, packaged as `jniLibs/arm64-v8a/libdeskfleet_unkernel_v8.so` on Android and `UnkernelV8Runtime.xcframework` on iOS) includes only Apache-2.0-compatible third-party components:

### 1. V8 JavaScript & WebAssembly Engine (`rusty_v8`)

- **Upstream**:
  - V8 (`https://v8.dev/`, `BSD-3-Clause`)
  - `rusty_v8` (`v152.2.0`, `https://github.com/denoland/rusty_v8`, `MIT`)
- **Scope**: Compiled into `libdeskfleet_unkernel_v8.so` (Android `arm64-v8a`, standard V8 JIT without patches) and `UnkernelV8Runtime.xcframework` (iOS `arm64`, TXM dual-mapping JIT) to execute the embedded `unkernel` WebAssembly Linux guest.
- **Reproducible builds & modifications**:
  - **Android**: Unmodified upstream `rusty_v8 v152.2.0` compiled with standard JIT via `scripts/build-android-v8.ts` and `.github/workflows/android-v8.yml`.
  - **iOS**: BSD-3-Clause-compatible modifications to V8 for iOS 26+ TXM strict W^X dual-mapping (`RX + vm_remap RW` single `CodeRange` and StikJIT 2.x debugger detach) are published in source form at `packages/capacitor-bridge/unkernel-v8/patches/v8-ios-txm-dual-map.patch`, with reproducible build tooling in `scripts/build-ios-v8-txm.ts` and `.github/workflows/ios-v8-txm.yml`.

```text
Copyright 2014, the V8 project authors. All rights reserved.
Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

    * Redistributions of source code must retain the above copyright
      notice, this list of conditions and the following disclaimer.
    * Redistributions in binary form must reproduce the above
      copyright notice, this list of conditions and the following
      disclaimer in the documentation and/or other materials provided
      with the distribution.
    * Neither the name of Google Inc. nor the names of its
      contributors may be used to endorse or promote products derived
      from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

```text
MIT License — rusty_v8
Copyright (c) 2018-2026 the Deno authors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### 2. `pithings/unkernel` JavaScript Host SDK (MIT) & Runtime-Downloaded Guest Assets (GPL-2.0-only)

- **Upstream**: `https://github.com/pithings/unkernel` (`v0.2.0-261128-df6d726`)
- **Bundled JavaScript Host SDK (`package/dist/_chunks/core.mjs`)**: `MIT` License. Extracted and wrapped into a classic script at build time (`scripts/unkernel-v8-common.ts` + `packages/capacitor-bridge/unkernel-v8/build.rs`) from the pinned npm package `unkernel-0.2.0-261128-df6d726.tgz` (`core.mjs` `SHA-256: 09bb0ae3503da2f85ccd1df7ea1a29ef27552cbaf4ea5762e4fcdbfd3a8dae3a`).
- **Runtime-Downloaded Guest Kernel & Distro (`unkernel.wasm`, `debian.erofs`)**: **Not bundled in the APK or IPA.** Downloaded on-device at runtime directly from `https://github.com/pithings/unkernel/releases/download/v0.2.0-261128-df6d726/` with SHA-256 verification. `unkernel.wasm` (Linux 7.3.4 + BusyBox 1.37.0 compiled to WebAssembly) is licensed under `GPL-2.0-only`; corresponding source code is published upstream at `https://github.com/pithings/unkernel`.

```text
MIT License — unkernel JavaScript SDK
Copyright (c) 2026 Pooya Parsa <pooya@pi0.io>

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### 3. `takanawa` (`takanawa-core` & `takanawa-http`)

- **Upstream**: `https://github.com/yet-another-ai/takanawa` (`0.9`)
- **License**: `Apache-2.0` / `MIT`
- **Scope**: Used inside `packages/capacitor-bridge/unkernel-v8/` for resumable multi-chunk HTTPS downloads and streaming SHA-256 verification of runtime guest assets.

---

## Android

### 1. `scrcpy-server` (`v3.1`)

- **Packaged file**: `assets/scrcpy-server.jar`
- **License**: `Apache-2.0`
- **Copyright**: Genymobile and Romain Vimont (`Genymobile/scrcpy`)
- **Source**: `https://github.com/Genymobile/scrcpy/tree/v3.1`
- **Release binary**: `https://github.com/Genymobile/scrcpy/releases/download/v3.1/scrcpy-server-v3.1`
- **Modifications**: Unmodified.

---

## iOS

### 1. StikJIT

- **Upstream**: `https://github.com/StikDebug/StikJIT` (`v1.9.0`)
- **License**: Mozilla Public License, Version 2.0 (`MPL-2.0`)
- **Scope**: Embedded unmodified as `StikJIT.xcframework` inside `DeskFleetJITHelper.appex` for on-device JIT activation.
- **License text**: `https://www.mozilla.org/en-US/MPL/2.0/`

### 2. `rppairing` (On-Device RemotePairing) & `idevice`

- **Upstream**:
  - `packages/capacitor-bridge/ios/rppairing/` (`MIT`)
  - `idevice` (`https://github.com/jkcoxson/idevice`, `MIT`)
  - `tokio` (`https://github.com/tokio-rs/tokio`, `MIT`)
- **License**: `MIT`
- **Scope**: Compiled into `IshPlusRPPairing.xcframework` for iOS 27+ on-device RemotePairing and CoreDevice screen/HID/pasteboard streaming.
