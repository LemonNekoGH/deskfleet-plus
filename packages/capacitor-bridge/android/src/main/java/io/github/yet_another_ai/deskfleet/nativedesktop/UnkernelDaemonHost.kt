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

internal data class ShellResult(val exitCode: Int, val stdout: String, val stderr: String)

internal fun interface EmbeddedAssetOpener {
    fun open(assetName: String): InputStream?
}

/** 3-method abstraction over [UnkernelV8Native] for JVM unit tests. */
internal interface UnkernelNativeRuntime {
    fun create(configJson: String, callbacks: UnkernelHostCallbacks): Long
    fun call(handle: Long, method: String, paramsJson: String): String
    fun destroy(handle: Long)
}

internal object JniUnkernelNativeRuntime : UnkernelNativeRuntime {
    override fun create(configJson: String, callbacks: UnkernelHostCallbacks): Long =
        UnkernelV8Native.nativeCreate(configJson, callbacks)

    override fun call(handle: Long, method: String, paramsJson: String): String =
        UnkernelV8Native.nativeCall(handle, method, paramsJson)

    override fun destroy(handle: Long) = UnkernelV8Native.nativeDestroy(handle)
}

/**
 * Thin Android host shell over the shared Rust `UnkernelManager` (`libdeskfleet_unkernel_v8.so`).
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
        override fun onEvent(kind: String, payload: String) {
            when (kind) {
                "log" -> for (listener in logListeners) listener(payload)
                "state" -> for (listener in stateListeners) listener(payload)
                "vm_stopped" -> runCatching { stopKeepAliveService() }
            }
        }

        override fun onHostCall(op: String, arg: String): String? = when (op) {
            "before_vm_start" -> runCatching { startKeepAliveService(); null }
                .getOrElse { it.message ?: "Failed to start local daemon foreground service" }
            "host_network" -> runCatching { hostNetworkProvider() }.getOrDefault("{}")
            "daemon_env" -> JSONObject()
                .put("DESKFLEET_ANDROID_SCRCPY_SERVER", GUEST_SCRCPY_PATH)
                .put("DESKFLEET_ANDROID_SCRCPY_VERSION", SCRCPY_VERSION)
                .toString()
            "staged_files" -> stagedScrcpyFilesJson()
            "apt_packages" -> JSONArray().put("adb").toString()
            else -> null
        }
    }

    private val handle: Long

    init {
        cleanupLegacyProotDirectories(filesDir, cacheDir)
        vmDir.mkdirs()
        // Avoid V8 Wasm SIGSEGV trap-handler conflicts with Android ART's libsigchain.
        val configJson = JSONObject()
            .put("vmDir", vmDir.absolutePath)
            .put("versionName", versionName)
            .put("fallbackMachineName", fallbackMachineName)
            .put("physicalMemoryBytes", physicalMemoryBytes)
            .put("enableTrapHandler", false)
            .toString()
        handle = runtime.create(configJson, callbacks)
    }

    private fun call(method: String, params: JSONObject = JSONObject()): String =
        runtime.call(handle, method, params.toString())

    private fun stagedScrcpyFilesJson(): String {
        val bytes = runCatching { assetOpener.open(EMBEDDED_SCRCPY_ASSET)?.use { it.readBytes() } }
            .getOrNull() ?: return "[]"
        if (bytes.isEmpty()) return "[]"
        return JSONArray().put(
            JSONObject()
                .put("guestPath", GUEST_SCRCPY_PATH)
                .put("contentBase64", Base64.getEncoder().encodeToString(bytes))
                .put("modeOctal", 0x1A4), // 0644
        ).toString()
    }

    fun addLogListener(listener: (String) -> Unit): () -> Unit {
        logListeners.add(listener)
        return { logListeners.remove(listener) }
    }

    fun addStateListener(listener: (String) -> Unit): () -> Unit {
        stateListeners.add(listener)
        return { stateListeners.remove(listener) }
    }

    fun isRunning(): Boolean = JSONObject(call("isRunning")).optBoolean("running", false)
    fun stateJson(): String = call("state")
    fun recentLogs(): String = JSONObject(call("recentLogs")).optString("logs", "")
    fun autoStartIfEnabled() { call("autoStart") }
    fun setEnabled(enabled: Boolean): String = call("setEnabled", JSONObject().put("enabled", enabled))
    fun setBackgroundMode(mode: String): String = call("setBackgroundMode", JSONObject().put("mode", mode))
    fun onBackground() { runCatching { call("onBackground") } }
    fun onForeground() { runCatching { call("onForeground") } }
    fun onMemoryWarning() { runCatching { call("onMemoryWarning") } }
    fun saveSnapshot(stop: Boolean): String = call("saveSnapshot", JSONObject().put("stop", stop))
    fun runtimeStats(log: Boolean = true): String = call("runtimeStats", JSONObject().put("log", log))
    fun start(interactive: Boolean): String = call("start", JSONObject().put("interactive", interactive))
    fun stop() { call("stop") }
    fun statusJson(): String = call("status")
    fun refreshCapabilities() { call("refreshCapabilities") }

    fun prepareEnrollment(serverUrl: String, teamId: String): String = call(
        "prepareEnrollment",
        JSONObject().put("serverUrl", serverUrl).put("teamId", teamId),
    )

    fun enroll(
        serverUrl: String,
        machineId: String,
        teamId: String,
        token: String,
        originId: String,
    ): String = call(
        "enroll",
        JSONObject()
            .put("serverUrl", serverUrl)
            .put("machineId", machineId)
            .put("teamId", teamId)
            .put("token", token)
            .put("originId", originId),
    )

    fun settings(args: List<String>): String = call(
        "settings",
        JSONObject().put("args", JSONArray(args)),
    )

    fun execGuest(command: String, timeoutSecs: Int = 30): ShellResult {
        val parsed = JSONObject(
            call("execGuest", JSONObject().put("command", command).put("timeoutSecs", timeoutSecs)),
        )
        return ShellResult(
            exitCode = parsed.optInt("exitCode", 1),
            stdout = parsed.optString("output", ""),
            stderr = "",
        )
    }

    fun runAdb(vararg args: String): ShellResult {
        val quoted = args.joinToString(" ") { shellQuote(it) }
        return execGuest(if (quoted.isEmpty()) "/usr/bin/adb" else "/usr/bin/adb $quoted", timeoutSecs = 30)
    }

    fun isAdbAvailable(): Boolean =
        isRunning() && runCatching { execGuest("test -x /usr/bin/adb", timeoutSecs = 10).exitCode == 0 }.getOrDefault(false)

    companion object {
        const val VM_DIR_NAME = "unkernel"
        const val EMBEDDED_SCRCPY_ASSET = "scrcpy-server.jar"
        const val GUEST_SCRCPY_PATH = "/opt/deskfleet/scrcpy-server.jar"
        const val SCRCPY_VERSION = "3.1"

        @Volatile
        private var instance: UnkernelDaemonHost? = null

        fun get(context: Context): UnkernelDaemonHost =
            instance ?: synchronized(this) {
                instance ?: createForContext(context.applicationContext).also { instance = it }
            }

        private fun createForContext(appContext: Context): UnkernelDaemonHost {
            val versionName = runCatching {
                appContext.packageManager.getPackageInfo(appContext.packageName, 0).versionName
            }.getOrNull()?.takeIf { it.isNotBlank() } ?: "0.0.0"
            return UnkernelDaemonHost(
                filesDir = appContext.filesDir,
                cacheDir = appContext.cacheDir,
                versionName = versionName,
                fallbackMachineName = Build.MODEL?.takeIf { it.isNotBlank() } ?: "Android",
                physicalMemoryBytes = readPhysicalMemoryBytes(appContext),
                runtime = JniUnkernelNativeRuntime,
                assetOpener = EmbeddedAssetOpener { name -> runCatching { appContext.assets.open(name) }.getOrNull() },
                startKeepAliveService = { LocalDaemonService.start(appContext) },
                stopKeepAliveService = { LocalDaemonService.stop(appContext) },
                hostNetworkProvider = { resolveAndroidHostNetworkJson(appContext) },
            )
        }

        internal fun cleanupLegacyProotDirectories(filesDir: File, cacheDir: File) {
            runCatching { File(filesDir, "linux").takeIf { it.exists() }?.deleteRecursively() }
            runCatching { File(cacheDir, "deskfleet-proot").takeIf { it.exists() }?.deleteRecursively() }
        }

        internal fun shellQuote(value: String): String = "'" + value.replace("'", "'\"'\"'") + "'"

        private fun readPhysicalMemoryBytes(context: Context): Long {
            val am = context.getSystemService(ActivityManager::class.java) ?: return 4L shl 30
            val info = ActivityManager.MemoryInfo()
            am.getMemoryInfo(info)
            return info.totalMem.takeIf { it > 0L } ?: (4L shl 30)
        }

        private fun resolveAndroidHostNetworkJson(context: Context): String {
            val cm = context.getSystemService(ConnectivityManager::class.java)
            val link = cm?.activeNetwork?.let { cm.getLinkProperties(it) }
            val dnsArray = JSONArray()
            val seen = LinkedHashSet<String>()
            link?.dnsServers?.forEach { addr ->
                if (addr is Inet4Address && !addr.isLoopbackAddress && !addr.isLinkLocalAddress && !addr.isAnyLocalAddress) {
                    addr.hostAddress?.takeIf { it.isNotBlank() && seen.add(it) }?.let(dnsArray::put)
                }
            }
            val payload = JSONObject().put("dns", dnsArray)
            val proxy = link?.httpProxy
            val host = proxy?.host?.trim().orEmpty()
            if (host.isNotEmpty() && host.lowercase() !in setOf("localhost", "127.0.0.1", "::1", "0.0.0.0")) {
                val port = proxy?.port ?: -1
                val url = if (port > 0) "http://$host:$port" else "http://$host"
                payload.put("httpProxy", url).put("httpsProxy", url)
            }
            return payload.toString()
        }
    }
}
