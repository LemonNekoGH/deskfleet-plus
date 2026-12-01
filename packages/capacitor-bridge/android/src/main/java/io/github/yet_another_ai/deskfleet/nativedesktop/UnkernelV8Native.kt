package io.github.yet_another_ai.deskfleet.nativedesktop

/**
 * Callbacks invoked from the shared Rust `UnkernelManager` (`libdeskfleet_unkernel_v8.so`)
 * back into the thin Android host shell.
 */
internal interface UnkernelHostCallbacks {
    fun onLog(chunk: String)
    fun onStateChanged(stateJson: String)
    fun beforeVmStart(interactive: Boolean): String?
    fun afterVmStop()
    fun resolveHostNetworkJson(): String
    fun extraDaemonEnvJson(): String
    fun stagedGuestFilesJson(): String
    fun extraAptPackagesJson(): String
}

/**
 * Thin JNI entry points into the shared Android + iOS `deskfleet-unkernel-v8` Rust crate.
 */
internal class UnkernelV8Native {
    companion object {
        init {
            System.loadLibrary("deskfleet_unkernel_v8")
        }

        @JvmStatic
        external fun nativeCreate(
            vmDir: String,
            versionName: String,
            fallbackMachineName: String,
            physicalMemoryBytes: Long,
            enableTrapHandler: Boolean,
            guestImageBaseUrl: String?,
            daemonReleaseBaseUrl: String?,
            callbacks: Any?,
        ): Long

        @JvmStatic
        external fun nativeDestroy(handle: Long)

        @JvmStatic
        external fun nativeIsRunning(handle: Long): Boolean

        @JvmStatic
        external fun nativeStateJson(handle: Long): String

        @JvmStatic
        external fun nativeRecentLogs(handle: Long): String

        @JvmStatic
        external fun nativeAutoStartIfEnabled(handle: Long)

        @JvmStatic
        external fun nativeSetEnabled(handle: Long, enabled: Boolean): String

        @JvmStatic
        external fun nativeStart(handle: Long, interactive: Boolean): String

        @JvmStatic
        external fun nativeStop(handle: Long)

        @JvmStatic
        external fun nativeStatusJson(handle: Long): String

        @JvmStatic
        external fun nativePrepareEnrollment(handle: Long, serverUrl: String, teamId: String): String

        @JvmStatic
        external fun nativeEnroll(
            handle: Long,
            serverUrl: String,
            machineId: String,
            teamId: String,
            token: String,
            originId: String,
        ): String

        @JvmStatic
        external fun nativeSettings(handle: Long, argsJson: String): String

        @JvmStatic
        external fun nativeExecGuestJson(handle: Long, command: String, timeoutSecs: Int): String

        @JvmStatic
        external fun nativeRefreshCapabilities(handle: Long)
    }
}
