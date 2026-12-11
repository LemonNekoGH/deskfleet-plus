// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
import CFNetwork
import Foundation
import UIKit
import UnkernelRuntime
import UnkernelV8Runtime

/// Thin iOS host shell over the shared Rust `UnkernelManager` (`packages/capacitor-bridge/unkernel-v8`).
/// Only iOS-specific concerns live here: TXM Pure JIT activation, silent-audio background
/// keep-alive, Darwin DNS/proxy discovery, and `IosScreenBridgeServer` environment wiring.
internal final class UnkernelDaemonManager {
    private static var appGroupId: String { IosScreenShareProtocol.appGroupId }
    private static let legacyEnabledPrefKey = "moe.remon.deskfleet.plus.localDaemonEnabled"

    private let onLog: (String) -> Void
    private let onStateChanged: ([String: Any]) -> Void
    private let screenBridgeProvider: () -> IosScreenShareProtocol.ScreenBridgeConfig?
    private let keepAlive = UnkernelBackgroundKeepAlive()
    private let jitActivationLock = NSLock()
    private let presenterLock = NSLock()
    private var activePresenterProvider: (() -> UIViewController?)?
    private var handle: OpaquePointer?
    private var lifecycleObservers: [NSObjectProtocol] = []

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
        installAppLifecycleObservers()
    }

    deinit {
        for observer in lifecycleObservers {
            NotificationCenter.default.removeObserver(observer)
        }
        lifecycleObservers.removeAll()
        if let handle {
            unkernel_manager_destroy(handle)
            self.handle = nil
        }
    }

    private func installAppLifecycleObservers() {
        let center = NotificationCenter.default
        lifecycleObservers = [
            center.addObserver(
                forName: UIApplication.didEnterBackgroundNotification,
                object: nil,
                queue: nil
            ) { [weak self] _ in
                self?.onBackground()
            },
            center.addObserver(
                forName: UIApplication.willEnterForegroundNotification,
                object: nil,
                queue: nil
            ) { [weak self] _ in
                self?.onForeground()
            },
            center.addObserver(
                forName: UIApplication.didReceiveMemoryWarningNotification,
                object: nil,
                queue: nil
            ) { [weak self] _ in
                self?.onMemoryWarning()
            },
        ]
    }

    // MARK: - Local daemon lifecycle & bridge operations

    func localDaemonState() -> [String: Any] {
        (try? callRust("state")) ?? ["enabled": false, "status": "stopped"]
    }

    func recentLogs() -> String {
        ((try? callRust("recentLogs"))?["logs"] as? String) ?? ""
    }

    func autoStartIfEnabled() {
        _ = try? callRust("autoStart")
    }

    func setLocalDaemonEnabled(_ enabled: Bool, presenterProvider: @escaping () -> UIViewController?) -> [String: Any] {
        withPresenter(presenterProvider) {
            (try? callRust("setEnabled", params: ["enabled": enabled])) ?? ["enabled": enabled, "status": "stopped"]
        }
    }

    func setBackgroundMode(_ mode: String) throws -> [String: Any] {
        try callRust("setBackgroundMode", params: ["mode": mode])
    }

    func onBackground() {
        _ = try? callRust("onBackground")
    }

    func onForeground() {
        _ = try? callRust("onForeground")
    }

    func onMemoryWarning() {
        _ = try? callRust("onMemoryWarning")
    }

    func saveSnapshot(stop: Bool) throws -> [String: Any] {
        try callRust("saveSnapshot", params: ["stop": stop])
    }

    func runtimeStats(log: Bool) throws -> [String: Any] {
        try callRust("runtimeStats", params: ["log": log])
    }

    func runBenchmark(params: [String: Any] = [:], presenterProvider: @escaping () -> UIViewController?) throws -> [String: Any] {
        try withPresenter(presenterProvider) {
            try callRust("runBenchmark", params: params)
        }
    }

    func startLocalDaemon(interactive: Bool, presenterProvider: @escaping () -> UIViewController?) -> [String: Any] {
        withPresenter(presenterProvider) {
            (try? callRust("start", params: ["interactive": interactive])) ?? ["enabled": false, "status": "stopped"]
        }
    }

    func status() -> [String: Any] {
        (try? callRust("status")) ?? ["machineName": "iOS", "registrations": []]
    }

    func prepareEnrollment(
        serverUrl: String,
        teamId: String,
        presenterProvider: @escaping () -> UIViewController?
    ) throws -> [String: Any] {
        try withPresenter(presenterProvider) {
            try callRust("prepareEnrollment", params: ["serverUrl": serverUrl, "teamId": teamId])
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
        try withPresenter(presenterProvider) {
            try callRust("enroll", params: [
                "serverUrl": serverUrl,
                "machineId": machineId,
                "teamId": teamId,
                "token": token,
                "originId": originId,
            ])
        }
    }

    func settings(args: [String]) throws -> [String: Any] {
        try callRust("settings", params: ["args": args])
    }

    func refreshCapabilitiesAsync() {
        _ = try? callRust("refreshCapabilities")
    }

    internal func pairingFileURL() -> URL {
        let vmFallback = Self.vmDirectoryURL().appendingPathComponent("pairingFile.plist")
        if let group = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: Self.appGroupId) {
            let groupFile = group.appendingPathComponent("pairingFile.plist")
            if FileManager.default.fileExists(atPath: groupFile.path) || !FileManager.default.fileExists(atPath: vmFallback.path) {
                return groupFile
            }
        }
        return vmFallback
    }

    // MARK: - 3-function Rust JSON FFI bridge

    private func createRustHandle(versionName: String, fallbackMachineName: String) -> OpaquePointer? {
        var config: [String: Any] = [
            "vmDir": Self.vmDirectoryURL().path,
            "versionName": versionName,
            "fallbackMachineName": fallbackMachineName,
            "physicalMemoryBytes": ProcessInfo.processInfo.physicalMemory,
            "enableTrapHandler": true,
            "detachJitAfterInit": ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 26,
        ]
        if let guestBase = Self.infoString("DeskFleetGuestImageBaseURL") { config["guestImageBaseUrl"] = guestBase }
        if let daemonBase = Self.infoString("DeskFleetDaemonReleaseBaseURL") { config["daemonReleaseBaseUrl"] = daemonBase }
        if UserDefaults.standard.object(forKey: Self.legacyEnabledPrefKey) != nil {
            config["initialEnabledOverride"] = UserDefaults.standard.bool(forKey: Self.legacyEnabledPrefKey)
        }
        let configJson = Self.encodeJson(config)
        let userData = Unmanaged.passUnretained(self).toOpaque()
        var errBuf = [CChar](repeating: 0, count: 512)

        return configJson.withCString { cfgPtr in
            unkernel_manager_create(
                cfgPtr,
                userData,
                { ctx, cKind, bytes, len in
                    guard let ctx, let cKind else { return }
                    let mgr = Unmanaged<UnkernelDaemonManager>.fromOpaque(ctx).takeUnretainedValue()
                    let payload = (bytes != nil && len > 0) ? String(decoding: Data(bytes: bytes!, count: len), as: UTF8.self) : ""
                    mgr.handleEvent(kind: String(cString: cKind), payload: payload)
                },
                { ctx, cOp, cArg, outBuf, outCap in
                    guard let ctx, let cOp else { return 0 }
                    let mgr = Unmanaged<UnkernelDaemonManager>.fromOpaque(ctx).takeUnretainedValue()
                    let arg = cArg.map { String(cString: $0) } ?? ""
                    return mgr.handleHostCall(op: String(cString: cOp), arg: arg, outBuf: outBuf, outCap: outCap)
                },
                &errBuf,
                errBuf.count
            )
        }
    }

    private func callRust(_ method: String, params: [String: Any] = [:]) throws -> [String: Any] {
        guard let handle else { throw Self.makeError(1, "Unkernel manager unavailable") }
        let paramsJson = Self.encodeJson(params)
        var errBuf = [CChar](repeating: 0, count: 1024)
        let ptr = method.withCString { mPtr in
            paramsJson.withCString { pPtr in
                unkernel_manager_call(handle, mPtr, pPtr, &errBuf, errBuf.count)
            }
        }
        guard let ptr else {
            let msg = String(cString: errBuf)
            throw Self.makeError(2, msg.isEmpty ? "Unkernel daemon command failed" : msg)
        }
        defer { unkernel_string_free(ptr) }
        guard let data = String(cString: ptr).data(using: .utf8),
              let dict = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else {
            throw Self.makeError(2, "Invalid JSON response from UnkernelManager")
        }
        return dict
    }

    private func handleEvent(kind: String, payload: String) {
        switch kind {
        case "log":
            if !payload.isEmpty { onLog(payload) }
        case "state":
            if let data = payload.data(using: .utf8),
               let dict = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] {
                onStateChanged(dict)
            }
        case "vm_stopped":
            keepAlive.stop()
        default:
            break
        }
    }

    private func handleHostCall(
        op: String,
        arg: String,
        outBuf: UnsafeMutablePointer<CChar>?,
        outCap: Int
    ) -> Int64 {
        switch op {
        case "before_vm_start":
            do {
                try ensureJitAndKeepAlive(interactive: arg == "true")
                return 0
            } catch {
                Self.writeCString(error.localizedDescription, to: outBuf, maxLen: outCap)
                return -1
            }
        case "host_network":
            return Int64(Self.writeCString(resolveHostNetworkJson(), to: outBuf, maxLen: outCap))
        case "daemon_env":
            return Int64(Self.writeCString(resolveExtraDaemonEnvJson(), to: outBuf, maxLen: outCap))
        case "asset_override":
            let ext = (arg as NSString).pathExtension
            let stem = (arg as NSString).deletingPathExtension
            guard let bundled = Bundle.main.url(forResource: stem, withExtension: ext, subdirectory: "Guest") else { return 0 }
            return Int64(Self.writeCString(bundled.path, to: outBuf, maxLen: outCap))
        case "has_external_setup":
            let fm = FileManager.default
            let exists = fm.fileExists(atPath: pairingFileURL().path)
                || fm.fileExists(atPath: Self.vmDirectoryURL().appendingPathComponent("pairingFile.plist").path)
            return Int64(Self.writeCString(exists ? "true" : "false", to: outBuf, maxLen: outCap))
        default:
            return 0
        }
    }

    // MARK: - iOS-specific Pure JIT & host helpers

    private func isV8IsolateInitialized() -> Bool {
        ((try? callRust("isIsolateInitialized"))?["initialized"] as? Bool) == true
    }

    private func isJitReadyForColdStart() -> Bool {
        ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 26
            ? unkernel_host_is_traced()
            : unkernel_host_check_jit_enabled()
    }

    private func ensureJitAndKeepAlive(interactive: Bool) throws {
        if isV8IsolateInitialized() {
            onLog("\u{1B}[1;32m✓ Reusing blessed Pure JIT CodeRange.\u{1B}[0m\n")
            keepAlive.start()
            return
        }
        jitActivationLock.lock()
        defer { jitActivationLock.unlock() }
        if isV8IsolateInitialized() {
            onLog("\u{1B}[1;32m✓ Reusing blessed Pure JIT CodeRange.\u{1B}[0m\n")
        } else if !isJitReadyForColdStart() {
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
                let deadline = Date().addingTimeInterval(20.0)
                while Date() < deadline {
                    if isJitReadyForColdStart() {
                        // Give StikJIT universal.js time to send `c` after `vAttach` before V8 hits `brk #0xf00d`.
                        Thread.sleep(forTimeInterval: 0.05)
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
                silentFailureReason = silentFailureReason ?? "Timed out activating Pure JIT automatically."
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
            guard let presenter = presenterProvider?() else { semaphore.signal(); return }
            var top = presenter
            while let next = top.presentedViewController, !next.isBeingDismissed { top = next }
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
            ? String(cString: dnsBuf).split(whereSeparator: \.isNewline)
                .map { String($0).trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
            : []

        var payload: [String: Any] = ["dns": dnsServers]
        if let raw = CFNetworkCopySystemProxySettings()?.takeRetainedValue() as? [String: Any] {
            func endpoint(_ enableKey: String, _ hostKey: String, _ portKey: String) -> String? {
                guard let enabled = raw[enableKey] as? NSNumber, enabled.boolValue,
                      let host = (raw[hostKey] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
                      !host.isEmpty,
                      !["localhost", "127.0.0.1", "::1", "0.0.0.0"].contains(host.lowercased()) else { return nil }
                if let port = raw[portKey] as? NSNumber, port.intValue > 0 { return "http://\(host):\(port.intValue)" }
                return "http://\(host)"
            }
            if let http = endpoint("HTTPEnable", "HTTPProxy", "HTTPPort") { payload["httpProxy"] = http }
            if let https = endpoint("HTTPSEnable", "HTTPSProxy", "HTTPSPort") ?? (payload["httpProxy"] as? String) {
                payload["httpsProxy"] = https
            }
        }
        return Self.encodeJson(payload)
    }

    private func resolveExtraDaemonEnvJson() -> String {
        guard let cfg = screenBridgeProvider(), cfg.port > 0, !cfg.host.isEmpty else { return "{}" }
        return Self.encodeJson([
            "DESKFLEET_SCREEN_BRIDGE_ADDR": "\(cfg.host):\(cfg.port)",
            "DESKFLEET_SCREEN_BRIDGE_TOKEN": cfg.token,
            "DESKFLEET_SCREEN_BRIDGE_SCOPE": "self",
        ])
    }

    // MARK: - Helpers

    private func withPresenter<T>(_ provider: @escaping () -> UIViewController?, body: () throws -> T) rethrows -> T {
        presenterLock.lock(); let previous = activePresenterProvider; activePresenterProvider = provider; presenterLock.unlock()
        defer { presenterLock.lock(); activePresenterProvider = previous; presenterLock.unlock() }
        return try body()
    }

    private func currentPresenterProvider() -> (() -> UIViewController?)? {
        presenterLock.lock(); defer { presenterLock.unlock() }; return activePresenterProvider
    }

    private static func vmDirectoryURL() -> URL {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        let dir = docs.appendingPathComponent("VM", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private static func infoString(_ key: String) -> String? {
        (Bundle.main.object(forInfoDictionaryKey: key) as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .nilIfEmpty
    }

    private static func encodeJson(_ object: Any) -> String {
        guard let data = try? JSONSerialization.data(withJSONObject: object),
              let text = String(data: data, encoding: .utf8) else { return "{}" }
        return text
    }

    @discardableResult
    private static func writeCString(_ text: String, to buffer: UnsafeMutablePointer<CChar>?, maxLen: Int) -> Int {
        guard let buffer, maxLen > 0 else { return 0 }
        let bytes = Array(text.utf8)
        let count = min(bytes.count, maxLen - 1)
        for i in 0..<count { buffer[i] = CChar(bitPattern: bytes[i]) }
        buffer[count] = 0
        return count
    }

    private static func makeError(_ code: Int, _ message: String) -> NSError {
        NSError(domain: "UnkernelDaemonManager", code: code, userInfo: [NSLocalizedDescriptionKey: message])
    }
}

private extension String {
    var nilIfEmpty: String? { isEmpty ? nil : self }
}
