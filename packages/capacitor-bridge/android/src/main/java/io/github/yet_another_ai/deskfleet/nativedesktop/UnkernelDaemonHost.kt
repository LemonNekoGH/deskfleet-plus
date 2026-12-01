package io.github.yet_another_ai.deskfleet.nativedesktop

import android.app.ActivityManager
import android.content.Context
import android.net.ConnectivityManager
import android.os.Build
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.InputStream
import java.net.Inet4Address
import java.util.Base64
import java.util.concurrent.CopyOnWriteArrayList

internal data class ShellResult(
    val exitCode: Int,
    val stdout: String,
    val stderr: String,
)

internal fun interface EmbeddedAssetOpener {
    fun open(assetName: String): InputStream?
}

/**
 * Abstraction over [UnkernelV8Native] so [UnkernelDaemonHost] can be unit-tested on the JVM.
 */
internal interface UnkernelNativeRuntime {
    fun create(
        vmDir: String,
        versionName: String,
        fallbackMachineName: String,
        physicalMemoryBytes: Long,
        enableTrapHandler: Boolean,
        guestImageBaseUrl: String?,
        daemonReleaseBaseUrl: String?,
        callbacks: UnkernelHostCallbacks,
    ): Long

    fun destroy(handle: Long)
    fun isRunning(handle: Long): Boolean
    fun stateJson(handle: Long): String
    fun recentLogs(handle: Long): String
    fun autoStartIfEnabled(handle: Long)
    fun setEnabled(handle: Long, enabled: Boolean): String
    fun start(handle: Long, interactive: Boolean): String
    fun stop(handle: Long)
    fun statusJson(handle: Long): String
    fun prepareEnrollment(handle: Long, serverUrl: String, teamId: String): String
    fun enroll(
        handle: Long,
        serverUrl: String,
        machineId: String,
        teamId: String,
        token: String,
        originId: String,
    ): String

    fun settings(handle: Long, argsJson: String): String
    fun execGuestJson(handle: Long, command: String, timeoutSecs: Int): String
    fun refreshCapabilities(handle: Long)
}

internal object JniUnkernelNativeRuntime : UnkernelNativeRuntime {
    override fun create(
        vmDir: String,
        versionName: String,
        fallbackMachineName: String,
        physicalMemoryBytes: Long,
        enableTrapHandler: Boolean,
        guestImageBaseUrl: String?,
        daemonReleaseBaseUrl: String?,
        callbacks: UnkernelHostCallbacks,
    ): Long = UnkernelV8Native.nativeCreate(
        vmDir = vmDir,
        versionName = versionName,
        fallbackMachineName = fallbackMachineName,
        physicalMemoryBytes = physicalMemoryBytes,
        enableTrapHandler = enableTrapHandler,
        guestImageBaseUrl = guestImageBaseUrl,
        daemonReleaseBaseUrl = daemonReleaseBaseUrl,
        callbacks = callbacks,
    )

    override fun destroy(handle: Long) = UnkernelV8Native.nativeDestroy(handle)
    override fun isRunning(handle: Long): Boolean = UnkernelV8Native.nativeIsRunning(handle)
    override fun stateJson(handle: Long): String = UnkernelV8Native.nativeStateJson(handle)
    override fun recentLogs(handle: Long): String = UnkernelV8Native.nativeRecentLogs(handle)
    override fun autoStartIfEnabled(handle: Long) = UnkernelV8Native.nativeAutoStartIfEnabled(handle)
    override fun setEnabled(handle: Long, enabled: Boolean): String = UnkernelV8Native.nativeSetEnabled(handle, enabled)
    override fun start(handle: Long, interactive: Boolean): String = UnkernelV8Native.nativeStart(handle, interactive)
    override fun stop(handle: Long) = UnkernelV8Native.nativeStop(handle)
    override fun statusJson(handle: Long): String = UnkernelV8Native.nativeStatusJson(handle)
    override fun prepareEnrollment(handle: Long, serverUrl: String, teamId: String): String =
        UnkernelV8Native.nativePrepareEnrollment(handle, serverUrl, teamId)

    override fun enroll(
        handle: Long,
        serverUrl: String,
        machineId: String,
        teamId: String,
        token: String,
        originId: String,
    ): String = UnkernelV8Native.nativeEnroll(handle, serverUrl, machineId, teamId, token, originId)

    override fun settings(handle: Long, argsJson: String): String =
        UnkernelV8Native.nativeSettings(handle, argsJson)

    override fun execGuestJson(handle: Long, command: String, timeoutSecs: Int): String =
        UnkernelV8Native.nativeExecGuestJson(handle, command, timeoutSecs)

    override fun refreshCapabilities(handle: Long) = UnkernelV8Native.nativeRefreshCapabilities(handle)
}

/**
 * Thin Android host shell over the shared Rust `UnkernelManager` (`libdeskfleet_unkernel_v8.so`).
 * All guest provisioning, download (via Takanawa), exec framing, and lifecycle state management
 * live in `packages/capacitor-bridge/unkernel-v8`.
 */
internal class UnkernelDaemonHost internal constructor(
    filesDir: File,
    cacheDir: File,
    versionName: String,
    fallbackMachineName: String,
    physicalMemoryBytes: Long,
    private val runtime: UnkernelNativeRuntime,
    private val assetOpener: EmbeddedAssetOpener,
    private val startKeepAliveService: () -> Unit,
    private val stopKeepAliveService: () -> Unit,
    private val hostNetworkProvider: () -> String,
) {
    private val vmDir = File(filesDir, VM_DIR_NAME)
    private val logListeners = CopyOnWriteArrayList<(String) -> Unit>()
    private val stateListeners = CopyOnWriteArrayList<(String) -> Unit>()

    private val callbacks = object : UnkernelHostCallbacks {
        override fun onLog(chunk: String) {
            for (listener in logListeners) listener(chunk)
        }

        override fun onStateChanged(stateJson: String) {
            for (listener in stateListeners) listener(stateJson)
        }

        override fun beforeVmStart(interactive: Boolean): String? {
            return runCatching {
                startKeepAliveService()
                null
            }.getOrElse { error ->
                error.message ?: "Failed to start local daemon foreground service"
            }
        }

        override fun afterVmStop() {
            runCatching { stopKeepAliveService() }
        }

        override fun resolveHostNetworkJson(): String = runCatching { hostNetworkProvider() }.getOrDefault("{}")

        override fun extraDaemonEnvJson(): String = JSONObject()
            .put("DESKFLEET_ANDROID_SCRCPY_SERVER", GUEST_SCRCPY_PATH)
            .put("DESKFLEET_ANDROID_SCRCPY_VERSION", SCRCPY_VERSION)
            .toString()

        override fun stagedGuestFilesJson(): String {
            val jarBytes = runCatching {
                assetOpener.open(EMBEDDED_SCRCPY_ASSET)?.use { it.readBytes() }
            }.getOrNull() ?: return "[]"
            if (jarBytes.isEmpty()) return "[]"
            val entry = JSONObject()
                .put("guestPath", GUEST_SCRCPY_PATH)
                .put("contentBase64", Base64.getEncoder().encodeToString(jarBytes))
                .put("modeOctal", 0x1A4) // 0644
            return JSONArray().put(entry).toString()
        }

        override fun extraAptPackagesJson(): String = JSONArray().put("adb").toString()
    }

    private val handle: Long

    init {
        cleanupLegacyProotDirectories(filesDir, cacheDir)
        vmDir.mkdirs()
        handle = runtime.create(
            vmDir = vmDir.absolutePath,
            versionName = versionName,
            fallbackMachineName = fallbackMachineName,
            physicalMemoryBytes = physicalMemoryBytes,
            // Avoid V8 Wasm SIGSEGV trap-handler conflicts with Android ART's libsigchain.
            enableTrapHandler = false,
            guestImageBaseUrl = null,
            daemonReleaseBaseUrl = null,
            callbacks = callbacks,
        )
    }

    fun addLogListener(listener: (String) -> Unit): () -> Unit {
        logListeners.add(listener)
        return { logListeners.remove(listener) }
    }

    fun addStateListener(listener: (String) -> Unit): () -> Unit {
        stateListeners.add(listener)
        return { stateListeners.remove(listener) }
    }

    fun isRunning(): Boolean = runtime.isRunning(handle)
    fun stateJson(): String = runtime.stateJson(handle)
    fun recentLogs(): String = runtime.recentLogs(handle)
    fun autoStartIfEnabled() = runtime.autoStartIfEnabled(handle)
    fun setEnabled(enabled: Boolean): String = runtime.setEnabled(handle, enabled)
    fun start(interactive: Boolean): String = runtime.start(handle, interactive)
    fun stop() = runtime.stop(handle)
    fun statusJson(): String = runtime.statusJson(handle)
    fun prepareEnrollment(serverUrl: String, teamId: String): String =
        runtime.prepareEnrollment(handle, serverUrl, teamId)

    fun enroll(
        serverUrl: String,
        machineId: String,
        teamId: String,
        token: String,
        originId: String,
    ): String = runtime.enroll(handle, serverUrl, machineId, teamId, token, originId)

    fun settings(args: List<String>): String {
        val arr = JSONArray()
        for (arg in args) arr.put(arg)
        return runtime.settings(handle, arr.toString())
    }

    fun execGuest(command: String, timeoutSecs: Int = 30): ShellResult {
        val parsed = JSONObject(runtime.execGuestJson(handle, command, timeoutSecs))
        return ShellResult(
            exitCode = parsed.optInt("exitCode", 1),
            stdout = parsed.optString("output", ""),
            stderr = "",
        )
    }

    fun runAdb(vararg args: String): ShellResult {
        val quoted = args.joinToString(" ") { shellQuote(it) }
        val command = if (quoted.isEmpty()) "/usr/bin/adb" else "/usr/bin/adb $quoted"
        return execGuest(command, timeoutSecs = 30)
    }

    fun isAdbAvailable(): Boolean {
        if (!isRunning()) return false
        return runCatching {
            execGuest("test -x /usr/bin/adb", timeoutSecs = 10).exitCode == 0
        }.getOrDefault(false)
    }

    fun refreshCapabilities() = runtime.refreshCapabilities(handle)

    companion object {
        const val VM_DIR_NAME = "unkernel"
        const val EMBEDDED_SCRCPY_ASSET = "scrcpy-server.jar"
        const val GUEST_SCRCPY_PATH = "/opt/deskfleet/scrcpy-server.jar"
        const val SCRCPY_VERSION = "3.1"

        @Volatile
        private var instance: UnkernelDaemonHost? = null

        fun get(context: Context): UnkernelDaemonHost {
            val existing = instance
            if (existing != null) return existing
            return synchronized(this) {
                instance ?: createForContext(context.applicationContext).also { instance = it }
            }
        }

        private fun createForContext(appContext: Context): UnkernelDaemonHost {
            val versionName = runCatching {
                appContext.packageManager.getPackageInfo(appContext.packageName, 0).versionName
            }.getOrNull()?.takeIf { it.isNotBlank() } ?: "0.0.0"
            val fallbackName = Build.MODEL?.takeIf { it.isNotBlank() } ?: "Android"
            val totalMem = readPhysicalMemoryBytes(appContext)
            return UnkernelDaemonHost(
                filesDir = appContext.filesDir,
                cacheDir = appContext.cacheDir,
                versionName = versionName,
                fallbackMachineName = fallbackName,
                physicalMemoryBytes = totalMem,
                runtime = JniUnkernelNativeRuntime,
                assetOpener = EmbeddedAssetOpener { name ->
                    runCatching { appContext.assets.open(name) }.getOrNull()
                },
                startKeepAliveService = { LocalDaemonService.start(appContext) },
                stopKeepAliveService = { LocalDaemonService.stop(appContext) },
                hostNetworkProvider = { resolveAndroidHostNetworkJson(appContext) },
            )
        }

        internal fun cleanupLegacyProotDirectories(filesDir: File, cacheDir: File) {
            runCatching { File(filesDir, "linux").takeIf { it.exists() }?.deleteRecursively() }
            runCatching { File(cacheDir, "deskfleet-proot").takeIf { it.exists() }?.deleteRecursively() }
        }

        internal fun shellQuote(value: String): String =
            "'" + value.replace("'", "'\"'\"'") + "'"

        private fun readPhysicalMemoryBytes(context: Context): Long {
            val am = context.getSystemService(ActivityManager::class.java) ?: return 4L * 1024L * 1024L * 1024L
            val info = ActivityManager.MemoryInfo()
            am.getMemoryInfo(info)
            return info.totalMem.takeIf { it > 0L } ?: (4L * 1024L * 1024L * 1024L)
        }

        private fun resolveAndroidHostNetworkJson(context: Context): String {
            val cm = context.getSystemService(ConnectivityManager::class.java)
            val link = cm?.activeNetwork?.let { cm.getLinkProperties(it) }
            val dnsArray = JSONArray()
            val seen = LinkedHashSet<String>()
            link?.dnsServers?.forEach { addr ->
                if (addr is Inet4Address && !addr.isLoopbackAddress && !addr.isLinkLocalAddress && !addr.isAnyLocalAddress) {
                    val host = addr.hostAddress
                    if (!host.isNullOrBlank() && seen.add(host)) {
                        dnsArray.put(host)
                    }
                }
            }
            val payload = JSONObject().put("dns", dnsArray)
            val proxy = link?.httpProxy
            val host = proxy?.host?.trim().orEmpty()
            val lower = host.lowercase()
            if (host.isNotEmpty() && lower !in setOf("localhost", "127.0.0.1", "::1", "0.0.0.0")) {
                val port = proxy?.port ?: -1
                val url = if (port > 0) "http://$host:$port" else "http://$host"
                payload.put("httpProxy", url)
                payload.put("httpsProxy", url)
            }
            return payload.toString()
        }
    }
}
