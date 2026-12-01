// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
import Foundation
import XCTest
@testable import DeskFleetLocalFiles

final class UnkernelDaemonCommandsTests: XCTestCase {
    func testShellQuoteEscapesSingleQuotes() {
        XCTAssertEqual(UnkernelDaemonCommands.shellQuote("simple"), "'simple'")
        XCTAssertEqual(UnkernelDaemonCommands.shellQuote("a'b"), "'a'\"'\"'b'")
    }

    func testCredentialsJsonRoundTrips() throws {
        let json = try UnkernelDaemonCommands.credentialsJson(
            machineId: "m-1",
            teamId: "t-2",
            token: "sec-tok",
            originId: "orig-3"
        )
        let parsed = try UnkernelDaemonCommands.extractJsonObject(from: json)
        XCTAssertEqual(parsed["machineId"] as? String, "m-1")
        XCTAssertEqual(parsed["teamId"] as? String, "t-2")
        XCTAssertEqual(parsed["token"] as? String, "sec-tok")
        XCTAssertEqual(parsed["originId"] as? String, "orig-3")
    }

    func testEnrollCommandUsesBase64StdinPipe() {
        let cmd = UnkernelDaemonCommands.enrollCommand(
            serverUrl: "https://fleet.example",
            credentialsJson: #"{"token":"super-secret"}"#
        )
        XCTAssertFalse(cmd.contains("super-secret"))
        XCTAssertTrue(cmd.contains("base64 -d"))
        XCTAssertTrue(cmd.contains("HOME=/root '/opt/deskfleet/deskfleet-daemon' enroll --server-url 'https://fleet.example'"))
    }

    func testPrepareEnrollmentCommandFormatsFlags() {
        let cmd = UnkernelDaemonCommands.prepareEnrollmentCommand(
            serverUrl: "https://fleet.example",
            teamId: "team-42"
        )
        XCTAssertEqual(
            cmd,
            "HOME=/root '/opt/deskfleet/deskfleet-daemon' prepare-enrollment --server-url 'https://fleet.example' --team-id 'team-42'"
        )
    }

    func testFramedExecRequestAndResponseHeaderParsing() {
        let frame = UnkernelDaemonCommands.formatExecRequest(id: 7, command: "echo hi")
        XCTAssertEqual(String(data: frame, encoding: .utf8), "7 7\necho hi")

        let header = UnkernelDaemonCommands.parseExecResponseHeader("7 0 128\r\n")
        XCTAssertEqual(header?.id, 7)
        XCTAssertEqual(header?.exitCode, 0)
        XCTAssertEqual(header?.byteLength, 128)

        XCTAssertNil(UnkernelDaemonCommands.parseExecResponseHeader("bad header"))
        XCTAssertNil(UnkernelDaemonCommands.parseExecResponseHeader("7 0 -1"))
    }

    func testExtractJsonObjectIgnoresLeadingLogs() throws {
        let noisy = """
        [boot] starting daemon check
        {"machineName":"iPhone","registrations":[]}
        """
        let parsed = try UnkernelDaemonCommands.extractJsonObject(from: noisy)
        XCTAssertEqual(parsed["machineName"] as? String, "iPhone")
    }

    func testProvisionScriptTargetsArm64AssetWithLatestFallbackAndProxy() {
        XCTAssertEqual(UnkernelDaemonCommands.daemonReleaseAsset, "deskfleet-linux-arm64.tar.gz")
        XCTAssertEqual(UnkernelDaemonCommands.kernelWasmAsset, "unkernel.wasm")
        XCTAssertEqual(UnkernelDaemonCommands.kernelWasmSha256.count, 64)
        XCTAssertEqual(UnkernelDaemonCommands.distroImageAsset, "debian.erofs")
        XCTAssertEqual(UnkernelDaemonCommands.distroImageSha256.count, 64)
        let urls = UnkernelDaemonCommands.upstreamDaemonReleaseUrls(versionName: "0.24.0")
        XCTAssertEqual(urls.primary, "https://github.com/yet-another-ai/deskfleet/releases/download/v0.24.0/deskfleet-linux-arm64.tar.gz")
        XCTAssertEqual(urls.fallback, "https://github.com/yet-another-ai/deskfleet/releases/latest/download/deskfleet-linux-arm64.tar.gz")

        let script = UnkernelDaemonCommands.provisionDaemonCommand(
            releaseUrl: urls.primary,
            fallbackReleaseUrl: urls.fallback,
            versionName: "0.24.0",
            proxy: UnkernelDaemonCommands.ProxyConfig(httpProxy: "http://192.168.1.2:7890", httpsProxy: nil)
        )
        XCTAssertTrue(script.contains("deskfleet-linux-arm64.tar.gz"))
        XCTAssertTrue(script.contains(urls.primary))
        XCTAssertTrue(script.contains(urls.fallback))
        XCTAssertTrue(script.contains("export HTTP_PROXY='http://192.168.1.2:7890'"))
        XCTAssertTrue(script.contains("./deskfleet-daemon"))
        XCTAssertTrue(script.contains("/opt/deskfleet/deskfleet-daemon"))
    }

    func testProvisionScriptSkipsRedownloadOnDevVersion() {
        let urls = UnkernelDaemonCommands.upstreamDaemonReleaseUrls(versionName: "1.0")
        XCTAssertEqual(urls.primary, urls.fallback)
        let script = UnkernelDaemonCommands.provisionDaemonCommand(
            releaseUrl: urls.primary,
            versionName: "1.0"
        )
        XCTAssertTrue(script.contains("need_download=0"))
        XCTAssertFalse(script.contains("--no-sparkplug"))
        XCTAssertFalse(script.contains("--jitless"))
    }

    func testEnsureDaemonRunningCommandConfiguresEnvAndBackgroundLaunch() {
        let plain = UnkernelDaemonCommands.ensureDaemonRunningCommand()
        XCTAssertTrue(plain.contains("/root/.deskfleet"))
        XCTAssertTrue(plain.contains("export HOME=/root"))
        XCTAssertTrue(plain.contains("export PATH='/root/.local/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin'"))
        XCTAssertTrue(plain.contains("NODE_OPTIONS='--dns-result-order=ipv4first'"))
        XCTAssertTrue(plain.contains(UnkernelDaemonCommands.daemonPidFile))
        XCTAssertTrue(plain.contains(UnkernelDaemonCommands.daemonLogFile))
        XCTAssertTrue(plain.contains(UnkernelDaemonCommands.daemonEnvFile))
        XCTAssertTrue(plain.contains("rm -f '/root/.deskfleet/daemon.json'"))
        XCTAssertTrue(plain.contains("nohup '/opt/deskfleet/deskfleet-daemon'"))
        XCTAssertFalse(plain.contains("GODEBUG"))
        XCTAssertFalse(plain.contains("NODE_USE_ENV_PROXY=1"))

        let proxied = UnkernelDaemonCommands.ensureDaemonRunningCommand(
            proxy: UnkernelDaemonCommands.ProxyConfig(
                httpProxy: "http://192.168.1.2:7890",
                httpsProxy: "http://192.168.1.2:7890"
            )
        )
        XCTAssertTrue(proxied.contains("NODE_OPTIONS='--dns-result-order=ipv4first --use-env-proxy'"))
        XCTAssertTrue(proxied.contains("export NODE_USE_ENV_PROXY=1"))
        XCTAssertTrue(proxied.contains("export HTTP_PROXY='http://192.168.1.2:7890'"))
        XCTAssertTrue(proxied.contains("export HTTPS_PROXY='http://192.168.1.2:7890'"))
        XCTAssertTrue(proxied.contains("export NO_PROXY='localhost,127.0.0.1,::1,10.0.2.2'"))
    }

    func testDaemonProbeCommandAndOutputParsing() {
        let cmd = UnkernelDaemonCommands.daemonProbeCommand(logOffset: 128)
        XCTAssertTrue(cmd.contains(UnkernelDaemonCommands.daemonDiscoveryPath))
        XCTAssertTrue(cmd.contains("tail -c +$((128 + 1))"))

        let waiting = UnkernelDaemonCommands.parseDaemonProbeOutput("STATE alive waiting 64\nbooting...\n")
        XCTAssertEqual(waiting?.alive, true)
        XCTAssertEqual(waiting?.discoveryReady, false)
        XCTAssertEqual(waiting?.nextOffset, 64)
        XCTAssertEqual(waiting?.logChunk, "booting...\n")

        let ready = UnkernelDaemonCommands.parseDaemonProbeOutput("STATE alive ready 128\n{\"event\":\"ready\"}\nnext\n")
        XCTAssertEqual(ready?.alive, true)
        XCTAssertEqual(ready?.discoveryReady, true)
        XCTAssertEqual(ready?.nextOffset, 128)
        XCTAssertEqual(ready?.logChunk, "{\"event\":\"ready\"}\nnext\n")

        let dead = UnkernelDaemonCommands.parseDaemonProbeOutput("STATE dead waiting 0\n")
        XCTAssertEqual(dead?.alive, false)
        XCTAssertEqual(dead?.discoveryReady, false)
        XCTAssertEqual(dead?.nextOffset, 0)
        XCTAssertEqual(dead?.logChunk, "")

        XCTAssertNil(UnkernelDaemonCommands.parseDaemonProbeOutput("garbage output"))
    }

    func testFormatByteCountFormatsUnitsConsistently() {
        XCTAssertEqual(UnkernelDaemonCommands.formatByteCount(512), "512 B")
        XCTAssertEqual(UnkernelDaemonCommands.formatByteCount(1536), "1.5 KiB")
        XCTAssertEqual(UnkernelDaemonCommands.formatByteCount(342 * 1024 * 1024), "342.0 MiB")
    }

    func testConfigureGuestNetworkAndClockCommandPrioritizesUnkernelDns() {
        let cmd = UnkernelDaemonCommands.configureGuestNetworkAndClockCommand(
            unixSeconds: 1_763_700_000,
            dnsServers: ["198.18.0.2", "1.1.1.1", "198.18.0.2", "bad-ip", "10.0.0.1"]
        )
        XCTAssertTrue(cmd.contains("date -u -s '@1763700000'"))
        XCTAssertTrue(cmd.contains("nameserver 10.0.2.3\nnameserver 198.18.0.2\nnameserver 1.1.1.1\nnameserver 10.0.0.1\nnameserver 8.8.8.8"))
        XCTAssertFalse(cmd.contains("box64"))
        XCTAssertTrue(cmd.contains("ip -4 route show default"))
    }

    func testRecommendedMemoryAndCodeRangeScaleSafely() {
        let giB: UInt64 = 1024 * 1024 * 1024
        XCTAssertEqual(UnkernelDaemonCommands.recommendedMemoryBytes(physicalMemoryBytes: 4 * giB), 512 * 1024 * 1024)
        XCTAssertEqual(UnkernelDaemonCommands.recommendedMemoryBytes(physicalMemoryBytes: 8 * giB), 1024 * 1024 * 1024)
        XCTAssertEqual(UnkernelDaemonCommands.recommendedMemoryBytes(physicalMemoryBytes: 12 * giB), 1024 * 1024 * 1024)
        XCTAssertEqual(UnkernelDaemonCommands.recommendedCodeRangeBytes(physicalMemoryBytes: 8 * giB), 192 * 1024 * 1024)
    }

    func testNetworkDiagnosticCommandUsesCurlProbe() {
        let diag = UnkernelDaemonCommands.networkDiagnosticCommand(
            serverUrl: "https://deskfleet.yetanother.ai/",
            proxy: UnkernelDaemonCommands.ProxyConfig(
                httpProxy: "http://192.168.1.2:7890",
                httpsProxy: nil
            )
        )
        XCTAssertTrue(diag.contains("https://deskfleet.yetanother.ai/api/site"))
        XCTAssertTrue(diag.contains("curl -fsS"))
        XCTAssertTrue(diag.contains("export HTTP_PROXY='http://192.168.1.2:7890'"))
        XCTAssertTrue(diag.contains("/etc/resolv.conf"))

        XCTAssertNil(UnkernelDaemonCommands.extractProbeError(from: "PROBE_HTTP 200\n"))
        XCTAssertEqual(
            UnkernelDaemonCommands.extractProbeError(from: "ip addr\nPROBE_ERR curl: (6) Could not resolve host\n"),
            "curl: (6) Could not resolve host"
        )
    }

    func testSettingsCommandQuotesArgumentsAndSetsHome() {
        XCTAssertEqual(
            UnkernelDaemonCommands.settingsCommand(args: ["get"]),
            "if [ -x '/opt/deskfleet/deskfleet-daemon' ]; then HOME=/root '/opt/deskfleet/deskfleet-daemon' settings 'get'; else exit 127; fi"
        )
        XCTAssertEqual(
            UnkernelDaemonCommands.settingsCommand(args: ["set", "remoteAgents.allowRead", "true"]),
            "if [ -x '/opt/deskfleet/deskfleet-daemon' ]; then HOME=/root '/opt/deskfleet/deskfleet-daemon' settings 'set' 'remoteAgents.allowRead' 'true'; else exit 127; fi"
        )
        XCTAssertEqual(
            UnkernelDaemonCommands.settingsCommand(args: ["set", "worktrees.root", "/tmp/a'b"]),
            "if [ -x '/opt/deskfleet/deskfleet-daemon' ]; then HOME=/root '/opt/deskfleet/deskfleet-daemon' settings 'set' 'worktrees.root' '/tmp/a'\"'\"'b'; else exit 127; fi"
        )
    }

    func testEnsureDaemonRunningCommandExportsIosScreenBridgeEnvWhenProvided() {
        let withoutBridge = UnkernelDaemonCommands.ensureDaemonRunningCommand()
        XCTAssertFalse(withoutBridge.contains("DESKFLEET_SCREEN_BRIDGE_ADDR"))
        XCTAssertFalse(withoutBridge.contains("DESKFLEET_SCREEN_BRIDGE_TOKEN"))

        let withBridge = UnkernelDaemonCommands.ensureDaemonRunningCommand(
            screenBridge: UnkernelDaemonCommands.ScreenBridgeConfig(
                host: IosScreenShareProtocol.guestBridgeHost,
                port: 49152,
                token: "deadbeef0123"
            )
        )
        XCTAssertTrue(withBridge.contains("export DESKFLEET_SCREEN_BRIDGE_ADDR='10.0.2.2:49152'"))
        XCTAssertTrue(withBridge.contains("export DESKFLEET_SCREEN_BRIDGE_TOKEN='deadbeef0123'"))
        XCTAssertTrue(withBridge.contains("export DESKFLEET_SCREEN_BRIDGE_SCOPE='self'"))
    }
}
