package io.github.yet_another_ai.deskfleet.nativedesktop

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.IBinder
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat

/**
 * Keeps the Android app process alive with a special-use foreground service and partial wake lock
 * while the embedded in-process unkernel + V8 Linux guest and deskfleet-daemon are running,
 * and coordinates background Wireless ADB discovery/keep-alive.
 */
class LocalDaemonService : Service() {
    private var wakeLock: PowerManager.WakeLock? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopKeepAlive(callStopSelf = true)
            return START_NOT_STICKY
        }

        isActive = true
        startForegroundNotification()
        acquireWakeLock()
        WirelessAdbController.get(applicationContext).startBackgroundMonitoring()
        // If Android restarted the sticky service after a process kill, resume the VM if enabled.
        runCatching { UnkernelDaemonHost.get(applicationContext).autoStartIfEnabled() }
        return START_STICKY
    }

    override fun onDestroy() {
        stopKeepAlive(callStopSelf = false)
        super.onDestroy()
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
        isActive = false
        WirelessAdbController.get(applicationContext).stopBackgroundMonitoring()
        releaseWakeLock()
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        if (callStopSelf) stopSelf()
    }

    private fun startForegroundNotification() {
        val manager = getSystemService(NotificationManager::class.java)
        if (manager != null && manager.getNotificationChannel(CHANNEL_ID) == null) {
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL_ID, "Local machine daemon", NotificationManager.IMPORTANCE_LOW).apply {
                    setShowBadge(false)
                    enableVibration(false)
                    setSound(null, null)
                },
            )
        }
        val notification = NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(applicationInfo.icon.takeIf { it != 0 } ?: android.R.drawable.ic_media_play)
            .setContentTitle("DeskFleet Plus")
            .setContentText("Local Linux guest and daemon running")
            .setOngoing(true)
            .setSilent(true)
            .setCategory(NotificationCompat.CATEGORY_SERVICE)
            .build()

        ServiceCompat.startForeground(this, NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
    }

    companion object {
        private const val CHANNEL_ID = "deskfleet_local_daemon"
        private const val NOTIFICATION_ID = 47702
        private const val WAKE_LOCK_TAG = "DeskFleetPlus:LocalDaemon"
        private const val ACTION_STOP = "io.github.yet_another_ai.deskfleet.action.STOP_LOCAL_DAEMON"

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
    }
}
