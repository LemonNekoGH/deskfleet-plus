package io.github.yet_another_ai.deskfleet.nativedesktop

import org.json.JSONArray
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.*
import org.junit.Test
import java.io.ByteArrayInputStream
import java.io.File
import java.nio.file.Files
import java.util.Base64

class UnkernelDaemonHostTest {
    private val tempDir = Files.createTempDirectory("deskfleet-unkernel-host-test").toFile()
    private val filesDir = File(tempDir, "files")
    private val cacheDir = File(tempDir, "cache")

    @After
    fun cleanup() {
        tempDir.deleteRecursively()
    }

    private class FakeNativeRuntime : UnkernelNativeRuntime {
        var createdConfig = JSONObject()
        var callbacks: UnkernelHostCallbacks? = null
        var running = false
        val executedCommands = mutableListOf<String>()
        var lastSettingsArgsJson: String? = null

        override fun create(configJson: String, callbacks: UnkernelHostCallbacks): Long {
            this.createdConfig = JSONObject(configJson)
            this.callbacks = callbacks
            return 42L
        }

        override fun call(handle: Long, method: String, paramsJson: String): String {
            val params = JSONObject(paramsJson)
            return when (method) {
                "isRunning" -> JSONObject().put("running", running).toString()
                "state" -> """{"enabled":true,"status":"${if (running) "running" else "stopped"}"}"""
                "recentLogs" -> JSONObject().put("logs", "boot ok\n").toString()
                "setEnabled" -> {
                    if (params.getBoolean("enabled")) {
                        callbacks?.onHostCall("before_vm_start", "true")
                        running = true
                    } else {
                        running = false
                        callbacks?.onEvent("vm_stopped", "")
                    }
                    call(handle, "state", "{}")
                }
                "settings" -> {
                    lastSettingsArgsJson = params.getJSONArray("args").toString()
                    """{"remoteAgents":{},"worktrees":{}}"""
                }
                "execGuest" -> {
                    executedCommands += params.getString("command")
                    JSONObject()
                        .put("exitCode", 0)
                        .put("output", "List of devices attached\n10.0.2.2:5555\tdevice\n")
                        .toString()
                }
                else -> "{}"
            }
        }

        override fun destroy(handle: Long) {
            running = false
        }
    }

    @Test
    fun initCleansLegacyProotDirectoriesAndConfiguresCallbacks() {
        File(filesDir, "linux/rootfs/bin").apply { mkdirs() }.let { File(it, "sh").writeText("legacy") }
        File(cacheDir, "deskfleet-proot").apply { mkdirs() }.let { File(it, "debian.tar").writeText("legacy") }

        val fake = FakeNativeRuntime()
        var serviceStarts = 0
        var serviceStops = 0
        val host = UnkernelDaemonHost(
            filesDir = filesDir,
            cacheDir = cacheDir,
            versionName = "0.25.0",
            fallbackMachineName = "Pixel 9",
            physicalMemoryBytes = 8L shl 30,
            runtime = fake,
            assetOpener = EmbeddedAssetOpener { name ->
                if (name == UnkernelDaemonHost.EMBEDDED_SCRCPY_ASSET) ByteArrayInputStream("scrcpy-jar-bytes".toByteArray()) else null
            },
            startKeepAliveService = { serviceStarts += 1 },
            stopKeepAliveService = { serviceStops += 1 },
            hostNetworkProvider = { """{"dns":["192.168.1.1"],"httpProxy":"http://192.168.1.2:7890"}""" },
        )

        assertFalse(File(filesDir, "linux").exists())
        assertFalse(File(cacheDir, "deskfleet-proot").exists())
        assertEquals(File(filesDir, "unkernel").absolutePath, fake.createdConfig.getString("vmDir"))
        assertFalse(fake.createdConfig.getBoolean("enableTrapHandler"))

        val cb = requireNotNull(fake.callbacks)
        val env = JSONObject(requireNotNull(cb.onHostCall("daemon_env", "")))
        assertEquals(UnkernelDaemonHost.GUEST_SCRCPY_PATH, env.getString("DESKFLEET_ANDROID_SCRCPY_SERVER"))
        assertEquals("adb", JSONArray(requireNotNull(cb.onHostCall("apt_packages", ""))).getString(0))

        val staged = JSONArray(requireNotNull(cb.onHostCall("staged_files", ""))).getJSONObject(0)
        assertEquals(UnkernelDaemonHost.GUEST_SCRCPY_PATH, staged.getString("guestPath"))
        assertEquals("scrcpy-jar-bytes", String(Base64.getDecoder().decode(staged.getString("contentBase64"))))

        val logs = mutableListOf<String>()
        val states = mutableListOf<String>()
        host.addLogListener { logs += it }
        host.addStateListener { states += it }
        cb.onEvent("log", "hello\n")
        cb.onEvent("state", """{"enabled":true,"status":"starting"}""")
        assertEquals(listOf("hello\n"), logs)
        assertEquals(listOf("""{"enabled":true,"status":"starting"}"""), states)

        host.setEnabled(true)
        assertEquals(1, serviceStarts)
        assertTrue(host.isRunning())
        assertTrue(host.isAdbAvailable())

        val adbRes = host.runAdb("connect", "10.0.2.2:5555")
        assertEquals(0, adbRes.exitCode)
        assertEquals("/usr/bin/adb 'connect' '10.0.2.2:5555'", fake.executedCommands.last())

        host.settings(listOf("set", "remoteAgents.allowRead", "true"))
        assertEquals("""["set","remoteAgents.allowRead","true"]""", fake.lastSettingsArgsJson)

        host.setEnabled(false)
        assertEquals(1, serviceStops)
        assertFalse(host.isRunning())
    }
}
