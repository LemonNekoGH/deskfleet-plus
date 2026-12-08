package io.github.yet_another_ai.deskfleet.nativedesktop

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.IBinder
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat

internal enum class LocalDaemonQuickAction(val label: String) {
    RECONNECT("Reconnect"),
    START_PAIRING("Pair"),
    STOP_PAIRING("Stop pairing"),
    OPEN_DEVELOPER_OPTIONS("Dev options"),
}

internal data class LocalDaemonNotificationSpec(
    val contentText: String,
    val actions: List<LocalDaemonQuickAction>,
)

/**
 * Keeps the Android app process alive with a special-use foreground service and partial wake lock
 * while the embedded in-process unkernel + V8 Linux guest and deskfleet-daemon are running,
 * and coordinates background Wireless ADB discovery/keep-alive.
 */
class LocalDaemonService : Service() {
    private val notificationLock = Any()
    private var wakeLock: PowerManager.WakeLock? = null
    private var stopWirelessAdbListener: (() -> Unit)? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val action = intent?.action
        if (action == ACTION_STOP) {
            stopKeepAlive(callStopSelf = true)
            return START_NOT_STICKY
        }

        val controller = WirelessAdbController.get(applicationContext)
        val isQuickAction = action in QUICK_ACTION_INTENTS
        if (!isActive || !isQuickAction) {
            synchronized(notificationLock) {
                isActive = true
                ensureWirelessAdbListenerLocked(controller)
                startForegroundNotification(controller.getStatus(refresh = false))
            }
            acquireWakeLock()
            controller.startBackgroundMonitoring()
            // If Android restarted the sticky service after a process kill, resume the VM if enabled.
            runCatching { UnkernelDaemonHost.get(applicationContext).autoStartIfEnabled() }
        }

        when (action) {
            ACTION_WIRELESS_ADB_RECONNECT -> controller.reconnectAsync()
            ACTION_WIRELESS_ADB_START_PAIRING -> controller.startPairingDiscoveryAsync()
            ACTION_WIRELESS_ADB_STOP_PAIRING -> controller.stopPairingDiscoveryAsync()
        }
        return START_STICKY
    }

    override fun onDestroy() {
        stopKeepAlive(callStopSelf = false)
        super.onDestroy()
    }

    private fun ensureWirelessAdbListenerLocked(controller: WirelessAdbController) {
        if (stopWirelessAdbListener != null) return
        stopWirelessAdbListener = controller.addStateListener { state ->
            updateForegroundNotification(state)
        }
    }

    private fun acquireWakeLock() {
        if (wakeLock?.isHeld == true) return
        val power = getSystemService(PowerManager::class.java) ?: return
        wakeLock = power.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, WAKE_LOCK_TAG).apply {
            setReferenceCounted(false)
            acquire()
        }
    }

    private fun releaseWakeLock() {
        wakeLock?.let { lock ->
            wakeLock = null
            if (lock.isHeld) {
                runCatching { lock.release() }
            }
        }
    }

    private fun stopKeepAlive(callStopSelf: Boolean) {
        synchronized(notificationLock) {
            isActive = false
            stopWirelessAdbListener?.invoke()
            stopWirelessAdbListener = null
            ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        }
        WirelessAdbController.get(applicationContext).stopBackgroundMonitoring()
        releaseWakeLock()
        if (callStopSelf) stopSelf()
    }

    private fun ensureNotificationChannel() {
        val manager = getSystemService(NotificationManager::class.java) ?: return
        if (manager.getNotificationChannel(CHANNEL_ID) == null) {
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL_ID, "Local machine daemon", NotificationManager.IMPORTANCE_LOW).apply {
                    setShowBadge(false)
                    enableVibration(false)
                    setSound(null, null)
                },
            )
        }
    }

    private fun startForegroundNotification(wirelessAdbState: WirelessAdbState) {
        ensureNotificationChannel()
        val notification = buildForegroundNotification(wirelessAdbState)
        ServiceCompat.startForeground(this, NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
    }

    private fun updateForegroundNotification(wirelessAdbState: WirelessAdbState) {
        synchronized(notificationLock) {
            if (!isActive) return
            ensureNotificationChannel()
            val manager = getSystemService(NotificationManager::class.java) ?: return
            runCatching {
                manager.notify(NOTIFICATION_ID, buildForegroundNotification(wirelessAdbState))
            }
        }
    }

    private fun buildForegroundNotification(wirelessAdbState: WirelessAdbState): Notification {
        val spec = buildNotificationSpec(wirelessAdbState)
        val builder = NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(applicationInfo.icon.takeIf { it != 0 } ?: android.R.drawable.ic_media_play)
            .setContentTitle("DeskFleet Plus")
            .setSubText("Local daemon running")
            .setContentText(spec.contentText)
            .setStyle(NotificationCompat.BigTextStyle().bigText(spec.contentText))
            .setOngoing(true)
            .setSilent(true)
            .setOnlyAlertOnce(true)
            .setCategory(NotificationCompat.CATEGORY_SERVICE)

        packageManager.getLaunchIntentForPackage(packageName)?.let { launchIntent ->
            val contentIntent = PendingIntent.getActivity(
                this,
                REQUEST_CODE_OPEN_APP,
                launchIntent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            builder.setContentIntent(contentIntent)
        }

        for (quickAction in spec.actions) {
            val pendingIntent = when (quickAction) {
                LocalDaemonQuickAction.RECONNECT -> serviceActionPendingIntent(
                    REQUEST_CODE_RECONNECT,
                    ACTION_WIRELESS_ADB_RECONNECT,
                )
                LocalDaemonQuickAction.START_PAIRING -> serviceActionPendingIntent(
                    REQUEST_CODE_START_PAIRING,
                    ACTION_WIRELESS_ADB_START_PAIRING,
                )
                LocalDaemonQuickAction.STOP_PAIRING -> serviceActionPendingIntent(
                    REQUEST_CODE_STOP_PAIRING,
                    ACTION_WIRELESS_ADB_STOP_PAIRING,
                )
                LocalDaemonQuickAction.OPEN_DEVELOPER_OPTIONS -> PendingIntent.getActivity(
                    this,
                    REQUEST_CODE_OPEN_DEV_OPTIONS,
                    WirelessAdbController.createDeveloperOptionsIntent(this),
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                )
            }
            builder.addAction(0, quickAction.label, pendingIntent)
        }

        return builder.build()
    }

    private fun serviceActionPendingIntent(requestCode: Int, action: String): PendingIntent {
        val intent = Intent(this, LocalDaemonService::class.java).setAction(action)
        return PendingIntent.getService(
            this,
            requestCode,
            intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }

    companion object {
        private const val CHANNEL_ID = "deskfleet_local_daemon"
        private const val NOTIFICATION_ID = 47702
        private const val WAKE_LOCK_TAG = "DeskFleetPlus:LocalDaemon"
        private const val ACTION_STOP = "io.github.yet_another_ai.deskfleet.action.STOP_LOCAL_DAEMON"
        private const val ACTION_WIRELESS_ADB_RECONNECT =
            "io.github.yet_another_ai.deskfleet.action.WIRELESS_ADB_RECONNECT"
        private const val ACTION_WIRELESS_ADB_START_PAIRING =
            "io.github.yet_another_ai.deskfleet.action.WIRELESS_ADB_START_PAIRING"
        private const val ACTION_WIRELESS_ADB_STOP_PAIRING =
            "io.github.yet_another_ai.deskfleet.action.WIRELESS_ADB_STOP_PAIRING"
        private val QUICK_ACTION_INTENTS = setOf(
            ACTION_WIRELESS_ADB_RECONNECT,
            ACTION_WIRELESS_ADB_START_PAIRING,
            ACTION_WIRELESS_ADB_STOP_PAIRING,
        )
        private const val REQUEST_CODE_OPEN_APP = 100
        private const val REQUEST_CODE_RECONNECT = 101
        private const val REQUEST_CODE_START_PAIRING = 102
        private const val REQUEST_CODE_STOP_PAIRING = 103
        private const val REQUEST_CODE_OPEN_DEV_OPTIONS = 104

        @Volatile var isActive: Boolean = false
            private set

        fun start(context: Context) {
            ContextCompat.startForegroundService(context, Intent(context, LocalDaemonService::class.java))
        }

        fun stop(context: Context) {
            if (isActive) {
                context.startService(Intent(context, LocalDaemonService::class.java).setAction(ACTION_STOP))
            }
        }

        internal fun buildNotificationSpec(state: WirelessAdbState): LocalDaemonNotificationSpec {
            return when (state.phase) {
                WirelessAdbPhase.UNPROVISIONED -> LocalDaemonNotificationSpec(
                    contentText = "Local Linux guest running · Wireless ADB unavailable",
                    actions = emptyList(),
                )
                WirelessAdbPhase.CONNECTED -> {
                    val statusText = when {
                        state.tcpip5555Active -> "Wireless ADB connected (TCP/IP 5555)"
                        !state.endpoint.isNullOrBlank() -> "Wireless ADB connected (${state.endpoint})"
                        else -> "Wireless ADB connected"
                    }
                    LocalDaemonNotificationSpec(
                        contentText = statusText,
                        actions = listOf(
                            LocalDaemonQuickAction.RECONNECT,
                            LocalDaemonQuickAction.OPEN_DEVELOPER_OPTIONS,
                        ),
                    )
                }
                WirelessAdbPhase.CONNECTING -> LocalDaemonNotificationSpec(
                    contentText = "Wireless ADB connecting...",
                    actions = if (state.pairingDiscoveryActive) {
                        listOf(LocalDaemonQuickAction.STOP_PAIRING)
                    } else {
                        emptyList()
                    },
                )
                WirelessAdbPhase.PAIRING -> LocalDaemonNotificationSpec(
                    contentText = state.pairingPort?.let { "Wireless ADB pairing (port $it)..." }
                        ?: "Wireless ADB pairing...",
                    actions = emptyList(),
                )
                WirelessAdbPhase.DISCONNECTED,
                WirelessAdbPhase.ERROR -> {
                    val statusText = when {
                        state.pairingPort != null -> "Wireless ADB pairing port ${state.pairingPort} ready"
                        state.pairingDiscoveryActive -> "Wireless ADB waiting for pairing code..."
                        state.phase == WirelessAdbPhase.ERROR && !state.detail.isNullOrBlank() ->
                            "Wireless ADB error: ${state.detail}"
                        else -> "Wireless ADB disconnected"
                    }
                    val actions = if (state.pairingDiscoveryActive) {
                        listOf(
                            LocalDaemonQuickAction.STOP_PAIRING,
                            LocalDaemonQuickAction.OPEN_DEVELOPER_OPTIONS,
                        )
                    } else {
                        listOf(
                            LocalDaemonQuickAction.RECONNECT,
                            LocalDaemonQuickAction.START_PAIRING,
                            LocalDaemonQuickAction.OPEN_DEVELOPER_OPTIONS,
                        )
                    }
                    LocalDaemonNotificationSpec(
                        contentText = statusText,
                        actions = actions,
                    )
                }
            }
        }
    }
}
