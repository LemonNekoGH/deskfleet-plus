// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
import Foundation
import XCTest
@testable import DeskFleetLocalFiles

final class UnkernelJitRoutingTests: XCTestCase {
    func testPreferredCallbackSchemePrefersForkBundleIdentifierOverUpstream() {
        let scheme = UnkernelJitRouting.preferredCallbackScheme(
            registeredSchemes: ["ai.yetanother.deskfleet", "moe.remon.deskfleet.plus"],
            bundleIdentifier: "moe.remon.deskfleet.plus"
        )
        XCTAssertEqual(scheme, "moe.remon.deskfleet.plus")

        // Re-signed sideloaded builds may rewrite bundleIdentifier to include a Team ID suffix,
        // while keeping DeskFleet Plus's URL scheme in Info.plist.
        let resigned = UnkernelJitRouting.preferredCallbackScheme(
            registeredSchemes: ["ai.yetanother.deskfleet", "moe.remon.deskfleet.plus"],
            bundleIdentifier: "moe.remon.deskfleet.plus.TEAM123"
        )
        XCTAssertEqual(resigned, "moe.remon.deskfleet.plus")

        // Fallback when no URL types are registered.
        let fallback = UnkernelJitRouting.preferredCallbackScheme(
            registeredSchemes: [],
            bundleIdentifier: nil
        )
        XCTAssertEqual(fallback, UnkernelJitRouting.defaultCallbackScheme)
    }

    func testLocalDevVpnEnableURLIncludesCallbackScheme() {
        let url = UnkernelJitRouting.localDevVpnEnableURL(callbackScheme: "moe.remon.deskfleet.plus")
        XCTAssertEqual(url.absoluteString, "localdevvpn://enable?scheme=moe.remon.deskfleet.plus")

        let noCallback = UnkernelJitRouting.localDevVpnEnableURL(callbackScheme: "  ")
        XCTAssertEqual(noCallback.absoluteString, "localdevvpn://enable")
    }

    func testDeveloperModeSettingsURLsProvideOrderedFallbackChain() {
        let urls = UnkernelJitRouting.developerModeSettingsURLs(fallbackSettingsURL: "app-settings:")
        XCTAssertEqual(
            urls.map(\.absoluteString),
            [
                "App-Prefs:Privacy&path=DEVELOPER_MODE",
                "App-Prefs:root=Privacy&path=DEVELOPER_MODE",
                "App-Prefs:Privacy",
                "app-settings:",
            ]
        )

        let deduplicated = UnkernelJitRouting.developerModeSettingsURLs(fallbackSettingsURL: "App-Prefs:Privacy")
        XCTAssertEqual(
            deduplicated.map(\.absoluteString),
            [
                "App-Prefs:Privacy&path=DEVELOPER_MODE",
                "App-Prefs:root=Privacy&path=DEVELOPER_MODE",
                "App-Prefs:Privacy",
            ]
        )
    }

    func testShouldAutoActivateJitRequiresPairingVpnIdleAndSingleAttempt() {
        XCTAssertTrue(UnkernelJitRouting.shouldAutoActivateJit(
            hasPairingFile: true,
            vpnReachable: true,
            isBusy: false,
            isPairing: false,
            hasAttemptedAutoActivation: false
        ))
        XCTAssertFalse(UnkernelJitRouting.shouldAutoActivateJit(
            hasPairingFile: false,
            vpnReachable: true,
            isBusy: false,
            isPairing: false,
            hasAttemptedAutoActivation: false
        ))
        XCTAssertFalse(UnkernelJitRouting.shouldAutoActivateJit(
            hasPairingFile: true,
            vpnReachable: false,
            isBusy: false,
            isPairing: false,
            hasAttemptedAutoActivation: false
        ))
        XCTAssertFalse(UnkernelJitRouting.shouldAutoActivateJit(
            hasPairingFile: true,
            vpnReachable: true,
            isBusy: true,
            isPairing: false,
            hasAttemptedAutoActivation: false
        ))
        XCTAssertFalse(UnkernelJitRouting.shouldAutoActivateJit(
            hasPairingFile: true,
            vpnReachable: true,
            isBusy: false,
            isPairing: true,
            hasAttemptedAutoActivation: false
        ))
        XCTAssertFalse(UnkernelJitRouting.shouldAutoActivateJit(
            hasPairingFile: true,
            vpnReachable: true,
            isBusy: false,
            isPairing: false,
            hasAttemptedAutoActivation: true
        ))
    }

    func testShouldAutoLaunchLocalDevVpnPreventsLoopsAndRespectsAvailability() {
        XCTAssertTrue(UnkernelJitRouting.shouldAutoLaunchLocalDevVpn(
            autoTriggerRequested: true,
            hasPairingFile: true,
            vpnReachable: false,
            canOpenLocalDevVpn: true,
            isBusy: false,
            isPairing: false,
            hasAttemptedAutoLaunch: false
        ))
        XCTAssertFalse(UnkernelJitRouting.shouldAutoLaunchLocalDevVpn(
            autoTriggerRequested: false,
            hasPairingFile: true,
            vpnReachable: false,
            canOpenLocalDevVpn: true,
            isBusy: false,
            isPairing: false,
            hasAttemptedAutoLaunch: false
        ))
        XCTAssertFalse(UnkernelJitRouting.shouldAutoLaunchLocalDevVpn(
            autoTriggerRequested: true,
            hasPairingFile: true,
            vpnReachable: true,
            canOpenLocalDevVpn: true,
            isBusy: false,
            isPairing: false,
            hasAttemptedAutoLaunch: false
        ))
        XCTAssertFalse(UnkernelJitRouting.shouldAutoLaunchLocalDevVpn(
            autoTriggerRequested: true,
            hasPairingFile: true,
            vpnReachable: false,
            canOpenLocalDevVpn: false,
            isBusy: false,
            isPairing: false,
            hasAttemptedAutoLaunch: false
        ))
        XCTAssertFalse(UnkernelJitRouting.shouldAutoLaunchLocalDevVpn(
            autoTriggerRequested: true,
            hasPairingFile: true,
            vpnReachable: false,
            canOpenLocalDevVpn: true,
            isBusy: false,
            isPairing: false,
            hasAttemptedAutoLaunch: true
        ))
    }
}
