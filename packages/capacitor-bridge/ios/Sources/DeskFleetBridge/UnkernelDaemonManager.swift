// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
import CFNetwork
import Foundation
import UnkernelRuntime
import UIKit

/// Manages the embedded pure-JIT unkernel (ARM64 Linux over WebAssembly on V8 TXM JIT)
/// guest and DeskFleet daemon on iOS, mirroring Android's ProotDaemonManager contract.
internal final class UnkernelDaemonManager {
    private static let appGroupId = "group.moe.remon.deskfleet.plus"

    private let versionName: String
    private let fallbackMachineName: String
    private let onLog: (String) -> Void
    private let screenBridgeProvider: () -> UnkernelDaemonCommands.ScreenBridgeConfig?
    private let lifecycle: UnkernelLocalDaemonLifecycle
    private let lifecycleQueue = DispatchQueue(label: "moe.remon.deskfleet.plus.unkernel.lifecycle", qos: .userInitiated)
    private let keepAlive = UnkernelBackgroundKeepAlive()
    private let execChannel = UnkernelExecChannel()
    private let stateLock = NSLock()

    private var vmHandle: OpaquePointer?
    private var guestNetworkConfigured = false

    init(
        versionName: String,
        fallbackMachineName: String,
        onLog: @escaping (String) -> Void = { _ in },
        onStateChanged: @escaping ([String: Any]) -> Void = { _ in },
        screenBridgeProvider: @escaping () -> UnkernelDaemonCommands.ScreenBridgeConfig? = { nil }
    ) {
        self.versionName = versionName
        self.fallbackMachineName = fallbackMachineName
        self.onLog = onLog
        self.screenBridgeProvider = screenBridgeProvider
        self.lifecycle = UnkernelLocalDaemonLifecycle(
            hasExistingSetup: {
                Self.hasExistingSetupOnDisk()
            },
            onChanged: onStateChanged
        )
    }

    private static func hasExistingSetupOnDisk() -> Bool {
        let fm = FileManager.default
        if let group = fm.containerURL(forSecurityApplicationGroupIdentifier: appGroupId),
           fm.fileExists(atPath: group.appendingPathComponent("pairingFile.plist").path) {
            return true
        }
        if let docs = fm.urls(for: .documentDirectory, in: .userDomainMask).first {
            let vmDir = docs.appendingPathComponent("VM", isDirectory: true)
            if fm.fileExists(atPath: vmDir.appendingPathComponent("pairingFile.plist").path)
                || fm.fileExists(atPath: vmDir.appendingPathComponent(UnkernelDaemonCommands.kernelWasmAsset).path)
                || fm.fileExists(atPath: vmDir.appendingPathComponent(UnkernelDaemonCommands.distroImageAsset).path)
                || fm.fileExists(atPath: vmDir.appendingPathComponent(UnkernelDaemonCommands.dataDiskFilename).path) {
                return true
            }
        }
        return false
    }

    deinit {
        stopVM()
    }

    // MARK: - Logging helpers

    private func appendAndEmitLog(_ text: String) {
        lifecycle.appendLog(text)
        onLog(text)
    }

    private func emitStep(_ text: String) {
        appendAndEmitLog("\u{1B}[1;36m==> \(text)\u{1B}[0m\n")
    }

    private func emitInfo(_ text: String) {
        appendAndEmitLog("  \(text)\n")
    }

    private func emitSuccess(_ text: String) {
        appendAndEmitLog("\u{1B}[1;32m✓ \(text)\u{1B}[0m\n")
    }

    private func emitWarning(_ text: String) {
        appendAndEmitLog("\u{1B}[33m! \(text)\u{1B}[0m\n")
    }

    private func emitError(_ text: String) {
        appendAndEmitLog("\u{1B}[1;31m✗ \(text)\u{1B}[0m\n")
    }

    // MARK: - Local daemon lifecycle (Electron LocalAgentController parity)

    func localDaemonState() -> [String: Any] {
        return lifecycle.snapshot().toDictionary()
    }

    func recentLogs() -> String {
        return lifecycle.recentLogs()
    }

    /// Mirrors Electron's startup behavior: if the persisted local daemon toggle is enabled,
    /// attempts a silent background boot on app launch and records an error state (without
    /// forcing an unsolicited modal sheet) if JIT/LocalDevVPN or VM startup fails.
    func autoStartIfEnabled() {
        lifecycleQueue.async { [weak self] in
            guard let self else { return }
            guard self.lifecycle.isEnabled else { return }
            let current = self.lifecycle.snapshot()
            guard current.status == .stopped else { return }
            _ = self.startLocalDaemonLocked(interactive: false, presenterProvider: { nil })
        }
    }

    func setLocalDaemonEnabled(
        _ enabled: Bool,
        presenterProvider: @escaping () -> UIViewController?
    ) -> [String: Any] {
        return lifecycleQueue.sync {
            _ = lifecycle.setEnabledPreference(enabled)
            if enabled {
                return startLocalDaemonLocked(interactive: true, presenterProvider: presenterProvider)
            }
            _ = lifecycle.transition(to: .stopping)
            stopVM()
            return lifecycle.transition(to: .stopped).toDictionary()
        }
    }

    func startLocalDaemon(
        interactive: Bool,
        presenterProvider: @escaping () -> UIViewController?
    ) -> [String: Any] {
        return lifecycleQueue.sync {
            if interactive && !lifecycle.isEnabled {
                _ = lifecycle.setEnabledPreference(true)
            }
            return startLocalDaemonLocked(interactive: interactive, presenterProvider: presenterProvider)
        }
    }

    private func startLocalDaemonLocked(
        interactive: Bool,
        presenterProvider: @escaping () -> UIViewController?
    ) -> [String: Any] {
        if isVMRunning() && isGuestDaemonReady() {
            return lifecycle.transition(to: .running).toDictionary()
        }
        lifecycle.resetLogBuffer()
        _ = lifecycle.transition(to: .starting)
        do {
            try ensureRunningAndProvisioned(
                allowInteractiveJitPrompt: interactive,
                presenterProvider: presenterProvider
            )
            return lifecycle.transition(to: .running).toDictionary()
        } catch {
            let msg = error.localizedDescription
            return lifecycle.transition(to: .error, error: msg).toDictionary()
        }
    }

    // MARK: - LocalDaemonBridgePlugin operations

    func status() -> [String: Any] {
        guard isVMRunning() else {
            return [
                "machineName": fallbackMachineName,
                "registrations": [],
            ]
        }
        do {
            let output = try execInGuest(UnkernelDaemonCommands.statusCommand(), timeoutSeconds: 30)
            let parsed = try UnkernelDaemonCommands.extractJsonObject(from: output)
            if parsed["registrations"] != nil {
                return parsed
            }
        } catch {
            // Passive status queries should never crash or prompt for JIT; fall back to idle payload.
        }
        return [
            "machineName": fallbackMachineName,
            "registrations": [],
        ]
    }

    func prepareEnrollment(
        serverUrl: String,
        teamId: String,
        presenterProvider: @escaping () -> UIViewController?
    ) throws -> [String: Any] {
        try ensureStartedOnLifecycleQueue(interactive: true, presenterProvider: presenterProvider)
        emitStep("Preparing machine identity for \(serverUrl)...")
        let cmd = UnkernelDaemonCommands.prepareEnrollmentCommand(serverUrl: serverUrl, teamId: teamId)
        let output = try execInGuest(cmd, timeoutSeconds: 60)
        emitSuccess("Machine identity prepared.")
        return try UnkernelDaemonCommands.extractJsonObject(from: output)
    }

    func enroll(
        serverUrl: String,
        credentialsJson: String,
        presenterProvider: @escaping () -> UIViewController?
    ) throws -> [String: Any] {
        try ensureStartedOnLifecycleQueue(interactive: true, presenterProvider: presenterProvider)
        emitStep("Saving machine credentials into local daemon...")
        let proxy = resolveSystemProxy()
        let cmd = UnkernelDaemonCommands.enrollCommand(serverUrl: serverUrl, credentialsJson: credentialsJson)
        let output: String
        do {
            output = try execInGuest(cmd, timeoutSeconds: 60)
        } catch {
            emitStep("Collecting guest network diagnostics...")
            if let diag = try? execInGuest(
                UnkernelDaemonCommands.networkDiagnosticCommand(serverUrl: serverUrl, proxy: proxy),
                timeoutSeconds: 25
            ) {
                let trimmedDiag = diag.trimmingCharacters(in: .newlines)
                if !trimmedDiag.isEmpty {
                    appendAndEmitLog("\(trimmedDiag)\n")
                }
                if let probeErr = UnkernelDaemonCommands.extractProbeError(from: trimmedDiag) {
                    let combined = "\(error.localizedDescription) (\(probeErr))"
                    throw NSError(
                        domain: "UnkernelDaemonManager",
                        code: (error as NSError).code,
                        userInfo: [NSLocalizedDescriptionKey: combined]
                    )
                }
            }
            throw error
        }
        let enrolled = try UnkernelDaemonCommands.extractJsonObject(from: output)
        emitSuccess("Local daemon enrolled.")
        let screenBridge = screenBridgeProvider()
        _ = try execInGuest(
            UnkernelDaemonCommands.ensureDaemonRunningCommand(proxy: proxy, screenBridge: screenBridge),
            timeoutSeconds: 20
        )
        _ = try? execInGuest("sync >/dev/null 2>&1 || true", timeoutSeconds: 10)
        _ = lifecycle.setEnabledPreference(true)
        _ = lifecycle.transition(to: .running)
        return enrolled
    }

    private func ensureStartedOnLifecycleQueue(
        interactive: Bool,
        presenterProvider: @escaping () -> UIViewController?
    ) throws {
        var thrownError: Error?
        lifecycleQueue.sync {
            if interactive && !lifecycle.isEnabled {
                _ = lifecycle.setEnabledPreference(true)
            }
            if isVMRunning() && isGuestDaemonReady() {
                _ = lifecycle.transition(to: .running)
                return
            }
            lifecycle.resetLogBuffer()
            _ = lifecycle.transition(to: .starting)
            do {
                try ensureRunningAndProvisioned(
                    allowInteractiveJitPrompt: interactive,
                    presenterProvider: presenterProvider
                )
                _ = lifecycle.transition(to: .running)
            } catch {
                _ = lifecycle.transition(to: .error, error: error.localizedDescription)
                thrownError = error
            }
        }
        if let thrownError {
            throw thrownError
        }
    }

    func refreshCapabilitiesAsync() {
        guard isVMRunning() else { return }
        DispatchQueue.global(qos: .utility).async { [weak self] in
            guard let self, self.isVMRunning() else { return }
            _ = try? self.execInGuest(UnkernelDaemonCommands.statusCommand(), timeoutSeconds: 15)
        }
    }

    func settings(args: [String]) throws -> [String: Any] {
        guard isVMRunning() else {
            throw NSError(
                domain: "UnkernelDaemonManager",
                code: 19,
                userInfo: [NSLocalizedDescriptionKey: "Embedded Linux daemon is not running"]
            )
        }
        let cmd = UnkernelDaemonCommands.settingsCommand(args: args)
        let output = try execInGuest(cmd, timeoutSeconds: 20)
        let parsed = try UnkernelDaemonCommands.extractJsonObject(from: output)
        if args.first == "set" || args.first == "reset" {
            _ = try? execInGuest("sync >/dev/null 2>&1 || true", timeoutSeconds: 10)
        }
        return parsed
    }

    // MARK: - VM lifecycle

    private func isVMRunning() -> Bool {
        stateLock.lock()
        defer { stateLock.unlock() }
        guard let vmHandle else { return false }
        return unkernel_host_is_running(vmHandle)
    }

    private func stopVM() {
        stateLock.lock()
        let handle = vmHandle
        vmHandle = nil
        guestNetworkConfigured = false
        stateLock.unlock()
        execChannel.reset()
        if let handle {
            unkernel_host_stop(handle)
        }
        keepAlive.stop()
    }

    private func ensureRunningAndProvisioned(
        allowInteractiveJitPrompt: Bool,
        presenterProvider: @escaping () -> UIViewController?
    ) throws {
        try ensureJitEnabled(
            allowInteractiveJitPrompt: allowInteractiveJitPrompt,
            presenterProvider: presenterProvider
        )
        try ensureVMBooted()
        try ensureGuestDaemonProvisioned()
    }

    private func isJitReadyForColdStart() -> Bool {
        // On iOS 26+ (TXM devices like iPhone 17 Pro), CS_DEBUGGED alone (e.g. from devicectl
        // --console) is NOT enough for dual-mapped TXM CodeRange allocation: an attached TXM
        // brk #0xf00d debugger (P_TRACED == true) is required before V8 allocates its CodeRange.
        if ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 26 {
            return unkernel_host_is_traced()
        }
        return unkernel_host_check_jit_enabled()
    }

    private func ensureJitEnabled(
        allowInteractiveJitPrompt: Bool,
        presenterProvider: @escaping () -> UIViewController?
    ) throws {
        stateLock.lock()
        let alreadyRunning = (vmHandle != nil && unkernel_host_is_running(vmHandle))
        stateLock.unlock()
        if alreadyRunning {
            return
        }
        if isJitReadyForColdStart() {
            emitSuccess("Pure JIT is already active.")
            return
        }

        let pairingURL = pairingFileURL()
        let majorVersion = ProcessInfo.processInfo.operatingSystemVersion.majorVersion
        let needsScript = majorVersion >= 26

        // Try silent activation first only when both a pairing file and LocalDevVPN are ready.
        let hasPairingFile = FileManager.default.fileExists(atPath: pairingURL.path)
        var silentFailureReason: String?
        if hasPairingFile {
            if UnkernelJitSetupViewController.probeLocalDevVpnSync(timeout: 0.8) {
                emitStep("LocalDevVPN detected; activating Pure JIT for embedded Linux VM...")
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

                let quickDeadline = Date().addingTimeInterval(8.0)
                while Date() < quickDeadline {
                    if isJitReadyForColdStart() {
                        emitSuccess("Pure JIT activated.")
                        return
                    }
                    helperLock.lock()
                    let failure = helperFailedMessage
                    helperLock.unlock()
                    if let failure {
                        emitWarning("Silent JIT activation failed: \(failure)")
                        silentFailureReason = "Pure JIT activation failed: \(failure)"
                        break
                    }
                    Thread.sleep(forTimeInterval: 0.15)
                }
                if silentFailureReason == nil {
                    silentFailureReason = "Timed out activating Pure JIT automatically."
                }
            } else {
                emitInfo("LocalDevVPN (10.7.0.1:62078) not detected.")
                silentFailureReason = "LocalDevVPN (10.7.0.1) is not active; unable to activate Pure JIT."
            }
        } else {
            silentFailureReason = "Pairing file is missing; open Local Daemon setup to pair."
        }

        if !allowInteractiveJitPrompt {
            let msg = silentFailureReason ?? "Pure JIT is required to run the embedded Linux daemon."
            emitError(msg)
            throw NSError(
                domain: "UnkernelDaemonManager",
                code: 9,
                userInfo: [NSLocalizedDescriptionKey: msg]
            )
        }

        emitStep("Waiting for JIT activation...")
        let semaphore = DispatchSemaphore(value: 0)
        var setupResult: Result<Void, Error> = .failure(NSError(
            domain: "UnkernelDaemonManager",
            code: 10,
            userInfo: [NSLocalizedDescriptionKey: "Unable to present JIT activation sheet"]
        ))

        DispatchQueue.main.async {
            guard let presenter = presenterProvider() else {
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
            emitError(msg)
            throw NSError(
                domain: "UnkernelDaemonManager",
                code: 11,
                userInfo: [NSLocalizedDescriptionKey: msg]
            )
        }
        emitSuccess("Pure JIT activated.")
    }

    private func ensureVMBooted() throws {
        stateLock.lock()
        if let vmHandle, unkernel_host_is_running(vmHandle) {
            stateLock.unlock()
            try waitForGuestExecAgent(timeoutSeconds: 60, consoleLogURL: nil, initialConsoleOffset: 0)
            configureGuestNetworkAndClock()
            return
        }
        stateLock.unlock()

        keepAlive.start()
        var handedOffToVM = false
        defer {
            if !handedOffToVM {
                keepAlive.stop()
            }
        }

        let kernelWasmURL = try resolveGuestKernelWasmURL()
        let distroDiskURL = try resolveGuestDistroDiskURL()
        let dataDiskURL = vmDirectoryURL().appendingPathComponent(UnkernelDaemonCommands.dataDiskFilename)
        let consoleLogURL = vmDirectoryURL().appendingPathComponent("console.log")
        let initialConsoleOffset = execChannel.fileSize(consoleLogURL)

        emitStep("Booting embedded ARM64 Linux guest (unkernel + V8 TXM JIT)...")
        let physicalMemory = ProcessInfo.processInfo.physicalMemory
        let memoryBytes = UnkernelDaemonCommands.recommendedMemoryBytes(physicalMemoryBytes: physicalMemory)
        let codeRangeBytes = UnkernelDaemonCommands.recommendedCodeRangeBytes(physicalMemoryBytes: physicalMemory)
        let isIos26OrNewer = ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 26
        emitInfo("Guest RAM: \(memoryBytes / (1024 * 1024)) MiB, V8 CodeRange: \(codeRangeBytes / (1024 * 1024)) MiB")

        var errorBuffer = [CChar](repeating: 0, count: 512)
        let startedHandle: OpaquePointer? = kernelWasmURL.path.withCString { wasmCStr in
            distroDiskURL.path.withCString { distroCStr in
                dataDiskURL.path.withCString { dataCStr in
                    consoleLogURL.path.withCString { logCStr in
                        var cfg = unkernel_host_config_t(
                            memory_bytes: memoryBytes,
                            code_range_bytes: codeRangeBytes,
                            enable_jit: true,
                            enable_trap_handler: true,
                            detach_jit_after_init: isIos26OrNewer,
                            enable_network: true,
                            kernel_wasm_path: wasmCStr,
                            distro_disk_path: distroCStr,
                            data_disk_path: dataCStr,
                            console_log_path: logCStr
                        )
                        return unkernel_host_start(&cfg, &errorBuffer, errorBuffer.count)
                    }
                }
            }
        }

        guard let startedHandle else {
            let errText = String(cString: errorBuffer)
            let msg = "Failed to start embedded Linux guest: \(errText)"
            emitError(msg)
            throw NSError(
                domain: "UnkernelDaemonManager",
                code: 12,
                userInfo: [NSLocalizedDescriptionKey: msg]
            )
        }

        handedOffToVM = true
        stateLock.lock()
        vmHandle = startedHandle
        guestNetworkConfigured = false
        stateLock.unlock()
        execChannel.reset()

        try waitForGuestExecAgent(
            timeoutSeconds: 60,
            consoleLogURL: consoleLogURL,
            initialConsoleOffset: initialConsoleOffset
        )
        configureGuestNetworkAndClock()
    }

    private func resolveHostIpv4DnsServers() -> [String] {
        var buffer = [CChar](repeating: 0, count: 1024)
        let written = unkernel_host_copy_ipv4_dns_servers(&buffer, buffer.count)
        guard written > 0 else { return [] }
        let raw = String(cString: buffer)
        return raw
            .split(whereSeparator: \.isNewline)
            .map { String($0).trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
    }

    private func resolveSystemProxy() -> UnkernelDaemonCommands.ProxyConfig? {
        guard let raw = CFNetworkCopySystemProxySettings()?.takeRetainedValue() as? [String: Any] else {
            return nil
        }
        func proxyEndpoint(enableKey: String, hostKey: String, portKey: String) -> String? {
            guard let enabled = raw[enableKey] as? NSNumber, enabled.boolValue,
                  let hostRaw = raw[hostKey] as? String else {
                return nil
            }
            let host = hostRaw.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !host.isEmpty else { return nil }
            let lower = host.lowercased()
            if lower == "localhost" || lower == "127.0.0.1" || lower == "::1" || lower == "0.0.0.0" {
                return nil
            }
            if let portNum = raw[portKey] as? NSNumber, portNum.intValue > 0 {
                return "http://\(host):\(portNum.intValue)"
            }
            return "http://\(host)"
        }
        let http = proxyEndpoint(enableKey: "HTTPEnable", hostKey: "HTTPProxy", portKey: "HTTPPort")
        let https = proxyEndpoint(enableKey: "HTTPSEnable", hostKey: "HTTPSProxy", portKey: "HTTPSPort") ?? http
        let config = UnkernelDaemonCommands.ProxyConfig(httpProxy: http, httpsProxy: https)
        return config.hasAny ? config : nil
    }

    private func configureGuestNetworkAndClock() {
        stateLock.lock()
        if guestNetworkConfigured {
            stateLock.unlock()
            return
        }
        stateLock.unlock()

        let dnsServers = resolveHostIpv4DnsServers()
        let proxy = resolveSystemProxy()
        emitStep("Configuring Linux guest network, DNS, and clock...")
        let unixSeconds = Int64(Date().timeIntervalSince1970)
        let cmd = UnkernelDaemonCommands.configureGuestNetworkAndClockCommand(
            unixSeconds: unixSeconds,
            dnsServers: dnsServers
        )
        if let summary = try? execInGuest(cmd, timeoutSeconds: 25) {
            let clean = summary.trimmingCharacters(in: .whitespacesAndNewlines)
            if !clean.isEmpty {
                emitInfo(clean)
            }
        }
        emitInfo("DNS: \(dnsServers.isEmpty ? "fallback 1.1.1.1, 8.8.8.8" : dnsServers.joined(separator: ", "))")
        if let proxy, proxy.hasAny {
            let desc = [proxy.httpProxy.map { "http=\($0)" }, proxy.httpsProxy.map { "https=\($0)" }]
                .compactMap { $0 }
                .joined(separator: " ")
            emitInfo("Proxy: \(desc)")
        }

        stateLock.lock()
        guestNetworkConfigured = true
        stateLock.unlock()
    }

    private func guestDistroBaseURL() -> String {
        if let configured = (Bundle.main.object(forInfoDictionaryKey: "DeskFleetGuestImageBaseURL") as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines),
           !configured.isEmpty {
            return configured.hasSuffix("/") ? String(configured.dropLast()) : configured
        }
        return UnkernelDaemonCommands.defaultUnkernelReleaseBase
    }

    private func daemonReleaseUrls() -> (primary: String, fallback: String?) {
        if let configured = (Bundle.main.object(forInfoDictionaryKey: "DeskFleetDaemonReleaseBaseURL") as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines),
           !configured.isEmpty {
            let base = configured.hasSuffix("/") ? String(configured.dropLast()) : configured
            return (primary: "\(base)/\(UnkernelDaemonCommands.daemonReleaseAsset)", fallback: nil)
        }
        let upstream = UnkernelDaemonCommands.upstreamDaemonReleaseUrls(versionName: versionName)
        return (primary: upstream.primary, fallback: upstream.fallback)
    }

    private func isGuestDaemonReady() -> Bool {
        guard let probeOut = try? execInGuest(UnkernelDaemonCommands.daemonProbeCommand(logOffset: 0), timeoutSeconds: 10),
              let probe = UnkernelDaemonCommands.parseDaemonProbeOutput(probeOut),
              probe.alive,
              probe.discoveryReady else {
            return false
        }
        do {
            let output = try execInGuest(UnkernelDaemonCommands.statusCommand(), timeoutSeconds: 30)
            let parsed = try UnkernelDaemonCommands.extractJsonObject(from: output)
            return parsed["registrations"] != nil
        } catch {
            return false
        }
    }

    private func ensureGuestDaemonProvisioned() throws {
        emitStep("Checking /opt/deskfleet/deskfleet-daemon (linux-arm64) inside guest...")
        let urls = daemonReleaseUrls()
        let proxy = resolveSystemProxy()
        let script = UnkernelDaemonCommands.provisionDaemonCommand(
            releaseUrl: urls.primary,
            fallbackReleaseUrl: urls.fallback,
            versionName: versionName,
            proxy: proxy
        )
        _ = try execInGuest(script, timeoutSeconds: 240)

        if isGuestDaemonReady() {
            emitSuccess("Local deskfleet-daemon is already running.")
            return
        }

        let logSizeRaw = (try? execInGuest(UnkernelDaemonCommands.daemonLogSizeCommand(), timeoutSeconds: 10)) ?? "0"
        let initialOffset = UInt64(logSizeRaw.trimmingCharacters(in: .whitespacesAndNewlines)) ?? 0

        emitStep("Starting local deskfleet-daemon service...")
        let screenBridge = screenBridgeProvider()
        _ = try execInGuest(
            UnkernelDaemonCommands.ensureDaemonRunningCommand(proxy: proxy, screenBridge: screenBridge),
            timeoutSeconds: 30
        )
        try waitForGuestDaemonReady(initialLogOffset: initialOffset, timeoutSeconds: 90)
    }

    private func waitForGuestDaemonReady(initialLogOffset: UInt64, timeoutSeconds: TimeInterval) throws {
        var logOffset = initialLogOffset
        let startGraceDeadline = Date().addingTimeInterval(5)
        let deadline = Date().addingTimeInterval(timeoutSeconds)
        while Date() < deadline {
            if let probeOut = try? execInGuest(UnkernelDaemonCommands.daemonProbeCommand(logOffset: logOffset), timeoutSeconds: 10),
               let probe = UnkernelDaemonCommands.parseDaemonProbeOutput(probeOut) {
                if !probe.logChunk.isEmpty {
                    appendAndEmitLog(probe.logChunk)
                }
                logOffset = probe.nextOffset

                if !probe.alive && Date() >= startGraceDeadline {
                    let tail = ((try? execInGuest(UnkernelDaemonCommands.daemonLogTailCommand(), timeoutSeconds: 10)) ?? "")
                        .trimmingCharacters(in: .whitespacesAndNewlines)
                    let msg = tail.isEmpty
                        ? "Local deskfleet-daemon exited before becoming ready."
                        : "Local deskfleet-daemon exited unexpectedly:\n\(tail)"
                    emitError(msg)
                    throw NSError(
                        domain: "UnkernelDaemonManager",
                        code: 25,
                        userInfo: [NSLocalizedDescriptionKey: msg]
                    )
                }

                if probe.alive && probe.discoveryReady && isGuestDaemonReady() {
                    emitSuccess("Local deskfleet-daemon is ready.")
                    return
                }
            }
            Thread.sleep(forTimeInterval: 0.5)
        }

        let tail = ((try? execInGuest(UnkernelDaemonCommands.daemonLogTailCommand(), timeoutSeconds: 10)) ?? "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let msg = tail.isEmpty
            ? "Timed out waiting for local deskfleet-daemon to become ready."
            : "Timed out waiting for local deskfleet-daemon to become ready:\n\(tail)"
        emitError(msg)
        throw NSError(
            domain: "UnkernelDaemonManager",
            code: 26,
            userInfo: [NSLocalizedDescriptionKey: msg]
        )
    }

    // MARK: - Framed kwtty exec channel

    private func currentVMHandle() -> OpaquePointer? {
        stateLock.lock()
        defer { stateLock.unlock() }
        return vmHandle
    }

    private func waitForGuestExecAgent(
        timeoutSeconds: TimeInterval,
        consoleLogURL: URL?,
        initialConsoleOffset: UInt64
    ) throws {
        try execChannel.waitUntilReady(
            handleProvider: { [weak self] in self?.currentVMHandle() },
            timeoutSeconds: timeoutSeconds,
            consoleLogURL: consoleLogURL,
            initialConsoleOffset: initialConsoleOffset,
            onLog: { [weak self] text in self?.onLog(text) },
            onSuccess: { [weak self] text in self?.emitSuccess(text) },
            onError: { [weak self] text in self?.emitError(text) }
        )
    }

    private func execInGuest(_ command: String, timeoutSeconds: TimeInterval) throws -> String {
        return try execChannel.exec(
            command: command,
            handleProvider: { [weak self] in self?.currentVMHandle() },
            timeoutSeconds: timeoutSeconds
        )
    }

    // MARK: - Paths & Guest Assets

    private func vmDirectoryURL() -> URL {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        let dir = docs.appendingPathComponent("VM", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    internal func pairingFileURL() -> URL {
        if let group = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: Self.appGroupId) {
            return group.appendingPathComponent("pairingFile.plist")
        }
        return vmDirectoryURL().appendingPathComponent("pairingFile.plist")
    }

    private func resolveGuestKernelWasmURL() throws -> URL {
        return try UnkernelAssetDownloader.ensureAsset(
            UnkernelAssetDownloader.AssetSpec(
                filename: UnkernelDaemonCommands.kernelWasmAsset,
                displayName: "ARM64 Linux kernel (unkernel.wasm)",
                expectedSha256: UnkernelDaemonCommands.kernelWasmSha256,
                minimumValidBytes: 1_000_000
            ),
            vmDirectory: vmDirectoryURL(),
            baseURL: guestDistroBaseURL(),
            defaultReleaseBase: UnkernelDaemonCommands.defaultUnkernelReleaseBase,
            onStep: { [weak self] text in self?.emitStep(text) },
            onSuccess: { [weak self] text in self?.emitSuccess(text) },
            onError: { [weak self] text in self?.emitError(text) },
            onLog: { [onLog] text in onLog(text) }
        )
    }

    private func resolveGuestDistroDiskURL() throws -> URL {
        return try UnkernelAssetDownloader.ensureAsset(
            UnkernelAssetDownloader.AssetSpec(
                filename: UnkernelDaemonCommands.distroImageAsset,
                displayName: "ARM64 Debian 13 distro image",
                expectedSha256: UnkernelDaemonCommands.distroImageSha256,
                minimumValidBytes: 1_024 * 1_024
            ),
            vmDirectory: vmDirectoryURL(),
            baseURL: guestDistroBaseURL(),
            defaultReleaseBase: UnkernelDaemonCommands.defaultUnkernelReleaseBase,
            onStep: { [weak self] text in self?.emitStep(text) },
            onSuccess: { [weak self] text in self?.emitSuccess(text) },
            onError: { [weak self] text in self?.emitError(text) },
            onLog: { [onLog] text in onLog(text) }
        )
    }
}
