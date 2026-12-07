package io.github.yet_another_ai.deskfleet.nativedesktop

import org.junit.Assert.assertEquals
import org.junit.Test

class LocalDaemonServiceTest {
    @Test
    fun connectedTcpip5555ShowsStatusAndReconnectPlusDevOptions() {
        val spec = LocalDaemonService.buildNotificationSpec(
            WirelessAdbState(
                phase = WirelessAdbPhase.CONNECTED,
                endpoint = "10.0.2.2:5555",
                tcpip5555Active = true,
            ),
        )
        assertEquals("Wireless ADB connected (TCP/IP 5555)", spec.contentText)
        assertEquals(
            listOf(
                LocalDaemonQuickAction.RECONNECT,
                LocalDaemonQuickAction.OPEN_DEVELOPER_OPTIONS,
            ),
            spec.actions,
        )
    }

    @Test
    fun connectedTlsShowsEndpoint() {
        val spec = LocalDaemonService.buildNotificationSpec(
            WirelessAdbState(
                phase = WirelessAdbPhase.CONNECTED,
                endpoint = "10.0.2.2:41234",
                tcpip5555Active = false,
            ),
        )
        assertEquals("Wireless ADB connected (10.0.2.2:41234)", spec.contentText)
        assertEquals(
            listOf(
                LocalDaemonQuickAction.RECONNECT,
                LocalDaemonQuickAction.OPEN_DEVELOPER_OPTIONS,
            ),
            spec.actions,
        )
    }

    @Test
    fun disconnectedOffersReconnectPairAndDevOptions() {
        val spec = LocalDaemonService.buildNotificationSpec(
            WirelessAdbState(phase = WirelessAdbPhase.DISCONNECTED),
        )
        assertEquals("Wireless ADB disconnected", spec.contentText)
        assertEquals(
            listOf(
                LocalDaemonQuickAction.RECONNECT,
                LocalDaemonQuickAction.START_PAIRING,
                LocalDaemonQuickAction.OPEN_DEVELOPER_OPTIONS,
            ),
            spec.actions,
        )
    }

    @Test
    fun pairingDiscoveryOffersStopPairingAndDevOptions() {
        val searching = LocalDaemonService.buildNotificationSpec(
            WirelessAdbState(
                phase = WirelessAdbPhase.DISCONNECTED,
                pairingDiscoveryActive = true,
            ),
        )
        assertEquals("Wireless ADB waiting for pairing code...", searching.contentText)
        assertEquals(
            listOf(
                LocalDaemonQuickAction.STOP_PAIRING,
                LocalDaemonQuickAction.OPEN_DEVELOPER_OPTIONS,
            ),
            searching.actions,
        )

        val discovered = LocalDaemonService.buildNotificationSpec(
            WirelessAdbState(
                phase = WirelessAdbPhase.DISCONNECTED,
                pairingDiscoveryActive = true,
                pairingPort = 37123,
            ),
        )
        assertEquals("Wireless ADB pairing port 37123 ready", discovered.contentText)
        assertEquals(
            listOf(
                LocalDaemonQuickAction.STOP_PAIRING,
                LocalDaemonQuickAction.OPEN_DEVELOPER_OPTIONS,
            ),
            discovered.actions,
        )
    }

    @Test
    fun errorConnectingPairingAndUnprovisionedReflectCurrentState() {
        val error = LocalDaemonService.buildNotificationSpec(
            WirelessAdbState(
                phase = WirelessAdbPhase.ERROR,
                detail = "Connection refused",
            ),
        )
        assertEquals("Wireless ADB error: Connection refused", error.contentText)
        assertEquals(
            listOf(
                LocalDaemonQuickAction.RECONNECT,
                LocalDaemonQuickAction.START_PAIRING,
                LocalDaemonQuickAction.OPEN_DEVELOPER_OPTIONS,
            ),
            error.actions,
        )

        val pairing = LocalDaemonService.buildNotificationSpec(
            WirelessAdbState(
                phase = WirelessAdbPhase.PAIRING,
                pairingPort = 39812,
            ),
        )
        assertEquals("Wireless ADB pairing (port 39812)...", pairing.contentText)
        assertEquals(emptyList<LocalDaemonQuickAction>(), pairing.actions)

        val unprovisioned = LocalDaemonService.buildNotificationSpec(
            WirelessAdbState(phase = WirelessAdbPhase.UNPROVISIONED),
        )
        assertEquals("Local Linux guest running · Wireless ADB unavailable", unprovisioned.contentText)
        assertEquals(emptyList<LocalDaemonQuickAction>(), unprovisioned.actions)
    }
}
