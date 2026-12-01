// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
import CFNetwork
import Foundation
import UIKit
import UnkernelRuntime
import UnkernelV8Runtime

/// Thin iOS host shell over the shared Rust `UnkernelManager` (`packages/capacitor-bridge/unkernel-v8`).
/// Only iOS-specific concerns live here: StikJIT / Pure JIT activation, silent-audio background
/// keep-alive, Darwin DNS/proxy discovery, and `IosScreenBridgeServer` environment wiring.
internal final class UnkernelDaemonManager {
    private static let appGroupId = "group.moe.remon.deskfleet.plus"
    private static let legacyEnabledPrefKey = "moe.remon.deskfleet.plus.localDaemonEnabled"

    private let onLog: (String) -> Void
    private let onStateChanged: ([String: Any]) -> Void
    private let screenBridgeProvider: () -> IosScreenShareProtocol.ScreenBridgeConfig?
    private let keepAlive = UnkernelBackgroundKeepAlive()
    private let presenterLock = NSLock()
    private var activePresenterProvider: (() -> UIViewController?)?
    private var handle: OpaquePointer?

    init(
        versionName: String,
        fallbackMachineName: String,
        onLog: @escaping (String) -> Void = { _ in },
        onStateChanged: @escaping ([String: Any]) -> Void = { _ in },
        screenBridgeProvider: @escaping () -> IosScreenShareProtocol.ScreenBridgeConfig? = { nil }
    ) {
        self.onLog = onLog
        self.onStateChanged = onStateChanged
        self.screenBridgeProvider = screenBridgeProvider
        self.handle = createRustHandle(versionName: versionName, fallbackMachineName: fallbackMachineName)
    }

    deinit {
        if let handle {
            unkernel_manager_destroy(handle)
            self.handle = nil
        }
    }

    // MARK: - Local daemon lifecycle & bridge operations

    func localDaemonState() -> [String: Any] {
        guard let handle else { return ["enabled": false, "status": "stopped"] }
        return Self.takeJsonDictionary(unkernel_manager_state_json(handle)) ?? ["enabled": false, "status": "stopped"]
    }

    func recentLogs() -> String {
        guard let handle else { return "" }
        return Self.takeString(unkernel_manager_recent_logs(handle)) ?? ""
    }

    func autoStartIfEnabled() {
        guard let handle else { return }
        unkernel_manager_auto_start_if_enabled(handle)
    }

    func setLocalDaemonEnabled(
        _ enabled: Bool,
        presenterProvider: @escaping () -> UIViewController?
    ) -> [String: Any] {
        guard let handle else { return ["enabled": enabled, "status": "stopped"] }
        return withPresenter(presenterProvider) {
            Self.takeJsonDictionary(unkernel_manager_set_enabled(handle, enabled))
                ?? ["enabled": enabled, "status": "stopped"]
        }
    }

    func startLocalDaemon(
        interactive: Bool,
        presenterProvider: @escaping () -> UIViewController?
    ) -> [String: Any] {
        guard let handle else { return ["enabled": false, "status": "stopped"] }
        return withPresenter(presenterProvider) {
            Self.takeJsonDictionary(unkernel_manager_start(handle, interactive))
                ?? ["enabled": false, "status": "stopped"]
        }
    }

    func status() -> [String: Any] {
        guard let handle else { return ["machineName": "iOS", "registrations": []] }
        return Self.takeJsonDictionary(unkernel_manager_status_json(handle))
            ?? ["machineName": "iOS", "registrations": []]
    }

    func prepareEnrollment(
        serverUrl: String,
        teamId: String,
        presenterProvider: @escaping () -> UIViewController?
    ) throws -> [String: Any] {
        guard let handle else { throw Self.makeError(1, "Unkernel manager unavailable") }
        return try withPresenter(presenterProvider) {
            var errBuf = [CChar](repeating: 0, count: 1024)
            let ptr = serverUrl.withCString { sPtr in
                teamId.withCString { tPtr in
                    unkernel_manager_prepare_enrollment(handle, sPtr, tPtr, &errBuf, errBuf.count)
                }
            }
            return try Self.requireJsonDictionary(ptr, errBuf: errBuf)
        }
    }

    func enroll(
        serverUrl: String,
        machineId: String,
        teamId: String,
        token: String,
        originId: String,
        presenterProvider: @escaping () -> UIViewController?
    ) throws -> [String: Any] {
        guard let handle else { throw Self.makeError(1, "Unkernel manager unavailable") }
        return try withPresenter(presenterProvider) {
            var errBuf = [CChar](repeating: 0, count: 1024)
            let ptr = serverUrl.withCString { sPtr in
                machineId.withCString { mPtr in
                    teamId.withCString { tPtr in
                        token.withCString { tokPtr in
                            originId.withCString { oPtr in
                                unkernel_manager_enroll(handle, sPtr, mPtr, tPtr, tokPtr, oPtr, &errBuf, errBuf.count)
                            }
                        }
                    }
                }
            }
            return try Self.requireJsonDictionary(ptr, errBuf: errBuf)
        }
    }

    func settings(args: [String]) throws -> [String: Any] {
        guard let handle else { throw Self.makeError(1, "Unkernel manager unavailable") }
        let argsData = try JSONSerialization.data(withJSONObject: args)
        let argsJson = String(data: argsData, encoding: .utf8) ?? "[]"
        var errBuf = [CChar](repeating: 0, count: 1024)
        let ptr = argsJson.withCString { aPtr in
            unkernel_manager_settings(handle, aPtr, &errBuf, errBuf.count)
        }
        return try Self.requireJsonDictionary(ptr, errBuf: errBuf)
    }

    func refreshCapabilitiesAsync() {
        guard let handle else { return }
        unkernel_manager_refresh_capabilities(handle)
    }

    internal func pairingFileURL() -> URL {
        if let group = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: Self.appGroupId) {
            return group.appendingPathComponent("pairingFile.plist")
        }
        return Self.vmDirectoryURL().appendingPathComponent("pairingFile.plist")
    }

    // MARK: - Rust FFI wiring

    private func createRustHandle(versionName: String, fallbackMachineName: String) -> OpaquePointer? {
        let vmDirPath = Self.vmDirectoryURL().path
        let guestBase = Self.infoString("DeskFleetGuestImageBaseURL")
        let daemonBase = Self.infoString("DeskFleetDaemonReleaseBaseURL")
        let legacyEnabled: Int32 = UserDefaults.standard.object(forKey: Self.legacyEnabledPrefKey) != nil
            ? (UserDefaults.standard.bool(forKey: Self.legacyEnabledPrefKey) ? 1 : 0)
            : -1
        let isIos26OrNewer = ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 26
        let userData = Unmanaged.passUnretained(self).toOpaque()

        var callbacks = unkernel_manager_callbacks_t(
            user_data: userData,
            on_log: { ctx, bytes, len in
                guard let ctx, let bytes, len > 0 else { return }
                let mgr = Unmanaged<UnkernelDaemonManager>.fromOpaque(ctx).takeUnretainedValue()
                let data = Data(bytes: bytes, count: len)
                mgr.onLog(String(decoding: data, as: UTF8.self))
            },
            on_state_changed: { ctx, bytes, len in
                guard let ctx, let bytes, len > 0 else { return }
                let mgr = Unmanaged<UnkernelDaemonManager>.fromOpaque(ctx).takeUnretainedValue()
                let data = Data(bytes: bytes, count: len)
                if let dict = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] {
                    mgr.onStateChanged(dict)
                }
            },
            before_vm_start: { ctx, interactive, errBuf, errLen in
                guard let ctx else { return true }
                let mgr = Unmanaged<UnkernelDaemonManager>.fromOpaque(ctx).takeUnretainedValue()
                do {
                    try mgr.ensureJitAndKeepAlive(interactive: interactive)
                    return true
                } catch {
                    UnkernelDaemonManager.writeCString(error.localizedDescription, to: errBuf, maxLen: errLen)
                    return false
                }
            },
            after_vm_stop: { ctx in
                guard let ctx else { return }
                let mgr = Unmanaged<UnkernelDaemonManager>.fromOpaque(ctx).takeUnretainedValue()
                mgr.keepAlive.stop()
            },
            resolve_host_network: { ctx, outBuf, outLen in
                guard let ctx, let outBuf, outLen > 1 else { return 0 }
                let mgr = Unmanaged<UnkernelDaemonManager>.fromOpaque(ctx).takeUnretainedValue()
                let json = mgr.resolveHostNetworkJson()
                return UnkernelDaemonManager.writeCString(json, to: outBuf, maxLen: outLen)
            },
            extra_daemon_env: { ctx, outBuf, outLen in
                guard let ctx, let outBuf, outLen > 1 else { return 0 }
                let mgr = Unmanaged<UnkernelDaemonManager>.fromOpaque(ctx).takeUnretainedValue()
                let json = mgr.resolveExtraDaemonEnvJson()
                return UnkernelDaemonManager.writeCString(json, to: outBuf, maxLen: outLen)
            },
            local_asset_override: { _, cFilename, outBuf, outLen in
                guard let cFilename, let outBuf, outLen > 1 else { return 0 }
                let filename = String(cString: cFilename)
                let ext = (filename as NSString).pathExtension
                let stem = (filename as NSString).deletingPathExtension
                guard let bundled = Bundle.main.url(forResource: stem, withExtension: ext, subdirectory: "Guest") else {
                    return 0
                }
                return UnkernelDaemonManager.writeCString(bundled.path, to: outBuf, maxLen: outLen)
            },
            has_external_setup: { ctx in
                guard let ctx else { return false }
                let mgr = Unmanaged<UnkernelDaemonManager>.fromOpaque(ctx).takeUnretainedValue()
                let fm = FileManager.default
                if fm.fileExists(atPath: mgr.pairingFileURL().path) {
                    return true
                }
                return fm.fileExists(atPath: UnkernelDaemonManager.vmDirectoryURL().appendingPathComponent("pairingFile.plist").path)
            }
        )

        var errBuf = [CChar](repeating: 0, count: 512)
        return vmDirPath.withCString { dirPtr in
            versionName.withCString { verPtr in
                fallbackMachineName.withCString { namePtr in
                    Self.withOptionalCString(guestBase) { guestPtr in
                        Self.withOptionalCString(daemonBase) { daemonPtr in
                            var cfg = unkernel_manager_config_t(
                                vm_dir: dirPtr,
                                version_name: verPtr,
                                fallback_machine_name: namePtr,
                                physical_memory_bytes: ProcessInfo.processInfo.physicalMemory,
                                enable_trap_handler: true,
                                detach_jit_after_init: isIos26OrNewer,
                                guest_image_base_url: guestPtr,
                                daemon_release_base_url: daemonPtr,
                                initial_enabled_override: legacyEnabled
                            )
                            return unkernel_manager_create(&cfg, &callbacks, &errBuf, errBuf.count)
                        }
                    }
                }
            }
        }
    }

    // MARK: - iOS-specific Pure JIT & host helpers

    private func isJitReadyForColdStart() -> Bool {
        if ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 26 {
            return unkernel_host_is_traced()
        }
        return unkernel_host_check_jit_enabled()
    }

    private func ensureJitAndKeepAlive(interactive: Bool) throws {
        if !isJitReadyForColdStart() {
            try activateJit(interactive: interactive)
        } else {
            onLog("\u{1B}[1;32m✓ Pure JIT is already active.\u{1B}[0m\n")
        }
        keepAlive.start()
    }

    private func activateJit(interactive: Bool) throws {
        let pairingURL = pairingFileURL()
        let needsScript = ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 26
        let hasPairingFile = FileManager.default.fileExists(atPath: pairingURL.path)
        var silentFailureReason: String?

        if hasPairingFile {
            if UnkernelJitSetupViewController.probeLocalDevVpnSync(timeout: 0.8) {
                onLog("\u{1B}[1;36m==> LocalDevVPN detected; activating Pure JIT for embedded Linux VM...\u{1B}[0m\n")
                let helperLock = NSLock()
                var helperFailedMessage: String?
                UnkernelJitHelperLauncher.activateJit(
                    withPairingPath: pairingURL.path,
                    targetPid: getpid(),
                    needsScript: needsScript
                ) { success, errorMessage in
                    guard !success else { return }
                    helperLock.lock()
                    helperFailedMessage = errorMessage ?? "JIT helper failed"
                    helperLock.unlock()
                }
                let deadline = Date().addingTimeInterval(8.0)
                while Date() < deadline {
                    if isJitReadyForColdStart() {
                        onLog("\u{1B}[1;32m✓ Pure JIT activated.\u{1B}[0m\n")
                        return
                    }
                    helperLock.lock()
                    let failure = helperFailedMessage
                    helperLock.unlock()
                    if let failure {
                        onLog("\u{1B}[33m! Silent JIT activation failed: \(failure)\u{1B}[0m\n")
                        silentFailureReason = "Pure JIT activation failed: \(failure)"
                        break
                    }
                    Thread.sleep(forTimeInterval: 0.15)
                }
                if silentFailureReason == nil {
                    silentFailureReason = "Timed out activating Pure JIT automatically."
                }
            } else {
                onLog("  LocalDevVPN (10.7.0.1:62078) not detected.\n")
                silentFailureReason = "LocalDevVPN (10.7.0.1) is not active; unable to activate Pure JIT."
            }
        } else {
            silentFailureReason = "Pairing file is missing; open Local Daemon setup to pair."
        }

        if !interactive {
            let msg = silentFailureReason ?? "Pure JIT is required to run the embedded Linux daemon."
            onLog("\u{1B}[1;31m✗ \(msg)\u{1B}[0m\n")
            throw Self.makeError(9, msg)
        }

        onLog("\u{1B}[1;36m==> Waiting for JIT activation...\u{1B}[0m\n")
        let semaphore = DispatchSemaphore(value: 0)
        var setupResult: Result<Void, Error> = .failure(Self.makeError(10, "Unable to present JIT activation sheet"))
        let presenterProvider = currentPresenterProvider()

        DispatchQueue.main.async {
            guard let presenter = presenterProvider?() else {
                semaphore.signal()
                return
            }
            var top = presenter
            while let next = top.presentedViewController, !next.isBeingDismissed {
                top = next
            }
            let controller = UnkernelJitSetupViewController(
                pairingFileURL: pairingURL,
                autoLaunchVpnOnAppear: hasPairingFile
            ) { result in
                setupResult = result
                semaphore.signal()
            }
            let nav = UINavigationController(rootViewController: controller)
            nav.modalPresentationStyle = .formSheet
            top.present(nav, animated: true)
        }

        semaphore.wait()
        try setupResult.get()
        guard isJitReadyForColdStart() else {
            let msg = "Pure JIT is required to run the embedded Linux daemon"
            onLog("\u{1B}[1;31m✗ \(msg)\u{1B}[0m\n")
            throw Self.makeError(11, msg)
        }
        onLog("\u{1B}[1;32m✓ Pure JIT activated.\u{1B}[0m\n")
    }

    private func resolveHostNetworkJson() -> String {
        var dnsBuf = [CChar](repeating: 0, count: 1024)
        let written = unkernel_host_copy_ipv4_dns_servers(&dnsBuf, dnsBuf.count)
        let dnsServers: [String] = written > 0
            ? String(cString: dnsBuf)
                .split(whereSeparator: \.isNewline)
                .map { String($0).trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
            : []

        var payload: [String: Any] = ["dns": dnsServers]
        if let raw = CFNetworkCopySystemProxySettings()?.takeRetainedValue() as? [String: Any] {
            func endpoint(_ enableKey: String, _ hostKey: String, _ portKey: String) -> String? {
                guard let enabled = raw[enableKey] as? NSNumber, enabled.boolValue,
                      let hostRaw = raw[hostKey] as? String else { return nil }
                let host = hostRaw.trimmingCharacters(in: .whitespacesAndNewlines)
                let lower = host.lowercased()
                if host.isEmpty || lower == "localhost" || lower == "127.0.0.1" || lower == "::1" || lower == "0.0.0.0" {
                    return nil
                }
                if let port = raw[portKey] as? NSNumber, port.intValue > 0 {
                    return "http://\(host):\(port.intValue)"
                }
                return "http://\(host)"
            }
            if let http = endpoint("HTTPEnable", "HTTPProxy", "HTTPPort") {
                payload["httpProxy"] = http
            }
            if let https = endpoint("HTTPSEnable", "HTTPSProxy", "HTTPSPort") ?? (payload["httpProxy"] as? String) {
                payload["httpsProxy"] = https
            }
        }
        guard let data = try? JSONSerialization.data(withJSONObject: payload),
              let text = String(data: data, encoding: .utf8) else {
            return "{}"
        }
        return text
    }

    private func resolveExtraDaemonEnvJson() -> String {
        guard let cfg = screenBridgeProvider(), cfg.port > 0, !cfg.host.isEmpty else {
            return "{}"
        }
        let env: [String: String] = [
            "DESKFLEET_SCREEN_BRIDGE_ADDR": "\(cfg.host):\(cfg.port)",
            "DESKFLEET_SCREEN_BRIDGE_TOKEN": cfg.token,
            "DESKFLEET_SCREEN_BRIDGE_SCOPE": "self",
        ]
        guard let data = try? JSONSerialization.data(withJSONObject: env),
              let text = String(data: data, encoding: .utf8) else {
            return "{}"
        }
        return text
    }

    // MARK: - Helpers

    private func withPresenter<T>(_ provider: @escaping () -> UIViewController?, body: () throws -> T) rethrows -> T {
        presenterLock.lock()
        let previous = activePresenterProvider
        activePresenterProvider = provider
        presenterLock.unlock()
        defer {
            presenterLock.lock()
            activePresenterProvider = previous
            presenterLock.unlock()
        }
        return try body()
    }

    private func currentPresenterProvider() -> (() -> UIViewController?)? {
        presenterLock.lock()
        defer { presenterLock.unlock() }
        return activePresenterProvider
    }

    private static func vmDirectoryURL() -> URL {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        let dir = docs.appendingPathComponent("VM", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private static func infoString(_ key: String) -> String? {
        guard let raw = (Bundle.main.object(forInfoDictionaryKey: key) as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines),
              !raw.isEmpty else {
            return nil
        }
        return raw
    }

    private static func withOptionalCString<R>(_ text: String?, body: (UnsafePointer<CChar>?) -> R) -> R {
        guard let text else { return body(nil) }
        return text.withCString(body)
    }

    @discardableResult
    private static func writeCString(_ text: String, to buffer: UnsafeMutablePointer<CChar>?, maxLen: Int) -> Int {
        guard let buffer, maxLen > 0 else { return 0 }
        let bytes = Array(text.utf8)
        let count = min(bytes.count, maxLen - 1)
        for i in 0..<count {
            buffer[i] = CChar(bitPattern: bytes[i])
        }
        buffer[count] = 0
        return count
    }

    private static func takeString(_ ptr: UnsafeMutablePointer<CChar>?) -> String? {
        guard let ptr else { return nil }
        defer { unkernel_string_free(ptr) }
        return String(cString: ptr)
    }

    private static func takeJsonDictionary(_ ptr: UnsafeMutablePointer<CChar>?) -> [String: Any]? {
        guard let text = takeString(ptr),
              let data = text.data(using: .utf8) else {
            return nil
        }
        return (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
    }

    private static func requireJsonDictionary(
        _ ptr: UnsafeMutablePointer<CChar>?,
        errBuf: [CChar]
    ) throws -> [String: Any] {
        if let dict = takeJsonDictionary(ptr) {
            return dict
        }
        let msg = String(cString: errBuf)
        throw makeError(2, msg.isEmpty ? "Unkernel daemon command failed" : msg)
    }

    private static func makeError(_ code: Int, _ message: String) -> NSError {
        NSError(domain: "UnkernelDaemonManager", code: code, userInfo: [NSLocalizedDescriptionKey: message])
    }
}
