package io.github.yet_another_ai.deskfleet.nativedesktop

/**
 * Callbacks invoked from the shared Rust `UnkernelManager` (`libdeskfleet_unkernel_v8.so`)
 * back into the thin Android host shell.
 */
internal interface UnkernelHostCallbacks {
    fun onEvent(kind: String, payload: String)
    fun onHostCall(op: String, arg: String): String?
}

/**
 * Thin 3-function JSON JNI bridge into the shared Android + iOS `deskfleet-unkernel-v8` crate.
 */
internal class UnkernelV8Native {
    companion object {
        init {
            System.loadLibrary("deskfleet_unkernel_v8")
        }

        @JvmStatic
        external fun nativeCreate(configJson: String, callbacks: Any?): Long

        @JvmStatic
        external fun nativeCall(handle: Long, method: String, paramsJson: String): String

        @JvmStatic
        external fun nativeDestroy(handle: Long)
    }
}
